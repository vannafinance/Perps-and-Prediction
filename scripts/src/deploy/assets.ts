/**
 * Phase 2, the assets: each token's price source (`set_price_source`) and its registration (`admin_register_asset`),
 * then its risk settings, direct deposits and place on the allow-list whenever they differ from the config.
 */
import { PublicKey, SystemProgram } from "@solana/web3.js";
import { AssetSpec, capUnits, tokenProgramOf } from "../lib/config";
import { oracleMetas } from "../lib/oracle";
import { assetConfigPda, ORACLE, priceBookPda, protocolConfigPda } from "../lib/pda";
import { configIx, Ctx, fetchCore, same, Step } from "./context";
import { kindByte, oracleOf } from "./sources";

/** The price book's sources, by mint. */
export async function priceSources(ctx: Ctx): Promise<Map<string, unknown>> {
  const book: any = await (ctx.oracle.account as any).priceBook.fetchNullable(priceBookPda());
  const sources = new Map<string, unknown>();
  for (const source of book ? book.sources.slice(0, book.count) : []) sources.set(source.mint.toBase58(), { kind: source.kind, config: source.config });
  return sources;
}

/** The asset indexes on the collateral allow-list. */
export async function allowedTokens(ctx: Ctx): Promise<number[]> {
  const current = await fetchCore(ctx, "protocolConfig", protocolConfigPda()[0]);
  return current ? current.allowedTokens.filter((i: number) => i !== 65535) : [];
}

async function assetStepsFor(ctx: Ctx, symbol: string, spec: AssetSpec, sources: Map<string, unknown>, allowed: number[]): Promise<Step[]> {
  const { cfg, core, oracle, admin } = ctx;
  const mint = new PublicKey(spec.mint);
  const [protocolConfig] = protocolConfigPda();
  const [assetConfig] = assetConfigPda(mint);
  const { kind, config, accounts } = oracleOf(cfg, spec.oracle);
  const setSource = await oracle.methods
    .setPriceSource(kind, config)
    .accounts({ admin, protocolConfig, priceBook: priceBookPda(), mint } as any)
    .remainingAccounts(oracleMetas(accounts))
    .instruction();
  const maxCollateral = capUnits(spec.maxCollateralPerMargin, spec.decimals);
  const deposits = spec.deposit ?? true;
  const current = await fetchCore(ctx, "assetConfig", assetConfig);
  if (!current) {
    const register = await core.methods
      .adminRegisterAsset(maxCollateral, spec.collateral, !!spec.acceptIssuerControls, deposits)
      .accounts({ admin, payer: admin, protocolConfig, underlyingMint: mint, assetConfig, oracle: ORACLE, tokenProgram: tokenProgramOf(spec), systemProgram: SystemProgram.programId } as any)
      .remainingAccounts(oracleMetas([priceBookPda(), ...accounts]))
      .instruction();
    const traits = [spec.collateral ? "collateral" : "not collateral", ...(cfg.pools[symbol] ? ["borrowable from its pool"] : []), ...(deposits ? [] : ["no direct deposits"])];
    return [{ what: `register ${symbol} (${traits.join(", ")})`, ixs: [setSource, register] }];
  }
  const steps: Step[] = [];
  if (!same(sources.get(mint.toBase58()), { kind: kindByte(kind), config })) steps.push({ what: `update ${symbol}'s price source`, ixs: [setSource] });
  if (!same([maxCollateral.toString(), spec.collateral], [current.maxCollateralPerMargin.toString(), current.collateralEnabled])) {
    const ix = await configIx(ctx, { assetLimits: { maxCollateralPerMargin: maxCollateral, collateralEnabled: spec.collateral } }, { assetConfig });
    steps.push({ what: `update ${symbol}'s risk settings`, ixs: [ix] });
  }
  if (!!current.depositsEnabled !== deposits) {
    const ix = await configIx(ctx, { assetDeposits: { enabled: deposits } }, { assetConfig });
    steps.push({ what: `${deposits ? "allow" : "stop"} direct ${symbol} deposits`, ixs: [ix] });
  }
  if (spec.collateral && !allowed.includes(current.assetIndex)) {
    const ix = await configIx(ctx, { tokenAllowed: { allowed: true } }, { assetConfig, mint });
    steps.push({ what: `put ${symbol} back on the collateral allow-list`, ixs: [ix] });
  }
  return steps;
}

export async function assetSteps(ctx: Ctx, symbols: string[]): Promise<Step[]> {
  const [sources, allowed] = await Promise.all([priceSources(ctx), allowedTokens(ctx)]);
  const steps: Step[] = [];
  for (const symbol of symbols) {
    const spec = ctx.cfg.assets[symbol];
    if (!spec) throw new Error(`asset "${symbol}" is not in the network config`);
    steps.push(...(await assetStepsFor(ctx, symbol, spec, sources, allowed)));
  }
  return steps;
}

/** What every `npm run devnet` command shares: its context, account reads, and the margin's health as the program sees it. */
import * as anchor from "@coral-xyz/anchor";
import { PublicKey } from "@solana/web3.js";
import { agentAs, coreConstant, log } from "../lib/chain";
import { ata, toBigInt, tokenBalance } from "../lib/cli";
import {
  accrue,
  borrowLineWad,
  calculateHealth,
  debtSharesToAssetsUp,
  healthLineWad,
  RateCurve,
  ReserveLike,
} from "../lib/math";
import { debtPositionPda, marginPda, priceBookPda, protocolConfigPda, reservePda } from "../lib/pda";
import { AssetKey, ASSET_DECIMALS, ASSET_MINTS } from "../lib/tokens";
import { refreshOraclesOnFork } from "../fork/pyth";
import { receiptUnderlying } from "../protocols/kamino";
import { perenaShareValue } from "../protocols/perena";
import { AssetIndexInfo, countedTokens, EMPTY_ASSET_INDEX, fetchAllowedTokens, getAssetIndexMap, PositionKey } from "./positions";
import { readPrice, valueOf } from "./prices";

export interface Ctx {
  args: Record<string, string>;
  conn: anchor.web3.Connection;
  wallet: anchor.web3.Keypair;
  anchorWallet: anchor.Wallet;
  program: anchor.Program;
}

export type Command = (ctx: Ctx) => Promise<void>;

export const U128_MAX = new anchor.BN("340282366920938463463374607431768211455");
export const MODE_NAMES = ["Normal", "BorrowPaused", "WithdrawOnly", "Halted"];
export const RESERVE_STATUS_NAMES = ["Active", "SupplyOnly", "RepayOnly", "Frozen"];

/** Makes the prices of `assets` fresh on the fork; with none named, every price the CLI and `config/fork.json` read. */
export async function refreshOracles(ctx: Ctx, assets?: AssetKey[]): Promise<void> {
  const all = assets ?? (Object.keys(ASSET_MINTS) as AssetKey[]);
  log("refreshing oracles", `${all.join(" + ")} (Kamino cTokens use their underlying's)`);
  await refreshOraclesOnFork(ctx.conn, ctx.anchorWallet, all, assets === undefined);
}

export async function fetchAccount(program: anchor.Program, name: string, address: PublicKey): Promise<any> {
  return (program.account as Record<string, { fetch(a: PublicKey): Promise<any> }>)[name].fetch(address);
}

export function rateCurveFromAccount(curve: any): RateCurve {
  return {
    linearCoeffWad: toBigInt(curve.linearCoeffWad),
    jumpCoeffWad: toBigInt(curve.jumpCoeffWad),
    rateMultiplierWad: toBigInt(curve.rateMultiplierWad),
  };
}

function reserveFromAccount(reserveAcc: any): ReserveLike {
  return {
    accountedLiquidityAssets: toBigInt(reserveAcc.accountedLiquidityAssets),
    totalBorrowAssets: toBigInt(reserveAcc.totalBorrowAssets),
    accruedProtocolFees: toBigInt(reserveAcc.accruedProtocolFees),
    interestRemainderWad: toBigInt(reserveAcc.interestRemainderWad),
    feeRemainder: toBigInt(reserveAcc.feeRemainder),
    lastUpdateTimestamp: toBigInt(reserveAcc.lastUpdateTimestamp),
    rateCurve: rateCurveFromAccount(reserveAcc.rateCurve),
    reserveFactorBps: reserveAcc.reserveFactorBps,
  };
}

/** The pool as the program would book it now: interest accrued up to the wall clock. */
export function liveAccrual(reserveAcc: any) {
  return accrue(reserveFromAccount(reserveAcc), BigInt(Math.floor(Date.now() / 1000)));
}

/** What a margin owes in `debt`'s token now, rounded up as the program rounds it. */
export async function liveDebt(program: anchor.Program, margin: PublicKey, mint: PublicKey): Promise<bigint> {
  const [reserve] = reservePda(mint);
  const reserveAcc = await fetchAccount(program, "reserve", reserve);
  const position = await fetchAccount(program, "debtPosition", debtPositionPda(margin, reserve)[0]);
  return debtSharesToAssetsUp(toBigInt(position.borrowShares), toBigInt(reserveAcc.totalBorrowShares), liveAccrual(reserveAcc).newTotalBorrowAssets);
}

/**
 * Warns before a close-out the liquidator may be unable to pay for: it repays every debt in full, from its account for
 * each debt token after the margin's own balance of that token. The transaction is simulated before it is sent, so a
 * short liquidator only gets a failed simulation; this says which token is short first.
 */
export async function warnIfShort(ctx: Ctx, margin: PublicKey, debts: { mint: PublicKey; tokenProgram: PublicKey }[]): Promise<void> {
  const { conn, program, wallet } = ctx;
  const balance = async (account: PublicKey) => ((await conn.getAccountInfo(account)) ? tokenBalance(conn, account) : 0n);
  for (const debt of debts) {
    const owed = await liveDebt(program, margin, debt.mint);
    const fromMargin = await balance(ata(margin, debt.mint, debt.tokenProgram));
    const held = await balance(ata(wallet.publicKey, debt.mint, debt.tokenProgram));
    const needed = owed > fromMargin ? owed - fromMargin : 0n;
    if (held < needed) {
      log("warning", `${debt.mint.toBase58()}: the liquidator holds ${held} base units; repaying this debt in full needs up to ${needed} more than the margin's own ${fromMargin}`);
    }
  }
}

async function positionValue(conn: anchor.web3.Connection, info: AssetIndexInfo, raw: bigint, roundUp: boolean): Promise<bigint> {
  if (info.share) return perenaShareValue(conn, info.share, raw);
  const price = await readPrice(conn, info.priceKey);
  if (!price.fresh) console.warn(`[oracle] ${info.priceKey} price is stale (${price.source}); the program would refuse it`);
  if (info.receipt) return valueOf(price, await receiptUnderlying(conn, info.receipt, raw), ASSET_DECIMALS[info.priceKey], roundUp);
  return valueOf(price, raw, info.decimals, roundUp);
}

/** The price book's entry for `mint`, as the CLI prints it. */
export async function priceSourceOf(ctx: Ctx, mint: PublicKey) {
  const oracle = agentAs(ctx.conn, ctx.wallet, "vanna_oracle");
  const book: any = await (oracle.account as any).priceBook.fetchNullable(priceBookPda());
  const source = book?.sources.slice(0, book.count).find((s: any) => s.mint.equals(mint));
  if (!source) return null;
  const c = source.config;
  return {
    kind: ["none", "market", "kamino", "perena"][source.kind] ?? `unknown ${source.kind}`,
    decimals: source.decimals,
    scopePrices: c.scopePrices.toBase58(),
    scopeChain: c.scopeChain,
    scopeTwapChain: c.scopeTwapChain,
    pythPrice: c.pythPrice.toBase58(),
    pythFactor: c.pythFactor.toBase58(),
    receiptAccount: c.receiptAccount.toBase58(),
    receiptProgram: c.receiptProgram.toBase58(),
    maxAgeSecs: c.maxAgeSecs,
    maxTwapDivergenceBps: c.maxTwapDivergenceBps,
    maxConfidenceBps: c.maxConfidenceBps,
  };
}

/** The lines in force on chain (`ConfigUpdate::HealthLine`, `ConfigUpdate::BorrowLine`), as WADs. */
export async function protocolLines(program: anchor.Program): Promise<{ liquidation: bigint; borrow: bigint }> {
  const config = await fetchAccount(program, "protocolConfig", protocolConfigPda()[0]);
  const defaultBorrowLine = Number(coreConstant("DEFAULT_BORROW_LINE_BPS"));
  return { liquidation: healthLineWad(config.healthLineBps), borrow: borrowLineWad(config.borrowLineBps, config.healthLineBps, defaultBorrowLine) };
}

type Breakdown = { asset: PositionKey; decimals: number; amountRaw: bigint; valueUsd: bigint }[];

/** Every counted token and every debt of `owner`'s margin, priced, and its health as the program computes it. */
export async function computePositionHealth(program: anchor.Program, conn: anchor.web3.Connection, owner: PublicKey) {
  const [margin] = marginPda(owner);
  const marginAcc = await fetchAccount(program, "marginAccount", margin);
  const byIndex = new Map<number, AssetIndexInfo>(Object.values(await getAssetIndexMap(program)).map((info) => [info.index, info]));

  const collateralBreakdown: Breakdown = [];
  const counts = await countedTokens(program, marginAcc);
  for (const idx of await fetchAllowedTokens(program)) {
    const info = byIndex.get(idx);
    if (!info || !counts(idx)) continue;
    const amountRaw = await tokenBalance(conn, ata(margin, info.mint, info.tokenProgram)).catch(() => 0n);
    collateralBreakdown.push({ asset: info.key, decimals: info.decimals, amountRaw, valueUsd: await positionValue(conn, info, amountRaw, false) });
  }

  const debtBreakdown: Breakdown = [];
  for (const idx of marginAcc.debtAssetIndexes as number[]) {
    const info = idx === EMPTY_ASSET_INDEX ? undefined : byIndex.get(idx);
    if (!info) continue;
    const amountRaw = await liveDebt(program, margin, info.mint);
    debtBreakdown.push({ asset: info.key, decimals: info.decimals, amountRaw, valueUsd: await positionValue(conn, info, amountRaw, true) });
  }

  // Health as the program computes it: every counted position at its full value, no per-asset weights.
  const health = calculateHealth(
    collateralBreakdown.map((c) => ({ collateralValue: c.valueUsd })),
    debtBreakdown.map((d) => ({ debtValue: d.valueUsd })),
  );
  return { margin, collateralBreakdown, debtBreakdown, health };
}

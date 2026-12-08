/**
 * The gamma vaults' deploy (`vanna_hedging_vault`): three vaults (SOL, ETH, BTC) that write weekly calls on Vanna's
 * options venue (`vanna_options`) and hold a long Phoenix perp against them, each with its own caps from
 * `config/gamma-vaults.json`, then the Vanna side a margin needs to hold their shares.
 *
 * It runs after the basis deploy (`npm run basis-vaults -- apply`), which deploys and initializes the vault program,
 * prices PHUSD and registers the program as an integration. `run()` makes the chain match the config in two phases,
 * each planned only where the chain differs, so re-running is safe:
 * - vaults: `create_gamma_vault` for each vault missing, `update_gamma_vault` when a live one's caps differ;
 * - vanna: each share's price source (`PhoenixGamma`: the oracle values the vault itself, its idle USDC, its options
 *   position at the venue's cost to close it and its Phoenix account) and its registration as collateral, and the
 *   vault program as an integration (already there after the basis deploy).
 *
 * Nothing is restated that the chain holds: Phoenix's accounts and each market come from Phoenix's global config and
 * perp asset map; the venue's USDC, its listed underlyings and their Pyth feeds from the venue's own config (each
 * vault's underlying must be listed there with the feed the config names, which `tests/basis_vault` checks is the
 * one the oracle pins); USDC's and PHUSD's price accounts from the price book. The program's ids, seeds and ceilings
 * come from its IDL.
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { Connection, Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import { randomBytes } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { agentAs, loadIdl, pythFeedAccount, SCRIPTS_DIR } from "../lib/chain";
import { toBaseUnits } from "../lib/cli";
import { Cap, capUnits } from "../lib/config";
import { oracleMetas } from "../lib/oracle";
import { assetConfigPda, ORACLE, priceBookPda, protocolConfigPda } from "../lib/pda";
import { allowedTokens, priceSources } from "../deploy/assets";
import { configIx, Ctx, fetchCore, same, Step } from "../deploy/context";
import { programIntegrationSteps } from "../deploy/integrations";
import { execute, Mode } from "../deploy/run";
import { emptyOracleConfig, kindByte, SourceKind } from "../deploy/sources";
import {
  authorityPda,
  configPda,
  marketOf,
  PHOENIX_GLOBAL_CONFIG,
  PHOENIX_LOG_AUTHORITY,
  PHOENIX_PROGRAM_ID,
  PhoenixView,
  readMarkets,
  readPhoenix,
  SHARE_DECIMALS,
  shareMintPda,
  splinePda,
  traderPda,
  VAULT_NAME,
} from "../basis/deploy";

/* PROGRAM CONSTANTS, FROM THE IDLS */

const VAULT_IDL = loadIdl(VAULT_NAME);

function vaultConstant(name: string): string {
  const constant = (VAULT_IDL as any).constants?.find((c: any) => c.name === name);
  if (!constant) throw new Error(`the ${VAULT_NAME} IDL has no constant ${name}: rebuild it with \`anchor idl build -p ${VAULT_NAME}\``);
  return constant.value;
}
const vaultSeed = (name: string) => Buffer.from(JSON.parse(vaultConstant(name)) as number[]);
const vaultNumber = (name: string) => Number(vaultConstant(name));

export const OPTIONS_PROGRAM = new PublicKey(vaultConstant("OPTIONS_PROGRAM"));
export const OPTIONS_VENUE = new PublicKey(vaultConstant("OPTIONS_VENUE"));
const GAMMA_VAULT_SEED = vaultSeed("GAMMA_VAULT_SEED");
const MIN_CALL_COLLATERAL_BPS = vaultNumber("MIN_CALL_COLLATERAL_BPS");
const MAX_CALL_COLLATERAL_BPS = vaultNumber("MAX_CALL_COLLATERAL_BPS");
const MAX_STRIKE_BPS = vaultNumber("MAX_STRIKE_BPS");
const MAX_GAMMA_EXPIRY_SECS = vaultNumber("MAX_GAMMA_EXPIRY_SECS");
const MAX_OPTION_BAND_BPS = vaultNumber("MAX_OPTION_BAND_BPS");
const MAX_KEEPER_BAND_BPS = vaultNumber("MAX_KEEPER_BAND_BPS");
const MIN_MARGIN_BPS = vaultNumber("MIN_MARGIN_BPS");
/** An option contract is one unit of the asset, in six decimals (`vanna_options::state::CONTRACT`). */
const CONTRACT_DECIMALS = 6;
const BPS = 10_000;
/** The venue's position PDA of a margin: the vault's authority holds one (`vanna_options::state::Position::address`). */
const POSITION_SEED = Buffer.from("position");
const OPTIONS_NAME = "vanna_options";
/** The price book's byte for `SourceKind::PhoenixGamma`. */
const PHOENIX_GAMMA = 5;

/* CONFIG FILE */

export interface GammaParamsSpec {
  /** Contracts (whole units of the asset) written and on order at once. */
  maxCalls: string;
  /** USDC kept behind each call written, in bps of spot. */
  callCollateralBps: number;
  /** The strike range, in bps above spot, and the furthest expiry, in seconds from now. */
  minStrikeBps: number;
  maxStrikeBps: number;
  maxExpirySecs: number;
  /** The least premium a write accepts, in bps of spot per contract. */
  minPremiumBps: number;
  /** How far above the venue's mark the keeper may buy a call back. */
  optionBandBps: number;
  /** USDC kept idle for instant withdrawals, in bps of the vault's value. */
  minIdleBps: number;
  /** USD amounts are whole dollars. */
  maxDepositUsd: string;
  maxNavUsd: string;
  keeperBandBps: number;
  maxRebalanceUsd: string;
  marginBps: number;
  /** At creation only: afterwards the keeper opens and closes deposits, and the deploy leaves them as they are. */
  depositsOpen: boolean;
}

export interface GammaSpec {
  /** The asset the calls and the perp are on; the vault's address is the program's PDA of it. It is never held. */
  assetMint: string;
  /** The asset's index on the options venue, and the Pyth feed the venue lists there. */
  underlying: number;
  feed: string;
  /**
   * The accounts the oracle reads the Phoenix market's index from (`vanna_oracle::phoenix::MARKETS`): the network's
   * Scope prices and/or a Pyth feed, as for the basis vault on the same market.
   */
  index: { scope?: boolean; pyth?: string };
  params: GammaParamsSpec;
  /** The share token as a margin's collateral. */
  share: { maxCollateralPerMargin?: Cap; collateral: boolean; deposit?: boolean };
}

/** `config/gamma-vaults.json`. Each vault is keyed by its Phoenix market's symbol. */
export interface GammaConfig {
  vaults: Record<string, GammaSpec>;
}

export function loadGammaConfig(file?: string): GammaConfig {
  const at = file ?? path.join(SCRIPTS_DIR, "config", "gamma-vaults.json");
  const cfg = JSON.parse(fs.readFileSync(at, "utf8")) as GammaConfig;
  checkGammaConfig(cfg);
  return cfg;
}

/** Checked before anything reaches a network: keys, each vault once, and the ceilings the program enforces. */
export function checkGammaConfig(cfg: GammaConfig): void {
  const seen = new Set<string>();
  const indices = new Set<number>();
  for (const [symbol, spec] of Object.entries(cfg.vaults)) {
    const fail = (why: string): never => {
      throw new Error(`gamma vault ${symbol}: ${why}`);
    };
    const mint = new PublicKey(spec.assetMint).toBase58();
    if (seen.has(mint)) fail(`asset ${mint} is listed twice (one vault per asset)`);
    seen.add(mint);
    if (!Number.isInteger(spec.underlying) || spec.underlying < 0 || spec.underlying > 255) fail("underlying must be the venue's index, 0 to 255");
    if (indices.has(spec.underlying)) fail(`underlying ${spec.underlying} is another vault's`);
    indices.add(spec.underlying);
    if (!/^[0-9a-f]{64}$/.test(spec.feed)) fail("feed is not a Pyth feed id");
    if (spec.index.pyth !== undefined && !/^[0-9a-f]{64}$/.test(spec.index.pyth)) fail("index.pyth is not a Pyth feed id");
    if (!spec.index.scope && !spec.index.pyth) fail("the index has no price account");
    const p = spec.params;
    toBaseUnits(p.maxCalls, CONTRACT_DECIMALS);
    for (const name of ["maxDepositUsd", "maxNavUsd", "maxRebalanceUsd"] as const) toBaseUnits(p[name], 6);
    if (p.callCollateralBps < MIN_CALL_COLLATERAL_BPS || p.callCollateralBps > MAX_CALL_COLLATERAL_BPS) {
      fail(`callCollateralBps must be ${MIN_CALL_COLLATERAL_BPS} to ${MAX_CALL_COLLATERAL_BPS}`);
    }
    if (p.minStrikeBps <= 0 || p.minStrikeBps > p.maxStrikeBps || p.maxStrikeBps > MAX_STRIKE_BPS) {
      fail(`the strike range must be above 0, minStrikeBps at most maxStrikeBps, and maxStrikeBps at most ${MAX_STRIKE_BPS}`);
    }
    if (p.maxExpirySecs <= 0 || p.maxExpirySecs > MAX_GAMMA_EXPIRY_SECS) fail(`maxExpirySecs must be 1 to ${MAX_GAMMA_EXPIRY_SECS}`);
    if (p.minPremiumBps < 0 || p.minPremiumBps >= BPS) fail(`minPremiumBps must be under ${BPS}`);
    if (p.optionBandBps < 0 || p.optionBandBps > MAX_OPTION_BAND_BPS) fail(`optionBandBps must be at most ${MAX_OPTION_BAND_BPS}`);
    if (p.minIdleBps < 0 || p.minIdleBps > BPS) fail(`minIdleBps must be at most ${BPS}`);
    if (p.keeperBandBps <= 0 || p.keeperBandBps > MAX_KEEPER_BAND_BPS) fail(`keeperBandBps must be above 0 and at most ${MAX_KEEPER_BAND_BPS}`);
    if (p.marginBps < MIN_MARGIN_BPS) fail(`marginBps must be at least ${MIN_MARGIN_BPS}`);
  }
}

/** The program's `GammaParams`. */
export function gammaParams(spec: GammaParamsSpec) {
  return {
    maxCalls: toBaseUnits(spec.maxCalls, CONTRACT_DECIMALS),
    callCollateralBps: spec.callCollateralBps,
    minStrikeBps: spec.minStrikeBps,
    maxStrikeBps: spec.maxStrikeBps,
    maxExpirySecs: spec.maxExpirySecs,
    minPremiumBps: spec.minPremiumBps,
    optionBandBps: spec.optionBandBps,
    minIdleBps: spec.minIdleBps,
    maxDepositUsd: toBaseUnits(spec.maxDepositUsd, 6),
    maxNavUsd: toBaseUnits(spec.maxNavUsd, 6),
    keeperBandBps: spec.keeperBandBps,
    maxRebalanceUsd: toBaseUnits(spec.maxRebalanceUsd, 6),
    marginBps: spec.marginBps,
    depositsOpen: spec.depositsOpen,
  };
}

/* CONTEXT AND ACCOUNTS */

export interface GammaCtx {
  cfg: GammaConfig;
  conn: Connection;
  /** Who signs the admin steps: the keypair, or a multisig the steps are exported for. */
  admin: PublicKey;
  vault: anchor.Program;
  options: anchor.Program;
}

export function createGammaContext(cfg: GammaConfig, conn: Connection, signer: Keypair | null, admin: PublicKey = signer!.publicKey): GammaCtx {
  // Building instructions needs a wallet even when nothing is signed here.
  const wallet = signer ?? Keypair.generate();
  return { cfg, conn, admin, vault: agentAs(conn, wallet, VAULT_NAME), options: agentAs(conn, wallet, OPTIONS_NAME) };
}

const vaultId = (ctx: GammaCtx) => ctx.vault.programId;
export const gammaVaultPda = (program: PublicKey, assetMint: PublicKey) =>
  PublicKey.findProgramAddressSync([GAMMA_VAULT_SEED, assetMint.toBuffer()], program)[0];
export const positionPda = (owner: PublicKey) => PublicKey.findProgramAddressSync([POSITION_SEED, owner.toBuffer()], OPTIONS_PROGRAM)[0];

/** A gamma vault's accounts: as it is on chain, or as `create_gamma_vault` will make it. */
export interface GammaAccounts {
  symbol: string;
  gammaVault: PublicKey;
  authority: PublicKey;
  shareMint: PublicKey;
  /** The authority's USDC account: the vault's idle cash. */
  usdcAccount: PublicKey;
  trader: PublicKey;
  optionsPosition: PublicKey;
  orderbook: PublicKey;
}

function plannedAccounts(program: PublicKey, symbol: string, assetMint: PublicKey, nonce: anchor.BN, orderbook: PublicKey, usdc: PublicKey): GammaAccounts {
  const gammaVault = gammaVaultPda(program, assetMint);
  const authority = authorityPda(program, gammaVault, nonce);
  return {
    symbol,
    gammaVault,
    authority,
    shareMint: shareMintPda(program, gammaVault),
    usdcAccount: getAssociatedTokenAddressSync(usdc, authority, true, TOKEN_PROGRAM_ID),
    trader: traderPda(authority),
    optionsPosition: positionPda(authority),
    orderbook,
  };
}

function liveAccounts(symbol: string, gammaVault: PublicKey, live: any): GammaAccounts {
  return {
    symbol,
    gammaVault,
    authority: live.authority,
    shareMint: live.shareMint,
    usdcAccount: live.usdcAccount,
    trader: live.traderAccount,
    optionsPosition: live.optionsPosition,
    orderbook: live.orderbook,
  };
}

const fetchVault = (ctx: GammaCtx, name: string, address: PublicKey): Promise<any> => (ctx.vault.account as any)[name].fetchNullable(address);

/** A random authority nonce: Phoenix lets anyone register a trader for any authority, so a guessable one could be taken. */
function randomNonce(): anchor.BN {
  return new anchor.BN(randomBytes(8), "le");
}

/** The vault program's config: the basis deploy creates it. */
async function programConfig(ctx: GammaCtx): Promise<any> {
  const config = await fetchVault(ctx, "config", configPda(vaultId(ctx)));
  if (!config) throw new Error("the vault program is not initialized on this network: run `npm run basis-vaults -- apply` first");
  if (!config.admin.equals(ctx.admin)) throw new Error(`the vault program's admin is ${config.admin.toBase58()}; sign with it (--keypair) or build for it (--admin)`);
  return config;
}

/**
 * The options venue's config, checked against the gamma config: its USDC must be the vault program's, and each
 * vault's underlying listed at its index with the feed the config names.
 */
export async function readVenue(ctx: GammaCtx, usdc: PublicKey): Promise<any> {
  const account = await ctx.conn.getAccountInfo(OPTIONS_VENUE);
  if (!account?.owner.equals(OPTIONS_PROGRAM)) {
    throw new Error(`Vanna's options venue (${OPTIONS_VENUE.toBase58()}, program ${OPTIONS_PROGRAM.toBase58()}) is not live on this network`);
  }
  const venue: any = await (ctx.options.account as any).config.fetch(OPTIONS_VENUE);
  if (!venue.usdcMint.equals(usdc)) throw new Error(`the options venue settles in ${venue.usdcMint.toBase58()}, not the vaults' USDC ${usdc.toBase58()}`);
  for (const [symbol, spec] of Object.entries(ctx.cfg.vaults)) {
    const listed = venue.underlyings[spec.underlying];
    const feed = listed ? Buffer.from(listed.feedId).toString("hex") : "";
    if (!listed?.listed || feed !== spec.feed) {
      throw new Error(`gamma vault ${symbol}: the venue's underlying ${spec.underlying} is ${listed?.listed ? `listed with feed ${feed}` : "not listed"}, not ${spec.feed}`);
    }
  }
  return venue;
}

/* PHASES */

/** `create_gamma_vault` for each vault missing; `update_gamma_vault` for each live one whose caps differ. */
async function vaultSteps(ctx: GammaCtx, config: any, phoenix: PhoenixView, vaults: GammaAccounts[]): Promise<Step[]> {
  const program = vaultId(ctx);
  const configKey = configPda(program);
  const markets = await readMarkets(ctx.conn, phoenix.perpAssetMap);
  const steps: Step[] = [];
  for (const [symbol, spec] of Object.entries(ctx.cfg.vaults)) {
    const assetMint = new PublicKey(spec.assetMint);
    const gammaVault = gammaVaultPda(program, assetMint);
    const live = await fetchVault(ctx, "gammaVault", gammaVault);
    if (live) {
      vaults.push(liveAccounts(symbol, gammaVault, live));
      if (live.underlying !== spec.underlying) throw new Error(`gamma vault ${symbol} is live on the venue's underlying ${live.underlying}, not ${spec.underlying}`);
      // Deposits are the keeper's to open and close: an update keeps them as they are.
      const params = { ...gammaParams(spec.params), depositsOpen: live.params.depositsOpen };
      if (!same(live.params, params)) {
        const ix = await ctx.vault.methods.updateGammaVault(params).accountsPartial({ admin: ctx.admin, config: configKey, gammaVault }).instruction();
        steps.push({ what: `update the ${symbol} gamma vault's caps`, ixs: [ix] });
      }
      continue;
    }

    const mint = await ctx.conn.getAccountInfo(assetMint);
    if (!mint?.owner.equals(TOKEN_PROGRAM_ID)) throw new Error(`the ${symbol} gamma vault's asset ${assetMint.toBase58()} is not an SPL Token mint on this network`);
    const market = marketOf(markets, symbol);
    const orderbook = await ctx.conn.getAccountInfo(market.orderbook);
    if (!orderbook?.owner.equals(PHOENIX_PROGRAM_ID)) throw new Error(`Phoenix's ${symbol} order book ${market.orderbook.toBase58()} does not exist`);
    // A nonce whose trader someone already registered would fail the vault; draw another.
    let nonce = randomNonce();
    let a = plannedAccounts(program, symbol, assetMint, nonce, market.orderbook, config.usdcMint);
    while (await ctx.conn.getAccountInfo(a.trader)) {
      nonce = randomNonce();
      a = plannedAccounts(program, symbol, assetMint, nonce, market.orderbook, config.usdcMint);
    }
    vaults.push(a);
    const ix = await ctx.vault.methods
      .createGammaVault(
        { assetId: market.assetId, baseLotDecimals: market.baseLotDecimals, tickSize: market.tickSize },
        spec.underlying,
        gammaParams(spec.params),
        nonce,
      )
      .accountsPartial({
        admin: ctx.admin,
        config: configKey,
        assetMint,
        gammaVault: a.gammaVault,
        authority: a.authority,
        shareMint: a.shareMint,
        usdcMint: config.usdcMint,
        phoenixMint: config.phoenixMint,
        vaultUsdc: a.usdcAccount,
        vaultPhoenix: getAssociatedTokenAddressSync(config.phoenixMint, a.authority, true, TOKEN_PROGRAM_ID),
        queueShares: getAssociatedTokenAddressSync(a.shareMint, a.authority, true, TOKEN_PROGRAM_ID),
        traderAccount: a.trader,
        phoenixProgram: PHOENIX_PROGRAM_ID,
        logAuthority: PHOENIX_LOG_AUTHORITY,
        globalConfig: PHOENIX_GLOBAL_CONFIG,
        orderbook: market.orderbook,
        splineCollection: splinePda(market.orderbook),
        perpAssetMap: phoenix.perpAssetMap,
        optionsProgram: OPTIONS_PROGRAM,
        venue: OPTIONS_VENUE,
        optionsPosition: a.optionsPosition,
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      } as any)
      .instruction();
    steps.push({
      what: `create the ${symbol} gamma vault ${a.gammaVault.toBase58()} on Phoenix's ${symbol} market (asset ${market.assetId}) and the venue's underlying ${spec.underlying}; Phoenix must then onboard its trader ${a.trader.toBase58()}`,
      ixs: [ix],
    });
  }
  return steps;
}

/** The accounts a stored market source reads: its Scope prices and Pyth feeds. */
function storedAccounts(source: any): PublicKey[] {
  const c = source.config;
  return [c.scopePrices, c.pythPrice, c.pythFactor].filter((k: PublicKey) => !k.equals(PublicKey.default));
}

/**
 * The accounts the oracle reads to price a gamma share: the vault, its share mint and USDC account, the venue, the
 * options position and the asset's Pyth feed there, Phoenix's global config, asset map, the vault's trader and the
 * market's order book, the market's index, PHUSD's price and USDC's. A deposit or a withdrawal passes every series the
 * position holds too (`legs`).
 */
export function shareOracleAccounts(v: GammaAccounts, phoenix: PhoenixView, feed: string, index: PublicKey[], phusd: PublicKey[], usdc: PublicKey[], legs: PublicKey[] = []): PublicKey[] {
  return [
    v.gammaVault,
    v.shareMint,
    v.usdcAccount,
    OPTIONS_VENUE,
    v.optionsPosition,
    pythFeedAccount(feed),
    PHOENIX_GLOBAL_CONFIG,
    phoenix.perpAssetMap,
    v.trader,
    v.orderbook,
    ...legs,
    ...index,
    ...phusd,
    ...usdc,
  ];
}

/** The accounts of a vault's market index, from the network config's Scope prices and the Pyth feed named. */
export function indexAccounts(core: Ctx, spec: GammaSpec): PublicKey[] {
  return [...(spec.index.scope ? [new PublicKey(core.cfg.scopePrices)] : []), ...(spec.index.pyth ? [pythFeedAccount(spec.index.pyth)] : [])];
}

/** The share's setting in the price book: the vault as its receipt, the vault program as the receipt's program. */
export function shareSource(program: PublicKey, gammaVault: PublicKey) {
  return { kind: { phoenixGamma: {} } as SourceKind, config: { ...emptyOracleConfig(), receiptAccount: gammaVault, receiptProgram: program } };
}

/** Each share's price source and registration, room for them on a margin, and the vault program as an integration. */
async function vannaSteps(ctx: GammaCtx, core: Ctx, config: any, phoenix: PhoenixView, vaults: GammaAccounts[]): Promise<Step[]> {
  const protocol = await fetchCore(core, "protocolConfig", protocolConfigPda()[0]);
  if (!protocol) throw new Error("the Vanna protocol is not deployed on this network: run `npm run deploy` first");
  const program = vaultId(ctx);
  const [sources, allowed] = await Promise.all([priceSources(core), allowedTokens(core)]);
  const usdcSource = sources.get(config.usdcMint.toBase58());
  const phusdSource = sources.get(config.phoenixMint.toBase58());
  if (!usdcSource || !phusdSource) throw new Error("USDC and PHUSD must be priced first: run `npm run deploy` and `npm run basis-vaults -- apply`");
  const usdc = storedAccounts(usdcSource);
  const phusd = storedAccounts(phusdSource);
  const protocolConfig = protocolConfigPda()[0];
  const steps: Step[] = [];

  // Every token on the allow-list and every debt must fit a margin at once.
  let adding = 0;
  for (const v of vaults) {
    if (!ctx.cfg.vaults[v.symbol].share.collateral) continue;
    const current = await fetchCore(core, "assetConfig", assetConfigPda(v.shareMint)[0]);
    if (!current || !allowed.includes(current.assetIndex)) adding += 1;
  }
  if (allowed.length + adding + protocol.maxDebtsPerMargin > protocol.maxAssetsPerMargin) {
    throw new Error(
      `${allowed.length} tokens on the allow-list, ${adding} gamma shares to add and ${protocol.maxDebtsPerMargin} debts do not fit ${protocol.maxAssetsPerMargin} positions per margin: raise maxAssetsPerMargin in the network config and run \`npm run deploy\``,
    );
  }

  for (const v of vaults) {
    const spec = ctx.cfg.vaults[v.symbol];
    const accounts = shareOracleAccounts(v, phoenix, spec.feed, indexAccounts(core, spec), phusd, usdc);
    const { kind, config: setting } = shareSource(program, v.gammaVault);
    const setSource = await core.oracle.methods
      .setPriceSource(kind, setting)
      .accounts({ admin: core.admin, protocolConfig, priceBook: priceBookPda(), mint: v.shareMint } as any)
      .remainingAccounts(oracleMetas(accounts))
      .instruction();
    const [assetConfig] = assetConfigPda(v.shareMint);
    const maxCollateral = capUnits(spec.share.maxCollateralPerMargin, SHARE_DECIMALS);
    const deposits = spec.share.deposit ?? true;
    const current = await fetchCore(core, "assetConfig", assetConfig);
    const name = `${v.symbol} gamma vault shares`;
    if (!current) {
      // The share mint has no freeze authority and no extensions: no issuer controls to accept.
      const register = await core.core.methods
        .adminRegisterAsset(maxCollateral, spec.share.collateral, false, deposits)
        .accounts({ admin: core.admin, payer: core.admin, protocolConfig, underlyingMint: v.shareMint, assetConfig, oracle: ORACLE, tokenProgram: TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId } as any)
        .remainingAccounts(oracleMetas([priceBookPda(), ...accounts]))
        .instruction();
      const traits = [spec.share.collateral ? "collateral" : "not collateral", deposits ? "direct deposits" : "only through the vault"];
      steps.push({ what: `register the ${name} ${v.shareMint.toBase58()} (${traits.join(", ")})`, ixs: [setSource, register] });
      continue;
    }
    if (!same(sources.get(v.shareMint.toBase58()), { kind: kindByte(kind), config: setting })) steps.push({ what: `update the ${name}' price source`, ixs: [setSource] });
    if (!same([maxCollateral.toString(), spec.share.collateral], [current.maxCollateralPerMargin.toString(), current.collateralEnabled])) {
      const ix = await configIx(core, { assetLimits: { maxCollateralPerMargin: maxCollateral, collateralEnabled: spec.share.collateral } }, { assetConfig });
      steps.push({ what: `update the ${name}' risk settings`, ixs: [ix] });
    }
    if (!!current.depositsEnabled !== deposits) {
      const ix = await configIx(core, { assetDeposits: { enabled: deposits } }, { assetConfig });
      steps.push({ what: `${deposits ? "allow" : "stop"} direct deposits of the ${name}`, ixs: [ix] });
    }
    if (spec.share.collateral && !allowed.includes(current.assetIndex)) {
      const ix = await configIx(core, { tokenAllowed: { allowed: true } }, { assetConfig, mint: v.shareMint });
      steps.push({ what: `put the ${name} back on the collateral allow-list`, ixs: [ix] });
    }
  }

  // The basis deploy registers the vault program; this is a no-op after it.
  steps.push(...(await programIntegrationSteps(core, "hedging vault", program)));
  return steps;
}

/** Every phase's steps, planned against the chain as it is now. */
export async function gammaPlan(ctx: GammaCtx, core: Ctx): Promise<{ phase: string; steps: Step[] }[]> {
  const config = await programConfig(ctx);
  const phoenix = await readPhoenix(ctx.conn);
  await readVenue(ctx, config.usdcMint);
  const vaults: GammaAccounts[] = [];
  const created = await vaultSteps(ctx, config, phoenix, vaults);
  return [
    { phase: "vaults", steps: created },
    { phase: "vanna", steps: await vannaSteps(ctx, core, config, phoenix, vaults) },
  ];
}

/** Plans the deploy against the chain and runs it under `mode`; `core` signs and sends. Returns how many steps failed. */
export async function run(ctx: GammaCtx, core: Ctx, mode: Mode): Promise<number> {
  return execute(core, await gammaPlan(ctx, core), mode);
}

/* STATUS */

const usd = (raw: anchor.BN) => `$${(Number(raw.toString()) / 1e6).toLocaleString("en-US")}`;

/** What is live: each gamma vault with its Phoenix trader, idle USDC, options legs and share supply, and the Vanna side. */
export async function gammaStatus(ctx: GammaCtx, core: Ctx): Promise<void> {
  const program = vaultId(ctx);
  const venue = await ctx.conn.getAccountInfo(OPTIONS_VENUE);
  console.log(`venue    ${OPTIONS_VENUE.toBase58()}  ${venue?.owner.equals(OPTIONS_PROGRAM) ? "live" : "NOT LIVE"}`);
  const sources = await priceSources(core);
  for (const [symbol, spec] of Object.entries(ctx.cfg.vaults)) {
    const gammaVault = gammaVaultPda(program, new PublicKey(spec.assetMint));
    const v = await fetchVault(ctx, "gammaVault", gammaVault);
    if (!v) {
      console.log(`${symbol.padEnd(5)} no gamma vault`);
      continue;
    }
    const [trader, share, idle, position, asset] = await Promise.all([
      ctx.conn.getAccountInfo(v.traderAccount),
      ctx.conn.getAccountInfo(v.shareMint),
      ctx.conn.getAccountInfo(v.usdcAccount),
      (ctx.options.account as any).position.fetchNullable(v.optionsPosition),
      fetchCore(core, "assetConfig", assetConfigPda(v.shareMint)[0]),
    ]);
    const supply = share ? Number(share.data.readBigUInt64LE(36)) / 10 ** SHARE_DECIMALS : 0;
    const legs = position ? position.legs.filter((leg: any) => !leg.amount.isZero()).length : 0;
    const source: any = sources.get(v.shareMint.toBase58());
    console.log(
      `${symbol.padEnd(5)} gamma vault ${gammaVault.toBase58()}: shares ${v.shareMint.toBase58()} (supply ${supply.toLocaleString("en-US")}), ` +
        `idle ${idle ? usd(new anchor.BN(idle.data.readBigUInt64LE(64).toString())) : "MISSING"}, ${legs} option leg${legs === 1 ? "" : "s"}, queued ${(Number(v.queuedShares.toString()) / 10 ** SHARE_DECIMALS).toLocaleString("en-US")} shares, ` +
        `trader ${v.traderAccount.toBase58()}${trader ? "" : " MISSING"}, max deposit ${usd(v.params.maxDepositUsd)}, max value ${usd(v.params.maxNavUsd)}, ` +
        `deposits ${v.params.depositsOpen ? "open" : "closed"}; Vanna: ${asset ? `registered${asset.collateralEnabled ? " as collateral" : ""}` : "not registered"}, ` +
        `${source?.kind === PHOENIX_GAMMA ? "priced by the vault" : "NOT PRICED"}`,
    );
  }
}

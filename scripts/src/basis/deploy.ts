/**
 * The Phoenix basis vaults' deploy (`vanna_hedging_vault`): one program, three vaults (SOL, ETH, BTC), each
 * with its own parameters from `config/basis-vaults.json`, then the Vanna side a margin needs to hold their shares.
 *
 * `run()` makes the chain match the config in three phases, each planned only where the chain differs, so re-running
 * is safe:
 * - config: `initialize` (signed by the program's upgrade authority), then `set_config` when the keeper differs;
 * - vaults: `create_vault` for each vault missing, `update_vault` when a live one's parameters differ;
 * - vanna: PHUSD's price source, each share's (`PhoenixBasis`: the oracle values the vault itself) and its
 *   registration as collateral, and the vault program as an integration whose calls `vanna_validator` checks.
 *
 * Nothing about Phoenix is restated here: its collateral mint, perp asset map, withdraw queue and token vault come from
 * its global config on chain, and each vault's market (asset id, order book, tick and lot size) from its perp asset
 * map, by symbol. The vault program checks every one of them again against Phoenix's own accounts. The vault's
 * program constants (ids, seeds, bounds) come from its IDL.
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { Connection, Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import { randomBytes } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { agentAs, loadIdl, pythFeedAccount, REPO_DIR, SCRIPTS_DIR } from "../lib/chain";
import { toBaseUnits } from "../lib/cli";
import { Cap, capUnits, configKey, OracleSpec } from "../lib/config";
import { oracleMetas } from "../lib/oracle";
import { assetConfigPda, integrationPda, ORACLE, priceBookPda, protocolConfigPda } from "../lib/pda";
import { allowedTokens, priceSources } from "../deploy/assets";
import { configIx, Ctx, fetchCore, same, Step } from "../deploy/context";
import { programIntegrationSteps } from "../deploy/integrations";
import { execute, Mode } from "../deploy/run";
import { emptyOracleConfig, kindByte, oracleOf, SourceKind } from "../deploy/sources";
import { programDataPda, programState } from "../prediction/deploy";

export const VAULT_NAME = "vanna_hedging_vault";
export const VAULT_ELF = path.join(REPO_DIR, "target", "deploy", `${VAULT_NAME}.so`);

/* PROGRAM CONSTANTS, FROM THE IDL */

const VAULT_IDL = loadIdl(VAULT_NAME);

function vaultConstant(name: string): string {
  const constant = (VAULT_IDL as any).constants?.find((c: any) => c.name === name);
  if (!constant) throw new Error(`the ${VAULT_NAME} IDL has no constant ${name}: rebuild it with \`anchor idl build -p ${VAULT_NAME}\``);
  return constant.value;
}
const vaultKey = (name: string) => new PublicKey(vaultConstant(name));
const vaultSeed = (name: string) => Buffer.from(JSON.parse(vaultConstant(name)) as number[]);
const vaultNumber = (name: string) => Number(vaultConstant(name));

export const PHOENIX_PROGRAM_ID = vaultKey("PHOENIX_PROGRAM_ID");
export const PHOENIX_LOG_AUTHORITY = vaultKey("PHOENIX_LOG_AUTHORITY");
export const PHOENIX_GLOBAL_CONFIG = vaultKey("PHOENIX_GLOBAL_CONFIG");
export const JUPITER_PROGRAM_ID = vaultKey("JUPITER_PROGRAM_ID");
export const NATIVE_MINT = vaultKey("NATIVE_MINT");
export const SHARE_DECIMALS = vaultNumber("SHARE_DECIMALS");
const MIN_SLIPPAGE_BPS = vaultNumber("MIN_SLIPPAGE_BPS");
const MAX_KEEPER_BAND_BPS = vaultNumber("MAX_KEEPER_BAND_BPS");
const MIN_MARGIN_BPS = vaultNumber("MIN_MARGIN_BPS");
/** The program's other bounds (the 10% slippage cap, the keeper's daily volume) are checked by the program itself. */
const MAX_SLIPPAGE_BPS = 1_000;
const BPS = 10_000;
const U64_MAX = new anchor.BN("18446744073709551615");

/* PHOENIX'S ACCOUNTS, AS THE VAULT PROGRAM READS THEM (`phoenix.rs`) */

// Phoenix's seeds: its trader account per authority (the default cross-margin account), a market's spline
// collection, and its token vault per collateral mint. The program derives each again and checks it.
const TRADER_SEED = Buffer.from("trader");
const SPLINE_SEED = Buffer.from("spline");
const PHOENIX_VAULT_SEED = Buffer.from("vault");

// The global config: the accounts Phoenix itself names.
const GLOBAL_CONFIG_DISCRIMINATOR = Buffer.from([0x25, 0x92, 0xd4, 0xd2, 0x2f, 0x88, 0x6f, 0x14]);
const GLOBAL_CONFIG_MIN_LEN = 1_104;
const COLLATERAL_MINT_AT = 296;
const GLOBAL_VAULT_AT = 328;
const PERP_ASSET_MAP_AT = 360;
const WITHDRAW_QUEUE_AT = 472;

// The perp asset map: a 48-byte header, then 1,024 slots of 1,584 bytes, one per market.
const ASSET_MAP_DISCRIMINANT = 2_768_851_190_529_865_358n;
const ASSET_MAP_HEADER = 48;
const ASSET_MAP_SLOTS_USED = 32;
const ASSET_SLOT = 1_584;
const ASSET_MAP_LEN = ASSET_MAP_HEADER + 1_024 * ASSET_SLOT;
const SLOT_SYMBOL_LEN = 16;
const SLOT_MARKET_ACCOUNT = 920;
const SLOT_TICK_SIZE = 952;
const SLOT_ASSET_ID_LOW = 960;
const SLOT_BASE_LOT_DECIMALS = 962;
const SLOT_ASSET_ID_HIGH = 964;
const SLOT_TOMBSTONED = 1_466;
const SLOT_VARIANT = 1_583;

const key = (data: Buffer, at: number) => new PublicKey(data.subarray(at, at + 32));
const phoenixPda = (...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, PHOENIX_PROGRAM_ID)[0];
export const traderPda = (authority: PublicKey) => phoenixPda(TRADER_SEED, authority.toBuffer(), Buffer.from([0, 0]));
export const splinePda = (orderbook: PublicKey) => phoenixPda(SPLINE_SEED, orderbook.toBuffer());

export interface PhoenixView {
  /** PHUSD: Phoenix's collateral token, minted 1:1 for USDC by Ember. */
  collateralMint: PublicKey;
  globalVault: PublicKey;
  perpAssetMap: PublicKey;
  withdrawQueue: PublicKey;
}

/** Phoenix's global config on this network, or an error naming what is wrong with it. */
export async function readPhoenix(conn: Connection): Promise<PhoenixView> {
  const account = await conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG);
  if (!account) throw new Error(`Phoenix's global config (${PHOENIX_GLOBAL_CONFIG.toBase58()}) does not exist on this network`);
  const data = account.data;
  if (!account.owner.equals(PHOENIX_PROGRAM_ID) || data.length < GLOBAL_CONFIG_MIN_LEN || !data.subarray(0, 8).equals(GLOBAL_CONFIG_DISCRIMINATOR)) {
    throw new Error(`${PHOENIX_GLOBAL_CONFIG.toBase58()} is not Phoenix's global config`);
  }
  const view = {
    collateralMint: key(data, COLLATERAL_MINT_AT),
    globalVault: key(data, GLOBAL_VAULT_AT),
    perpAssetMap: key(data, PERP_ASSET_MAP_AT),
    withdrawQueue: key(data, WITHDRAW_QUEUE_AT),
  };
  // Phoenix's token vault is its PDA for the collateral mint; the program requires both.
  if (!view.globalVault.equals(phoenixPda(PHOENIX_VAULT_SEED, view.collateralMint.toBuffer()))) {
    throw new Error("Phoenix's global config names a token vault that is not its own for its collateral mint");
  }
  return view;
}

export interface MarketListing {
  symbol: string;
  assetId: number;
  orderbook: PublicKey;
  tickSize: anchor.BN;
  baseLotDecimals: number;
}

/** Every live market in Phoenix's perp asset map. */
export async function readMarkets(conn: Connection, perpAssetMap: PublicKey): Promise<MarketListing[]> {
  const account = await conn.getAccountInfo(perpAssetMap);
  const data = account?.data;
  if (!account || !account.owner.equals(PHOENIX_PROGRAM_ID) || data!.length !== ASSET_MAP_LEN || data!.readBigUInt64LE(0) !== ASSET_MAP_DISCRIMINANT) {
    throw new Error(`${perpAssetMap.toBase58()} is not Phoenix's perp asset map`);
  }
  const used = data!.readUInt32LE(ASSET_MAP_SLOTS_USED);
  if (used > 1_024) throw new Error("Phoenix's perp asset map has more slots in use than it holds");
  const markets: MarketListing[] = [];
  for (let slot = 0; slot < used; slot++) {
    const at = ASSET_MAP_HEADER + slot * ASSET_SLOT;
    if (data![at + SLOT_TOMBSTONED] !== 0 || data![at + SLOT_VARIANT] !== 0) continue;
    markets.push({
      symbol: data!.subarray(at, at + SLOT_SYMBOL_LEN).toString("utf8").replace(/\0+$/, ""),
      assetId: data!.readUInt16LE(at + SLOT_ASSET_ID_LOW) | (data!.readUInt16LE(at + SLOT_ASSET_ID_HIGH) << 16),
      orderbook: key(data!, at + SLOT_MARKET_ACCOUNT),
      tickSize: new anchor.BN(data!.readBigUInt64LE(at + SLOT_TICK_SIZE).toString()),
      baseLotDecimals: data![at + SLOT_BASE_LOT_DECIMALS],
    });
  }
  return markets;
}

/** The one live market Phoenix lists under `symbol`. */
export function marketOf(markets: MarketListing[], symbol: string): MarketListing {
  const found = markets.filter((m) => m.symbol === symbol);
  if (found.length !== 1) throw new Error(`Phoenix lists ${found.length} live markets named ${symbol}; a vault needs exactly one`);
  return found[0];
}

/** A mint's token program and decimals, read from the chain. The vaults take SPL Token mints only, as the program does. */
async function readMint(conn: Connection, mint: PublicKey, what: string): Promise<{ tokenProgram: PublicKey; decimals: number }> {
  const account = await conn.getAccountInfo(mint);
  if (!account) throw new Error(`${what} mint ${mint.toBase58()} does not exist on this network`);
  if (!account.owner.equals(TOKEN_PROGRAM_ID) || account.data.length < 82 || account.data[45] !== 1) {
    throw new Error(`${what} (${mint.toBase58()}) is not an initialized SPL Token mint`);
  }
  return { tokenProgram: TOKEN_PROGRAM_ID, decimals: account.data[44] };
}

/* CONFIG FILE */

export interface VaultParamsSpec {
  /** USD amounts are whole dollars; `maxAssetUnits` is whole tokens of the asset, or "uncapped". */
  maxPositionUsd: string;
  maxAssetUnits: Cap;
  maxOiShareBps: number;
  maxDepositUsd: string;
  slippageBps: number;
  keeperBandBps: number;
  maxRebalanceUsd: string;
  marginBps: number;
  targetMarginBps: number;
  /** At creation only: afterwards the keeper opens and closes deposits, and the deploy leaves them as they are. */
  depositsOpen: boolean;
}

export interface VaultSpec {
  /** The asset the vault holds (the native mint for the SOL vault); the vault's address is the program's PDA of it. */
  assetMint: string;
  /**
   * The accounts the oracle reads the market's index from (`vanna_oracle::phoenix::MARKETS`): the network's Scope
   * prices and/or a Pyth feed. The share's price reads them; `tests/basis_vault` checks they are exactly the index's.
   */
  index: { scope?: boolean; pyth?: string };
  params: VaultParamsSpec;
  /** The share token as a margin's collateral. */
  share: { maxCollateralPerMargin?: Cap; collateral: boolean; deposit?: boolean };
}

/** `config/basis-vaults.json`. Each vault is keyed by its Phoenix market's symbol. */
export interface BasisConfig {
  /** Rebalances each vault within its band and daily volume, and opens and closes deposits. */
  keeper: string;
  /** PHUSD's price source, in the network config's terms (`same` names one of its assets). */
  phusd: { oracle: OracleSpec };
  vaults: Record<string, VaultSpec>;
}

export function loadBasisConfig(file?: string): BasisConfig {
  const at = file ?? path.join(SCRIPTS_DIR, "config", "basis-vaults.json");
  const cfg = JSON.parse(fs.readFileSync(at, "utf8")) as BasisConfig;
  checkBasisConfig(cfg);
  return cfg;
}

/** Checked before anything reaches a network: keys, each vault once, and the parameter bounds the program enforces. */
export function checkBasisConfig(cfg: BasisConfig): void {
  const seen = new Set<string>();
  for (const [symbol, spec] of Object.entries(cfg.vaults)) {
    const mint = new PublicKey(spec.assetMint).toBase58();
    if (seen.has(mint)) throw new Error(`vault ${symbol}: asset ${mint} is listed twice (one vault per asset)`);
    seen.add(mint);
    if (spec.index.pyth !== undefined && !/^[0-9a-f]{64}$/.test(spec.index.pyth)) throw new Error(`vault ${symbol}: index.pyth is not a Pyth feed id`);
    if (!spec.index.scope && !spec.index.pyth) throw new Error(`vault ${symbol}: the index has no price account`);
    const p = spec.params;
    const fail = (why: string) => {
      throw new Error(`vault ${symbol}: ${why}`);
    };
    for (const name of ["maxPositionUsd", "maxDepositUsd", "maxRebalanceUsd"] as const) toBaseUnits(p[name], 6);
    if (p.maxAssetUnits !== "uncapped") toBaseUnits(p.maxAssetUnits, 0);
    if (p.slippageBps < MIN_SLIPPAGE_BPS || p.slippageBps > MAX_SLIPPAGE_BPS) fail(`slippageBps must be ${MIN_SLIPPAGE_BPS} to ${MAX_SLIPPAGE_BPS}`);
    if (p.keeperBandBps <= 0 || p.keeperBandBps > p.slippageBps || p.keeperBandBps > MAX_KEEPER_BAND_BPS) {
      fail(`keeperBandBps must be above 0 and at most slippageBps and ${MAX_KEEPER_BAND_BPS}`);
    }
    if (p.marginBps < MIN_MARGIN_BPS) fail(`marginBps must be at least ${MIN_MARGIN_BPS}`);
    if (p.maxOiShareBps <= 0 || p.maxOiShareBps > BPS) fail(`maxOiShareBps must be 1 to ${BPS}`);
    // A spot vault's deposits must land above its margin floor; the SOL vault's SOL is its own margin.
    if (mint !== NATIVE_MINT.toBase58() && p.targetMarginBps <= p.marginBps) fail("targetMarginBps must be above marginBps");
  }
}

/** The program's `VaultParams` for a vault whose asset has `assetDecimals`. */
export function vaultParams(spec: VaultParamsSpec, assetDecimals: number) {
  return {
    maxPositionUsd: toBaseUnits(spec.maxPositionUsd, 6),
    maxAssetUnits: spec.maxAssetUnits === "uncapped" ? U64_MAX : toBaseUnits(spec.maxAssetUnits, assetDecimals),
    maxOiShareBps: spec.maxOiShareBps,
    maxDepositUsd: toBaseUnits(spec.maxDepositUsd, 6),
    slippageBps: spec.slippageBps,
    keeperBandBps: spec.keeperBandBps,
    maxRebalanceUsd: toBaseUnits(spec.maxRebalanceUsd, 6),
    marginBps: spec.marginBps,
    targetMarginBps: spec.targetMarginBps,
    depositsOpen: spec.depositsOpen,
  };
}

/* CONTEXT AND ACCOUNTS */

export interface BasisCtx {
  cfg: BasisConfig;
  conn: Connection;
  /** Who signs the admin steps: the keypair, or a multisig the steps are exported for. */
  admin: PublicKey;
  vault: anchor.Program;
}

export function createBasisContext(cfg: BasisConfig, conn: Connection, signer: Keypair | null, admin: PublicKey = signer!.publicKey): BasisCtx {
  // Building instructions needs a wallet even when nothing is signed here.
  return { cfg, conn, admin, vault: agentAs(conn, signer ?? Keypair.generate(), VAULT_NAME) };
}

export const vaultId = (ctx: BasisCtx) => ctx.vault.programId;

const pda = (program: PublicKey, ...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, program)[0];
export const configPda = (program: PublicKey) => pda(program, vaultSeed("CONFIG_SEED"));
export const basisVaultPda = (program: PublicKey, assetMint: PublicKey) => pda(program, vaultSeed("BASIS_VAULT_SEED"), assetMint.toBuffer());
export const shareMintPda = (program: PublicKey, vault: PublicKey) => pda(program, vaultSeed("SHARE_MINT_SEED"), vault.toBuffer());
export function authorityPda(program: PublicKey, vault: PublicKey, nonce: anchor.BN): PublicKey {
  return pda(program, vaultSeed("AUTHORITY_SEED"), vault.toBuffer(), nonce.toArrayLike(Buffer, "le", 8));
}

/** A vault's accounts: as it is on chain, or as `create_vault` will make it. */
export interface VaultAccounts {
  symbol: string;
  basisVault: PublicKey;
  assetMint: PublicKey;
  assetTokenProgram: PublicKey;
  authority: PublicKey;
  shareMint: PublicKey;
  trader: PublicKey;
  /** Its token account of the asset; null for the SOL vault, whose SOL is native collateral in its trader account. */
  assetAccount: PublicKey | null;
  orderbook: PublicKey;
}

function plannedAccounts(program: PublicKey, symbol: string, assetMint: PublicKey, assetTokenProgram: PublicKey, nonce: anchor.BN, orderbook: PublicKey): VaultAccounts {
  const basisVault = basisVaultPda(program, assetMint);
  const authority = authorityPda(program, basisVault, nonce);
  return {
    symbol,
    basisVault,
    assetMint,
    assetTokenProgram,
    authority,
    shareMint: shareMintPda(program, basisVault),
    trader: traderPda(authority),
    assetAccount: assetMint.equals(NATIVE_MINT) ? null : getAssociatedTokenAddressSync(assetMint, authority, true, assetTokenProgram),
    orderbook,
  };
}

function liveAccounts(symbol: string, basisVault: PublicKey, live: any): VaultAccounts {
  return {
    symbol,
    basisVault,
    assetMint: live.assetMint,
    assetTokenProgram: live.assetTokenProgram,
    authority: live.authority,
    shareMint: live.shareMint,
    trader: live.traderAccount,
    assetAccount: live.assetAccount.equals(PublicKey.default) ? null : live.assetAccount,
    orderbook: live.orderbook,
  };
}

const fetchVault = (ctx: BasisCtx, name: string, address: PublicKey): Promise<any> => (ctx.vault.account as any)[name].fetchNullable(address);

/** A random authority nonce: Phoenix lets anyone register a trader for any authority, so a guessable one could be taken. */
function randomNonce(): anchor.BN {
  return new anchor.BN(randomBytes(8), "le");
}

/** The network's USDC: the mint the vaults take and pay, the one a margin holds. */
function usdcMint(core: Ctx): PublicKey {
  const usdc = core.cfg.assets.usdc;
  if (!usdc) throw new Error("the network config has no usdc asset: the vaults take the USDC margins hold");
  return new PublicKey(usdc.mint);
}

/* PHASES */

/** `initialize` on a fresh program; `set_config` when the keeper or the swap venue differs. */
async function configSteps(ctx: BasisCtx, core: Ctx, phoenix: PhoenixView): Promise<Step[]> {
  const program = vaultId(ctx);
  const config = configPda(program);
  const keeper = configKey(ctx.cfg.keeper, "the basis vaults' keeper");
  const live = await fetchVault(ctx, "config", config);
  if (!live) {
    // Only the upgrade authority may initialize, so a stranger cannot claim a freshly deployed program.
    const { deployed, authority } = await programState(ctx.conn, program);
    if (deployed && !authority?.equals(ctx.admin)) {
      throw new Error(`initialize must be signed by the vault program's upgrade authority (${authority?.toBase58() ?? "none: the program is immutable"}), not ${ctx.admin.toBase58()}`);
    }
    const usdc = usdcMint(core);
    await readMint(ctx.conn, usdc, "USDC");
    await readMint(ctx.conn, phoenix.collateralMint, "PHUSD");
    const ix = await ctx.vault.methods
      .initialize(keeper, JUPITER_PROGRAM_ID)
      .accountsPartial({
        admin: ctx.admin,
        program,
        programData: programDataPda(program),
        config,
        usdcMint: usdc,
        phoenixMint: phoenix.collateralMint,
        perpAssetMap: phoenix.perpAssetMap,
        withdrawQueue: phoenix.withdrawQueue,
        globalVault: phoenix.globalVault,
        phoenixGlobalConfig: PHOENIX_GLOBAL_CONFIG,
        systemProgram: SystemProgram.programId,
      })
      .instruction();
    return [{ what: `initialize the vault program: admin ${ctx.admin.toBase58()}, keeper ${keeper.toBase58()}, swaps through Jupiter`, ixs: [ix] }];
  }
  if (!live.admin.equals(ctx.admin)) throw new Error(`the vault program's admin is ${live.admin.toBase58()}; sign with it (--keypair) or build for it (--admin)`);
  if (live.keeper.equals(keeper) && live.swapProgram.equals(JUPITER_PROGRAM_ID)) return [];
  // The pause stays as the admin left it.
  const ix = await ctx.vault.methods.setConfig(live.admin, keeper, JUPITER_PROGRAM_ID, live.paused).accountsPartial({ admin: ctx.admin, config }).instruction();
  return [{ what: `set the vaults' keeper to ${keeper.toBase58()} and swaps through Jupiter`, ixs: [ix] }];
}

/** `create_vault` for each vault missing; `update_vault` for each live one whose parameters differ. */
async function vaultSteps(ctx: BasisCtx, core: Ctx, phoenix: PhoenixView, vaults: VaultAccounts[]): Promise<Step[]> {
  const program = vaultId(ctx);
  const config = configPda(program);
  const markets = await readMarkets(ctx.conn, phoenix.perpAssetMap);
  const steps: Step[] = [];
  for (const [symbol, spec] of Object.entries(ctx.cfg.vaults)) {
    const assetMint = new PublicKey(spec.assetMint);
    const basisVault = basisVaultPda(program, assetMint);
    const live = await fetchVault(ctx, "basisVault", basisVault);
    if (live) {
      vaults.push(liveAccounts(symbol, basisVault, live));
      // Deposits are the keeper's to open and close: an update keeps them as they are.
      const params = { ...vaultParams(spec.params, live.assetDecimals), depositsOpen: live.depositsOpen };
      const current = Object.fromEntries(Object.keys(params).map((name) => [name, live[name]]));
      if (!same(current, params)) {
        const ix = await ctx.vault.methods.updateVault(params).accountsPartial({ admin: ctx.admin, config, basisVault }).instruction();
        steps.push({ what: `update the ${symbol} vault's parameters`, ixs: [ix] });
      }
      continue;
    }

    const native = assetMint.equals(NATIVE_MINT);
    const mint = await readMint(ctx.conn, assetMint, `the ${symbol} vault's asset`);
    // The SOL vault holds native SOL: its asset is the native mint under SPL Token.
    if (native && !mint.tokenProgram.equals(TOKEN_PROGRAM_ID)) throw new Error("the native mint is not an SPL Token mint");
    const market = marketOf(markets, symbol);
    const orderbook = await ctx.conn.getAccountInfo(market.orderbook);
    if (!orderbook?.owner.equals(PHOENIX_PROGRAM_ID)) throw new Error(`Phoenix's ${symbol} order book ${market.orderbook.toBase58()} does not exist`);
    // A nonce whose trader someone already registered would fail the vault; draw another.
    let nonce = randomNonce();
    let a = plannedAccounts(program, symbol, assetMint, mint.tokenProgram, nonce, market.orderbook);
    while (await ctx.conn.getAccountInfo(a.trader)) {
      nonce = randomNonce();
      a = plannedAccounts(program, symbol, assetMint, mint.tokenProgram, nonce, market.orderbook);
    }
    vaults.push(a);
    const usdc = usdcMint(core);
    const ix = await ctx.vault.methods
      .createVault(
        native ? { nativeSol: {} } : { spot: {} },
        { assetId: market.assetId, baseLotDecimals: market.baseLotDecimals, tickSize: market.tickSize },
        vaultParams(spec.params, mint.decimals),
        nonce,
      )
      .accountsPartial({
        admin: ctx.admin,
        config,
        assetMint,
        basisVault: a.basisVault,
        authority: a.authority,
        shareMint: a.shareMint,
        usdcMint: usdc,
        phoenixMint: phoenix.collateralMint,
        vaultUsdc: getAssociatedTokenAddressSync(usdc, a.authority, true, TOKEN_PROGRAM_ID),
        vaultPhoenix: getAssociatedTokenAddressSync(phoenix.collateralMint, a.authority, true, TOKEN_PROGRAM_ID),
        // Optional: unset (the program's id) for the SOL vault.
        vaultAsset: a.assetAccount,
        traderAccount: a.trader,
        phoenixProgram: PHOENIX_PROGRAM_ID,
        logAuthority: PHOENIX_LOG_AUTHORITY,
        globalConfig: PHOENIX_GLOBAL_CONFIG,
        orderbook: market.orderbook,
        splineCollection: splinePda(market.orderbook),
        perpAssetMap: phoenix.perpAssetMap,
        tokenProgram: TOKEN_PROGRAM_ID,
        assetTokenProgram: mint.tokenProgram,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      } as any)
      .instruction();
    steps.push({
      what: `create the ${symbol} vault ${a.basisVault.toBase58()} on Phoenix's ${symbol} market (asset ${market.assetId}); Phoenix must then onboard its trader ${a.trader.toBase58()}`,
      ixs: [ix],
    });
  }
  return steps;
}

/** The accounts the oracle reads to price a vault's share: the vault, its Phoenix account and market, the asset it holds, the index and PHUSD's price. */
export function shareOracleAccounts(v: VaultAccounts, phoenix: PhoenixView, index: PublicKey[], phusd: PublicKey[]): PublicKey[] {
  return [
    v.basisVault,
    v.shareMint,
    v.trader,
    v.orderbook,
    PHOENIX_GLOBAL_CONFIG,
    phoenix.perpAssetMap,
    ...(v.assetAccount ? [v.assetAccount] : []),
    ...index,
    ...phusd,
  ];
}

/** The accounts of a vault's market index, from the network config's Scope prices and the Pyth feed named. */
export function indexAccounts(core: Ctx, spec: VaultSpec): PublicKey[] {
  return [...(spec.index.scope ? [new PublicKey(core.cfg.scopePrices)] : []), ...(spec.index.pyth ? [pythFeedAccount(spec.index.pyth)] : [])];
}

/** The share's setting in the price book: the vault as its receipt, the vault program as the receipt's program. */
export function shareSource(program: PublicKey, basisVault: PublicKey) {
  return { kind: { phoenixBasis: {} } as SourceKind, config: { ...emptyOracleConfig(), receiptAccount: basisVault, receiptProgram: program } };
}

/** PHUSD's price source, each share's and its registration, and the vault program as an integration. */
async function vannaSteps(ctx: BasisCtx, core: Ctx, phoenix: PhoenixView, vaults: VaultAccounts[]): Promise<Step[]> {
  if (!(await fetchCore(core, "protocolConfig", protocolConfigPda()[0]))) throw new Error("the Vanna protocol is not deployed on this network: run `npm run deploy` first");
  const program = vaultId(ctx);
  const [sources, allowed] = await Promise.all([priceSources(core), allowedTokens(core)]);
  const protocolConfig = protocolConfigPda()[0];
  const steps: Step[] = [];

  // PHUSD prices the vaults' Phoenix accounts, as it does a margin's own.
  const phusd = oracleOf(core.cfg, ctx.cfg.phusd.oracle);
  if (!same(sources.get(phoenix.collateralMint.toBase58()), { kind: kindByte(phusd.kind), config: phusd.config })) {
    const ix = await core.oracle.methods
      .setPriceSource(phusd.kind, phusd.config)
      .accounts({ admin: core.admin, protocolConfig, priceBook: priceBookPda(), mint: phoenix.collateralMint } as any)
      .remainingAccounts(oracleMetas(phusd.accounts))
      .instruction();
    steps.push({ what: `price PHUSD (${phoenix.collateralMint.toBase58()}), Phoenix's collateral`, ixs: [ix] });
  }

  for (const v of vaults) {
    const spec = ctx.cfg.vaults[v.symbol];
    const accounts = shareOracleAccounts(v, phoenix, indexAccounts(core, spec), phusd.accounts);
    const { kind, config } = shareSource(program, v.basisVault);
    const setSource = await core.oracle.methods
      .setPriceSource(kind, config)
      .accounts({ admin: core.admin, protocolConfig, priceBook: priceBookPda(), mint: v.shareMint } as any)
      .remainingAccounts(oracleMetas(accounts))
      .instruction();
    const [assetConfig] = assetConfigPda(v.shareMint);
    const maxCollateral = capUnits(spec.share.maxCollateralPerMargin, SHARE_DECIMALS);
    const deposits = spec.share.deposit ?? true;
    const current = await fetchCore(core, "assetConfig", assetConfig);
    const name = `${v.symbol} vault shares`;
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
    if (!same(sources.get(v.shareMint.toBase58()), { kind: kindByte(kind), config })) steps.push({ what: `update the ${name}' price source`, ixs: [setSource] });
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

  steps.push(...(await programIntegrationSteps(core, "basis vault", program)));
  return steps;
}

/** Every phase's steps, planned against the chain as it is now. */
export async function basisPlan(ctx: BasisCtx, core: Ctx): Promise<{ phase: string; steps: Step[] }[]> {
  const phoenix = await readPhoenix(ctx.conn);
  const config = await configSteps(ctx, core, phoenix);
  const vaults: VaultAccounts[] = [];
  const created = await vaultSteps(ctx, core, phoenix, vaults);
  return [
    { phase: "config", steps: config },
    { phase: "vaults", steps: created },
    { phase: "vanna", steps: await vannaSteps(ctx, core, phoenix, vaults) },
  ];
}

/** Plans the deploy against the chain and runs it under `mode`; `core` signs and sends. Returns how many steps failed. */
export async function run(ctx: BasisCtx, core: Ctx, mode: Mode): Promise<number> {
  return execute(core, await basisPlan(ctx, core), mode);
}

/* STATUS */

const usd = (raw: anchor.BN) => `$${(Number(raw.toString()) / 1e6).toLocaleString("en-US")}`;

/** What is live: the program, its config, each vault with its Phoenix trader and share supply, and the Vanna side. */
export async function basisStatus(ctx: BasisCtx, core: Ctx): Promise<void> {
  const program = vaultId(ctx);
  const { deployed, authority } = await programState(ctx.conn, program);
  console.log(`program  ${program.toBase58()}  ${deployed ? `deployed, upgrade authority ${authority?.toBase58() ?? "none"}` : "NOT DEPLOYED"}`);
  const config = await fetchVault(ctx, "config", configPda(program));
  if (!config) {
    console.log("config   not initialized");
    return;
  }
  console.log(`config   admin ${config.admin.toBase58()}, keeper ${config.keeper.toBase58()}, swaps ${config.swapProgram.toBase58()}${config.paused ? ", PAUSED" : ""}`);
  const sources = await priceSources(core);
  const phusdSource: any = sources.get(config.phoenixMint.toBase58());
  console.log(`PHUSD    ${config.phoenixMint.toBase58()}  ${phusdSource ? "priced" : "NOT PRICED: the share prices need it"}`);
  for (const [symbol, spec] of Object.entries(ctx.cfg.vaults)) {
    const basisVault = basisVaultPda(program, new PublicKey(spec.assetMint));
    const v = await fetchVault(ctx, "basisVault", basisVault);
    if (!v) {
      console.log(`${symbol.padEnd(5)} no vault`);
      continue;
    }
    const [trader, share, asset] = await Promise.all([
      ctx.conn.getAccountInfo(v.traderAccount),
      ctx.conn.getAccountInfo(v.shareMint),
      fetchCore(core, "assetConfig", assetConfigPda(v.shareMint)[0]),
    ]);
    const supply = share ? Number(share.data.readBigUInt64LE(36)) / 10 ** SHARE_DECIMALS : 0;
    const source: any = sources.get(v.shareMint.toBase58());
    console.log(
      `${symbol.padEnd(5)} vault ${basisVault.toBase58()}: shares ${v.shareMint.toBase58()} (supply ${supply.toLocaleString("en-US")}), ` +
        `trader ${v.traderAccount.toBase58()}${trader ? "" : " MISSING"}, max deposit ${usd(v.maxDepositUsd)}, position ${usd(v.maxPositionUsd)}, ` +
        `deposits ${v.depositsOpen ? "open" : "closed"}; Vanna: ${asset ? `registered${asset.collateralEnabled ? " as collateral" : ""}` : "not registered"}, ` +
        `${source?.kind === 4 ? "priced by the vault" : "NOT PRICED"}`,
    );
  }
  const integration = await fetchCore(core, "integration", integrationPda(program)[0]);
  console.log(`integration  ${integration ? (integration.enabled ? "registered, enabled" : "registered, DISABLED") : "not registered"}`);
}

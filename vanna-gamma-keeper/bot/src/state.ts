/**
 * Everything the keeper decides from, read from the chain in one pass: the vault and its caps, the venue's rules,
 * the vault's options position and every series of its asset, spot from the venue's own Pyth feed, the vault's perp
 * and margin on Phoenix (Hawkeye's views), and the withdrawal queue. Nothing here is restated from config: the caps
 * are the vault's, the rules the venue's.
 */
import * as anchor from "@coral-xyz/anchor";
import { Keypair, PublicKey } from "@solana/web3.js";
import { Instrument } from "./derive";
import { ChainIO } from "./io";
import { decodeAsset, decodeMargin, PerpView, perpView, TraderIndex, viewAssetIx, viewMarginIx } from "./phoenix";
import {
  CONF_OFFSET,
  configPda,
  EXPONENT_OFFSET,
  gammaVaultPda,
  OPTIONS_PROGRAM,
  OPTIONS_VENUE,
  PHOENIX_GLOBAL_CONFIG,
  PHOENIX_PROGRAM_ID,
  PRICE_FEED_ID_OFFSET,
  PRICE_OFFSET,
  PUBLISH_TIME_OFFSET,
  pythFeedAccount,
} from "./programs";
import { PositionView, positionView, seriesAddress, SeriesView, seriesView, VenueView, venueView } from "./venue";

const bs58 = anchor.utils.bytes.bs58;
const big = (value: any): bigint => BigInt(value.toString());
const num = (value: any): number => Number(value.toString());

/** `GammaParams`, the vault's caps. */
export interface GammaParamsView {
  maxCalls: bigint;
  callCollateralBps: bigint;
  minStrikeBps: bigint;
  maxStrikeBps: bigint;
  maxExpirySecs: number;
  minPremiumBps: bigint;
  optionBandBps: bigint;
  minIdleBps: bigint;
  maxDepositUsd: bigint;
  maxNavUsd: bigint;
  keeperBandBps: bigint;
  maxRebalanceUsd: bigint;
  marginBps: bigint;
  depositsOpen: boolean;
}

export interface GammaVaultView {
  address: PublicKey;
  assetMint: PublicKey;
  shareMint: PublicKey;
  authority: PublicKey;
  usdcAccount: PublicKey;
  phoenixAccount: PublicKey;
  traderAccount: PublicKey;
  optionsPosition: PublicKey;
  underlying: number;
  assetId: number;
  orderbook: PublicKey;
  splineCollection: PublicKey;
  baseLotDecimals: number;
  tickSize: bigint;
  params: GammaParamsView;
  rebalanceWindowStart: number;
  rebalanceWindowUsd: bigint;
  queuedShares: bigint;
}

export interface ProgramConfigView {
  keeper: PublicKey;
  usdcMint: PublicKey;
  phoenixMint: PublicKey;
  perpAssetMap: PublicKey;
  withdrawQueue: PublicKey;
  globalVault: PublicKey;
  paused: boolean;
}

export interface Spot {
  usdc: bigint;
  publishTime: number;
  /** Within the venue's price age and confidence: what the venue and the vault take. */
  live: boolean;
}

export interface WithdrawalRequestView {
  address: PublicKey;
  user: PublicKey;
  shares: bigint;
  requestedAt: number;
}

export interface VaultState {
  symbol: string;
  /** Derive's name for the asset. */
  currency: string;
  now: number;
  config: ProgramConfigView;
  vault: GammaVaultView;
  venue: VenueView;
  /** The venue's Pyth account for the asset. */
  priceUpdate: PublicKey;
  spot?: Spot;
  idle: bigint;
  supply: bigint;
  position: PositionView;
  /** Every series of the asset on the venue, by address. */
  series: Map<string, SeriesView>;
  perp?: PerpView;
  /** Why the perp could not be read, if so. */
  perpError?: string;
  requests: WithdrawalRequestView[];
}

export interface Programs {
  vault: anchor.Program;
  options: anchor.Program;
}

/** An account type's discriminator, from the program's IDL (whose names anchor's client camel-cases). */
function discriminator(program: anchor.Program, name: string): Buffer {
  const account = (program.idl.accounts ?? []).find((a) => a.name.toLowerCase() === name.toLowerCase());
  if (!account) throw new Error(`the ${program.idl.metadata.name} IDL has no ${name} account`);
  return Buffer.from(account.discriminator);
}

function gammaVaultView(address: PublicKey, raw: any): GammaVaultView {
  const p = raw.params;
  return {
    address,
    assetMint: raw.assetMint,
    shareMint: raw.shareMint,
    authority: raw.authority,
    usdcAccount: raw.usdcAccount,
    phoenixAccount: raw.phoenixAccount,
    traderAccount: raw.traderAccount,
    optionsPosition: raw.optionsPosition,
    underlying: num(raw.underlying),
    assetId: num(raw.assetId),
    orderbook: raw.orderbook,
    splineCollection: raw.splineCollection,
    baseLotDecimals: num(raw.baseLotDecimals),
    tickSize: big(raw.tickSize),
    params: {
      maxCalls: big(p.maxCalls),
      callCollateralBps: big(p.callCollateralBps),
      minStrikeBps: big(p.minStrikeBps),
      maxStrikeBps: big(p.maxStrikeBps),
      maxExpirySecs: num(p.maxExpirySecs),
      minPremiumBps: big(p.minPremiumBps),
      optionBandBps: big(p.optionBandBps),
      minIdleBps: big(p.minIdleBps),
      maxDepositUsd: big(p.maxDepositUsd),
      maxNavUsd: big(p.maxNavUsd),
      keeperBandBps: big(p.keeperBandBps),
      maxRebalanceUsd: big(p.maxRebalanceUsd),
      marginBps: big(p.marginBps),
      depositsOpen: p.depositsOpen,
    },
    rebalanceWindowStart: num(raw.rebalanceWindowStart),
    rebalanceWindowUsd: big(raw.rebalanceWindowUsd),
    queuedShares: big(raw.queuedShares),
  };
}

/** Spot as the venue reads its Pyth push account (`vanna_options::state::read_pyth`). */
export function readSpot(data: Buffer, feedId: Buffer, maxConfidenceBps: bigint, now: number, maxAgeSecs: number): Spot | undefined {
  if (data.length < PUBLISH_TIME_OFFSET + 8 || data[40] !== 1 || !data.subarray(PRICE_FEED_ID_OFFSET, PRICE_FEED_ID_OFFSET + 32).equals(feedId)) return undefined;
  const price = data.readBigInt64LE(PRICE_OFFSET);
  if (price <= 0n) return undefined;
  const conf = data.readBigUInt64LE(CONF_OFFSET);
  const shift = data.readInt32LE(EXPONENT_OFFSET) + 6;
  const usdc = shift >= 0 ? price * 10n ** BigInt(shift) : price / 10n ** BigInt(-shift);
  const publishTime = Number(data.readBigInt64LE(PUBLISH_TIME_OFFSET));
  const live = conf * 10_000n <= price * maxConfidenceBps && Math.abs(now - publishTime) <= maxAgeSecs && usdc > 0n;
  return { usdc, publishTime, live };
}

export interface ReadArgs {
  io: ChainIO;
  programs: Programs;
  /** Pays for the simulated Hawkeye views (nothing is signed or sent). */
  payer: Keypair;
  index: TraderIndex;
  symbol: string;
  currency: string;
  assetMint: PublicKey;
  /**
   * Derive's live options of the currency, by name. On a node that serves no `getProgramAccounts` the series are read
   * at the addresses the venue lists Derive's calls at (`seriesAddress`), with those of the vault's own legs and
   * orders; a series Derive no longer lists is then one the vault cannot write anyway.
   */
  listings?: () => Promise<Map<string, Instrument>>;
}

/** One vault, as the chain has it now. */
export async function readVault(a: ReadArgs): Promise<VaultState> {
  const { io, programs } = a;
  const decode = (program: anchor.Program, name: string, data: Buffer) => program.coder.accounts.decode(name, data);
  const gammaVault = gammaVaultPda(programs.vault.programId, a.assetMint);
  const [now, configInfo, vaultInfo, venueInfo] = await Promise.all([
    io.now(),
    io.conn.getAccountInfo(configPda(programs.vault.programId)),
    io.conn.getAccountInfo(gammaVault),
    io.conn.getAccountInfo(OPTIONS_VENUE),
  ]);
  if (!configInfo) throw new Error("the vault program is not initialized");
  if (!vaultInfo) throw new Error(`no ${a.symbol} gamma vault at ${gammaVault.toBase58()}`);
  if (!venueInfo?.owner.equals(OPTIONS_PROGRAM)) throw new Error("the options venue is not live");
  const c = decode(programs.vault, "config", configInfo.data);
  const config: ProgramConfigView = {
    keeper: c.keeper,
    usdcMint: c.usdcMint,
    phoenixMint: c.phoenixMint,
    perpAssetMap: c.perpAssetMap,
    withdrawQueue: c.withdrawQueue,
    globalVault: c.globalVault,
    paused: c.paused,
  };
  const vault = gammaVaultView(gammaVault, decode(programs.vault, "gammaVault", vaultInfo.data));
  const venue = venueView(decode(programs.options, "config", venueInfo.data));
  const underlying = venue.underlyings[vault.underlying];
  if (!underlying?.listed) throw new Error(`the venue does not list the ${a.symbol} vault's underlying ${vault.underlying}`);
  const priceUpdate = pythFeedAccount(underlying.feedId.toString("hex"));

  const seriesFilter = [
    { memcmp: { offset: 0, bytes: bs58.encode(discriminator(programs.options, "Series")) } },
    { memcmp: { offset: 8, bytes: bs58.encode(Buffer.from([vault.underlying])) } },
  ];
  const requestFilter = [
    { memcmp: { offset: 0, bytes: bs58.encode(discriminator(programs.vault, "WithdrawalRequest")) } },
    { memcmp: { offset: 8, bytes: gammaVault.toBase58() } },
  ];
  const [usdcInfo, shareInfo, positionInfo, pythInfo] = await Promise.all([
    io.conn.getAccountInfo(vault.usdcAccount),
    io.conn.getAccountInfo(vault.shareMint),
    io.conn.getAccountInfo(vault.optionsPosition),
    io.conn.getAccountInfo(priceUpdate),
  ]);
  if (!usdcInfo || !shareInfo || !positionInfo) throw new Error(`the ${a.symbol} gamma vault's accounts are incomplete`);
  const position = positionView(decode(programs.options, "position", positionInfo.data));
  const seriesCandidates = async () => {
    const listings = (await a.listings?.().catch(() => undefined)) ?? new Map<string, Instrument>();
    const listed = [...listings.values()]
      .filter((i) => i.isCall && i.expiry > now && i.expiry <= now + vault.params.maxExpirySecs)
      .map((i) => seriesAddress(OPTIONS_PROGRAM, vault.underlying, true, i.expiry, i.strike));
    return [...position.legs.map((leg) => leg.series), ...position.intents.map((i) => i.series), ...listed];
  };
  const [seriesAccounts, requestAccounts] = await Promise.all([
    io.programAccounts(OPTIONS_PROGRAM, seriesFilter, { addresses: seriesCandidates }),
    io.programAccounts(programs.vault.programId, requestFilter, { history: gammaVault }),
  ]);
  const series = new Map<string, SeriesView>();
  for (const { pubkey, account } of seriesAccounts) series.set(pubkey.toBase58(), seriesView(pubkey, decode(programs.options, "series", account.data)));
  const requests = requestAccounts.map(({ pubkey, account }) => {
    const r = decode(programs.vault, "withdrawalRequest", account.data);
    return { address: pubkey, user: r.user, shares: big(r.shares), requestedAt: num(r.requestedAt) };
  });

  const state: VaultState = {
    symbol: a.symbol,
    currency: a.currency,
    now,
    config,
    vault,
    venue,
    priceUpdate,
    spot: pythInfo ? readSpot(pythInfo.data, underlying.feedId, underlying.maxConfidenceBps, now, venue.limits.priceMaxAgeSecs) : undefined,
    idle: usdcInfo.data.readBigUInt64LE(64),
    supply: shareInfo.data.readBigUInt64LE(36),
    position,
    series,
    requests,
  };
  try {
    state.perp = await readPerp(a, config, vault);
  } catch (error) {
    state.perpError = (error as Error).message;
  }
  return state;
}

/** The vault's perp and margin from Phoenix's Hawkeye views, simulated. */
export async function readPerp(a: ReadArgs, config: ProgramConfigView, vault: GammaVaultView): Promise<PerpView> {
  const accounts = { phoenixProgram: PHOENIX_PROGRAM_ID, globalConfig: PHOENIX_GLOBAL_CONFIG, perpAssetMap: config.perpAssetMap, trader: vault.traderAccount, index: a.index };
  const [asset, margin] = await Promise.all([a.io.simulate([viewAssetIx(accounts, vault.assetId)], a.payer), a.io.simulate([viewMarginIx(accounts)], a.payer)]);
  if (!asset.ok || !asset.returnData) throw new Error(`Hawkeye's asset view failed: ${asset.error ?? "no return data"}`);
  if (!margin.ok || !margin.returnData) throw new Error(`Hawkeye's margin view failed: ${margin.error ?? "no return data"}`);
  const view = decodeAsset(asset.returnData);
  if (view.assetId !== vault.assetId) throw new Error(`Hawkeye returned asset ${view.assetId}, not ${vault.assetId}`);
  return perpView(view, decodeMargin(margin.returnData));
}

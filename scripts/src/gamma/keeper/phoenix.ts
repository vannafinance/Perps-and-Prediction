/**
 * Phoenix as the keeper reads it: the trader index accounts every Phoenix trader instruction takes, and the vault's
 * long perp and margin from Phoenix's own Hawkeye views (simulated, as the vault reads them on chain).
 *
 * The trader index (`global_trader_index` and `active_trader_buffer` arenas) is not derived from seeds: Phoenix
 * publishes the list (`/v1/view/exchange/keys`), as its own clients read it. A config can name the accounts instead.
 */
import { createHash } from "node:crypto";
import { PublicKey, TransactionInstruction } from "@solana/web3.js";

export const PHOENIX_API = "https://perp-api.phoenix.trade";
export const HAWKEYE_PROGRAM_ID = new PublicKey("RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj");
export const EMBER_PROGRAM_ID = new PublicKey("EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy");
const HAWKEYE_RETURN_VERSION = 1;

/** Ember's state and vault: its PDAs for Phoenix's program (`phoenix_rise_ix::constants`). */
export const emberState = (phoenix: PublicKey) => PublicKey.findProgramAddressSync([phoenix.toBuffer(), Buffer.from("state")], EMBER_PROGRAM_ID)[0];
export const emberVault = (phoenix: PublicKey) => PublicKey.findProgramAddressSync([phoenix.toBuffer(), Buffer.from("vault")], EMBER_PROGRAM_ID)[0];

export interface TraderIndex {
  globalTraderIndex: PublicKey[];
  activeTraderBuffer: PublicKey[];
}

/** Phoenix's published trader index accounts. */
export async function fetchTraderIndex(api = PHOENIX_API, fetchImpl: typeof fetch = fetch): Promise<TraderIndex> {
  const response = await fetchImpl(`${api}/v1/view/exchange/keys`, { headers: { accept: "application/json" }, signal: AbortSignal.timeout(10_000) });
  if (!response.ok) throw new Error(`Phoenix ${api}/v1/view/exchange/keys: HTTP ${response.status}`);
  const keys: any = await response.json();
  return traderIndexOf(keys);
}

export function traderIndexOf(keys: { globalTraderIndex?: string[]; activeTraderBuffer?: string[] }): TraderIndex {
  if (!keys.globalTraderIndex?.length || !keys.activeTraderBuffer?.length) throw new Error("Phoenix's keys name no trader index accounts");
  return { globalTraderIndex: keys.globalTraderIndex.map((k) => new PublicKey(k)), activeTraderBuffer: keys.activeTraderBuffer.map((k) => new PublicKey(k)) };
}

/* HAWKEYE VIEWS (`phoenix_rise_ix::hawkeye`) */

const eight = (text: string) => createHash("sha256").update(text).digest().subarray(0, 8);
const VIEW_MARGIN = eight("global:view_margin");
const VIEW_MARGIN_FOR_ASSET = eight("global:view_margin_for_asset");
const MARGIN_MAGIC = eight("return:phoenix_hawkeye_margin");
const ASSET_MAGIC = eight("return:phoenix_hawkeye_asset");

export interface HawkeyeAccounts {
  phoenixProgram: PublicKey;
  globalConfig: PublicKey;
  perpAssetMap: PublicKey;
  trader: PublicKey;
  index: TraderIndex;
}

function hawkeyeIx(data: Buffer, a: HawkeyeAccounts): TransactionInstruction {
  const ro = (pubkey: PublicKey) => ({ pubkey, isSigner: false, isWritable: false });
  return new TransactionInstruction({
    programId: HAWKEYE_PROGRAM_ID,
    keys: [ro(a.phoenixProgram), ro(a.globalConfig), ...a.index.globalTraderIndex.map(ro), ...a.index.activeTraderBuffer.map(ro), ro(a.perpAssetMap), ro(a.trader)],
    data,
  });
}

export const viewMarginIx = (a: HawkeyeAccounts) => hawkeyeIx(Buffer.from(VIEW_MARGIN), a);

export function viewAssetIx(a: HawkeyeAccounts, assetId: number): TransactionInstruction {
  const params = Buffer.alloc(8);
  params.writeUInt32LE(assetId, 0);
  return hawkeyeIx(Buffer.concat([VIEW_MARGIN_FOR_ASSET, params]), a);
}

/** `ViewAssetReturn`: the trader's position in one market. */
export interface AssetView {
  assetId: number;
  baseLots: bigint;
  markTicks: bigint;
  unrealizedPnl: bigint;
}

/** `ViewMarginReturn`: the trader's whole account, in quote lots (USD, 6 dp). */
export interface MarginView {
  collateral: bigint;
  effective: bigint;
  withdrawable: bigint;
  initial: bigint;
  unrealizedPnl: bigint;
  unsettledFunding: bigint;
}

export function decodeAsset(data: Buffer): AssetView {
  if (data.length < 128 || !data.subarray(0, 8).equals(ASSET_MAGIC) || data.readUInt16LE(12) !== HAWKEYE_RETURN_VERSION) throw new Error("not a Hawkeye asset view");
  return { assetId: data.readUInt32LE(8), baseLots: data.readBigInt64LE(24), markTicks: data.readBigUInt64LE(40), unrealizedPnl: data.readBigInt64LE(64) };
}

export function decodeMargin(data: Buffer): MarginView {
  if (data.length < 112 || !data.subarray(0, 8).equals(MARGIN_MAGIC) || data.readUInt16LE(8) !== HAWKEYE_RETURN_VERSION) throw new Error("not a Hawkeye margin view");
  return {
    collateral: data.readBigInt64LE(16),
    effective: data.readBigInt64LE(24),
    withdrawable: data.readBigUInt64LE(40),
    initial: data.readBigUInt64LE(48),
    unrealizedPnl: data.readBigInt64LE(88),
    unsettledFunding: data.readBigInt64LE(104),
  };
}

/** The vault's long perp and the margin behind it, as `GammaCore::perp` reads them. */
export interface PerpView {
  /** Base lots; positive is long. */
  positionLots: bigint;
  markTicks: bigint;
  /** Collateral, unsettled funding and unrealized PnL: what the account is worth. */
  equity: bigint;
  /** Phoenix's risk-weighted collateral, which the vault's margin floor is measured in. */
  effective: bigint;
  withdrawable: bigint;
}

export function perpView(asset: AssetView, margin: MarginView): PerpView {
  return {
    positionLots: asset.baseLots,
    markTicks: asset.markTicks,
    equity: margin.collateral + margin.unsettledFunding + margin.unrealizedPnl,
    effective: margin.effective,
    withdrawable: margin.withdrawable,
  };
}

/** The perp market's units (`phoenix::Market`): USD (6 dp) per whole asset at `ticks`, and a position's notional. */
export const priceAt = (ticks: bigint, tickSize: bigint, baseLotDecimals: number) => ticks * tickSize * 10n ** BigInt(baseLotDecimals);
export const notional = (lots: bigint, ticks: bigint, tickSize: bigint) => (lots < 0n ? -lots : lots) * ticks * tickSize;
/** Contracts (6 dp) in base lots, rounded down (`options::contracts_to_lots`). */
export const contractsToLots = (contracts: bigint, baseLotDecimals: number) => (contracts * 10n ** BigInt(baseLotDecimals)) / 1_000_000n;

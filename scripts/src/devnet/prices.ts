/** Prices as the oracle reads them (Scope first, then Pyth), for the CLI's health view. */
import { Connection } from "@solana/web3.js";
import { chainTime, EXPONENT_OFFSET, PRICE_OFFSET, PUBLISH_TIME_OFFSET, pythFeedAccount, SCOPE_PRICES, SCOPE_UNUSED, scopeEntryOffset } from "../lib/chain";
import { normalizeTokenValue } from "../lib/math";
import { AssetKey, ASSET_ORACLES, PYTH_FEED_IDS, PythFeedKey } from "../lib/tokens";

export interface OraclePrice {
  value: bigint;
  exponent: number;
  timestamp: number;
  source: "scope" | "pyth";
  fresh: boolean;
}

function readScopeChain(data: Buffer, entries: number[]): { value: bigint; exponent: number; timestamp: number } | null {
  let value = 1n;
  let exponent = 0;
  let timestamp = Number.MAX_SAFE_INTEGER;
  for (const entry of entries.filter((e) => e !== SCOPE_UNUSED)) {
    const at = scopeEntryOffset(entry);
    const v = data.readBigUInt64LE(at);
    if (v === 0n) return null;
    value *= v;
    exponent -= Number(data.readBigUInt64LE(at + 8));
    timestamp = Math.min(timestamp, Number(data.readBigUInt64LE(at + 24)));
  }
  return { value, exponent, timestamp };
}

async function readPyth(conn: Connection, feed: PythFeedKey) {
  const info = await conn.getAccountInfo(pythFeedAccount(PYTH_FEED_IDS[feed]));
  if (!info) throw new Error(`Pyth ${feed} feed account missing — refresh oracles first`);
  return {
    value: info.data.readBigInt64LE(PRICE_OFFSET),
    exponent: info.data.readInt32LE(EXPONENT_OFFSET),
    timestamp: Number(info.data.readBigInt64LE(PUBLISH_TIME_OFFSET)),
  };
}

export async function readPrice(conn: Connection, asset: AssetKey): Promise<OraclePrice> {
  const o = ASSET_ORACLES[asset];
  const now = await chainTime(conn);
  const isFresh = (t: number) => now - t <= o.maxAgeSecs;
  let quote: Omit<OraclePrice, "fresh"> | null = null;
  if (o.scope) {
    const info = await conn.getAccountInfo(SCOPE_PRICES);
    if (!info) throw new Error("Scope prices account missing — refresh oracles first");
    const scope = readScopeChain(info.data, o.scope.chain);
    if (scope) quote = { ...scope, source: "scope" };
  }
  if (o.pyth && !(quote && isFresh(quote.timestamp))) {
    const base = await readPyth(conn, o.pyth);
    let fallback = { ...base, source: "pyth" as const };
    if (o.pythFactor) {
      const factor = await readPyth(conn, o.pythFactor);
      fallback = {
        value: base.value * factor.value,
        exponent: base.exponent + factor.exponent,
        timestamp: Math.min(base.timestamp, factor.timestamp),
        source: "pyth",
      };
    }
    if (!quote || fallback.timestamp > quote.timestamp) quote = fallback;
  }
  if (!quote) throw new Error(`${asset}: no usable price`);
  return { ...quote, fresh: isFresh(quote.timestamp) };
}

export function valueOf(price: OraclePrice, amount: bigint, decimals: number, roundUp: boolean): bigint {
  return normalizeTokenValue(amount, price.value, price.exponent, decimals, roundUp);
}

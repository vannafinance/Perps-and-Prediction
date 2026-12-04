/**
 * Fresh prices on a local fork (`surfpool`): Pyth push accounts updated from Hermes, copied from mainnet, or set to a
 * reference price, and Scope copied from mainnet with its entries restamped to the fork clock.
 */
import * as anchor from "@coral-xyz/anchor";
import { Connection, PublicKey } from "@solana/web3.js";
import { HermesClient } from "@pythnetwork/hermes-client";
import { PythSolanaReceiver } from "@pythnetwork/pyth-solana-receiver";
import { sendTransactions } from "@pythnetwork/solana-utils";
import {
  chainTime,
  CONF_OFFSET,
  EMA_CONF_OFFSET,
  EMA_PRICE_OFFSET,
  EXPONENT_OFFSET,
  MAINNET_RPC_URL,
  PREV_PUBLISH_TIME_OFFSET,
  PRICE_FEED_ID_OFFSET,
  PRICE_OFFSET,
  PRICE_UPDATE_V2_DISCRIMINATOR,
  PRICE_UPDATE_V2_LEN,
  PUBLISH_TIME_OFFSET,
  PYTH_RECEIVER_PROGRAM_ID,
  PYTH_SHARD_ID,
  pythFeedAccount,
  SCOPE_PRICES,
  SCOPE_PROGRAM_ID,
  SCOPE_UNUSED,
  scopeEntryOffset,
} from "../lib/chain";
import { loadConfig, NetworkConfig, pythFeedsOf, scopeEntriesOf } from "../lib/config";
import { AssetKey, ASSET_ORACLES, PYTH_FEED_IDS } from "../lib/tokens";

/** A price for a feed Hermes and mainnet cannot give, by feed id (only used to keep a fork usable). */
const REFERENCE_PRICE: Record<string, { name: string; price: number }> = {
  eaa020c61cc479712813461ce153894a96a6c00b21ed0cfc2798d1f9a9e9c94a: { name: "usdc", price: 1 },
  "2b89b9dc8fdf9f34709a5b106b472f0f39bb6ca9ce04b0fd7f2e971688e2e53b": { name: "usdt", price: 1 },
  ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d: { name: "wsol", price: 118 },
  f8d8d6b6c866c8b2624fb5b679ae846738725e5fc887fa8e927c8d8645018a2b: { name: "jupsolrate", price: 1.21 },
  "8ed858a2214e892c9371694fb6c8a9037b6ed4052c4edf209f8cb988484e81d9": { name: "jupusd", price: 1 },
  // Jupiter, 2026-11-16.
  "38846ec4d0dbe808091817f5c0d6ab8058e25422348ddf97db52b6c378a93bf9": { name: "skr", price: 0.0105 },
};
const SOL_FEED = "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d";

function hermesClient(): HermesClient {
  const key = process.env.PYTH_API_KEY;
  return new HermesClient(process.env.HERMES_URL ?? "https://hermes.pyth.network", key ? { headers: { Authorization: `Bearer ${key}` } } : undefined);
}

export async function callForkCheatcode(rpcUrl: string, method: string, params: unknown[]): Promise<void> {
  const response = await fetch(rpcUrl, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const body = (await response.json()) as { error?: { message: string } };
  if (body.error) throw new Error(`${method} failed: ${body.error.message}`);
}

async function setAccount(conn: Connection, address: PublicKey, lamports: number, data: Buffer, owner: PublicKey): Promise<void> {
  await callForkCheatcode(conn.rpcEndpoint, "surfnet_setAccount", [
    address.toBase58(),
    { lamports, data: data.toString("hex"), owner: owner.toBase58(), executable: false, rentEpoch: 0 },
  ]);
}

async function forkNow(conn: Connection): Promise<number> {
  return (await conn.getBlockTime(await conn.getSlot("confirmed"))) ?? Math.floor(Date.now() / 1000);
}

/** Writes a feed's reference price into a PriceUpdateV2 account, cloning the layout of one already on the fork. */
async function fabricatePrice(conn: Connection, feedId: string, price: number): Promise<PublicKey> {
  const address = pythFeedAccount(feedId);
  let template = await conn.getAccountInfo(address);
  if (!template?.owner.equals(PYTH_RECEIVER_PROGRAM_ID)) template = await conn.getAccountInfo(pythFeedAccount(SOL_FEED));
  if (!template?.owner.equals(PYTH_RECEIVER_PROGRAM_ID) || template.data.length < PRICE_UPDATE_V2_LEN) {
    throw new Error("no PriceUpdateV2 account on the fork to copy the layout from: refresh SOL's real price first");
  }
  const data = Buffer.from(template.data);
  const raw = BigInt(Math.round(price * 1e8));
  const conf = BigInt(Math.max(1, Math.round(price * 0.002 * 1e8)));
  const now = BigInt(await forkNow(conn));
  PRICE_UPDATE_V2_DISCRIMINATOR.copy(data, 0);
  Buffer.from(feedId, "hex").copy(data, PRICE_FEED_ID_OFFSET);
  data.writeBigInt64LE(raw, PRICE_OFFSET);
  data.writeBigUInt64LE(conf, CONF_OFFSET);
  data.writeInt32LE(-8, EXPONENT_OFFSET);
  data.writeBigInt64LE(now, PUBLISH_TIME_OFFSET);
  data.writeBigInt64LE(now - 1n, PREV_PUBLISH_TIME_OFFSET);
  data.writeBigInt64LE(raw, EMA_PRICE_OFFSET);
  data.writeBigUInt64LE(conf, EMA_CONF_OFFSET);
  await setAccount(conn, address, template.lamports, data, PYTH_RECEIVER_PROGRAM_ID);
  return address;
}

/** Mainnet's PriceUpdateV2 account for a feed, restamped to the fork clock: its last price, readable as fresh. */
async function copyPriceFromMainnet(conn: Connection, feedId: string): Promise<PublicKey | null> {
  const address = pythFeedAccount(feedId);
  const live = await new Connection(MAINNET_RPC_URL, "confirmed").getAccountInfo(address);
  if (!live?.owner.equals(PYTH_RECEIVER_PROGRAM_ID) || live.data.length < PRICE_UPDATE_V2_LEN) return null;
  const data = Buffer.from(live.data);
  const now = BigInt(await forkNow(conn));
  data.writeBigInt64LE(now, PUBLISH_TIME_OFFSET);
  data.writeBigInt64LE(now - 1n, PREV_PUBLISH_TIME_OFFSET);
  await setAccount(conn, address, live.lamports, data, PYTH_RECEIVER_PROGRAM_ID);
  return address;
}

/**
 * Makes a Pyth feed fresh on a fork: a real Hermes update when Hermes answers (it needs PYTH_API_KEY), otherwise
 * mainnet's account restamped to the fork clock, otherwise the feed's reference price. Fails rather than leave it stale.
 */
export async function refreshPriceFeed(conn: Connection, wallet: anchor.Wallet, feedId: string): Promise<PublicKey> {
  try {
    const update = await hermesClient().getLatestPriceUpdates([feedId], { encoding: "base64" });
    const receiver = new PythSolanaReceiver({ connection: conn, wallet });
    const builder = receiver.newTransactionBuilder({});
    await builder.addUpdatePriceFeed(update.binary.data, PYTH_SHARD_ID);
    await sendTransactions(await builder.buildVersionedTransactions({ computeUnitPriceMicroLamports: 50_000 }), conn, wallet as never);
    return receiver.getPriceFeedAccountAddress(PYTH_SHARD_ID, feedId);
  } catch (err) {
    const label = feedId.slice(0, 8);
    const reason = (err as Error).message.split("\n")[0];
    const copied = await copyPriceFromMainnet(conn, feedId).catch(() => null);
    if (copied) {
      console.warn(`[pyth] Hermes update for ${label} failed (${reason}); copied mainnet's last price, restamped to the fork clock`);
      return copied;
    }
    const reference = REFERENCE_PRICE[feedId];
    if (!reference) throw new Error(`[pyth] no price for ${label} (${feedId}): Hermes failed (${reason}) and mainnet has no account; set PYTH_API_KEY`);
    const override = process.env[`FORK_PRICE_${reference.name.toUpperCase()}`];
    console.warn(`[pyth] Hermes update for ${reference.name} failed (${reason}) and mainnet has no account; using its reference price on the fork`);
    return fabricatePrice(conn, feedId, override ? Number(override) : reference.price);
  }
}

/** The price accounts a fork refresh makes fresh: Pyth feeds by feed id, and Scope entries by index. */
export interface OracleTargets {
  pythFeeds: string[];
  scopeEntries: number[];
}

export function mergeTargets(...all: OracleTargets[]): OracleTargets {
  return {
    pythFeeds: [...new Set(all.flatMap((t) => t.pythFeeds))],
    scopeEntries: [...new Set(all.flatMap((t) => t.scopeEntries))].filter((e) => e !== SCOPE_UNUSED),
  };
}

/** Every feed and Scope entry a network config reads. */
export function configTargets(cfg: Pick<NetworkConfig, "assets">): OracleTargets {
  return mergeTargets({ pythFeeds: pythFeedsOf(cfg).map((feed) => feed.id), scopeEntries: scopeEntriesOf(cfg) });
}

/** What `config/fork.json` prices its assets with: the assets a fork deploy registers. */
export function forkConfigTargets(): OracleTargets {
  return configTargets(loadConfig("fork"));
}

/** Makes every target fresh on a fork: each Pyth feed updated, and Scope copied from mainnet with its entries restamped. */
export async function refreshTargetsOnFork(conn: Connection, wallet: anchor.Wallet, targets: OracleTargets): Promise<void> {
  for (const feed of targets.pythFeeds) await refreshPriceFeed(conn, wallet, feed);
  if (targets.scopeEntries.length === 0) return;
  const source = process.env.FORK_SCOPE_FROM_FORK === "true" ? conn : new Connection(MAINNET_RPC_URL, "confirmed");
  const live = await source.getAccountInfo(SCOPE_PRICES);
  if (!live?.owner.equals(SCOPE_PROGRAM_ID)) throw new Error(`could not read Scope prices from ${MAINNET_RPC_URL}`);
  const data = Buffer.from(live.data);
  const now = BigInt(await chainTime(conn));
  for (const entry of targets.scopeEntries) data.writeBigUInt64LE(now, scopeEntryOffset(entry) + 24);
  await setAccount(conn, SCOPE_PRICES, live.lamports, data, SCOPE_PROGRAM_ID);
  console.log(`✔ Scope prices copied from mainnet (${targets.scopeEntries.length} entries restamped to the fork clock)`);
}

/** The feeds and Scope entries the tokens table prices `assets` with. */
function tokenTargets(assets: AssetKey[]): OracleTargets {
  const oracles = assets.map((asset) => ASSET_ORACLES[asset]);
  return mergeTargets({
    pythFeeds: oracles.flatMap((o) => [o.pyth, o.pythFactor]).flatMap((feed) => (feed ? [PYTH_FEED_IDS[feed]] : [])),
    scopeEntries: oracles.flatMap((o) => (o.scope ? [...o.scope.chain, ...o.scope.twap] : [])),
  });
}

/**
 * Refreshes the prices of `assets` and, with `withConfig`, every price `config/fork.json` reads too, so assets only
 * the config lists (SPCXx, GLDx, cbBTC, ...) stay fresh.
 */
export async function refreshOraclesOnFork(conn: Connection, wallet: anchor.Wallet, assets: AssetKey[], withConfig = true): Promise<void> {
  await refreshTargetsOnFork(conn, wallet, withConfig ? mergeTargets(tokenTargets(assets), forkConfigTargets()) : tokenTargets(assets));
}

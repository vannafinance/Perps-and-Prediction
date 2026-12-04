/**
 * Keeps the Pyth push accounts a network config reads fresh, for the feeds Pyth does not keep fresh on that
 * cluster itself (on mainnet: SKR has no push account at all, and the xStock feeds lag by weeks):
 *
 *   npm run pyth-pusher -- --network mainnet --keypair ~/.config/solana/pusher.json
 *   npm run pyth-pusher -- --network mainnet --dry-run --once      # read-only: ages, what would be pushed
 *
 * Every asset's `pyth` and `pythFactor` feed is watched at the shard the oracle reads (`PYTH_SHARD_ID`). A feed is
 * pushed once its on-chain price is half its tightest `maxAgeSecs` old (so it never goes stale between rounds),
 * or when its push account does not exist yet. Updates come from Hermes (`HERMES_URL`, optional `PYTH_API_KEY`) and
 * are posted through Pyth's receiver, which anyone may do; each push costs the keypair a transaction fee and rent
 * for a new account. Run it as a long-lived service next to the liquidation bot.
 */
import * as anchor from "@coral-xyz/anchor";
import * as path from "path";
import { Connection, PublicKey } from "@solana/web3.js";
import { HermesClient } from "@pythnetwork/hermes-client";
import { PythSolanaReceiver } from "@pythnetwork/pyth-solana-receiver";
import { sendTransactions } from "@pythnetwork/solana-utils";
import { loadKeypair, PUBLISH_TIME_OFFSET, PYTH_SHARD_ID, pythFeedAccount } from "../lib/chain";
import { parseArgs } from "../lib/cli";
import { configFile, loadConfig, pythFeedsOf } from "../lib/config";

/** Feeds per Hermes request and per receiver build; the builder splits into as many transactions as it needs. */
const BATCH = 4;
const SWITCHES = ["dry-run", "once"];

interface Feed {
  id: string;
  account: PublicKey;
  maxAge: number;
  symbols: string[];
}

function hermes(): HermesClient {
  const key = process.env.PYTH_API_KEY;
  return new HermesClient(process.env.HERMES_URL ?? "https://hermes.pyth.network", key ? { headers: { Authorization: `Bearer ${key}` } } : undefined);
}

/** Seconds since each feed's on-chain publish time; undefined when its push account does not exist. */
async function ages(conn: Connection, feeds: Feed[]): Promise<(number | undefined)[]> {
  const now = Math.floor(Date.now() / 1000);
  const accounts = await conn.getMultipleAccountsInfo(feeds.map((f) => f.account));
  return accounts.map((a) => (a ? now - Number(a.data.readBigInt64LE(PUBLISH_TIME_OFFSET)) : undefined));
}

async function push(conn: Connection, wallet: anchor.Wallet, client: HermesClient, due: Feed[], priority: number): Promise<void> {
  const receiver = new PythSolanaReceiver({ connection: conn, wallet });
  for (let i = 0; i < due.length; i += BATCH) {
    const batch = due.slice(i, i + BATCH);
    const update = await client.getLatestPriceUpdates(batch.map((f) => f.id), { encoding: "base64" });
    const now = Math.floor(Date.now() / 1000);
    for (const parsed of update.parsed ?? []) {
      const lag = now - parsed.price.publish_time;
      if (lag > 60) console.warn(`  Hermes' latest ${parsed.id.slice(0, 8)}… is itself ${lag}s old: the publishers are quiet (market closed?)`);
    }
    const builder = receiver.newTransactionBuilder({});
    await builder.addUpdatePriceFeed(update.binary.data, PYTH_SHARD_ID);
    const txs = await builder.buildVersionedTransactions({ computeUnitPriceMicroLamports: priority });
    const signatures = await sendTransactions(txs, conn, wallet as never);
    console.log(`  pushed ${batch.map((f) => f.symbols.join("/")).join(", ")}: ${signatures.join(" ")}`);
  }
}

async function main(): Promise<void> {
  const args = parseArgs(process.argv.slice(2), SWITCHES);
  const network = args.network ?? "mainnet";
  const file = configFile(network, args.config);
  const cfg = loadConfig(network, args.config);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const feeds: Feed[] = pythFeedsOf(cfg).map((feed) => ({ ...feed, account: pythFeedAccount(feed.id) }));
  const dryRun = args["dry-run"] !== undefined;
  const wallet = dryRun ? null : new anchor.Wallet(loadKeypair(args.keypair));
  const interval = Number(args.interval ?? "15") * 1000;
  const priority = Number(args["priority-micro-lamports"] ?? "10000");
  const client = hermes();
  console.log(`${feeds.length} Pyth feeds in ${path.basename(file)}${wallet ? `, pushing as ${wallet.publicKey.toBase58()}` : " (dry run)"}`);

  for (;;) {
    const current = await ages(conn, feeds);
    const due = feeds.filter((f, i) => current[i] === undefined || current[i]! * 2 >= f.maxAge);
    for (const [i, f] of feeds.entries()) {
      const age = current[i] === undefined ? "no account" : `${current[i]}s old`;
      if (dryRun || due.includes(f)) console.log(`${due.includes(f) ? "due " : "ok  "} ${f.symbols.join("/").padEnd(18)} ${age.padEnd(12)} max ${f.maxAge}s  ${f.account.toBase58()}`);
    }
    if (!dryRun && due.length) {
      await push(conn, wallet!, client, due, priority).catch((err) => console.error(`push failed: ${(err as Error).message}`));
    }
    if (args.once !== undefined) break;
    await new Promise((r) => setTimeout(r, interval));
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});

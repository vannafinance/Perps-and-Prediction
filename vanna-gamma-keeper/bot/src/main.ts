#!/usr/bin/env node
/**
 * The gamma vaults' keeper: short weekly calls on Vanna's options venue, a long Phoenix perp at their delta, run on
 * Derive's market and the keeper's own volatility forecast.
 *
 *   npm run keeper -- run           a tick every `tickSecs` until stopped (SIGINT/SIGTERM finish the tick first)
 *   npm run keeper -- once          one tick
 *   npm run keeper -- plan          one tick, simulated: sends nothing, whatever KEEPER_SEND says
 *   npm run keeper -- status        each vault: its capital, book greeks, forecast and regime
 *   npm run keeper -- scan [ETH]    Derive alone: every call the strategy would weigh, and why it would or would not write
 *
 * Environment (a systemd EnvironmentFile on the VM, as the options bot's):
 *   KEEPER_RPC_URL        Solana RPC (required except for scan)
 *   KEEPER_KEYPAIR        the vault program's keeper keypair file (default ~/.config/solana/id.json)
 *   KEEPER_SEND=true      send what the chain accepts; anything else only simulates (the default, like DRY_RUN)
 *   KEEPER_CONFIG         the strategy file (default config/keeper.json)
 *   KEEPER_VAULTS         only these vaults (ETH,BTC)
 *   KEEPER_LOOKUP_TABLE   the keeper's address lookup table (default: the one in the state file, made on first need)
 *   KEEPER_STATE          the state file (default keeper-state.json here; /var/lib/vanna-gamma-keeper on the VM)
 *   DERIVE_API, PHOENIX_API   override the endpoints in the config
 *   LOG_FORMAT=json       one JSON object per line (Cloud Logging reads them as structured entries)
 */
import { Connection, Keypair, PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { configuredIndex, deriveApi, loadKeeperConfig, phoenixApi, vaultSpecs } from "./config";
import { RpcChain } from "./io";
import { Keeper } from "./keeper";
import { deriveMarket, TickMarket } from "./market";
import { fetchTraderIndex } from "./phoenix";
import { loadKeypair, OPTIONS_NAME, programAs, ROOT, VAULT_NAME } from "./programs";
import { formatScan, scanMarket } from "./scan";
import { bookOf, capital, describeBook, describeSeries, planPhase } from "./strategy";
import { forecastVol, pct, regime } from "./vol";

const COMMANDS = ["run", "once", "plan", "status", "scan"] as const;
type Command = (typeof COMMANDS)[number];

const json = process.env.LOG_FORMAT === "json";
function log(line: string, fields: Record<string, unknown> = {}): void {
  console.log(json ? JSON.stringify({ at: new Date().toISOString(), message: line, ...fields }) : line);
}

/** What the keeper keeps between starts: its lookup table. */
interface KeeperState {
  lookupTable?: string;
}
const statePath = () => process.env.KEEPER_STATE ?? path.join(ROOT, "keeper-state.json");
function readState(): KeeperState {
  try {
    return JSON.parse(fs.readFileSync(statePath(), "utf8"));
  } catch {
    return {};
  }
}
function writeState(state: KeeperState) {
  const file = statePath();
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(`${file}.tmp`, JSON.stringify(state, null, 2));
  fs.renameSync(`${file}.tmp`, file);
}

async function keeperFor(command: Command) {
  const cfg = loadKeeperConfig(process.env.KEEPER_CONFIG);
  const vaults = vaultSpecs(cfg, process.env.KEEPER_VAULTS);
  const rpc = process.env.KEEPER_RPC_URL;
  if (!rpc) throw new Error("KEEPER_RPC_URL is not set");
  const send = command !== "plan" && command !== "status" && process.env.KEEPER_SEND === "true";
  const conn = new Connection(rpc, "confirmed");
  // `status` sends nothing, but its simulations (Hawkeye's views) need a fee payer that exists: the keeper's key if
  // it is readable, else a throwaway (whose views then fail on a real node).
  const signer = command === "status" ? (() => { try { return loadKeypair(process.env.KEEPER_KEYPAIR); } catch { return Keypair.generate(); } })() : loadKeypair(process.env.KEEPER_KEYPAIR);
  for (const v of vaults) {
    if (v.strategy.ignoreGates) log(`${v.symbol}: ignoreGates is on: writes skip the regime and edge checks and nothing is bought back on the forecast. For a test only.`, { event: "ignoreGates", vault: v.symbol });
    if (v.strategy.windDown) log(`${v.symbol}: windDown is on: every call is bought back and none written; the perp and its margin follow`, { event: "windDown", vault: v.symbol });
  }
  const tableKey = process.env.KEEPER_LOOKUP_TABLE ?? readState().lookupTable;
  const table = tableKey ? new PublicKey(tableKey) : undefined;
  const io = new RpcChain(conn, cfg.priorityMicroLamports ?? 0, table, send, (address) => {
    writeState({ ...readState(), lookupTable: address.toBase58() });
    log(`keeper lookup table ${address.toBase58()}, kept in ${statePath()}`, { event: "lookupTable", address: address.toBase58() });
  });
  const index = configuredIndex(cfg) ?? (await fetchTraderIndex(phoenixApi(cfg)));
  const market = deriveMarket(deriveApi(cfg));
  const keeper = new Keeper({ io, programs: { vault: programAs(conn, signer, VAULT_NAME), options: programAs(conn, signer, OPTIONS_NAME) }, keeper: signer, index, market, vaults, send, log: (line) => log(line) });
  return { cfg, vaults, keeper, signer, send, market };
}

async function status(): Promise<number> {
  const { vaults, keeper, market } = await keeperFor("status");
  for (const spec of vaults) {
    try {
      const state = await keeper.read(spec);
      const tick = new TickMarket(market, state.now);
      const quotes = await keeper.quotes("defend", state, tick);
      const context = await keeper.context("write", state, spec, tick);
      const c = capital(state);
      log(`${spec.symbol}: vault ${state.vault.address.toBase58()}, keeper ${state.config.keeper.toBase58()}, spot ${state.spot ? `$${(Number(state.spot.usdc) / 1e6).toFixed(2)}${state.spot.live ? "" : " (stale)"}` : "unread"}`);
      if (typeof c === "string") log(`  value: ${c}`);
      else log(`  value $${(Number(c.exit) / 1e6).toFixed(2)}, free idle $${(Number(c.free) / 1e6).toFixed(2)}, calls written ${Number(c.written) / 1e6}, writing ${Number(c.writing) / 1e6}`);
      for (const leg of state.position.legs) {
        const s = state.series.get(leg.series.toBase58());
        log(`  leg: ${Number(leg.amount) / 1e6} × ${s ? describeSeries(s) : leg.series.toBase58()}${leg.closing ? `, ${Number(leg.closing) / 1e6} being bought back` : ""}, collateral $${(Number(leg.collateral) / 1e6).toFixed(2)}`);
      }
      for (const i of state.position.intents) log(`  order #${i.id}: ${i.kind} ${Number(i.amount) / 1e6}`);
      const book = bookOf(state, quotes, spec.strategy, context);
      log(`  ${typeof book === "string" ? `book: ${book}` : describeBook(book)}`);
      if (typeof context.vol === "string") log(`  volatility: ${context.vol}`);
      else {
        const v = context.vol;
        const r = regime(v, state.now, { stressRatio: spec.strategy.stressRatio, jumpSigmas: spec.strategy.jumpSigmas, maxCandleAgeSecs: spec.strategy.maxCandleAgeSecs });
        log(`  realized 1d ${pct(v.rv1d)}, 3d ${pct(v.rv3d)}, 7d ${pct(v.rv7d)}, 30d ${pct(v.rv30d)}; forecast to a week ${pct(forecastVol(v, 7, spec.strategy.volBufferBps))}; ${r.calm ? "calm" : r.notes.join("; ")}`);
      }
      const write = planPhase("write", state, await keeper.quotes("write", state, tick), spec.strategy, context);
      for (const a of write.actions) log(`  would write: ${a.reason}`);
      for (const n of write.notes.slice(-3)) log(`  write: ${n}`);
    } catch (error) {
      log(`${spec.symbol}: ${(error as Error).message}`);
    }
  }
  return 0;
}

async function scan(currencies: string[]): Promise<number> {
  const cfg = loadKeeperConfig(process.env.KEEPER_CONFIG);
  const specs = vaultSpecs(cfg, process.env.KEEPER_VAULTS).filter((v) => currencies.length === 0 || currencies.includes(v.currency));
  const market = deriveMarket(deriveApi(cfg));
  for (const spec of specs) {
    const result = await scanMarket(market, spec.currency, Math.floor(Date.now() / 1000), spec.strategy);
    console.log(formatScan(result));
    console.log("");
  }
  return 0;
}

async function main(): Promise<number> {
  const command = process.argv[2] as Command | undefined;
  if (!command || !COMMANDS.includes(command)) {
    console.log(`Usage: npm run keeper -- <${COMMANDS.join("|")}>   (see bot/src/main.ts for the environment)`);
    return command ? 1 : 0;
  }
  if (command === "scan") return scan(process.argv.slice(3).map((c) => c.toUpperCase()));
  if (command === "status") return status();

  const { cfg, vaults, keeper, signer, send } = await keeperFor(command);
  log(`keeper ${signer.publicKey.toBase58()}: ${vaults.map((v) => v.symbol).join(", ")}${send ? "" : " (simulating only: KEEPER_SEND is not true)"}`, { event: "start", command, send });
  if (command !== "run") {
    const reports = await keeper.tick();
    return reports.filter((r) => r.error).length;
  }
  let stopping = false;
  process.on("SIGINT", () => (stopping = true));
  process.on("SIGTERM", () => (stopping = true));
  while (!stopping) {
    const started = Date.now();
    log(`tick`, { event: "tick" });
    await keeper.tick().catch((error) => log(`tick failed: ${(error as Error).message}`, { event: "error" }));
    const wait = Math.max(0, cfg.tickSecs * 1000 - (Date.now() - started));
    for (let waited = 0; waited < wait && !stopping; waited += 500) await new Promise((r) => setTimeout(r, 500));
  }
  log("stopped", { event: "stop" });
  return 0;
}

main()
  .then((failed) => {
    if (failed > 0) process.exitCode = 1;
  })
  .catch((error) => {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  });

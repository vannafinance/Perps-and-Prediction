#!/usr/bin/env node
/**
 * `npm run gamma-keeper -- <command> --network fork|mainnet`: the gamma vaults' keeper (short weekly calls on Vanna's
 * options venue, a long Phoenix perp at their delta), reading Derive's option chain for the market.
 *
 *   plan    read every vault, plan each phase and simulate it; send nothing, the keeper's lookup table neither
 *           (an action too large without it is not simulated until `once` has made it, or --lookup-table names it)
 *   once    one tick: plan, simulate and send what the chain accepts
 *   run     a tick every `tickSecs`, until stopped
 *
 * Flags: --config file.json (the network config: its RPC), --gamma-config file.json (the vaults),
 * --keeper-config file.json (the strategy; `config/gamma-keeper.json`), --keypair path (the vault program's keeper),
 * --vault SYMBOL (one vault), --lookup-table address (reuse the keeper's table), --yes (send on a network that is not
 * a fork). DERIVE_API and PHOENIX_API override the configs' endpoints.
 */
import { Connection, PublicKey } from "@solana/web3.js";
import { agentAs, loadKeypair } from "../../lib/chain";
import { parseArgs, positionals } from "../../lib/cli";
import { loadConfig } from "../../lib/config";
import { VAULT_NAME } from "../../basis/deploy";
import { loadGammaConfig } from "../deploy";
import { configuredIndex, deriveApi, loadKeeperConfig, phoenixApi, vaultSpecs } from "./config";
import { RpcChain } from "./io";
import { Keeper } from "./keeper";
import { DeriveMarket } from "./market";
import { fetchTraderIndex } from "./phoenix";

const SWITCHES = ["yes"];
const COMMANDS = ["plan", "once", "run"];

async function main(): Promise<number> {
  const argv = process.argv.slice(2);
  const [command] = positionals(argv, SWITCHES);
  const args = parseArgs(argv, SWITCHES);
  if (!command || !COMMANDS.includes(command)) {
    console.log(`Usage: npm run gamma-keeper -- <${COMMANDS.join("|")}> --network fork|mainnet [--config file.json] [--gamma-config file.json] [--keeper-config file.json] [--keypair path] [--vault SYMBOL] [--lookup-table address] [--yes]`);
    return command ? 1 : 0;
  }
  const cfg = loadConfig(args.network ?? "fork", args.config);
  const keeperCfg = loadKeeperConfig(args["keeper-config"]);
  const vaults = vaultSpecs(keeperCfg, loadGammaConfig(args["gamma-config"]), args.vault);
  const send = command !== "plan";
  if (send && !cfg.fork && args.yes === undefined) throw new Error(`${command} sends transactions on ${args.network}: pass --yes`);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const signer = loadKeypair(args.keypair);
  const io = new RpcChain(conn, keeperCfg.priorityMicroLamports ?? 0, args["lookup-table"] ? new PublicKey(args["lookup-table"]) : undefined, send);
  const index = configuredIndex(keeperCfg) ?? (await fetchTraderIndex(phoenixApi(keeperCfg)));
  const keeper = new Keeper({
    io,
    programs: { vault: agentAs(conn, signer, VAULT_NAME), options: agentAs(conn, signer, "vanna_options") },
    keeper: signer,
    index,
    market: new DeriveMarket(deriveApi(keeperCfg)),
    vaults,
    send,
  });
  console.log(`keeper ${signer.publicKey.toBase58()} on ${args.network ?? "fork"}: ${vaults.map((v) => v.symbol).join(", ")}${send ? "" : " (plan only)"}`);

  if (command !== "run") {
    const reports = await keeper.tick();
    return reports.filter((r) => r.error).length;
  }
  let stopping = false;
  process.on("SIGINT", () => (stopping = true));
  process.on("SIGTERM", () => (stopping = true));
  while (!stopping) {
    const started = Date.now();
    console.log(`== tick ${new Date().toISOString()}`);
    await keeper.tick();
    const wait = Math.max(0, keeperCfg.tickSecs * 1000 - (Date.now() - started));
    for (let waited = 0; waited < wait && !stopping; waited += 500) await new Promise((r) => setTimeout(r, 500));
  }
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

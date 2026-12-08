#!/usr/bin/env node
/**
 * `npm run gamma-vaults -- <command> --network fork|mainnet`: creates the gamma vaults (short weekly calls on Vanna's
 * options venue, a long Phoenix perp against them) in `vanna_hedging_vault`, and makes the chain match
 * `config/gamma-vaults.json` (the steps are in `deploy.ts`).
 *
 *   plan | apply | status     what the deploy would send, send it, what is live
 *
 * Run it after `npm run basis-vaults -- apply`, which deploys and initializes the vault program, prices PHUSD and
 * registers the program as an integration. The options venue must be live with each vault's underlying listed at the
 * index and feed the config names. `apply` creates the three vaults, prices each vault's shares in Vanna's oracle
 * (`PhoenixGamma`) and registers them as collateral. Phoenix must onboard each vault's trader before it trades
 * (Phoenix's onboarding is permissioned); `status` lists them.
 *
 * Flags: --config file.json (the network config: its RPC, USDC and price accounts), --gamma-config file.json,
 * --keypair path, --admin pubkey with --export file.json (build for a multisig), --yes (send on a network that is
 * not a fork), --keep-going.
 */
import { Connection, Keypair, PublicKey } from "@solana/web3.js";
import { loadKeypair } from "../lib/chain";
import { parseArgs, positionals } from "../lib/cli";
import { loadConfig } from "../lib/config";
import { createContext } from "../deploy/context";
import { Mode } from "../deploy/run";
import { createGammaContext, gammaStatus, loadGammaConfig, run } from "./deploy";

const SWITCHES = ["yes", "keep-going"];
const COMMANDS = ["plan", "apply", "status"];

async function main(): Promise<number> {
  const argv = process.argv.slice(2);
  const [command] = positionals(argv, SWITCHES);
  const args = parseArgs(argv, SWITCHES);
  if (!command || !COMMANDS.includes(command)) {
    console.log(`Usage: npm run gamma-vaults -- <${COMMANDS.join("|")}> --network fork|mainnet [--config file.json] [--gamma-config file.json] [--keypair path] [--admin pubkey --export file.json] [--yes] [--keep-going]`);
    return command ? 1 : 0;
  }
  const gammaCfg = loadGammaConfig(args["gamma-config"]);
  const cfg = loadConfig(args.network ?? "fork", args.config);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const signer: Keypair | null = args.admin ? null : loadKeypair(args.keypair);
  const admin = args.admin ? new PublicKey(args.admin) : signer!.publicKey;
  const ctx = createGammaContext(gammaCfg, conn, signer, admin);
  const core = createContext(cfg, conn, signer, admin);
  const mode: Mode = {
    send: command !== "plan" && command !== "status",
    exportTo: args.export,
    confirmed: cfg.fork || args.yes !== undefined,
    keepGoing: args["keep-going"] !== undefined,
  };

  if (command === "status") {
    await gammaStatus(ctx, core);
    return 0;
  }
  const failed = await run(ctx, core, mode);
  if (mode.send && mode.confirmed && !mode.exportTo && signer) {
    console.log("== live");
    await gammaStatus(ctx, core);
  }
  return failed;
}

main()
  .then((failed) => {
    if (failed > 0) process.exitCode = 1;
  })
  .catch((error) => {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  });

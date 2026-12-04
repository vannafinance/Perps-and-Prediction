#!/usr/bin/env node
/**
 * `npm run deploy -- <command> [name] --network fork|mainnet`: makes the chain match `config/<network>.json`.
 *
 *   plan | apply | status                    the whole deploy (`run.ts`), what it would send, what is live
 *   mode <normal|borrow-paused|withdraw-only|halted>
 *   add-asset <name> | remove-asset <name> [--hard] | add-protocol <name> | remove-protocol <name>
 *   propose-admin <pubkey> | accept-admin    hand the admin over (to a multisig, which accepts with --admin --export)
 *
 * Flags: --config file.json, --keypair path, --admin pubkey (build for a multisig), --only protocol,assets,pools,
 * integrations,treasury, --export file.json, --hard, --force, --yes (send on a network that is not a fork),
 * --keep-going.
 */
import * as anchor from "@coral-xyz/anchor";
import { Connection, PublicKey } from "@solana/web3.js";
import { loadKeypair } from "../lib/chain";
import { parseArgs, positionals } from "../lib/cli";
import { loadConfig } from "../lib/config";
import { configTargets, refreshTargetsOnFork } from "../fork/pyth";
import { assetSteps } from "./assets";
import { checkLimits, checkPrices } from "./checks";
import { createContext, Step } from "./context";
import { integrationSteps } from "./integrations";
import { acceptAdminSteps, modeSteps, MODES, proposeAdminSteps, removeAssetSteps, removeProtocolSteps } from "./manage";
import { poolSteps } from "./pools";
import { execute, Mode, run } from "./run";
import { status } from "./status";
import { treasuryAccountSteps } from "./treasury";

const SWITCHES = ["hard", "force", "yes", "keep-going"];
const COMMANDS = ["plan", "apply", "status", "mode", "add-asset", "remove-asset", "add-protocol", "remove-protocol", "propose-admin", "accept-admin"];
/** Commands that need a name after them, and what it is. */
const TARGET: Record<string, string> = {
  mode: `one of ${MODES.join(", ")}`,
  "add-asset": "an asset name from the network config",
  "remove-asset": "an asset name from the network config",
  "add-protocol": "a protocol name from config/protocols.json",
  "remove-protocol": "a protocol name",
  "propose-admin": "the next admin's public key",
};

async function main(): Promise<number> {
  const argv = process.argv.slice(2);
  const [command, target] = positionals(argv, SWITCHES);
  const args = parseArgs(argv, SWITCHES);
  if (!command || !COMMANDS.includes(command)) {
    console.log(`Usage: npm run deploy -- <${COMMANDS.join("|")}> [name] --network fork|mainnet [--config file.json] [--keypair path] [--admin pubkey] [--only protocol,assets,pools,integrations,treasury] [--export file.json] [--hard] [--force] [--yes] [--keep-going]`);
    return command ? 1 : 0;
  }
  // Checked before any connection: a mistyped name must never reach a network.
  if (TARGET[command] && !target) throw new Error(`${command} needs ${TARGET[command]}`);
  if (command === "mode" && !MODES.includes(target)) throw new Error(`mode needs ${TARGET.mode}`);

  const cfg = loadConfig(args.network ?? "fork", args.config);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const signer = args.admin ? null : loadKeypair(args.keypair);
  const ctx = createContext(cfg, conn, signer, args.admin ? new PublicKey(args.admin) : undefined);
  const mode: Mode = {
    send: command !== "plan" && command !== "status",
    exportTo: args.export,
    confirmed: cfg.fork || args.yes !== undefined,
    keepGoing: args["keep-going"] !== undefined,
  };
  const force = args.force !== undefined;
  checkLimits(cfg, force);
  // Switching the mode or the admin moves no tokens, so it needs no fresh fork prices.
  if (cfg.fork && mode.send && signer && ["apply", "add-asset"].includes(command)) {
    await refreshTargetsOnFork(conn, new anchor.Wallet(signer), configTargets(cfg));
  }
  if (["plan", "apply", "add-asset"].includes(command)) await checkPrices(ctx, mode.send && !mode.exportTo, force);

  const steps = async (): Promise<Step[]> => {
    switch (command) {
      case "mode":
        return modeSteps(ctx, target);
      case "add-asset":
        return [...(await assetSteps(ctx, [target])), ...(cfg.pools[target] ? await poolSteps(ctx, [target]) : []), ...(await treasuryAccountSteps(ctx, [target]))];
      case "remove-asset":
        return removeAssetSteps(ctx, target, args.hard !== undefined);
      case "add-protocol":
        return integrationSteps(ctx, [target]);
      case "remove-protocol":
        return removeProtocolSteps(ctx, target);
      case "propose-admin":
        return proposeAdminSteps(ctx, new PublicKey(target));
      default:
        return acceptAdminSteps(ctx);
    }
  };
  switch (command) {
    case "status":
      await status(ctx);
      return 0;
    case "plan":
    case "apply":
      return run(ctx, mode, args.only?.split(","));
    default:
      return execute(ctx, [{ phase: command, steps: await steps() }], mode);
  }
}

main()
  .then((failed) => {
    if (failed > 0) process.exitCode = 1;
  })
  .catch((error) => {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  });

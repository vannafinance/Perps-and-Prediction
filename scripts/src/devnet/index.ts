#!/usr/bin/env node
/**
 * `npm run devnet -- <command> [--flag value]`: one Vanna instruction per command against the local fork, as a
 * lender, a margin owner or a liquidator, plus read-only views. Protocol setup (assets, pools, lines, modes, the admin
 * handover) is `npm run deploy`, from the network config.
 */
import * as anchor from "@coral-xyz/anchor";
import { forkConnection, loadKeypair, programAs } from "../lib/chain";
import { parseArgs } from "../lib/cli";
import { Command } from "./context";
import { LENDING } from "./lending";
import { MARGIN } from "./margin";
import { VIEWS } from "./views";

const COMMANDS: Record<string, Command> = { ...LENDING, ...MARGIN, ...VIEWS };

async function main(): Promise<void> {
  const [command, ...rest] = process.argv.slice(2);
  const handler = command ? COMMANDS[command] : undefined;
  if (!handler) {
    console.error("Usage: npm run devnet -- <command> [--flag value ...]\n");
    console.error(`Lending: ${Object.keys(LENDING).join(", ")}`);
    console.error(`Margin:  ${Object.keys(MARGIN).join(", ")}`);
    console.error(`Views:   ${Object.keys(VIEWS).join(", ")}`);
    console.error("Protocol setup (assets, pools, lines, modes, admin handover): npm run deploy");
    process.exit(command ? 1 : 0);
  }
  const args = parseArgs(rest);
  const conn = forkConnection();
  const wallet = loadKeypair(args.wallet);
  await handler({ args, conn, wallet, anchorWallet: new anchor.Wallet(wallet), program: programAs(conn, wallet) });
}

main().catch((err) => {
  console.error("❌ command failed:", err);
  process.exit(1);
});

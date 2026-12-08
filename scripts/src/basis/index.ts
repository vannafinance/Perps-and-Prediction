#!/usr/bin/env node
/**
 * `npm run basis-vaults -- <command> --network fork|mainnet`: deploys the Phoenix basis vaults (`vanna_hedging_vault`)
 * and makes the chain match `config/basis-vaults.json` (the steps are in `deploy.ts`).
 *
 *   plan | apply | status     what the deploy would send, send it, what is live
 *   deploy-program            deploy target/deploy/vanna_hedging_vault.so, or upgrade it when it is already live
 *
 * `apply` deploys the program when it is missing, then initializes it (signed by the program's upgrade authority),
 * creates the three vaults, prices PHUSD and each vault's shares in Vanna's oracle, registers the shares as collateral
 * and the vault program as an integration. Phoenix must onboard each vault's trader before it trades (Phoenix's
 * onboarding is permissioned); `status` lists them.
 *
 * Flags: --config file.json (the network config: its RPC, USDC and price accounts), --basis-config file.json,
 * --keypair path, --program-keypair path (the program id's keypair, for its first deploy off a fork; default
 * target/deploy/vanna_hedging_vault-keypair.json), --admin pubkey with --export file.json (build for a multisig),
 * --yes (send on a network that is not a fork), --keep-going.
 */
import { Connection, Keypair, PublicKey } from "@solana/web3.js";
import { spawnSync } from "node:child_process";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { loadKeypair, log, REPO_DIR } from "../lib/chain";
import { parseArgs, positionals } from "../lib/cli";
import { loadConfig, NetworkConfig } from "../lib/config";
import { createContext } from "../deploy/context";
import { Mode } from "../deploy/run";
import { callForkCheatcode } from "../fork/pyth";
import { LOADER, programState, upgradeableProgramAccounts } from "../prediction/deploy";
import { BasisCtx, basisStatus, createBasisContext, loadBasisConfig, run, VAULT_ELF, VAULT_NAME, vaultId } from "./deploy";

const SWITCHES = ["yes", "keep-going"];
const COMMANDS = ["plan", "apply", "status", "deploy-program"];

const walletPath = (args: Record<string, string>) =>
  args.keypair ?? process.env.ANCHOR_WALLET ?? path.join(os.homedir(), ".config", "solana", "id.json");

/**
 * Puts the vault program's bytecode on chain. A fork takes the program's accounts directly, with the admin as upgrade
 * authority; any other network gets `solana program deploy`: from the program id's keypair the first time, by the
 * upgrade authority after that.
 */
async function deployProgram(ctx: BasisCtx, cfg: NetworkConfig, args: Record<string, string>, mode: Mode): Promise<number> {
  if (!fs.existsSync(VAULT_ELF)) {
    throw new Error(`${path.relative(REPO_DIR, VAULT_ELF)} is missing: cargo build-sbf --tools-version v1.52 --manifest-path programs/${VAULT_NAME}/Cargo.toml`);
  }
  const program = vaultId(ctx);
  const elf = fs.readFileSync(VAULT_ELF);
  const { deployed, authority } = await programState(ctx.conn, program);
  const what = `${deployed ? "upgrade" : "deploy"} ${VAULT_NAME} at ${program.toBase58()} (${(elf.length / 1024).toFixed(0)} KiB)`;

  if (cfg.fork) {
    const { programData, dataAccount, programAccount } = upgradeableProgramAccounts(program, ctx.admin, elf);
    const write = async (key: PublicKey, data: Buffer, executable: boolean) =>
      callForkCheatcode(ctx.conn.rpcEndpoint, "surfnet_setAccount", [
        key.toBase58(),
        { lamports: await ctx.conn.getMinimumBalanceForRentExemption(data.length), data: data.toString("hex"), owner: LOADER.toBase58(), executable, rentEpoch: 0 },
      ]);
    await write(programData, dataAccount, false);
    await write(program, programAccount, true);
    log(what, `upgrade authority ${ctx.admin.toBase58()}`);
    return 0;
  }

  if (deployed && !authority?.equals(ctx.admin)) {
    throw new Error(`only the upgrade authority (${authority?.toBase58() ?? "none: the program is immutable"}) can upgrade the vault program`);
  }
  const wallet = walletPath(args);
  let programId = program.toBase58();
  if (!deployed) {
    // The first deploy creates the program at its keypair's address, which must be the id the program declares.
    programId = args["program-keypair"] ?? path.join(REPO_DIR, "target", "deploy", `${VAULT_NAME}-keypair.json`);
    const key = fs.existsSync(programId) ? loadKeypair(programId).publicKey : null;
    if (!key?.equals(program)) {
      throw new Error(`the first deploy needs the keypair of ${program.toBase58()} (--program-keypair); ${programId} ${key ? `is ${key.toBase58()}` : "does not exist"}`);
    }
  }
  const command = ["program", "deploy", VAULT_ELF, "--program-id", programId, "--keypair", wallet, "--upgrade-authority", wallet, "--url", process.env.RPC_URL ?? cfg.rpc];
  console.log(`solana ${command.join(" ")}`);
  if (!mode.confirmed) {
    console.log("this network is not a fork; review the command above and add --yes to run it");
    return 0;
  }
  const result = spawnSync("solana", command, { stdio: "inherit" });
  if (result.status !== 0) throw new Error(`solana program deploy failed (${result.error?.message ?? `exit ${result.status}`})`);
  log(what);
  return 0;
}

async function main(): Promise<number> {
  const argv = process.argv.slice(2);
  const [command] = positionals(argv, SWITCHES);
  const args = parseArgs(argv, SWITCHES);
  if (!command || !COMMANDS.includes(command)) {
    console.log(`Usage: npm run basis-vaults -- <${COMMANDS.join("|")}> --network fork|mainnet [--config file.json] [--basis-config file.json] [--keypair path] [--program-keypair path] [--admin pubkey --export file.json] [--yes] [--keep-going]`);
    return command ? 1 : 0;
  }
  const basisCfg = loadBasisConfig(args["basis-config"]);
  const cfg = loadConfig(args.network ?? "fork", args.config);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const signer: Keypair | null = args.admin ? null : loadKeypair(args.keypair);
  const admin = args.admin ? new PublicKey(args.admin) : signer!.publicKey;
  const ctx = createBasisContext(basisCfg, conn, signer, admin);
  const core = createContext(cfg, conn, signer, admin);
  const mode: Mode = {
    send: command !== "plan" && command !== "status",
    exportTo: args.export,
    confirmed: cfg.fork || args.yes !== undefined,
    keepGoing: args["keep-going"] !== undefined,
  };

  if (command === "status") {
    await basisStatus(ctx, core);
    return 0;
  }
  if (command === "deploy-program") {
    if (!signer) throw new Error("deploying the program needs the upgrade authority's keypair (--keypair)");
    return deployProgram(ctx, cfg, args, mode);
  }

  if (!(await programState(conn, vaultId(ctx))).deployed) {
    console.log("== program");
    if (!mode.send || mode.exportTo || !signer) {
      console.log(`0. deploy ${VAULT_NAME} at ${vaultId(ctx).toBase58()} (\`deploy-program\`, before the steps below)`);
    } else {
      await deployProgram(ctx, cfg, args, mode);
      if (!(await programState(conn, vaultId(ctx))).deployed) return 0;
    }
  }
  const failed = await run(ctx, core, mode);
  if (mode.send && mode.confirmed && !mode.exportTo && signer) {
    console.log("== live");
    await basisStatus(ctx, core);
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

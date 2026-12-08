#!/usr/bin/env node
/**
 * `npm run options-venue-fork`: Vanna's options venue (`vanna_options`, programs/vanna_options)
 * on a local mainnet fork, as the gamma vaults need it:
 * - the program at its id, with the admin as upgrade authority (from target/deploy/vanna_options.so);
 * - `initialize`, signed by that upgrade authority: the admin, the operator and the venue's limits;
 * - each gamma vault's underlying listed at the index and Pyth feed `config/gamma-vaults.json` names;
 * - the buffer funded in USDC (it pays the vaults' premiums and buys their calls back).
 *
 * Re-running it sends only what differs. Build the program first (README, "Build and test").
 *
 * Flags: --operator pubkey (default: the admin), --buffer usd (the least the buffer should hold, default 100000),
 * --gamma-config file.json, --keypair path.
 */
import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { Connection, Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { OPTIONS_PROGRAM, OPTIONS_VENUE, loadGammaConfig } from "../gamma/deploy";
import { agentAs, forkConnection, loadKeypair, log, REPO_DIR } from "../lib/chain";
import { optionalArg, parseArgs } from "../lib/cli";
import { USDC_MINT } from "../lib/tokens";
import { LOADER, programDataPda, programState, upgradeableProgramAccounts } from "../prediction/deploy";
import { callForkCheatcode } from "./pyth";

export const OPTIONS_ELF = path.join(REPO_DIR, "target", "deploy", "vanna_options.so");
const pda = (seed: string) => PublicKey.findProgramAddressSync([Buffer.from(seed)], OPTIONS_PROGRAM)[0];
export const OPTIONS_ESCROW = pda("escrow");
export const OPTIONS_BUFFER = pda("buffer");

const BN = (value: number | bigint) => new anchor.BN(value.toString());
const usdc = (usd: number) => BigInt(Math.round(usd * 1e6));

/**
 * The venue's limits on the fork: the Vanna core's `register-options` settings (a $0.20 spread, 120 s marks and prices,
 * 25% initial and 15% maintenance collateral on a written call, a 10% liquidation discount), with intent and hourly
 * budgets wide enough for the gamma vaults' sizes.
 */
export const FORK_LIMITS = {
  openPaused: false,
  closePaused: false,
  intentTtlSecs: 60,
  cutoffSecs: 3_600,
  maxIntentUsdc: BN(usdc(100_000)),
  hourlyOpenUsdc: BN(usdc(1_000_000)),
  hourlyCloseUsdc: BN(usdc(1_000_000)),
  settlementBandBps: 200,
  settlementWindowSecs: 600,
  settlementFallbackSecs: 1_800,
  spreadPerContract: BN(usdc(0.2)),
  markTtlSecs: 120,
  priceMaxAgeSecs: 120,
  liquidationDiscountBps: 1_000,
  shortInitialBps: 2_500,
  shortMaintenanceBps: 1_500,
};

export interface VenueSetup {
  admin: Keypair;
  operator: PublicKey;
  /** The least the buffer should hold, in USDC base units. */
  buffer: bigint;
  gammaConfig?: string;
}

/** Writes the program onto the fork unless the same bytecode is there already. */
async function deployOnFork(conn: Connection, authority: PublicKey): Promise<void> {
  if (!fs.existsSync(OPTIONS_ELF)) {
    throw new Error(`${path.relative(REPO_DIR, OPTIONS_ELF)} is missing: build programs/vanna_options (README, "Build and test")`);
  }
  const elf = fs.readFileSync(OPTIONS_ELF);
  const { deployed } = await programState(conn, OPTIONS_PROGRAM);
  if (deployed) {
    const live = await conn.getAccountInfo(programDataPda(OPTIONS_PROGRAM));
    if (live && live.data.subarray(45, 45 + elf.length).equals(elf)) return;
  }
  const { programData, dataAccount, programAccount } = upgradeableProgramAccounts(OPTIONS_PROGRAM, authority, elf);
  const write = async (key: PublicKey, data: Buffer, executable: boolean) =>
    callForkCheatcode(conn.rpcEndpoint, "surfnet_setAccount", [
      key.toBase58(),
      { lamports: await conn.getMinimumBalanceForRentExemption(data.length), data: data.toString("hex"), owner: LOADER.toBase58(), executable, rentEpoch: 0 },
    ]);
  await write(programData, dataAccount, false);
  await write(OPTIONS_PROGRAM, programAccount, true);
  log(`${deployed ? "upgraded" : "deployed"} vanna_options`, `${OPTIONS_PROGRAM.toBase58()} (${(elf.length / 1024).toFixed(0)} KiB), upgrade authority ${authority.toBase58()}`);
}

/** Brings the venue on the fork to `setup`; returns its config as the program reads it. */
export async function setUpVenueOnFork(conn: Connection, setup: VenueSetup): Promise<any> {
  const { admin, operator } = setup;
  await deployOnFork(conn, admin.publicKey);
  const options = agentAs(conn, admin, "vanna_options");
  const accounts = options.account as any;

  if (!(await conn.getAccountInfo(OPTIONS_VENUE))) {
    const sig = await options.methods
      .initialize(operator, FORK_LIMITS)
      .accountsStrict({
        admin: admin.publicKey,
        payer: admin.publicKey,
        programData: programDataPda(OPTIONS_PROGRAM),
        config: OPTIONS_VENUE,
        usdcMint: USDC_MINT,
        escrow: OPTIONS_ESCROW,
        buffer: OPTIONS_BUFFER,
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .rpc();
    log("initialize the options venue", `admin ${admin.publicKey.toBase58()}, operator ${operator.toBase58()} — ${sig}`);
  }
  let venue = await accounts.config.fetch(OPTIONS_VENUE);
  if (!new PublicKey(venue.operator).equals(operator)) {
    const sig = await options.methods.setOperator(operator).accountsStrict({ admin: admin.publicKey, config: OPTIONS_VENUE }).rpc();
    log("set the venue's operator", `${operator.toBase58()} — ${sig}`);
  }

  // Each gamma vault's underlying, at the index and Pyth feed its config names (the gamma deploy checks the same).
  const gamma = loadGammaConfig(setup.gammaConfig);
  for (const [symbol, spec] of Object.entries(gamma.vaults)) {
    const listed = venue.underlyings[spec.underlying];
    if (listed.listed && Buffer.from(listed.feedId).toString("hex") === spec.feed) continue;
    const sig = await options.methods
      .setUnderlying(spec.underlying, [...Buffer.from(spec.feed, "hex")], 200, true)
      .accountsStrict({ admin: admin.publicKey, config: OPTIONS_VENUE })
      .rpc();
    log(`list ${symbol} on the venue`, `underlying ${spec.underlying}, Pyth feed ${spec.feed} — ${sig}`);
  }

  // The buffer pays the vaults' premiums, so it starts funded: the admin's USDC is minted on the fork, then sent in.
  const held = BigInt((await conn.getTokenAccountBalance(OPTIONS_BUFFER)).value.amount);
  if (held < setup.buffer) {
    const amount = setup.buffer - held;
    const source = getAssociatedTokenAddressSync(USDC_MINT, admin.publicKey);
    const balance = BigInt((await conn.getTokenAccountBalance(source).catch(() => null))?.value.amount ?? "0");
    await callForkCheatcode(conn.rpcEndpoint, "surfnet_setTokenAccount", [
      admin.publicKey.toBase58(),
      USDC_MINT.toBase58(),
      { amount: Number(balance + amount) },
      TOKEN_PROGRAM_ID.toBase58(),
    ]);
    const sig = await options.methods
      .fundBuffer(BN(amount))
      .accountsStrict({ funder: admin.publicKey, config: OPTIONS_VENUE, source, buffer: OPTIONS_BUFFER, usdcMint: USDC_MINT, tokenProgram: TOKEN_PROGRAM_ID })
      .rpc();
    log("fund the venue's buffer", `${(Number(amount) / 1e6).toLocaleString("en-US")} USDC — ${sig}`);
  }
  venue = await accounts.config.fetch(OPTIONS_VENUE);
  return venue;
}

async function main() {
  const args = parseArgs();
  const conn = forkConnection();
  const admin = loadKeypair(args.keypair);
  const operator = new PublicKey(optionalArg(args, "operator", admin.publicKey.toBase58()));
  const venue = await setUpVenueOnFork(conn, { admin, operator, buffer: usdc(Number(optionalArg(args, "buffer", "100000"))), gammaConfig: args["gamma-config"] });
  const listed = venue.underlyings
    .map((u: any, i: number) => (u.listed ? `${i}: ${Buffer.from(u.feedId).toString("hex").slice(0, 8)}…` : null))
    .filter(Boolean)
    .join(", ");
  const buffer = Number((await conn.getTokenAccountBalance(OPTIONS_BUFFER)).value.amount) / 1e6;
  console.log(`venue ${OPTIONS_VENUE.toBase58()}: operator ${new PublicKey(venue.operator).toBase58()}, underlyings ${listed}, buffer ${buffer.toLocaleString("en-US")} USDC`);
}

if (require.main === module) {
  main().catch((err) => {
    console.error(err instanceof Error ? err.message : err);
    process.exit(1);
  });
}

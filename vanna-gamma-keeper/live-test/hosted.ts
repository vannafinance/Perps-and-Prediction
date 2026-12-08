#!/usr/bin/env node
/**
 * A gamma vault's live test on Vanna's hosted fork (`rpc-devnet.solana.vanna.finance`): the vault program as
 * built, Vanna's options venue with its live operator (which hedges every fill on Derive's testnet), Phoenix's perps,
 * and a test user. `live-test/README.md` has the run, in order. This script does the parts that are not the keeper's:
 *
 *   check                   the fork and the programs, and what `install` would change (reads only)
 *   backup                  every account the test changes, to live-test/backups/<time>.json
 *   install [--apply]       the vault program from the core repo's target/deploy, in place (upgrade authority kept)
 *   onboard [--apply]       Phoenix's onboarding of the gamma vault's trader
 *   user <usdc>             the test user (live-test/keys/user.json), given 2 SOL and <usdc> USDC by the admin
 *   deposit <usdc>          `gamma_deposit`: USDC in, shares out
 *   request [shares|all]    `request_gamma_withdrawal`: the shares queued, paid by the keeper's `claim_gamma_withdrawal`
 *   withdraw [shares|all]   `gamma_withdraw`: shares for idle USDC at once
 *   report                  the vault, the user's shares and what the user has made
 *   watch [secs]            `report`'s numbers every <secs> (default 60), appended to live-test/nav.jsonl
 *
 * Environment: KEEPER_RPC_URL (default the hosted fork), KEEPER_KEYPAIR (the vault program's admin and keeper: it
 * pays the Hawkeye views and signs `onboard`; required), CORE_REPO (default ..), GAMMA_SYMBOL (SOL, ETH or BTC, default
 * ETH: the vault tested; each has its own test user, ledger and NAV log, ETH's without a suffix).
 * The cheatcodes (`surfnet_setAccount`, `surfnet_setTokenAccount`) exist only on a Surfpool fork: this script refuses
 * any other node.
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, createAssociatedTokenAccountIdempotentInstruction, createTransferCheckedInstruction, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { AccountInfo, Connection, Keypair, LAMPORTS_PER_SOL, PublicKey, SystemProgram, TransactionInstruction, TransactionMessage, VersionedTransaction } from "@solana/web3.js";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";
import { core, remaining } from "../bot/src/actions";
import { RpcChain } from "../bot/src/io";
import { fetchTraderIndex, TraderIndex } from "../bot/src/phoenix";
import {
  configPda,
  gammaVaultPda,
  loadIdl,
  loadKeypair,
  OPTIONS_NAME,
  PHOENIX_GLOBAL_CONFIG,
  PHOENIX_LOG_AUTHORITY,
  PHOENIX_PROGRAM_ID,
  programAs,
  ROOT,
  VAULT_NAME,
  VAULT_PROGRAM,
  withdrawalRequestPda,
} from "../bot/src/programs";
import { readVault, VaultState } from "../bot/src/state";
import { capital } from "../bot/src/strategy";

const RPC = process.env.KEEPER_RPC_URL ?? "https://rpc-devnet.solana.vanna.finance";
const HERE = path.join(ROOT, "live-test");
const CORE = path.resolve(process.env.CORE_REPO ?? path.join(ROOT, ".."));
const LOADER = new PublicKey("BPFLoaderUpgradeab1e11111111111111111111111");
const ASSETS = {
  SOL: new PublicKey("So11111111111111111111111111111111111111112"),
  ETH: new PublicKey("7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs"),
  BTC: new PublicKey("cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),
};
const SYMBOL = (process.env.GAMMA_SYMBOL ?? "ETH").toUpperCase() as keyof typeof ASSETS;
if (!(SYMBOL in ASSETS)) throw new Error(`GAMMA_SYMBOL must be SOL, ETH or BTC, not ${SYMBOL}`);
/** A file of the test: ETH's as the first run named it, the others with their symbol. */
const perSymbol = (dir: string, name: string, ext: string) => path.join(dir, SYMBOL === "ETH" ? `${name}.${ext}` : `${name}-${SYMBOL}.${ext}`);
const USER_FILE = perSymbol(path.join(HERE, "keys"), "user", "json");
// The user's own lookup table: only its authority (the user) may extend it.
const USER_STATE = perSymbol(path.join(HERE, "keys"), "user-state", "json");
const LEDGER = perSymbol(HERE, "ledger", "json");
const NAV_LOG = perSymbol(HERE, "nav", "jsonl");

/** Phoenix's trader header: the capability flags after the discriminant, sequence number, key, authority and collateral. */
const TRADER_FLAGS_OFFSET = 8 + 16 + 32 + 32 + 8;
const TRADER_AUTHORITY_OFFSET = 8 + 16 + 32;
/** What Phoenix's onboarding grants: limit and market orders, risk up and down, deposits and withdrawals. */
const TRADER_CAPABLE = 0x3e;
/** Phoenix's global config: its discriminant and key, then its authorities (root, risk, ...). */
const RISK_AUTHORITY_OFFSET = 8 + 32 + 32;
/** `set_trader_capabilities_delegated`, every capability on, as Phoenix's own onboarding (`phoenix_rise_ix`) sends it. */
const SET_TRADER_CAPABILITIES_DELEGATED = Buffer.from("cfaa111535235897", "hex");
const ENABLE_ALL_CAPABILITIES = [0, 1, 1, 1, 3, 1, 2, 1, 4, 1, 5, 1];

const BN = (value: bigint | number) => new anchor.BN(value.toString());
const usd = (micro: bigint | number) => `$${(Number(micro) / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
const sha = (data: Buffer) => createHash("sha256").update(data).digest("hex");
const vaultIdl: any = loadIdl(VAULT_NAME);
const constant = (name: string) => vaultIdl.constants.find((c: any) => c.name === name).value as string;
const SHARE_DECIMALS = Number(constant("SHARE_DECIMALS"));
const seed = (name: string) => Buffer.from(JSON.parse(constant(name)) as number[]);
const basisVaultPda = (mint: PublicKey) => PublicKey.findProgramAddressSync([seed("BASIS_VAULT_SEED"), mint.toBuffer()], VAULT_PROGRAM)[0];
const programDataPda = PublicKey.findProgramAddressSync([VAULT_PROGRAM.toBuffer()], LOADER)[0];
const GAMMA_VAULT = gammaVaultPda(VAULT_PROGRAM, ASSETS[SYMBOL]);

function fail(message: string): never {
  throw new Error(message);
}

async function cheat(method: string, params: unknown[]): Promise<void> {
  const response = await fetch(RPC, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) });
  const body = (await response.json()) as { error?: { message: string } };
  if (body.error) fail(`${method}: ${body.error.message}`);
}

/** An account written as it is given (data, owner, lamports), the way the fork's cheatcode takes it. */
async function setAccount(key: PublicKey, info: { lamports: number; owner: PublicKey; executable: boolean; data: Buffer }): Promise<void> {
  await cheat("surfnet_setAccount", [key.toBase58(), { lamports: info.lamports, owner: info.owner.toBase58(), executable: info.executable, data: info.data.toString("hex"), rentEpoch: 0 }]);
}

type Saved = { lamports: number; owner: string; executable: boolean; data: string } | null;
const saved = (info: AccountInfo<Buffer> | null): Saved => info && { lamports: info.lamports, owner: info.owner.toBase58(), executable: info.executable, data: info.data.toString("base64") };

interface Ctx {
  conn: Connection;
  admin: Keypair;
  index: TraderIndex;
}

async function context(): Promise<Ctx> {
  const conn = new Connection(RPC, "confirmed");
  // A cheatcode without its arguments: a Surfpool fork says the arguments are wrong, any other node that the method is unknown.
  const probe: any = await fetch(RPC, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "surfnet_setAccount", params: [] }) }).then((r) => r.json());
  if (!probe?.error || /method not found|not available|not supported/i.test(probe.error.message ?? "")) fail(`${RPC} is not a Surfpool fork: this script writes accounts with its cheatcodes`);
  if (!process.env.KEEPER_KEYPAIR) fail("set KEEPER_KEYPAIR to the vault program's admin key file");
  const admin = loadKeypair(process.env.KEEPER_KEYPAIR);
  return { conn, admin, index: await fetchTraderIndex() };
}

/* WHAT THE TEST CHANGES, SAVED FIRST */

async function backup(c: Ctx, why: string): Promise<string> {
  const config = await c.conn.getAccountInfo(configPda(VAULT_PROGRAM));
  const perpAssetMap = config ? (programAs(c.conn, c.admin, VAULT_NAME).coder.accounts.decode("config", config.data).perpAssetMap as PublicKey) : undefined;
  const keys: [string, PublicKey][] = [
    ["vault program", VAULT_PROGRAM],
    ["vault program data", programDataPda],
    ["vault config", configPda(VAULT_PROGRAM)],
    ...Object.entries(ASSETS).map(([symbol, mint]) => [`${symbol} basis vault`, basisVaultPda(mint)] as [string, PublicKey]),
    [`${SYMBOL} gamma vault`, GAMMA_VAULT],
    ["Phoenix global config", PHOENIX_GLOBAL_CONFIG],
    ...(perpAssetMap ? [["Phoenix perp asset map", perpAssetMap] as [string, PublicKey]] : []),
  ];
  const infos = await c.conn.getMultipleAccountsInfo(keys.map(([, k]) => k));
  const file = path.join(HERE, "backups", `${new Date().toISOString().replace(/[:.]/g, "-")}-${why}.json`);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(
    file,
    JSON.stringify({ rpc: RPC, slot: await c.conn.getSlot("confirmed"), why, accounts: Object.fromEntries(keys.map(([name, key], i) => [key.toBase58(), { name, account: saved(infos[i]) }])) }),
  );
  console.log(`backup: ${path.relative(ROOT, file)} (${keys.length} accounts, ${infos.filter(Boolean).length} exist)`);
  return file;
}

/* THE VAULT PROGRAM, IN PLACE */

function newestSource(): { file: string; mtime: number } {
  let newest = { file: "", mtime: 0 };
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (full.endsWith(".rs") || entry.name === "Cargo.toml") {
        const mtime = fs.statSync(full).mtimeMs;
        if (mtime > newest.mtime) newest = { file: full, mtime };
      }
    }
  };
  walk(path.join(CORE, "programs", VAULT_NAME));
  return newest;
}

async function install(c: Ctx, apply: boolean): Promise<void> {
  const so = path.join(CORE, "target", "deploy", `${VAULT_NAME}.so`);
  const elf = fs.readFileSync(so);
  if (elf.subarray(0, 4).toString("hex") !== "7f454c46") fail(`${so} is not an ELF`);
  const source = newestSource();
  if (fs.statSync(so).mtimeMs < source.mtime) fail(`${VAULT_NAME}.so is older than ${path.relative(CORE, source.file)}: rebuild once the source is final`);
  const [program, data] = await c.conn.getMultipleAccountsInfo([VAULT_PROGRAM, programDataPda]);
  if (!program?.executable || !program.owner.equals(LOADER)) fail(`${VAULT_PROGRAM.toBase58()} is not an upgradeable program on ${RPC}`);
  if (!data?.owner.equals(LOADER) || data.data.readUInt32LE(0) !== 3) fail("unexpected program data account");
  const header = Buffer.from(data.data.subarray(0, 45));
  const authority = header[12] === 1 ? new PublicKey(header.subarray(13, 45)) : undefined;
  const deployed = data.data.subarray(45);
  const same = deployed.subarray(0, elf.length).equals(elf) && deployed.subarray(elf.length).every((b) => b === 0);
  console.log(
    JSON.stringify(
      {
        rpc: RPC,
        program: VAULT_PROGRAM.toBase58(),
        upgradeAuthority: authority?.toBase58() ?? "none",
        deployed: { bytes: deployed.length, sha256: sha(deployed) },
        build: { file: path.relative(CORE, so), bytes: elf.length, sha256: sha(elf), builtAfter: path.relative(CORE, source.file) },
        unchanged: same,
      },
      null,
      2,
    ),
  );
  if (same) return console.log("the build is already installed");
  if (!apply) return console.log("dry run: pass --apply to install it");
  const file = await backup(c, "install");
  const next = Buffer.concat([header, elf]);
  await setAccount(programDataPda, { lamports: Math.max(data.lamports, await c.conn.getMinimumBalanceForRentExemption(next.length)), owner: LOADER, executable: false, data: next });
  // Writing the program account again makes Surfpool drop its cached copy of the old program.
  await setAccount(VAULT_PROGRAM, { lamports: program.lamports, owner: LOADER, executable: true, data: Buffer.from(program.data) });
  const check = await c.conn.getAccountInfo(programDataPda);
  if (!check?.data.equals(next)) fail(`the program data did not verify: restore it from ${path.relative(ROOT, file)}`);
  console.log(`installed ${VAULT_NAME} ${sha(elf)}, upgrade authority ${authority?.toBase58() ?? "none"} kept`);
}

/** The basis vaults and the program's config still read with the new program's IDL, and their Phoenix views answer. */
async function checkVaults(c: Ctx): Promise<void> {
  const vault = programAs(c.conn, c.admin, VAULT_NAME);
  const config = await (vault.account as any).config.fetch(configPda(VAULT_PROGRAM));
  console.log(`config: admin ${config.admin.toBase58()}, keeper ${(config as any).keeper.toBase58()}, paused ${(config as any).paused}`);
  if (!(config as any).admin.equals(c.admin.publicKey)) fail(`KEEPER_KEYPAIR is not the program's admin (${(config as any).admin.toBase58()})`);
  for (const [symbol, mint] of Object.entries(ASSETS)) {
    const key = basisVaultPda(mint);
    const info = await c.conn.getAccountInfo(key);
    if (!info) {
      console.log(`${symbol} basis vault: none`);
      continue;
    }
    const b: any = vault.coder.accounts.decode("basisVault", info.data);
    const sigs = await c.conn.getSignaturesForAddress(key, { limit: 3 });
    const last = sigs[0];
    console.log(
      `${symbol} basis vault ${key.toBase58()}: ${info.data.length} bytes, decodes (trader ${b.traderAccount.toBase58()}, asset ${b.assetId}); last transaction ${last ? `${new Date((last.blockTime ?? 0) * 1000).toISOString()} ${last.err ? "FAILED" : "ok"}` : "none"}`,
    );
  }
  const gamma = await c.conn.getAccountInfo(GAMMA_VAULT);
  console.log(`${SYMBOL} gamma vault ${GAMMA_VAULT.toBase58()}: ${gamma ? `${gamma.data.length} bytes` : "not created"}`);
}

/* PHOENIX'S ONBOARDING */

/**
 * Phoenix onboards a trader with `set_trader_capabilities_delegated`, signed by its risk authority. The fork has no
 * such key, so the admin is the risk authority for that one transaction, and Phoenix's own is written back after it
 * (whatever happens). The global config is in the backup taken first.
 */
async function onboard(c: Ctx, apply: boolean): Promise<void> {
  const vault = programAs(c.conn, c.admin, VAULT_NAME);
  const gamma: any = await (vault.account as any).gammaVault.fetch(GAMMA_VAULT).catch(() => fail(`no ${SYMBOL} gamma vault at ${GAMMA_VAULT.toBase58()}: create it first`));
  const trader = gamma.traderAccount as PublicKey;
  const info = await c.conn.getAccountInfo(trader);
  if (!info?.owner.equals(PHOENIX_PROGRAM_ID)) fail(`the vault's trader ${trader.toBase58()} is not a Phoenix account`);
  if (!new PublicKey(info.data.subarray(TRADER_AUTHORITY_OFFSET, TRADER_AUTHORITY_OFFSET + 32)).equals(gamma.authority)) fail("the trader's authority is not the vault's");
  const before = info.data.readUInt32LE(TRADER_FLAGS_OFFSET);
  console.log(`trader ${trader.toBase58()}: flags 0b${before.toString(2)}`);
  if ((before & TRADER_CAPABLE) === TRADER_CAPABLE) return console.log("already onboarded");
  if (!apply) return console.log("dry run: pass --apply to onboard it");
  await backup(c, "onboard");
  const global = await c.conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG);
  if (!global) fail("no Phoenix global config");
  const riskAuthority = Buffer.from(global.data.subarray(RISK_AUTHORITY_OFFSET, RISK_AUTHORITY_OFFSET + 32));
  const swapped = Buffer.from(global.data);
  c.admin.publicKey.toBuffer().copy(swapped, RISK_AUTHORITY_OFFSET);
  await setAccount(PHOENIX_GLOBAL_CONFIG, { lamports: global.lamports, owner: global.owner, executable: false, data: swapped });
  try {
    const ix = new TransactionInstruction({
      programId: PHOENIX_PROGRAM_ID,
      keys: [
        { pubkey: PHOENIX_PROGRAM_ID, isSigner: false, isWritable: false },
        { pubkey: PHOENIX_LOG_AUTHORITY, isSigner: false, isWritable: false },
        { pubkey: PHOENIX_GLOBAL_CONFIG, isSigner: false, isWritable: false },
        { pubkey: c.admin.publicKey, isSigner: true, isWritable: false },
        // The permission account: the risk authority itself, as Phoenix's own onboarding names it.
        { pubkey: c.admin.publicKey, isSigner: false, isWritable: true },
        { pubkey: trader, isSigner: false, isWritable: true },
        ...[...c.index.globalTraderIndex, ...c.index.activeTraderBuffer].map((pubkey) => ({ pubkey, isSigner: false, isWritable: true })),
      ],
      data: Buffer.concat([SET_TRADER_CAPABILITIES_DELEGATED, Buffer.from([ENABLE_ALL_CAPABILITIES.length / 2, 0, 0, 0]), Buffer.from(ENABLE_ALL_CAPABILITIES)]),
    });
    const { blockhash } = await c.conn.getLatestBlockhash("confirmed");
    const tx = new VersionedTransaction(new TransactionMessage({ payerKey: c.admin.publicKey, recentBlockhash: blockhash, instructions: [ix] }).compileToV0Message());
    tx.sign([c.admin]);
    const signature = await c.conn.sendTransaction(tx);
    const result = await c.conn.confirmTransaction(signature, "confirmed");
    if (result.value.err) fail(`Phoenix refused the onboarding: ${JSON.stringify(result.value.err)} (${signature})`);
    console.log(`onboarded: ${signature}`);
  } finally {
    const now = await c.conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG);
    const restored = Buffer.from(now!.data);
    riskAuthority.copy(restored, RISK_AUTHORITY_OFFSET);
    await setAccount(PHOENIX_GLOBAL_CONFIG, { lamports: now!.lamports, owner: now!.owner, executable: false, data: restored });
    const check = await c.conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG);
    if (!check?.data.subarray(RISK_AUTHORITY_OFFSET, RISK_AUTHORITY_OFFSET + 32).equals(riskAuthority)) fail("Phoenix's risk authority did not restore: restore the global config from the backup");
    console.log(`Phoenix's risk authority restored (${new PublicKey(riskAuthority).toBase58()})`);
  }
  const after = (await c.conn.getAccountInfo(trader))!.data.readUInt32LE(TRADER_FLAGS_OFFSET);
  console.log(`trader flags now 0b${after.toString(2)}`);
}

/* THE TEST USER */

function userKey(): Keypair {
  if (!fs.existsSync(USER_FILE)) fail("no test user: run `user <usdc>` first");
  return Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(USER_FILE, "utf8"))));
}

interface Ledger {
  user: string;
  funded: string;
  events: { at: string; what: string; usdc?: string; shares?: string; signature?: string }[];
}
const readLedger = (): Ledger => JSON.parse(fs.readFileSync(LEDGER, "utf8"));
const writeLedger = (l: Ledger) => fs.writeFileSync(LEDGER, JSON.stringify(l, null, 2));

/**
 * The test user, given 2 SOL and `usdc` USDC by the admin: plain transfers, which any node takes (the hosted fork
 * refuses cheatcodes now). What the user is given is what their profit is counted against.
 */
async function user(c: Ctx, usdc: bigint): Promise<void> {
  if (!fs.existsSync(USER_FILE)) {
    fs.mkdirSync(path.dirname(USER_FILE), { recursive: true });
    fs.writeFileSync(USER_FILE, JSON.stringify([...Keypair.generate().secretKey]), { mode: 0o600 });
  }
  const u = userKey();
  const config: any = await (programAs(c.conn, c.admin, VAULT_NAME).account as any).config.fetch(configPda(VAULT_PROGRAM));
  const mint: PublicKey = config.usdcMint;
  const from = getAssociatedTokenAddressSync(mint, c.admin.publicKey);
  const to = getAssociatedTokenAddressSync(mint, u.publicKey);
  const ixs = [
    SystemProgram.transfer({ fromPubkey: c.admin.publicKey, toPubkey: u.publicKey, lamports: 2 * LAMPORTS_PER_SOL }),
    createAssociatedTokenAccountIdempotentInstruction(c.admin.publicKey, to, u.publicKey, mint),
    createTransferCheckedInstruction(from, mint, to, c.admin.publicKey, usdc, 6),
  ];
  const { blockhash } = await c.conn.getLatestBlockhash("confirmed");
  const tx = new VersionedTransaction(new TransactionMessage({ payerKey: c.admin.publicKey, recentBlockhash: blockhash, instructions: ixs }).compileToV0Message());
  tx.sign([c.admin]);
  const signature = await c.conn.sendTransaction(tx);
  const result = await c.conn.confirmTransaction(signature, "confirmed");
  if (result.value.err) fail(`funding the test user failed: ${JSON.stringify(result.value.err)} (${signature})`);
  const balance = BigInt((await c.conn.getTokenAccountBalance(to)).value.amount);
  writeLedger({ user: u.publicKey.toBase58(), funded: balance.toString(), events: [{ at: new Date().toISOString(), what: "funded", usdc: usdc.toString(), signature }] });
  console.log(`test user ${u.publicKey.toBase58()}: 2 SOL and ${usd(balance)} USDC from the admin (${signature}); key in ${path.relative(ROOT, USER_FILE)}`);
}

/** The gamma vault as the keeper reads it, with the series of its own legs and orders. */
async function read(c: Ctx): Promise<VaultState> {
  const programs = { vault: programAs(c.conn, c.admin, VAULT_NAME), options: programAs(c.conn, c.admin, OPTIONS_NAME) };
  return readVault({ io: new RpcChain(c.conn, 0, undefined, false), programs, payer: c.admin, index: c.index, symbol: SYMBOL, currency: SYMBOL, assetMint: ASSETS[SYMBOL] });
}

/** The user's transactions, through a lookup table of the user's own (the vault's instructions name ~40 accounts). */
function userChain(c: Ctx): RpcChain {
  const state = fs.existsSync(USER_STATE) ? JSON.parse(fs.readFileSync(USER_STATE, "utf8")) : {};
  return new RpcChain(c.conn, 0, state.lookupTable ? new PublicKey(state.lookupTable) : undefined, true, (address) => fs.writeFileSync(USER_STATE, JSON.stringify({ lookupTable: address.toBase58() })));
}

async function balances(c: Ctx, st: VaultState, owner: PublicKey): Promise<{ usdc: bigint; shares: bigint }> {
  const amount = (mint: PublicKey) =>
    c.conn
      .getTokenAccountBalance(getAssociatedTokenAddressSync(mint, owner))
      .then((b) => BigInt(b.value.amount))
      .catch(() => 0n);
  const [usdc, shares] = await Promise.all([amount(st.config.usdcMint), amount(st.vault.shareMint)]);
  return { usdc, shares };
}

async function userAction(c: Ctx, what: "deposit" | "request" | "withdraw", arg: string | undefined): Promise<void> {
  const u = userKey();
  const st = await read(c);
  const vault = programAs(c.conn, u, VAULT_NAME);
  const before = await balances(c, st, u.publicKey);
  const gti = c.index.globalTraderIndex.length;
  const atb = c.index.activeTraderBuffer.length;
  const userShares = getAssociatedTokenAddressSync(st.vault.shareMint, u.publicKey);
  const userUsdc = getAssociatedTokenAddressSync(st.config.usdcMint, u.publicKey);
  const sharesArg = () => (arg === undefined || arg === "all" ? before.shares : BigInt(Math.round(Number(arg) * 10 ** SHARE_DECIMALS)));
  let ix: TransactionInstruction;
  if (what === "deposit") {
    const amount = BigInt(Math.round(Number(arg ?? fail("deposit <usdc>")) * 1e6));
    ix = await vault.methods
      .gammaDeposit(gti, atb, BN(amount), BN(0))
      .accountsPartial({ user: u.publicKey, core: core(VAULT_PROGRAM, st), userShares, userUsdc, tokenProgram: TOKEN_PROGRAM_ID, associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId } as any)
      .remainingAccounts(remaining(c.index, st))
      .instruction();
  } else if (what === "request") {
    ix = await vault.methods
      .requestGammaWithdrawal(BN(sharesArg()))
      .accountsPartial({
        user: u.publicKey,
        gammaVault: st.vault.address,
        userShares,
        queueShares: getAssociatedTokenAddressSync(st.vault.shareMint, st.vault.authority, true),
        request: withdrawalRequestPda(VAULT_PROGRAM, st.vault.address, u.publicKey),
        tokenProgram: TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      } as any)
      .instruction();
  } else {
    ix = await vault.methods
      .gammaWithdraw(gti, atb, BN(sharesArg()), BN(0))
      .accountsPartial({ user: u.publicKey, core: core(VAULT_PROGRAM, st), userShares, userUsdc, tokenProgram: TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId } as any)
      .remainingAccounts(remaining(c.index, st))
      .instruction();
  }
  const chain = userChain(c);
  const sim = await chain.simulate([ix], u);
  if (!sim.ok) fail(`${what} refused: ${sim.error}\n${sim.logs.slice(-8).join("\n")}`);
  const signature = await chain.send([ix], u);
  const after = await balances(c, await read(c), u.publicKey);
  const ledger = readLedger();
  ledger.events.push({ at: new Date().toISOString(), what, usdc: (after.usdc - before.usdc).toString(), shares: (after.shares - before.shares).toString(), signature });
  writeLedger(ledger);
  console.log(`${what}: ${signature}\n  USDC ${usd(before.usdc)} → ${usd(after.usdc)}, shares ${Number(before.shares) / 10 ** SHARE_DECIMALS} → ${Number(after.shares) / 10 ** SHARE_DECIMALS}`);
}

/* WHAT THE USER HAS MADE */

async function snapshot(c: Ctx) {
  const st = await read(c);
  const counted = capital(st);
  const exit = typeof counted === "string" ? undefined : counted.exit;
  const navPerShare = exit !== undefined && st.supply > 0n ? Number(exit) / Number(st.supply) : undefined;
  const ledger = fs.existsSync(LEDGER) ? readLedger() : undefined;
  const owner = ledger ? new PublicKey(ledger.user) : undefined;
  const mine = owner ? await balances(c, st, owner) : undefined;
  const request = owner ? await c.conn.getAccountInfo(withdrawalRequestPda(VAULT_PROGRAM, st.vault.address, owner)) : null;
  const queued = request ? (programAs(c.conn, c.admin, VAULT_NAME).coder.accounts.decode("withdrawalRequest", request.data).shares as anchor.BN) : undefined;
  const heldShares = (mine?.shares ?? 0n) + BigInt(queued?.toString() ?? "0");
  // No shares are worth nothing, whatever the vault: a user who has withdrawn everything (supply 0) still has a P&L.
  const worth = heldShares === 0n ? 0 : navPerShare !== undefined ? Math.round(Number(heldShares) * navPerShare) : undefined;
  const funded = ledger ? BigInt(ledger.funded) : undefined;
  const pnl = mine && funded !== undefined && worth !== undefined ? mine.usdc + BigInt(worth) - funded : undefined;
  return {
    at: new Date().toISOString(),
    chainTime: st.now,
    spot: st.spot ? Number(st.spot.usdc) / 1e6 : undefined,
    idle: Number(st.idle) / 1e6,
    legs: st.position.legs.map((l) => ({ series: l.series.toBase58(), calls: Number(l.amount) / 1e6, closing: Number(l.closing) / 1e6, collateral: Number(l.collateral) / 1e6 })),
    orders: st.position.intents.map((i) => ({ kind: i.kind, calls: Number(i.amount) / 1e6, id: i.id.toString() })),
    perpLots: st.perp?.positionLots.toString(),
    phoenixEquity: st.perp ? Number(st.perp.equity) / 1e6 : st.perpError,
    exitValue: exit !== undefined ? Number(exit) / 1e6 : counted,
    supply: Number(st.supply) / 10 ** SHARE_DECIMALS,
    navPerShare: navPerShare !== undefined ? (navPerShare * 10 ** SHARE_DECIMALS) / 1e6 : undefined,
    user: owner && mine ? { usdc: Number(mine.usdc) / 1e6, shares: Number(mine.shares) / 10 ** SHARE_DECIMALS, queuedShares: queued ? Number(queued.toString()) / 10 ** SHARE_DECIMALS : 0, sharesWorth: worth !== undefined ? worth / 1e6 : undefined } : undefined,
    userPnl: pnl !== undefined ? Number(pnl) / 1e6 : undefined,
    userPnlPct: pnl !== undefined && funded ? (Number(pnl) / Number(funded)) * 100 : undefined,
  };
}

async function main(): Promise<void> {
  const [command, arg] = process.argv.slice(2).filter((a) => !a.startsWith("--"));
  const apply = process.argv.includes("--apply");
  const c = await context();
  switch (command) {
    case "check":
      await checkVaults(c);
      await install(c, false);
      return;
    case "backup":
      await backup(c, "manual");
      return;
    case "install":
      await install(c, apply);
      if (apply) await checkVaults(c);
      return;
    case "onboard":
      await onboard(c, apply);
      return;
    case "user":
      await user(c, BigInt(Math.round(Number(arg ?? fail("user <usdc>")) * 1e6)));
      return;
    case "deposit":
    case "request":
    case "withdraw":
      await userAction(c, command, arg);
      return;
    case "report":
      console.log(JSON.stringify(await snapshot(c), null, 2));
      return;
    case "watch": {
      const every = Number(arg ?? 60) * 1000;
      for (;;) {
        const s = await snapshot(c).catch((error) => ({ at: new Date().toISOString(), error: (error as Error).message }));
        fs.appendFileSync(NAV_LOG, JSON.stringify(s) + "\n");
        console.log(JSON.stringify(s));
        await new Promise((r) => setTimeout(r, every));
      }
    }
    default:
      console.log("usage: npx tsx live-test/hosted.ts check|backup|install [--apply]|onboard [--apply]|user <usdc>|deposit <usdc>|request [shares|all]|withdraw [shares|all]|report|watch [secs]");
  }
}

main().catch((error) => {
  console.error(error instanceof Error ? error.message : error);
  process.exit(1);
});

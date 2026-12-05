/**
 * The Prediction Earn Vault (`outcome_yield_pool`) deploy: the counterpart of the Solidity pool's `script/Deploy.s.sol`.
 *
 * There, `run()` deploys the factory and pools come later, one `deployPool` each. Here the vault has a single pool, and
 * `run()` creates it for the World market in `config/prediction-vault.json`. Like `npm run deploy`, the step is planned
 * only when the chain differs from the config, so re-running is safe.
 *
 * Every program constant (ids, mints, seeds, bounds) is read from the vault's IDL (`#[constant]` in `state.rs`), so
 * nothing here restates a value the program defines.
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_2022_PROGRAM_ID } from "@solana/spl-token";
import { Connection, Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { agentAs, loadIdl, REPO_DIR, SCRIPTS_DIR } from "../lib/chain";
import { Ctx, Step } from "../deploy/context";
import { execute, Mode } from "../deploy/run";

export const VAULT_NAME = "outcome_yield_pool";
export const VAULT_ELF = path.join(REPO_DIR, "target", "deploy", `${VAULT_NAME}.so`);
export const LOADER = new PublicKey("BPFLoaderUpgradeab1e11111111111111111111111");

/* PROGRAM CONSTANTS, FROM THE IDL */

const VAULT_IDL = loadIdl(VAULT_NAME);

function vaultConstant(name: string): string {
  const constant = (VAULT_IDL as any).constants?.find((c: any) => c.name === name);
  if (!constant) throw new Error(`the ${VAULT_NAME} IDL has no constant ${name}: rebuild it with \`anchor idl build -p ${VAULT_NAME}\``);
  return constant.value;
}
const vaultKey = (name: string) => new PublicKey(vaultConstant(name));
const vaultSeed = (name: string) => Buffer.from(JSON.parse(vaultConstant(name)) as number[]);

export const PREDICT_PROGRAM_ID = vaultKey("PREDICT_PROGRAM_ID");
export const CASH_MINT = vaultKey("CASH_MINT");

// prediCt's Market layout (`interface/predict.rs`). Byte offsets are usize there, which the IDL cannot carry.
const MARKET_DISCRIMINATOR = Buffer.from([0xdb, 0xbe, 0xd5, 0x37, 0x00, 0xe3, 0xc6, 0x9a]);
const MARKET_LEN = 320;
const MARKET_COLLATERAL_OFFSET = 40;
const MARKET_YES_MINT_OFFSET = 72;
const MARKET_NO_MINT_OFFSET = 104;
const MARKET_DETERMINED_SLOT_OFFSET = 176;

/* CONFIG FILE */

/** `config/prediction-vault.json`: the World market the pool is for. */
export interface VaultConfig {
  market: string;
  title?: string;
}

export function loadVaultConfig(file?: string): VaultConfig {
  const at = file ?? path.join(SCRIPTS_DIR, "config", "prediction-vault.json");
  const cfg = JSON.parse(fs.readFileSync(at, "utf8")) as VaultConfig;
  checkVaultConfig(cfg);
  return cfg;
}

/** Checked before anything reaches a network: the market is a key. */
export function checkVaultConfig(cfg: VaultConfig): void {
  if (typeof cfg.market !== "string") throw new Error("the vault config names no market");
  new PublicKey(cfg.market);
}

/* CONTEXT AND ACCOUNTS */

export interface VaultCtx {
  cfg: VaultConfig;
  conn: Connection;
  /** Who signs `create_pool`: the program's upgrade authority, or a multisig the step is exported for. */
  admin: PublicKey;
  vault: anchor.Program;
}

export function createVaultContext(cfg: VaultConfig, conn: Connection, signer: Keypair | null, admin: PublicKey = signer!.publicKey): VaultCtx {
  // Building instructions needs a wallet even when nothing is signed here.
  return { cfg, conn, admin, vault: agentAs(conn, signer ?? Keypair.generate(), VAULT_NAME) };
}

export const vaultId = (ctx: VaultCtx) => ctx.vault.programId;

const pda = (program: PublicKey, ...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, program)[0];

export const poolPda = (program: PublicKey) => pda(program, vaultSeed("POOL_SEED"));
export const yesSharesPda = (program: PublicKey, pool: PublicKey) => pda(program, vaultSeed("YES_SHARES_SEED"), pool.toBuffer());
export const noSharesPda = (program: PublicKey, pool: PublicKey) => pda(program, vaultSeed("NO_SHARES_SEED"), pool.toBuffer());
export const programDataPda = (program: PublicKey) => pda(LOADER, program.toBuffer());

export interface MarketView {
  collateralMint: PublicKey;
  yesMint: PublicKey;
  noMint: PublicKey;
  determined: boolean;
}

/** A World market as the pool reads it, or an error naming what is wrong with the account. */
export async function readMarket(conn: Connection, name: string, market: PublicKey): Promise<MarketView> {
  const account = await conn.getAccountInfo(market);
  if (!account) throw new Error(`market ${name} (${market.toBase58()}) does not exist on this network`);
  const data = account.data;
  if (!account.owner.equals(PREDICT_PROGRAM_ID) || data.length < MARKET_LEN || !data.subarray(0, 8).equals(MARKET_DISCRIMINATOR)) {
    throw new Error(`market ${name} (${market.toBase58()}) is not a World prediCt market`);
  }
  const key = (offset: number) => new PublicKey(data.subarray(offset, offset + 32));
  const view = {
    collateralMint: key(MARKET_COLLATERAL_OFFSET),
    yesMint: key(MARKET_YES_MINT_OFFSET),
    noMint: key(MARKET_NO_MINT_OFFSET),
    determined: data.readBigUInt64LE(MARKET_DETERMINED_SLOT_OFFSET) !== 0n,
  };
  if (!view.collateralMint.equals(CASH_MINT)) throw new Error(`market ${name} does not settle in CASH, so it cannot get a pool`);
  return view;
}

/** Whether `program` is a live upgradeable program, and who may upgrade it (null when it is immutable). */
export async function programState(conn: Connection, program: PublicKey): Promise<{ deployed: boolean; authority: PublicKey | null }> {
  const account = await conn.getAccountInfo(program);
  if (!account?.executable || !account.owner.equals(LOADER)) return { deployed: false, authority: null };
  const data = await conn.getAccountInfo(programDataPda(program));
  if (!data) return { deployed: false, authority: null };
  return { deployed: true, authority: data.data[12] === 1 ? new PublicKey(data.data.subarray(13, 45)) : null };
}

/**
 * The two accounts of an upgradeable program, as the loader writes them on deploy: the program, pointing at its data,
 * and the data (`ProgramData { slot, upgrade_authority }`, then the ELF). A fork takes them directly.
 */
export function upgradeableProgramAccounts(program: PublicKey, authority: PublicKey, elf: Buffer) {
  const u32 = (v: number) => {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(v);
    return b;
  };
  const programData = programDataPda(program);
  return {
    programData,
    dataAccount: Buffer.concat([u32(3), Buffer.alloc(8), Buffer.from([1]), authority.toBuffer(), elf]),
    programAccount: Buffer.concat([u32(2), programData.toBuffer()]),
  };
}

const fetchVault = (ctx: VaultCtx, name: string, address: PublicKey): Promise<any> => (ctx.vault.account as any)[name].fetchNullable(address);

/** The pool's accounts, for the market `view` describes. */
export function poolAccounts(program: PublicKey, view: MarketView) {
  const pool = poolPda(program);
  const ata = (mint: PublicKey, tokenProgram: PublicKey) => getAssociatedTokenAddressSync(mint, pool, true, tokenProgram);
  return {
    pool,
    yesShareMint: yesSharesPda(program, pool),
    noShareMint: noSharesPda(program, pool),
    poolYes: ata(view.yesMint, TOKEN_2022_PROGRAM_ID),
    poolNo: ata(view.noMint, TOKEN_2022_PROGRAM_ID),
  };
}

/* PHASES */

/** `create_pool` on a fresh program, for the config's market. */
async function poolSteps(ctx: VaultCtx): Promise<Step[]> {
  const program = vaultId(ctx);
  const market = new PublicKey(ctx.cfg.market);
  const live = await fetchVault(ctx, "pool", poolPda(program));
  if (live) {
    if (!live.market.equals(market)) throw new Error(`the vault's pool is for market ${live.market.toBase58()}, not ${market.toBase58()}`);
    return [];
  }
  // Only the upgrade authority may create the pool, so a stranger cannot pick the market of a freshly deployed vault.
  const { deployed, authority } = await programState(ctx.conn, program);
  if (deployed && !authority?.equals(ctx.admin)) {
    throw new Error(`create_pool must be signed by the vault's upgrade authority (${authority?.toBase58() ?? "none: the program is immutable"}), not ${ctx.admin.toBase58()}`);
  }
  const view = await readMarket(ctx.conn, "in the config", market);
  const a = poolAccounts(program, view);
  const ix = await ctx.vault.methods
    .createPool()
    .accountsPartial({
      authority: ctx.admin,
      program,
      programData: programDataPda(program),
      market,
      collateralMint: CASH_MINT,
      yesMint: view.yesMint,
      noMint: view.noMint,
      pool: a.pool,
      yesShareMint: a.yesShareMint,
      noShareMint: a.noShareMint,
      poolYes: a.poolYes,
      poolNo: a.poolNo,
      tokenProgram: TOKEN_2022_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    })
    .instruction();
  const title = ctx.cfg.title ? ` (${ctx.cfg.title})` : "";
  const determined = view.determined ? ", which is already determined" : "";
  return [{ what: `create the pool ${a.pool.toBase58()} for market ${market.toBase58()}${title}${determined}`, ixs: [ix] }];
}

/** Every phase's steps, planned against the chain as it is now. */
export async function vaultPlan(ctx: VaultCtx): Promise<{ phase: string; steps: Step[] }[]> {
  return [{ phase: "pool", steps: await poolSteps(ctx) }];
}

/**
 * Plans the deploy against the chain and runs it under `mode` (Solidity: `Deploy.run()`). `core` signs and sends, as
 * for `npm run deploy`. Returns how many steps failed.
 */
export async function run(ctx: VaultCtx, core: Ctx, mode: Mode): Promise<number> {
  return execute(core, await vaultPlan(ctx), mode);
}

/* STATUS */

/** A token account's balance in raw units (SPL and Token-2022 share the layout), or null when it does not exist. */
async function rawBalance(conn: Connection, account: PublicKey): Promise<bigint | null> {
  const info = await conn.getAccountInfo(account);
  return info && info.data.length >= 72 ? info.data.readBigUInt64LE(64) : null;
}

/** A mint's supply and decimals, or null when it does not exist. */
async function mintOf(conn: Connection, mint: PublicKey): Promise<{ supply: bigint; decimals: number } | null> {
  const info = await conn.getAccountInfo(mint);
  return info && info.data.length >= 45 ? { supply: info.data.readBigUInt64LE(36), decimals: info.data[44] } : null;
}

const units = (raw: bigint | null | undefined, decimals: number | undefined) => {
  if (raw === null || raw === undefined || decimals === undefined) return "-";
  if (decimals === 0) return raw.toString();
  const s = raw.toString().padStart(decimals + 1, "0");
  return `${s.slice(0, -decimals)}.${s.slice(-decimals)}`;
};

/** What is live: the program and its pool, with what it holds. */
export async function vaultStatus(ctx: VaultCtx): Promise<void> {
  const program = vaultId(ctx);
  const { deployed, authority } = await programState(ctx.conn, program);
  console.log(`program  ${program.toBase58()}  ${deployed ? `deployed, upgrade authority ${authority?.toBase58() ?? "none"}` : "NOT DEPLOYED"}`);
  const pool = await fetchVault(ctx, "pool", poolPda(program));
  if (!pool) {
    console.log("pool     not created");
    return;
  }
  const [yes, no, outcome, yesShares, noShares] = await Promise.all([
    rawBalance(ctx.conn, pool.poolYes),
    rawBalance(ctx.conn, pool.poolNo),
    mintOf(ctx.conn, pool.yesMint),
    mintOf(ctx.conn, pool.yesShareMint),
    mintOf(ctx.conn, pool.noShareMint),
  ]);
  console.log(
    `pool     ${poolPda(program).toBase58()} for market ${pool.market.toBase58()}: ` +
      `YES ${units(yes, outcome?.decimals)}, NO ${units(no, outcome?.decimals)}, ` +
      `YES shares ${units(yesShares?.supply, yesShares?.decimals)}, NO shares ${units(noShares?.supply, noShares?.decimals)}`,
  );
}

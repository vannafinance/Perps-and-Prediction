/**
 * The Prediction Earn Vault (`outcome_yield_pool`) deploy: the counterpart of the Solidity pool's `script/Deploy.s.sol`.
 *
 * There, `run()` deploys the factory and pools come later, one `deployPool` each. Here `run()` makes the chain match
 * `config/prediction-vault.json` in three phases: the vault's config (admin, resolver, keeper and swap policy), the
 * World markets it accepts, and one pool per market over Vanna's USDC reserve, where every pool lends. Like
 * `npm run deploy`, each step is planned only when the chain differs from the config, so re-running is safe.
 *
 * Every program constant (ids, mints, seeds, bounds) is read from the vault's IDL (`#[constant]` in `state.rs`), so
 * nothing here restates a value the program defines.
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { Connection, Keypair, PublicKey, SystemProgram, SYSVAR_CLOCK_PUBKEY } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { agentAs, IDL, loadIdl, REPO_DIR, SCRIPTS_DIR } from "../lib/chain";
import { reservePda, shareMintPda } from "../lib/pda";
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
export const VANNA_PROGRAM_ID = vaultKey("VANNA_PROGRAM_ID");
export const CASH_MINT = vaultKey("CASH_MINT");
export const USDC_MINT = vaultKey("USDC_MINT");
export const MAX_SWAP_LOSS_BPS_CAP = Number(vaultConstant("MAX_SWAP_LOSS_BPS_CAP"));
/** The loss budget's size, in parts per billion of a pool, and the window it refills over. */
export const MERGE_LOSS_BUDGET_PPB = BigInt(vaultConstant("MERGE_LOSS_BUDGET_BPS")) * (BigInt(vaultConstant("LOSS_PPB")) / BigInt(vaultConstant("BASIS_POINTS")));
export const MERGE_LOSS_WINDOW_SECS = BigInt(vaultConstant("MERGE_LOSS_WINDOW_SECS"));

// prediCt's Market layout (`interface/predict.rs`). Byte offsets are usize there, which the IDL cannot carry.
const MARKET_DISCRIMINATOR = Buffer.from([0xdb, 0xbe, 0xd5, 0x37, 0x00, 0xe3, 0xc6, 0x9a]);
const MARKET_LEN = 320;
const MARKET_COLLATERAL_OFFSET = 40;
const MARKET_YES_MINT_OFFSET = 72;
const MARKET_NO_MINT_OFFSET = 104;
const MARKET_DETERMINED_SLOT_OFFSET = 176;

/* CONFIG FILE */

/** `config/prediction-vault.json`. `resolver` and `keeper` take a public key, or "admin" for the signing admin. */
export interface VaultConfig {
  resolver: string;
  keeper: string;
  maxSwapLossBps: number;
  markets: Record<string, { market: string; title?: string }>;
}

export function loadVaultConfig(file?: string): VaultConfig {
  const at = file ?? path.join(SCRIPTS_DIR, "config", "prediction-vault.json");
  const cfg = JSON.parse(fs.readFileSync(at, "utf8")) as VaultConfig;
  checkVaultConfig(cfg);
  return cfg;
}

/** The bounds the program enforces, checked before anything reaches a network. */
export function checkVaultConfig(cfg: VaultConfig): void {
  const bps = cfg.maxSwapLossBps;
  if (!Number.isInteger(bps) || bps < 0 || bps > MAX_SWAP_LOSS_BPS_CAP) {
    throw new Error(`maxSwapLossBps must be an integer from 0 to ${MAX_SWAP_LOSS_BPS_CAP}; got ${bps}`);
  }
  for (const key of [cfg.resolver, cfg.keeper]) if (key !== "admin") new PublicKey(key);
  const seen = new Set<string>();
  for (const [name, { market }] of Object.entries(cfg.markets)) {
    const address = new PublicKey(market).toBase58();
    if (seen.has(address)) throw new Error(`market ${name} (${address}) is listed twice`);
    seen.add(address);
  }
}

/* CONTEXT AND ACCOUNTS */

export interface VaultCtx {
  cfg: VaultConfig;
  conn: Connection;
  /** Who signs the admin steps: the keypair, or a multisig the steps are exported for. */
  admin: PublicKey;
  vault: anchor.Program;
}

export function createVaultContext(cfg: VaultConfig, conn: Connection, signer: Keypair | null, admin: PublicKey = signer!.publicKey): VaultCtx {
  // Building instructions needs a wallet even when nothing is signed here.
  return { cfg, conn, admin, vault: agentAs(conn, signer ?? Keypair.generate(), VAULT_NAME) };
}

export const vaultId = (ctx: VaultCtx) => ctx.vault.programId;

const pda = (program: PublicKey, ...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, program)[0];

export const configPda = (program: PublicKey) => pda(program, vaultSeed("CONFIG_SEED"));
export const allowedMarketPda = (program: PublicKey, market: PublicKey) => pda(program, vaultSeed("ALLOWED_MARKET_SEED"), market.toBuffer());
export const poolPda = (program: PublicKey, market: PublicKey, reserve: PublicKey) => pda(program, vaultSeed("POOL_SEED"), market.toBuffer(), reserve.toBuffer());
export const yesSharesPda = (program: PublicKey, pool: PublicKey) => pda(program, vaultSeed("YES_SHARES_SEED"), pool.toBuffer());
export const noSharesPda = (program: PublicKey, pool: PublicKey) => pda(program, vaultSeed("NO_SHARES_SEED"), pool.toBuffer());
export const programDataPda = (program: PublicKey) => pda(LOADER, program.toBuffer());

/** The key a config entry names: "admin" is the signing admin. */
export const keyOf = (ctx: VaultCtx, value: string) => (value === "admin" ? ctx.admin : new PublicKey(value));

/** Vanna's USDC reserve: the one lending pool every vault pool supplies to. */
export const usdcReserve = () => reservePda(USDC_MINT)[0];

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

/** The accounts of a market's pool over Vanna's USDC reserve. */
export function poolAccounts(program: PublicKey, market: PublicKey, view: MarketView) {
  const reserve = usdcReserve();
  const pool = poolPda(program, market, reserve);
  const ata = (mint: PublicKey, tokenProgram: PublicKey) => getAssociatedTokenAddressSync(mint, pool, true, tokenProgram);
  const vannaShareMint = shareMintPda(USDC_MINT)[0];
  return {
    reserve,
    pool,
    vannaShareMint,
    yesShareMint: yesSharesPda(program, pool),
    noShareMint: noSharesPda(program, pool),
    poolCash: ata(CASH_MINT, TOKEN_2022_PROGRAM_ID),
    poolYes: ata(view.yesMint, TOKEN_2022_PROGRAM_ID),
    poolNo: ata(view.noMint, TOKEN_2022_PROGRAM_ID),
    poolUsdc: ata(USDC_MINT, TOKEN_PROGRAM_ID),
    poolVannaShares: ata(vannaShareMint, TOKEN_PROGRAM_ID),
  };
}

/* PHASES */

/** `initialize_config` on a fresh program, else `set_resolver` / `set_swap_policy` for what the config changed. */
async function configSteps(ctx: VaultCtx): Promise<Step[]> {
  const program = vaultId(ctx);
  const resolver = keyOf(ctx, ctx.cfg.resolver);
  const keeper = keyOf(ctx, ctx.cfg.keeper);
  const bps = ctx.cfg.maxSwapLossBps;
  const config = configPda(program);
  const live = await fetchVault(ctx, "config", config);
  if (!live) {
    // Only the upgrade authority may bootstrap the admin, so a stranger cannot claim a freshly deployed vault.
    const { deployed, authority } = await programState(ctx.conn, program);
    if (deployed && !authority?.equals(ctx.admin)) {
      throw new Error(`initialize_config must be signed by the vault's upgrade authority (${authority?.toBase58() ?? "none: the program is immutable"}), not ${ctx.admin.toBase58()}`);
    }
    const ix = await ctx.vault.methods
      .initializeConfig(resolver, keeper, bps)
      .accountsPartial({ admin: ctx.admin, config, program, programData: programDataPda(program), systemProgram: SystemProgram.programId })
      .instruction();
    return [{ what: `initialize the vault: admin ${ctx.admin.toBase58()}, resolver ${resolver.toBase58()}, keeper ${keeper.toBase58()}, max swap loss ${bps} bp`, ixs: [ix] }];
  }
  if (!live.admin.equals(ctx.admin)) throw new Error(`the vault's admin is ${live.admin.toBase58()}; sign with it (--keypair) or build for it (--admin)`);
  const steps: Step[] = [];
  if (!live.resolver.equals(resolver)) {
    const ix = await ctx.vault.methods.setResolver(resolver).accountsPartial({ admin: ctx.admin, config }).instruction();
    steps.push({ what: `set the resolver: ${live.resolver.toBase58()} -> ${resolver.toBase58()}`, ixs: [ix] });
  }
  if (!live.keeper.equals(keeper) || live.maxSwapLossBps !== bps) {
    const ix = await ctx.vault.methods.setSwapPolicy(keeper, bps).accountsPartial({ admin: ctx.admin, config }).instruction();
    steps.push({ what: `set the swap policy: keeper ${keeper.toBase58()}, max swap loss ${live.maxSwapLossBps} -> ${bps} bp`, ixs: [ix] });
  }
  return steps;
}

/** `allow_market` for every market in the config the vault does not accept yet. */
async function marketSteps(ctx: VaultCtx): Promise<Step[]> {
  const program = vaultId(ctx);
  const steps: Step[] = [];
  for (const [name, spec] of Object.entries(ctx.cfg.markets)) {
    const market = new PublicKey(spec.market);
    const allowedMarket = allowedMarketPda(program, market);
    // Read only what still needs a step: World closes resolved markets, and a closed one must not block a re-run.
    if (await ctx.conn.getAccountInfo(allowedMarket)) continue;
    await readMarket(ctx.conn, name, market);
    const ix = await ctx.vault.methods
      .allowMarket()
      .accountsPartial({ admin: ctx.admin, config: configPda(program), market, allowedMarket, systemProgram: SystemProgram.programId })
      .instruction();
    steps.push({ what: `allow market ${name}${spec.title ? ` (${spec.title})` : ""}`, ixs: [ix] });
  }
  return steps;
}

/** `create_pool` over Vanna's USDC reserve for every market in the config that has no pool yet. */
async function poolSteps(ctx: VaultCtx): Promise<Step[]> {
  const program = vaultId(ctx);
  // The vault calls Vanna at the id it was built with; a core deployed elsewhere would leave every pool unusable.
  const core = new PublicKey((IDL as any).address);
  if (!core.equals(VANNA_PROGRAM_ID)) {
    throw new Error(`the vault is built for Vanna at ${VANNA_PROGRAM_ID.toBase58()}, but the core program is ${core.toBase58()}`);
  }
  if (!(await ctx.conn.getAccountInfo(usdcReserve()))) {
    throw new Error("Vanna's USDC pool is not open on this network: run `npm run deploy -- apply` first, then this");
  }
  const steps: Step[] = [];
  for (const [name, spec] of Object.entries(ctx.cfg.markets)) {
    const market = new PublicKey(spec.market);
    if (await ctx.conn.getAccountInfo(poolPda(program, market, usdcReserve()))) continue;
    const view = await readMarket(ctx.conn, name, market);
    const a = poolAccounts(program, market, view);
    const ix = await ctx.vault.methods
      .createPool()
      .accountsPartial({
        payer: ctx.admin,
        allowedMarket: allowedMarketPda(program, market),
        market,
        vannaReserve: a.reserve,
        usdcMint: USDC_MINT,
        vannaShareMint: a.vannaShareMint,
        collateralMint: CASH_MINT,
        yesMint: view.yesMint,
        noMint: view.noMint,
        pool: a.pool,
        yesShareMint: a.yesShareMint,
        noShareMint: a.noShareMint,
        poolCash: a.poolCash,
        poolYes: a.poolYes,
        poolNo: a.poolNo,
        poolUsdc: a.poolUsdc,
        poolVannaShares: a.poolVannaShares,
        tokenProgram: TOKEN_2022_PROGRAM_ID,
        splTokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .instruction();
    steps.push({ what: `create the ${name} pool ${a.pool.toBase58()}, lending in Vanna's USDC reserve${view.determined ? " (the market is already determined)" : ""}`, ixs: [ix] });
  }
  return steps;
}

/** Every phase's steps, planned against the chain as it is now. */
export async function vaultPlan(ctx: VaultCtx): Promise<{ phase: string; steps: Step[] }[]> {
  return [
    { phase: "config", steps: await configSteps(ctx) },
    { phase: "markets", steps: await marketSteps(ctx) },
    { phase: "pools", steps: await poolSteps(ctx) },
  ];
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

/** The loss budget a pool has in use at `now`, in parts per billion: `LossBudget::used_at` in `state.rs`. */
export function lossBudgetUsedAt(budget: { usedPpb: anchor.BN; updatedAt: anchor.BN }, now: bigint): bigint {
  const elapsed = now > BigInt(budget.updatedAt.toString()) ? now - BigInt(budget.updatedAt.toString()) : 0n;
  const refilled = (MERGE_LOSS_BUDGET_PPB * elapsed) / MERGE_LOSS_WINDOW_SECS;
  const used = BigInt(budget.usedPpb.toString());
  return used > refilled ? used - refilled : 0n;
}

/** The cluster's `Clock.unix_timestamp`, the time the program charges and refills loss budgets at. */
async function chainTime(conn: Connection): Promise<bigint> {
  const clock = await conn.getAccountInfo(SYSVAR_CLOCK_PUBKEY);
  // `Clock`: slot, epoch_start_timestamp, epoch, leader_schedule_epoch, then unix_timestamp.
  return clock ? clock.data.readBigInt64LE(32) : BigInt(Math.floor(Date.now() / 1000));
}

/** What is live: the program, its config, and each market's pool with what it holds, has lent and has lost. */
export async function vaultStatus(ctx: VaultCtx): Promise<void> {
  const program = vaultId(ctx);
  const { deployed, authority } = await programState(ctx.conn, program);
  console.log(`program  ${program.toBase58()}  ${deployed ? `deployed, upgrade authority ${authority?.toBase58() ?? "none"}` : "NOT DEPLOYED"}`);
  const config = await fetchVault(ctx, "config", configPda(program));
  if (!config) {
    console.log("config   not initialized");
    return;
  }
  const pending = config.pendingAdmin.equals(PublicKey.default) ? "" : `  (handover proposed to ${config.pendingAdmin.toBase58()})`;
  console.log(`config   admin ${config.admin.toBase58()}${pending}  resolver ${config.resolver.toBase58()}  keeper ${config.keeper.toBase58()}  max swap loss ${config.maxSwapLossBps} bp`);
  const now = await chainTime(ctx.conn);
  for (const [name, spec] of Object.entries(ctx.cfg.markets)) {
    const market = new PublicKey(spec.market);
    const allowed = !!(await ctx.conn.getAccountInfo(allowedMarketPda(program, market)));
    const pool = await fetchVault(ctx, "pool", poolPda(program, market, usdcReserve()));
    if (!pool) {
      console.log(`${name.padEnd(16)} ${allowed ? "allowed" : "not allowed"}, no pool`);
      continue;
    }
    const status = Object.keys(pool.status)[0] + (pool.status.settled ? ` (${pool.status.settled.yesWon ? "YES" : "NO"} won)` : "");
    const [usdc, shares, yes, no, outcome, vannaShare, yesShares, noShares] = await Promise.all([
      rawBalance(ctx.conn, pool.poolUsdc),
      rawBalance(ctx.conn, pool.poolVannaShares),
      rawBalance(ctx.conn, pool.poolYes),
      rawBalance(ctx.conn, pool.poolNo),
      mintOf(ctx.conn, pool.yesMint),
      mintOf(ctx.conn, pool.vannaShareMint),
      mintOf(ctx.conn, pool.yesShareMint),
      mintOf(ctx.conn, pool.noShareMint),
    ]);
    const budgetBps = Number(lossBudgetUsedAt(pool.lossBudget, now)) / 1e5;
    console.log(
      `${name.padEnd(16)} ${allowed ? "allowed" : "disallowed"}, pool ${poolPda(program, market, usdcReserve()).toBase58()} ${status}: ` +
        `idle USDC ${units(usdc, 6)}, Vanna USDC shares ${units(shares, vannaShare?.decimals)}, ` +
        `YES ${units(yes, outcome?.decimals)}, NO ${units(no, outcome?.decimals)}, ` +
        `YES shares ${units(yesShares?.supply, yesShares?.decimals)}, NO shares ${units(noShares?.supply, noShares?.decimals)}, ` +
        `merge loss budget ${budgetBps.toFixed(3)} of ${Number(MERGE_LOSS_BUDGET_PPB) / 1e5} bp in use, ${units(BigInt(pool.lossBudget.totalLoss.toString()), 6)} CASH lost in all`,
    );
  }
}

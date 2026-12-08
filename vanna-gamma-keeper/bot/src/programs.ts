/**
 * The programs the keeper talks to, from their IDLs in `idl/` (copied from the Vanna core build by
 * `scripts/sync-core.sh`): the vault program (`vanna_hedging_vault`) and Vanna's options venue (`vanna_options`).
 * Every address, seed and bound below is read from the vault program's IDL, so nothing here restates the program.
 */
import * as anchor from "@coral-xyz/anchor";
import { Connection, Keypair, PublicKey, SYSVAR_CLOCK_PUBKEY } from "@solana/web3.js";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

/** The repository root. */
export const ROOT = path.resolve(__dirname, "..", "..");
export const VAULT_NAME = "vanna_hedging_vault";
export const OPTIONS_NAME = "vanna_options";

export function loadIdl(name: string): anchor.Idl {
  const file = path.join(ROOT, "idl", `${name}.json`);
  if (!fs.existsSync(file)) throw new Error(`idl/${name}.json is missing: run scripts/sync-core.sh <path to the Vanna core repo>`);
  return JSON.parse(fs.readFileSync(file, "utf8")) as anchor.Idl;
}

const VAULT_IDL = loadIdl(VAULT_NAME);
const OPTIONS_IDL = loadIdl(OPTIONS_NAME);

function vaultConstant(name: string): string {
  const constant = (VAULT_IDL as any).constants?.find((c: any) => c.name === name);
  if (!constant) throw new Error(`the ${VAULT_NAME} IDL has no constant ${name}: sync the IDLs from a current core build`);
  return constant.value;
}
const vaultKey = (name: string) => new PublicKey(vaultConstant(name));
const vaultSeed = (name: string) => Buffer.from(JSON.parse(vaultConstant(name)) as number[]);

export const VAULT_PROGRAM = new PublicKey((VAULT_IDL as any).address);
export const OPTIONS_PROGRAM = vaultKey("OPTIONS_PROGRAM");
export const OPTIONS_VENUE = vaultKey("OPTIONS_VENUE");
export const PHOENIX_PROGRAM_ID = vaultKey("PHOENIX_PROGRAM_ID");
export const PHOENIX_LOG_AUTHORITY = vaultKey("PHOENIX_LOG_AUTHORITY");
export const PHOENIX_GLOBAL_CONFIG = vaultKey("PHOENIX_GLOBAL_CONFIG");

if (!new PublicKey((OPTIONS_IDL as any).address).equals(OPTIONS_PROGRAM)) {
  throw new Error(`idl/${OPTIONS_NAME}.json is for ${(OPTIONS_IDL as any).address}, the vault program calls ${OPTIONS_PROGRAM.toBase58()}: sync both IDLs from one build`);
}

const pda = (program: PublicKey, ...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, program)[0];
export const configPda = (program: PublicKey) => pda(program, vaultSeed("CONFIG_SEED"));
export const gammaVaultPda = (program: PublicKey, assetMint: PublicKey) => pda(program, vaultSeed("GAMMA_VAULT_SEED"), assetMint.toBuffer());
export const withdrawalRequestPda = (program: PublicKey, gammaVault: PublicKey, user: PublicKey) => pda(program, vaultSeed("WITHDRAWAL_SEED"), gammaVault.toBuffer(), user.toBuffer());

/** A venue `Position` array's length, from the venue's IDL (`MAX_LEGS`, `MAX_INTENTS`). */
export function positionSlots(field: "legs" | "intents"): number {
  const position = (OPTIONS_IDL as any).types.find((t: any) => t.name === "Position");
  const length = position?.type?.fields?.find((f: any) => f.name === field)?.type?.array?.[1];
  if (typeof length !== "number") throw new Error(`idl/${OPTIONS_NAME}.json has no Position.${field} array: sync the IDLs from a current core build`);
  return length;
}

/** The vault program's bounds its IDL leaves out, as `scripts/sync-core.sh` read them from its source. */
export interface VaultBounds {
  MAX_GAMMA_SERIES: number;
  REBALANCE_WINDOW_SECONDS: number;
}

export const VAULT_BOUNDS: VaultBounds = (() => {
  const file = path.join(ROOT, "idl", "bounds.json");
  if (!fs.existsSync(file)) throw new Error("idl/bounds.json is missing: run scripts/sync-core.sh <path to the Vanna core repo>");
  const bounds = JSON.parse(fs.readFileSync(file, "utf8"));
  for (const key of ["MAX_GAMMA_SERIES", "REBALANCE_WINDOW_SECONDS"]) {
    if (!Number.isInteger(bounds[key]) || bounds[key] <= 0) throw new Error(`idl/bounds.json: ${key} is not a positive integer`);
  }
  return bounds;
})();

/** A program's client by IDL name, signing as `wallet`. */
export function programAs(connection: Connection, wallet: Keypair, name: typeof VAULT_NAME | typeof OPTIONS_NAME): anchor.Program {
  const provider = new anchor.AnchorProvider(connection, new anchor.Wallet(wallet), { commitment: "confirmed" });
  return new anchor.Program(name === VAULT_NAME ? VAULT_IDL : OPTIONS_IDL, provider);
}

export function loadKeypair(explicitPath?: string): Keypair {
  const walletPath = explicitPath ?? path.join(os.homedir(), ".config", "solana", "id.json");
  return Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(walletPath, "utf8"))));
}

/** The chain's unix time, from the clock sysvar. */
export async function chainTime(conn: Connection): Promise<number> {
  const info = await conn.getAccountInfo(SYSVAR_CLOCK_PUBKEY);
  if (!info) throw new Error("clock sysvar not found");
  return Number(info.data.readBigInt64LE(32));
}

// Pyth push accounts (`PriceUpdateV2`), at the shard the venue reads.
const PYTH_PUSH_ORACLE_PROGRAM_ID = new PublicKey("pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT");
export const PRICE_FEED_ID_OFFSET = 41;
export const PRICE_OFFSET = 73;
export const CONF_OFFSET = 81;
export const EXPONENT_OFFSET = 89;
export const PUBLISH_TIME_OFFSET = 93;
export const PREV_PUBLISH_TIME_OFFSET = 101;
export const EMA_PRICE_OFFSET = 109;
export const EMA_CONF_OFFSET = 117;

export function pythFeedAccount(feedHex: string): PublicKey {
  const shard = Buffer.alloc(2);
  shard.writeUInt16LE(0);
  return PublicKey.findProgramAddressSync([shard, Buffer.from(feedHex, "hex")], PYTH_PUSH_ORACLE_PROGRAM_ID)[0];
}

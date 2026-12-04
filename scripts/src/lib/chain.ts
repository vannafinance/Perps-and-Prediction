/**
 * What every script shares about the chain: where the repo is, the programs' IDLs and clients, the admin keypair,
 * and the layout of the price accounts the oracle reads (Pyth push accounts and Scope prices).
 */
import * as anchor from "@coral-xyz/anchor";
import { Connection, Keypair, PublicKey, SYSVAR_CLOCK_PUBKEY } from "@solana/web3.js";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";

/** `scripts/` and the repository root. */
export const SCRIPTS_DIR = path.resolve(__dirname, "..", "..");
export const REPO_DIR = path.resolve(SCRIPTS_DIR, "..");

/** The local fork every fork tool talks to (`surfpool`). */
export const FORK_RPC_URL = process.env.DEVNET_RPC_URL ?? process.env.FORK_RPC_URL ?? "http://127.0.0.1:8899";
export const MAINNET_RPC_URL = process.env.MAINNET_RPC_URL ?? "https://api.mainnet-beta.solana.com";

export function forkConnection(): Connection {
  return new Connection(FORK_RPC_URL, "confirmed");
}

export function loadIdl(name: string): anchor.Idl {
  return JSON.parse(fs.readFileSync(path.join(REPO_DIR, "target", "idl", `${name}.json`), "utf8")) as anchor.Idl;
}

export const IDL = loadIdl("vanna_credit_layer");

/** A `#[constant]` of the core program, read from its IDL, so no script restates a program bound. */
export function coreConstant(name: string): bigint {
  const constant = (IDL as any).constants?.find((c: any) => c.name === name);
  if (!constant) throw new Error(`the core IDL has no constant ${name}: rebuild it with \`anchor idl build\``);
  return BigInt(constant.value);
}

/** `MAX_ASSETS`, the length of `ProtocolConfig.allowed_tokens` (Anchor cannot put a usize constant in the IDL). */
export function coreMaxAssets(): number {
  const config = (IDL as any).types.find((t: any) => t.name === "ProtocolConfig");
  return config.type.fields.find((f: any) => f.name === "allowed_tokens").type.array[1];
}

export function loadKeypair(explicitPath?: string): Keypair {
  const walletPath = explicitPath ?? process.env.ANCHOR_WALLET ?? path.join(os.homedir(), ".config", "solana", "id.json");
  return Keypair.fromSecretKey(Uint8Array.from(JSON.parse(fs.readFileSync(walletPath, "utf8"))));
}

/** The core program's client, signing as `wallet`. */
export function programAs(connection: Connection, wallet: Keypair): anchor.Program {
  return agentAs(connection, wallet, "vanna_credit_layer");
}

/** A program's client by IDL name (`vanna_oracle`, `vanna_validator`), signing as `wallet`. */
export function agentAs(connection: Connection, wallet: Keypair, name: string): anchor.Program {
  const provider = new anchor.AnchorProvider(connection, new anchor.Wallet(wallet), { commitment: "confirmed" });
  return new anchor.Program(name === "vanna_credit_layer" ? IDL : loadIdl(name), provider);
}

export function log(step: string, detail?: string): void {
  console.log(detail ? `✔ ${step} — ${detail}` : `✔ ${step}`);
}

/** The chain's unix time, from the clock sysvar. */
export async function chainTime(conn: Connection): Promise<number> {
  const info = await conn.getAccountInfo(SYSVAR_CLOCK_PUBKEY);
  if (!info) throw new Error("clock sysvar not found");
  return Number(info.data.readBigInt64LE(32));
}

// Pyth push accounts (`PriceUpdateV2`), at the shard the oracle reads.
export const PYTH_SHARD_ID = 0;
export const PYTH_RECEIVER_PROGRAM_ID = new PublicKey("rec5EKMGg6MxZYaMdyBfgwp4d5rB9T1VQH5pJv5LtFJ");
const PYTH_PUSH_ORACLE_PROGRAM_ID = new PublicKey("pythWSnswVUd12oZpeFP8e9CVaEqJg25g1Vtc2biRsT");
export const PRICE_UPDATE_V2_DISCRIMINATOR = Buffer.from([0x22, 0xf1, 0x23, 0x63, 0x9d, 0x7e, 0xf4, 0xcd]);
export const PRICE_FEED_ID_OFFSET = 41;
export const PRICE_OFFSET = 73;
export const CONF_OFFSET = 81;
export const EXPONENT_OFFSET = 89;
export const PUBLISH_TIME_OFFSET = 93;
export const PREV_PUBLISH_TIME_OFFSET = 101;
export const EMA_PRICE_OFFSET = 109;
export const EMA_CONF_OFFSET = 117;
export const PRICE_UPDATE_V2_LEN = 134;

export function pythFeedAccount(feedHex: string): PublicKey {
  const shard = Buffer.alloc(2);
  shard.writeUInt16LE(PYTH_SHARD_ID);
  return PublicKey.findProgramAddressSync([shard, Buffer.from(feedHex, "hex")], PYTH_PUSH_ORACLE_PROGRAM_ID)[0];
}

// Scope prices: dated prices from byte 40, 56 bytes each (value, exponent, slot, unix timestamp at +24).
export const SCOPE_PRICES = new PublicKey("3t4JZcueEzTbVP6kLxXrL3VpWx45jDer4eqysweBchNH");
export const SCOPE_PROGRAM_ID = new PublicKey("HFn8GnPADiny6XqUoWE8uRPPxb29ikn4yTuPa9MF2fWJ");
export const SCOPE_UNUSED = 65535;

export function scopeEntryOffset(index: number): number {
  return 40 + 56 * index;
}

/** A Scope chain of up to four entries, padded with `SCOPE_UNUSED`. */
export const chain = (...entries: number[]): number[] => [...entries, SCOPE_UNUSED, SCOPE_UNUSED, SCOPE_UNUSED, SCOPE_UNUSED].slice(0, 4);

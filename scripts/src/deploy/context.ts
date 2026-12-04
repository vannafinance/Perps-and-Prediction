/** What every deploy phase shares: its context, a planned step, and `admin_update_config`. */
import * as anchor from "@coral-xyz/anchor";
import { Connection, Keypair, PublicKey, TransactionInstruction } from "@solana/web3.js";
import { agentAs, coreConstant, coreMaxAssets, programAs } from "../lib/chain";
import { NetworkConfig } from "../lib/config";
import { protocolConfigPda } from "../lib/pda";

/** One transaction the deploy sends: what it does, in words, and its instructions. */
export interface Step {
  what: string;
  ixs: TransactionInstruction[];
}

export interface Ctx {
  cfg: NetworkConfig;
  conn: Connection;
  /** Who signs as the admin: the keypair, or a multisig the steps are exported for. */
  admin: PublicKey;
  /** The admin keypair when the deploy sends the steps itself; null when it only exports them. */
  signer: Keypair | null;
  core: anchor.Program;
  oracle: anchor.Program;
}

export function createContext(cfg: NetworkConfig, conn: Connection, signer: Keypair | null, admin: PublicKey = signer!.publicKey): Ctx {
  // Building instructions needs a wallet even when nothing is signed here.
  const builder = signer ?? Keypair.generate();
  return { cfg, conn, admin, signer, core: programAs(conn, builder), oracle: agentAs(conn, builder, "vanna_oracle") };
}

// The program's own bounds, from its IDL: a config is checked against exactly what the program accepts.
export const STATUS = { active: 0, "supply-only": 1, "repay-only": 2, frozen: 3 } as const;
export const MIN_HEALTH_LINE_BPS = Number(coreConstant("MIN_HEALTH_LINE_BPS"));
export const MAX_HEALTH_LINE_BPS = Number(coreConstant("MAX_HEALTH_LINE_BPS"));
export const DEFAULT_BORROW_LINE_BPS = Number(coreConstant("DEFAULT_BORROW_LINE_BPS"));
export const MAX_TOTAL_POSITIONS = Number(coreConstant("MAX_TOTAL_POSITIONS"));
export const MAX_ASSETS = coreMaxAssets();

/** An account of the core by its IDL name, or null when it does not exist. */
export async function fetchCore(ctx: Ctx, name: string, address: PublicKey): Promise<any> {
  return (ctx.core.account as any)[name].fetchNullable(address);
}

/**
 * `admin_update_config(ConfigUpdate)`: every setting after `initialize_protocol`, with the account the update changes
 * (an asset config, a reserve or an integration, and the mint when a token comes back on the allow-list). The values
 * all come from the network config; the program only checks their bounds.
 */
export function configIx(
  ctx: Ctx,
  update: object,
  target: { assetConfig?: PublicKey; reserve?: PublicKey; integration?: PublicKey; mint?: PublicKey } = {},
): Promise<TransactionInstruction> {
  const accounts = {
    admin: ctx.admin,
    protocolConfig: protocolConfigPda()[0],
    assetConfig: target.assetConfig ?? null,
    reserve: target.reserve ?? null,
    integration: target.integration ?? null,
    mint: target.mint ?? null,
  };
  return ctx.core.methods.adminUpdateConfig(update).accounts(accounts as any).instruction();
}

function plain(value: unknown): unknown {
  if (value instanceof PublicKey) return value.toBase58();
  if (anchor.BN.isBN(value)) return (value as anchor.BN).toString();
  if (Array.isArray(value)) return value.map(plain);
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.entries(value as Record<string, unknown>).sort(([a], [b]) => a.localeCompare(b)).map(([k, v]) => [k, plain(v)]));
  }
  return value;
}

/** Whether a setting on chain already equals the config's (keys, numbers and nested values compared as plain JSON). */
export const same = (a: unknown, b: unknown) => JSON.stringify(plain(a)) === JSON.stringify(plain(b));

import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync } from "@solana/spl-token";
import { Connection, PublicKey } from "@solana/web3.js";
import { coreConstant } from "./chain";

/** `--flag value` pairs; a flag with no value, or one of `switches` (which never take one), reads "true". */
export function parseArgs(argv: string[] = process.argv.slice(2), switches: string[] = []): Record<string, string> {
  const out: Record<string, string> = {};
  for (let i = 0; i < argv.length; i++) {
    const token = argv[i];
    if (!token.startsWith("--")) continue;
    const key = token.slice(2);
    const next = argv[i + 1];
    if (next !== undefined && !next.startsWith("--") && !switches.includes(key)) {
      out[key] = next;
      i++;
    } else {
      out[key] = "true";
    }
  }
  return out;
}

/** The words of `argv` that are neither a flag nor a flag's value: a command and its target. */
export function positionals(argv: string[], switches: string[] = []): string[] {
  const out: string[] = [];
  for (let i = 0; i < argv.length; i++) {
    if (!argv[i].startsWith("--")) out.push(argv[i]);
    else if (!switches.includes(argv[i].slice(2)) && argv[i + 1] !== undefined && !argv[i + 1].startsWith("--")) i++;
  }
  return out;
}

export function requireArg(args: Record<string, string>, key: string): string {
  const value = args[key];
  if (value === undefined) {
    throw new Error(`missing required --${key} argument`);
  }
  return value;
}

export function optionalArg(args: Record<string, string>, key: string, fallback: string): string {
  return args[key] ?? fallback;
}

/** The program's "no cap" (`UNCAPPED`), from its IDL. */
export const UNCAPPED = new anchor.BN(coreConstant("UNCAPPED").toString());

export function describeCap(cap: { toString(): string }, format: (raw: bigint) => string): string {
  return cap.toString() === UNCAPPED.toString() ? "uncapped" : format(BigInt(cap.toString()));
}

export function toBaseUnits(humanAmount: string, decimals: number): anchor.BN {
  const negative = humanAmount.startsWith("-");
  const unsigned = negative ? humanAmount.slice(1) : humanAmount;
  const [wholePart, fracPart = ""] = unsigned.split(".");
  if (fracPart.length > decimals) {
    throw new Error(`amount "${humanAmount}" has more than ${decimals} decimal places`);
  }
  const fracPadded = fracPart.padEnd(decimals, "0");
  const combined = `${wholePart || "0"}${fracPadded}`.replace(/^0+(?=\d)/, "");
  const bn = new anchor.BN(combined || "0");
  return negative ? bn.neg() : bn;
}

export function toBigInt(bn: anchor.BN): bigint {
  return BigInt(bn.toString());
}

export function ata(owner: PublicKey, mint: PublicKey, tokenProgram?: PublicKey): PublicKey {
  return getAssociatedTokenAddressSync(mint, owner, true, tokenProgram);
}

export async function tokenBalance(connection: Connection, tokenAccount: PublicKey): Promise<bigint> {
  const info = await connection.getTokenAccountBalance(tokenAccount, "confirmed");
  return BigInt(info.value.amount);
}

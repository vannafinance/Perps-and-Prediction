import { PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { CONFIG_DIR } from "../lib/config";

/**
 * A program a margin may call. Which of its calls are allowed is decided by that program's own module in
 * `vanna_validator` (Jupiter, Kamino, Perena); a program with no module there gets no call through.
 */
export interface ProtocolSpec {
  program: string;
}

export const PROTOCOLS: Record<string, ProtocolSpec> = JSON.parse(
  fs.readFileSync(path.join(CONFIG_DIR, "protocols.json"), "utf8"),
);

export function protocol(name: string): ProtocolSpec {
  const spec = PROTOCOLS[name];
  if (!spec) throw new Error(`unknown protocol "${name}" — add it to scripts/config/protocols.json (known: ${Object.keys(PROTOCOLS).join(", ")})`);
  return spec;
}

export function protocolProgram(name: string): PublicKey {
  return new PublicKey(protocol(name).program);
}

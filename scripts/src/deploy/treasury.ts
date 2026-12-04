/**
 * Phase 5, the treasury: its token account for every pool's mint, where `admin_collect_protocol_fees` pays the pool's
 * interest fees (the reserve factor). The admin pays the rent.
 */
import { ASSOCIATED_TOKEN_PROGRAM_ID, createAssociatedTokenAccountIdempotentInstruction } from "@solana/spl-token";
import { PublicKey } from "@solana/web3.js";
import { ata } from "../lib/cli";
import { NetworkConfig, tokenProgramOf } from "../lib/config";
import { Ctx, Step } from "./context";
import { treasuryOf } from "./protocol";

/** Every pool's mint (or only `symbols`'), with its token program. */
export function feeMints(cfg: NetworkConfig, symbols?: string[]): { name: string; mint: PublicKey; program: PublicKey }[] {
  return Object.entries(cfg.assets)
    .filter(([symbol]) => cfg.pools[symbol] && (!symbols || symbols.includes(symbol)))
    .map(([symbol, spec]) => ({ name: symbol, mint: new PublicKey(spec.mint), program: tokenProgramOf(spec) }));
}

export async function treasuryAccountSteps(ctx: Ctx, symbols?: string[]): Promise<Step[]> {
  const treasury = treasuryOf(ctx);
  const steps: Step[] = [];
  for (const { name, mint, program } of feeMints(ctx.cfg, symbols)) {
    const account = ata(treasury, mint, program);
    if (await ctx.conn.getAccountInfo(account)) continue;
    const ix = createAssociatedTokenAccountIdempotentInstruction(ctx.admin, account, treasury, mint, program, ASSOCIATED_TOKEN_PROGRAM_ID);
    steps.push({ what: `open the treasury's ${name} account for interest fees`, ixs: [ix] });
  }
  return steps;
}

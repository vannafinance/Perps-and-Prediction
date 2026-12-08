/**
 * Phase 4, the integrations: each program a margin may call, registered with `vanna_validator` as the module that
 * checks its calls, and enabled again when it was disabled.
 */
import { PublicKey, SystemProgram } from "@solana/web3.js";
import { integrationPda, protocolConfigPda, VALIDATOR } from "../lib/pda";
import { protocolProgram } from "../protocols";
import { configIx, Ctx, fetchCore, Step } from "./context";

export async function integrationSteps(ctx: Ctx, names: string[]): Promise<Step[]> {
  const steps: Step[] = [];
  for (const name of names) steps.push(...(await programIntegrationSteps(ctx, name, protocolProgram(name))));
  return steps;
}

/** One program's registration (or its re-enabling), `name` being its module in `vanna_validator`. */
export async function programIntegrationSteps(ctx: Ctx, name: string, program: PublicKey): Promise<Step[]> {
  const [integration] = integrationPda(program);
  const current = await fetchCore(ctx, "integration", integration);
  if (!current) {
    const ix = await ctx.core.methods
      .adminRegisterIntegration()
      .accounts({ admin: ctx.admin, payer: ctx.admin, protocolConfig: protocolConfigPda()[0], targetProgram: program, validator: VALIDATOR, integration, systemProgram: SystemProgram.programId } as any)
      .instruction();
    return [{ what: `register ${name} (its calls checked by vanna_validator's ${name} module)`, ixs: [ix] }];
  }
  if (!current.enabled) return [{ what: `enable ${name}`, ixs: [await configIx(ctx, { integrationEnabled: { enabled: true } }, { integration })] }];
  return [];
}

/**
 * Phase 4, the integrations: each program a margin may call, registered with `vanna_validator` as the module that
 * checks its calls, and enabled again when it was disabled.
 */
import { SystemProgram } from "@solana/web3.js";
import { integrationPda, protocolConfigPda, VALIDATOR } from "../lib/pda";
import { protocolProgram } from "../protocols";
import { configIx, Ctx, fetchCore, Step } from "./context";

export async function integrationSteps(ctx: Ctx, names: string[]): Promise<Step[]> {
  const steps: Step[] = [];
  for (const name of names) {
    const program = protocolProgram(name);
    const [integration] = integrationPda(program);
    const current = await fetchCore(ctx, "integration", integration);
    if (!current) {
      const ix = await ctx.core.methods
        .adminRegisterIntegration()
        .accounts({ admin: ctx.admin, payer: ctx.admin, protocolConfig: protocolConfigPda()[0], targetProgram: program, validator: VALIDATOR, integration, systemProgram: SystemProgram.programId } as any)
        .instruction();
      steps.push({ what: `register ${name} (its calls checked by vanna_validator's ${name} module)`, ixs: [ix] });
    } else if (!current.enabled) {
      steps.push({ what: `enable ${name}`, ixs: [await configIx(ctx, { integrationEnabled: { enabled: true } }, { integration })] });
    }
  }
  return steps;
}

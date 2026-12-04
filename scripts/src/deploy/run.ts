/**
 * The deploy, as a Solidity deploy script's `run()`: the phases in order (protocol, assets, pools, integrations,
 * treasury), each printed as it goes, then what is live. Each phase compares the chain with the network config and
 * returns only what differs, so a fresh chain gets the whole deploy and a live one only its changes; re-running it
 * is safe.
 */
import { ComputeBudgetProgram } from "@solana/web3.js";
import * as fs from "node:fs";
import { sendV0 } from "../lib/send";
import { assetSteps } from "./assets";
import { Ctx, Step } from "./context";
import { integrationSteps } from "./integrations";
import { poolSteps } from "./pools";
import { protocolSteps } from "./protocol";
import { status } from "./status";
import { treasuryAccountSteps } from "./treasury";

export interface Phase {
  name: string;
  plan(ctx: Ctx): Promise<Step[]>;
}

export const PHASES: Phase[] = [
  { name: "protocol", plan: protocolSteps },
  { name: "assets", plan: (ctx) => assetSteps(ctx, Object.keys(ctx.cfg.assets)) },
  { name: "pools", plan: (ctx) => poolSteps(ctx, Object.keys(ctx.cfg.pools)) },
  { name: "integrations", plan: (ctx) => integrationSteps(ctx, ctx.cfg.integrations) },
  { name: "treasury", plan: (ctx) => treasuryAccountSteps(ctx) },
];

/** How the planned steps leave: shown only, sent by the admin keypair, or written for a multisig. */
export interface Mode {
  send: boolean;
  exportTo?: string;
  /** A network that is not a fork needs `--yes` before anything is sent. */
  confirmed: boolean;
  keepGoing: boolean;
}

/** Every phase's steps (or only the phases in `only`), planned against the chain as it is now. */
export async function plan(ctx: Ctx, only?: string[]): Promise<{ phase: string; steps: Step[] }[]> {
  const unknown = only?.filter((name) => !PHASES.some((phase) => phase.name === name)) ?? [];
  if (unknown.length) throw new Error(`--only takes ${PHASES.map((p) => p.name).join(",")}; got ${unknown.join(",")}`);
  const planned = [];
  for (const phase of PHASES.filter((p) => !only || only.includes(p.name))) planned.push({ phase: phase.name, steps: await phase.plan(ctx) });
  return planned;
}

/** Prints the steps, then writes them for a multisig, or sends them one transaction each. Returns how many failed. */
export async function execute(ctx: Ctx, phases: { phase: string; steps: Step[] }[], mode: Mode): Promise<number> {
  const steps = phases.flatMap(({ phase, steps }) => steps.map((step) => ({ phase, ...step })));
  if (steps.length === 0) {
    console.log("on-chain state already matches the config");
    return 0;
  }
  let shown = "";
  for (const [n, step] of steps.entries()) {
    if (step.phase !== shown) console.log(`== ${(shown = step.phase)}`);
    console.log(`${n + 1}. ${step.what}`);
  }
  if (mode.exportTo) {
    const out = steps.map((step) => ({
      phase: step.phase,
      step: step.what,
      instructions: step.ixs.map((ix) => ({
        programId: ix.programId.toBase58(),
        keys: ix.keys.map((k) => ({ pubkey: k.pubkey.toBase58(), isSigner: k.isSigner, isWritable: k.isWritable })),
        data: ix.data.toString("base64"),
      })),
    }));
    fs.writeFileSync(mode.exportTo, JSON.stringify(out, null, 2));
    console.log(`wrote ${steps.length} steps to ${mode.exportTo} for the admin multisig`);
    return 0;
  }
  if (!mode.send) {
    console.log("plan only; run `apply` to send");
    return 0;
  }
  if (!ctx.signer) throw new Error("sending needs the admin keypair (--keypair), or use --export for a multisig");
  if (!mode.confirmed) {
    console.log("this network is not a fork; review the steps above and add --yes to send them");
    return 0;
  }
  const failed: string[] = [];
  for (const step of steps) {
    try {
      const sig = await sendV0(ctx.conn, ctx.signer, [ComputeBudgetProgram.setComputeUnitLimit({ units: 600_000 }), ...step.ixs]);
      console.log(`✔ ${step.what} — ${sig}`);
    } catch (error) {
      if (!mode.keepGoing) throw error;
      console.error(`✘ ${step.what} — ${(error as Error).message.split("\n")[0]}`);
      failed.push(step.what);
    }
  }
  if (failed.length > 0) console.error(`${failed.length} steps failed: ${failed.join("; ")}`);
  return failed.length;
}

/** `deploy apply`: every phase in order, then what is live once anything was sent. */
export async function run(ctx: Ctx, mode: Mode, only?: string[]): Promise<number> {
  const failed = await execute(ctx, await plan(ctx, only), mode);
  if (mode.send && mode.confirmed && !mode.exportTo && ctx.signer) {
    console.log("== live");
    await status(ctx);
  }
  return failed;
}

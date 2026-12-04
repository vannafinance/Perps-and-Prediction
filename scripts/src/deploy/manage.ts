/**
 * Steps outside the config-driven deploy: winding an asset or a protocol down, switching the operating mode, and
 * handing the admin over (to a multisig, which then accepts it).
 */
import { PublicKey } from "@solana/web3.js";
import { assetConfigPda, integrationPda, protocolConfigPda, reservePda } from "../lib/pda";
import { protocolProgram } from "../protocols";
import { configIx, Ctx, fetchCore, STATUS, Step } from "./context";

/** Stops an asset counting toward borrowing and sets its pool repay-only; `hard` also takes it off the allow-list. */
export async function removeAssetSteps(ctx: Ctx, symbol: string, hard: boolean): Promise<Step[]> {
  const spec = ctx.cfg.assets[symbol];
  if (!spec) throw new Error(`asset "${symbol}" is not in the network config`);
  const mint = new PublicKey(spec.mint);
  const [assetConfig] = assetConfigPda(mint);
  const current = await fetchCore(ctx, "assetConfig", assetConfig);
  if (!current) throw new Error(`${symbol} is not registered`);
  const steps: Step[] = [];
  const limits = { assetLimits: { maxCollateralPerMargin: current.maxCollateralPerMargin, collateralEnabled: false } };
  steps.push({ what: `stop ${symbol} counting toward borrowing (held ${symbol} still counts against liquidation)`, ixs: [await configIx(ctx, limits, { assetConfig })] });
  const [reserve] = reservePda(mint);
  const pool = await fetchCore(ctx, "reserve", reserve);
  if (pool && pool.status !== STATUS["repay-only"]) {
    const settings = { reserve: { rateCurve: pool.rateCurve, reserveFactorBps: pool.reserveFactorBps, supplyCap: pool.supplyCap, borrowCap: pool.borrowCap, status: STATUS["repay-only"] } };
    steps.push({ what: `set the ${symbol} pool to repay-only`, ixs: [await configIx(ctx, settings, { reserve })] });
  }
  if (hard) {
    const ix = await configIx(ctx, { tokenAllowed: { allowed: false } }, { assetConfig });
    steps.push({ what: `take ${symbol} off the allow-list: held ${symbol} stops counting at once and may trigger liquidations`, ixs: [ix] });
  }
  return steps;
}

/** Disables an integration: no call that spends from a margin goes through it. */
export async function removeProtocolSteps(ctx: Ctx, name: string): Promise<Step[]> {
  const [integration] = integrationPda(protocolProgram(name));
  const current = await fetchCore(ctx, "integration", integration);
  return current?.enabled ? [{ what: `disable ${name}`, ixs: [await configIx(ctx, { integrationEnabled: { enabled: false } }, { integration })] }] : [];
}

/** `OperatingMode` 0 to 3, as `deploy mode <name>` takes them. */
export const MODES = ["normal", "borrow-paused", "withdraw-only", "halted"];

/**
 * Switches the operating mode: `borrow-paused` stops only borrowing (liquidations keep running), `withdraw-only` is the
 * pause (only withdrawing collateral, redeeming and repaying; no liquidations or swaps), `halted` leaves only repaying.
 * Depositing a token a margin owes stays open in every mode, so it can be repaid.
 */
export async function modeSteps(ctx: Ctx, name: string): Promise<Step[]> {
  const value = MODES.indexOf(name);
  if (value < 0) throw new Error(`mode must be one of ${MODES.join(", ")}, got "${name}"`);
  const current = await fetchCore(ctx, "protocolConfig", protocolConfigPda()[0]);
  if (!current) throw new Error("the protocol is not initialized yet");
  if (current.operatingMode === value) return [];
  return [{ what: `switch the protocol from ${MODES[current.operatingMode] ?? current.operatingMode} to ${name}`, ixs: [await configIx(ctx, { operatingMode: { mode: value } })] }];
}

/** Proposes `next` as the admin (`ConfigUpdate::ProposeAdmin`); nothing changes until it accepts. */
export async function proposeAdminSteps(ctx: Ctx, next: PublicKey): Promise<Step[]> {
  return [{ what: `propose ${next.toBase58()} as the admin: it takes over once it signs \`deploy accept-admin\``, ixs: [await configIx(ctx, { proposeAdmin: { admin: next } })] }];
}

/** The proposed admin (`--admin` or the keypair) takes over (`authority_accept_admin`). */
export async function acceptAdminSteps(ctx: Ctx): Promise<Step[]> {
  const ix = await ctx.core.methods.authorityAcceptAdmin().accounts({ pendingAdmin: ctx.admin, protocolConfig: protocolConfigPda()[0] } as any).instruction();
  return [{ what: `${ctx.admin.toBase58()} accepts the admin role`, ixs: [ix] }];
}

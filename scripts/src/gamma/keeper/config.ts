/**
 * `config/gamma-keeper.json`: how the keeper runs each gamma vault. The vaults' caps are on chain and the keeper reads
 * them there; this file is the strategy inside them (which calls to write, when to buy back, how much perp to hold)
 * and where the market data comes from.
 */
import { PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { SCRIPTS_DIR } from "../../lib/chain";
import { GammaConfig } from "../deploy";
import { VaultSpec } from "./keeper";
import { DERIVE_API } from "./market";
import { PHOENIX_API, TraderIndex, traderIndexOf } from "./phoenix";
import { DEFAULT_STRATEGY, Strategy } from "./strategy";

export interface KeeperConfig {
  tickSecs: number;
  priorityMicroLamports?: number;
  derive?: { api?: string };
  /** Phoenix's API, for its trader index accounts; or the accounts themselves. */
  phoenix?: { api?: string; globalTraderIndex?: string[]; activeTraderBuffer?: string[] };
  /** Each vault the keeper runs, by its symbol in `config/gamma-vaults.json`: Derive's currency and the strategy's settings over the defaults. */
  vaults: Record<string, { currency: string; strategy?: Partial<Strategy> }>;
}

export function loadKeeperConfig(file?: string): KeeperConfig {
  const at = file ?? path.join(SCRIPTS_DIR, "config", "gamma-keeper.json");
  const cfg = JSON.parse(fs.readFileSync(at, "utf8")) as KeeperConfig;
  if (!(cfg.tickSecs >= 5)) throw new Error("tickSecs must be at least 5");
  for (const [symbol, v] of Object.entries(cfg.vaults)) checkStrategy(symbol, { ...DEFAULT_STRATEGY, ...v.strategy });
  return cfg;
}

/** The settings that make sense together: a write band around the target delta, a buy-back above it, margin above Phoenix's floor. */
export function checkStrategy(symbol: string, s: Strategy): void {
  const fail = (why: string): never => {
    throw new Error(`gamma keeper ${symbol}: ${why}`);
  };
  const unknown = Object.keys(s).filter((k) => !(k in DEFAULT_STRATEGY));
  if (unknown.length > 0) fail(`unknown settings ${unknown.join(", ")}`);
  if (!(0 < s.minDelta && s.minDelta <= s.targetDelta && s.targetDelta <= s.maxDelta && s.maxDelta < s.closeDelta && s.closeDelta <= 1)) {
    fail("deltas must run 0 < minDelta <= targetDelta <= maxDelta < closeDelta <= 1");
  }
  if (!(s.minIv >= 0 && s.maxSpreadPct > 0 && s.minHoursToCutoff >= 0)) fail("minIv, maxSpreadPct and minHoursToCutoff must be positive");
  if (!(s.utilizationBps > 0 && s.utilizationBps <= 10_000)) fail("utilizationBps must be 1 to 10000");
  if (!(s.amountStep > 0 && s.minWrite >= s.amountStep)) fail("amountStep must be positive and minWrite at least one step");
  if (!(s.premiumHaircutBps >= 0 && s.premiumHaircutBps < 10_000)) fail("premiumHaircutBps must be under 10000");
  if (!(s.collateralExtraBps >= 0 && s.collateralBufferBps >= 0 && s.takeProfitBps >= 0)) fail("bps settings must not be negative");
  if (!(s.hedgeRatio >= 0 && s.hedgeRatio <= 1)) fail("hedgeRatio must be 0 to 1: the vault caps the long at the calls written");
  if (!(s.fallbackDelta >= 0 && s.fallbackDelta <= 1)) fail("fallbackDelta must be 0 to 1");
  if (!(s.marginTargetBps >= 1_000 && s.marginReleaseBps > s.marginTargetBps)) fail("marginTargetBps must be at least 1000 and marginReleaseBps above it");
  if (!(s.marginFloorBps >= 1_000 && s.marginFloorBps <= s.marginTargetBps)) fail("marginFloorBps must be 1000 to marginTargetBps");
  if (!(s.hedgeBandBps >= 0 && s.minHedgeLots >= 1 && s.minMarginMoveUsd >= 0)) fail("hedgeBandBps, minHedgeLots and minMarginMoveUsd must be positive");
  if (!(s.cancelAfterSecs > 0 && s.orderTtlSecs >= 0)) fail("cancelAfterSecs must be positive");
}

/** The vaults the keeper runs: in both configs, optionally only `only`. */
export function vaultSpecs(keeper: KeeperConfig, gamma: GammaConfig, only?: string): VaultSpec[] {
  const symbols = Object.keys(keeper.vaults).filter((s) => !only || s === only);
  if (only && symbols.length === 0) throw new Error(`no ${only} vault in the keeper config`);
  return symbols.map((symbol) => {
    const spec = gamma.vaults[symbol];
    if (!spec) throw new Error(`the keeper runs ${symbol}, which config/gamma-vaults.json does not list`);
    const v = keeper.vaults[symbol];
    return { symbol, assetMint: new PublicKey(spec.assetMint), currency: v.currency, strategy: { ...DEFAULT_STRATEGY, ...v.strategy } };
  });
}

export const deriveApi = (cfg: KeeperConfig) => process.env.DERIVE_API ?? cfg.derive?.api ?? DERIVE_API;
export const phoenixApi = (cfg: KeeperConfig) => process.env.PHOENIX_API ?? cfg.phoenix?.api ?? PHOENIX_API;

/** The trader index named in the config, if it names one. */
export function configuredIndex(cfg: KeeperConfig): TraderIndex | undefined {
  const p = cfg.phoenix;
  return p?.globalTraderIndex?.length ? traderIndexOf(p) : undefined;
}

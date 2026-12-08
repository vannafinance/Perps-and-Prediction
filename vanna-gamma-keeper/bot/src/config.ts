/**
 * `config/keeper.json`: which gamma vaults the keeper runs and how. The vaults' caps are on chain and the keeper reads
 * them there; this file is the strategy inside them (which calls are worth writing, when to buy back, how much perp
 * to hold) and where the market data comes from.
 */
import { PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { DERIVE_API } from "./derive";
import { VaultSpec } from "./keeper";
import { PHOENIX_API, TraderIndex, traderIndexOf } from "./phoenix";
import { ROOT } from "./programs";
import { DEFAULT_STRATEGY, Strategy } from "./strategy";

export interface KeeperConfig {
  tickSecs: number;
  priorityMicroLamports?: number;
  derive?: { api?: string };
  /** Phoenix's API, for its trader index accounts; or the accounts themselves. */
  phoenix?: { api?: string; globalTraderIndex?: string[]; activeTraderBuffer?: string[] };
  /** Each vault, by name: its asset mint (the vault is the program's PDA of it), Derive's currency, and the strategy's settings over the defaults. */
  vaults: Record<string, { assetMint: string; currency: string; strategy?: Partial<Strategy> }>;
}

export const DEFAULT_CONFIG = path.join(ROOT, "config", "keeper.json");

export function loadKeeperConfig(file = DEFAULT_CONFIG): KeeperConfig {
  const cfg = JSON.parse(fs.readFileSync(file, "utf8")) as KeeperConfig;
  if (!(cfg.tickSecs >= 5)) throw new Error("tickSecs must be at least 5");
  for (const [symbol, v] of Object.entries(cfg.vaults)) {
    try {
      new PublicKey(v.assetMint);
    } catch {
      throw new Error(`gamma keeper ${symbol}: assetMint ${v.assetMint} is not a public key`);
    }
    if (!/^[A-Z]+$/.test(v.currency ?? "")) throw new Error(`gamma keeper ${symbol}: currency must be Derive's (ETH, BTC, SOL)`);
    checkStrategy(symbol, { ...DEFAULT_STRATEGY, ...v.strategy });
  }
  return cfg;
}

/** The settings that make sense together. */
export function checkStrategy(symbol: string, s: Strategy): void {
  const fail = (why: string): never => {
    throw new Error(`gamma keeper ${symbol}: ${why}`);
  };
  const unknown = Object.keys(s).filter((k) => !(k in DEFAULT_STRATEGY));
  if (unknown.length > 0) fail(`unknown settings ${unknown.join(", ")}`);
  if (!(0 < s.minDelta && s.minDelta < s.maxDelta && s.maxDelta < s.closeDelta && s.closeDelta <= 1)) fail("deltas must run 0 < minDelta < maxDelta < closeDelta <= 1");
  if (!(s.minIv >= 0 && s.maxSpreadPct > 0 && s.minHoursToCutoff >= 0)) fail("minIv, maxSpreadPct and minHoursToCutoff must be positive");
  if (!(s.volBufferBps >= 0 && s.minVolEdge >= 0 && s.fullSizeVolEdge > s.minVolEdge)) fail("volBufferBps and minVolEdge must not be negative, fullSizeVolEdge must be over minVolEdge");
  if (!(s.minEdgeShareBps >= 0 && s.minEdgeShareBps <= 10_000 && s.minAprBps >= 0 && s.perpCostBps >= 0)) fail("minEdgeShareBps must be 0 to 10000, minAprBps and perpCostBps not negative");
  if (!(s.stressRatio > 1 && s.jumpSigmas > 0 && s.jumpWindowMins > 0 && s.maxBackwardationBps >= 0 && s.maxCandleAgeSecs > 0)) fail("stressRatio must be over 1; jumpSigmas, jumpWindowMins and maxCandleAgeSecs positive");
  if (!(s.utilizationBps > 0 && s.utilizationBps <= 10_000)) fail("utilizationBps must be 1 to 10000");
  if (!(s.minSizeShareBps > 0 && s.minSizeShareBps <= 10_000)) fail("minSizeShareBps must be 1 to 10000");
  if (!(s.amountStep > 0 && s.minWrite >= s.amountStep)) fail("amountStep must be positive and minWrite at least one step");
  if (!(s.premiumHaircutBps >= 0 && s.premiumHaircutBps < 10_000)) fail("premiumHaircutBps must be under 10000");
  if (!(s.maxGammaLossBps > 0 && s.gammaStressSigmas > 0 && s.gammaCoverBps >= 10_000)) fail("maxGammaLossBps and gammaStressSigmas must be positive, gammaCoverBps at least 10000 (the budget itself)");
  if (!(s.coverEdgeBps >= 0 && s.coverEdgeBps < 10_000 && s.minCoverEdgeUsd >= 0)) fail("coverEdgeBps must be 0 to 9999 and minCoverEdgeUsd not negative");
  if (!(s.collateralExtraBps >= 0 && s.collateralBufferBps >= 0 && s.takeProfitBps >= 0 && s.minThetaYieldBps >= 0)) fail("bps settings must not be negative");
  if (!(s.hedgeRatio >= 0 && s.hedgeRatio <= 1)) fail("hedgeRatio must be 0 to 1: the vault caps the long at the calls written");
  if (!(s.fallbackDelta >= 0 && s.fallbackDelta <= 1)) fail("fallbackDelta must be 0 to 1");
  if (!(s.marginTargetBps >= 1_000 && s.marginReleaseBps > s.marginTargetBps)) fail("marginTargetBps must be at least 1000 and marginReleaseBps above it");
  if (!(s.marginFloorBps >= 1_000 && s.marginFloorBps <= s.marginTargetBps)) fail("marginFloorBps must be 1000 to marginTargetBps");
  if (!(s.hedgeBandBps >= 0 && s.minHedgeLots >= 1 && s.minMarginMoveUsd >= 0)) fail("hedgeBandBps, minHedgeLots and minMarginMoveUsd must be positive");
  if (!(s.cancelAfterSecs > 0 && s.orderTtlSecs >= 0)) fail("cancelAfterSecs must be positive");
}

/** The vaults the keeper runs, optionally only those named in `only` (comma separated). */
export function vaultSpecs(cfg: KeeperConfig, only?: string): VaultSpec[] {
  const wanted = only ? only.split(",").map((s) => s.trim().toUpperCase()).filter(Boolean) : undefined;
  for (const name of wanted ?? []) if (!cfg.vaults[name]) throw new Error(`no ${name} vault in the keeper config`);
  return Object.entries(cfg.vaults)
    .filter(([symbol]) => !wanted || wanted.includes(symbol))
    .map(([symbol, v]) => ({ symbol, assetMint: new PublicKey(v.assetMint), currency: v.currency, strategy: { ...DEFAULT_STRATEGY, ...v.strategy } }));
}

export const deriveApi = (cfg: KeeperConfig) => process.env.DERIVE_API ?? cfg.derive?.api ?? DERIVE_API;
export const phoenixApi = (cfg: KeeperConfig) => process.env.PHOENIX_API ?? cfg.phoenix?.api ?? PHOENIX_API;

/** The trader index named in the config, if it names one. */
export function configuredIndex(cfg: KeeperConfig): TraderIndex | undefined {
  const p = cfg.phoenix;
  return p?.globalTraderIndex?.length ? traderIndexOf(p) : undefined;
}

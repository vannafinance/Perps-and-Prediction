/**
 * The network config (`scripts/config/<network>.json`): every asset, its price source, every pool and the protocol's
 * settings. The one source the deploy, the config check, the Pyth pusher and the fork tools read.
 */
import * as anchor from "@coral-xyz/anchor";
import { TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { SCRIPTS_DIR } from "./chain";
import { toBaseUnits, UNCAPPED } from "./cli";

/** A cap in whole tokens, or no cap. */
export type Cap = "uncapped" | string;

export interface OracleSpec {
  /** Another asset whose price source this one takes, overriding only what it sets itself. */
  same?: string;
  pyth?: string;
  pythFactor?: string;
  scope?: { chain: number[]; twap?: number[] };
  /** A Kamino reserve or a Perena share account the token is a receipt of. */
  receipt?: { account: string; program: string };
  maxAgeSecs?: number;
  maxTwapDivergenceBps?: number;
  maxConfidenceBps?: number;
}

export interface AssetSpec {
  /** How much of the token one margin may count toward borrowing; a liquidation counts all of it. */
  maxCollateralPerMargin?: Cap;
  mint: string;
  decimals: number;
  tokenProgram?: "token" | "token-2022";
  collateral: boolean;
  acceptIssuerControls?: boolean;
  /**
   * Whether owners may deposit the token directly (`deposits_enabled`); true when absent. A farm's receipt (kSOL,
   * kUSDC, USD*, ...) is collateral that only arrives through `margin_execute`: false.
   */
  deposit?: boolean;
  oracle: OracleSpec;
}

export interface PoolSpec {
  rateCurve: { linear: string; jump: string; multiplier: string };
  reserveFactorBps: number;
  supplyCap?: Cap;
  borrowCap?: Cap;
  status?: "active" | "supply-only" | "repay-only" | "frozen";
}

export interface NetworkConfig {
  rpc: string;
  fork: boolean;
  accountLimit: number;
  scopePrices: string;
  protocol: {
    treasury: string;
    maxAssetsPerMargin: number;
    maxDebtsPerMargin: number;
    /**
     * The most allowed tokens a margin may hold at once (`admin_set_token_limit`), 1 to 24; required. It bounds a
     * liquidation close-out, and once set it cannot be switched off.
     */
    maxTokensPerMargin: number;
    /**
     * The liquidation line in bps of debt (`ConfigUpdate::HealthLine`): a margin whose value / debt is at or under it
     * is liquidated. 10,500 to 20,000, under `borrowLineBps`. Mainnet: 11,000 (1.1).
     */
    healthLineBps: number;
    /**
     * The borrow line in bps of debt (`ConfigUpdate::BorrowLine`): borrowing, withdrawing and `margin_execute` need
     * value / debt above it afterwards, so a position is at most borrowLine / (borrowLine - 1) times its collateral.
     * 10,500 to 20,000, above `healthLineBps`. Mainnet: 12,500 (1.25, at most 5x).
     */
    borrowLineBps: number;
  };
  assets: Record<string, AssetSpec>;
  pools: Record<string, PoolSpec>;
  integrations: string[];
}

export const CONFIG_DIR = path.join(SCRIPTS_DIR, "config");

/** `--config file.json`, or `config/<network>.json`. */
export function configFile(network: string, file?: string): string {
  return file ?? path.join(CONFIG_DIR, `${network}.json`);
}

export function loadConfig(network: string, file?: string): NetworkConfig {
  const at = configFile(network, file);
  if (!fs.existsSync(at)) throw new Error(`no network config ${at}`);
  return JSON.parse(fs.readFileSync(at, "utf8"));
}

/** A key the config sets, refusing a placeholder still left in it. */
export function configKey(value: string, what: string): PublicKey {
  if (value.startsWith("REPLACE")) throw new Error(`${what} is still "${value}" in the network config`);
  return new PublicKey(value);
}

export function tokenProgramOf(spec: { tokenProgram?: string }): PublicKey {
  return spec.tokenProgram === "token-2022" ? TOKEN_2022_PROGRAM_ID : TOKEN_PROGRAM_ID;
}

/** A cap in base units: the program's `UNCAPPED` when absent or "uncapped". */
export function capUnits(cap: Cap | undefined, decimals: number): anchor.BN {
  return !cap || cap === "uncapped" ? UNCAPPED : toBaseUnits(cap, decimals);
}

/** An asset's price source with `same` followed: the named asset's source, overridden by what this one sets. */
export function resolveOracle(cfg: Pick<NetworkConfig, "assets">, spec: OracleSpec, seen: string[] = []): OracleSpec {
  if (!spec.same) return spec;
  if (seen.includes(spec.same)) throw new Error(`price "same" loop through ${[...seen, spec.same].join(" -> ")}`);
  const base = cfg.assets[spec.same];
  if (!base) throw new Error(`price "same": "${spec.same}" is not an asset in the network config`);
  const { receipt: _receipt, ...inherited } = resolveOracle(cfg, base.oracle, [...seen, spec.same]);
  return { ...inherited, ...spec, same: undefined };
}

/** Every Pyth feed the config reads, with the assets that read it and the tightest `maxAgeSecs` among them. */
export function pythFeedsOf(cfg: Pick<NetworkConfig, "assets">): { id: string; symbols: string[]; maxAge: number }[] {
  const feeds = new Map<string, { id: string; symbols: string[]; maxAge: number }>();
  for (const [symbol, asset] of Object.entries(cfg.assets)) {
    const oracle = resolveOracle(cfg, asset.oracle);
    const maxAge = oracle.maxAgeSecs || 60;
    for (const id of [oracle.pyth, oracle.pythFactor].filter((f): f is string => !!f)) {
      const feed = feeds.get(id) ?? { id, symbols: [], maxAge };
      feed.maxAge = Math.min(feed.maxAge, maxAge);
      feed.symbols.push(symbol);
      feeds.set(id, feed);
    }
  }
  return [...feeds.values()];
}

/** Every Scope entry the config reads (prices and TWAPs). */
export function scopeEntriesOf(cfg: Pick<NetworkConfig, "assets">): number[] {
  const entries = Object.values(cfg.assets).flatMap((asset) => {
    const scope = resolveOracle(cfg, asset.oracle).scope;
    return scope ? [...scope.chain, ...(scope.twap ?? [])] : [];
  });
  return [...new Set(entries)];
}

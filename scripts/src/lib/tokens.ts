/**
 * The tokens the fork tools (`npm run devnet`, `npm run integrations-fork`) know by name: mint, decimals, token
 * program and the price accounts the oracle reads for each. The deploy reads `config/<network>.json` instead.
 */
import { TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { PublicKey } from "@solana/web3.js";
import { chain, pythFeedAccount, SCOPE_PRICES } from "./chain";

export type AssetKey = "usdc" | "usdt" | "wsol" | "jitosol" | "jupsol" | "jupusd" | "nvdax" | "tslax" | "googlx" | "aaplx" | "skr";

export const ASSET_MINTS: Record<AssetKey, PublicKey> = {
  usdc: new PublicKey("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
  usdt: new PublicKey("Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB"),
  wsol: new PublicKey("So11111111111111111111111111111111111111112"),
  jitosol: new PublicKey("J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn"),
  jupsol: new PublicKey("jupSoLaHXQiZZTSfEWMTRRgpnyFm8f6sZdosWBjx93v"),
  jupusd: new PublicKey("JuprjznTrTSp2UFa3ZBUFgwdAmtZCq4MQCwysN55USD"),
  nvdax: new PublicKey("Xsc9qvGR1efVDFGLrVsmkzv3qi45LTBjeUKSPmx9qEh"),
  tslax: new PublicKey("XsDoVfqeBukxuZHWhdvWHBhgEHjGNst4MLodqsJHzoB"),
  googlx: new PublicKey("XsCPL9dNWBMvFtTmwcCA5v3xWPSMEBCszbQdiLLq6aN"),
  aaplx: new PublicKey("XsbEhLAtcf6HdfpFZ5xEMdqW8nfAvcsP5bdudRLJzJp"),
  // Seeker (Solana Mobile). Registered for the mobile app only; the website does not list it.
  skr: new PublicKey("SKRbvo6Gf7GondiT3BbTfuRDPqLWei4j2Qy2NPGZhW3"),
};
export const USDC_MINT = ASSET_MINTS.usdc;

export const ASSET_DECIMALS: Record<AssetKey, number> = {
  usdc: 6,
  usdt: 6,
  wsol: 9,
  jitosol: 9,
  jupsol: 9,
  jupusd: 6,
  nvdax: 8,
  tslax: 8,
  googlx: 8,
  aaplx: 8,
  skr: 6,
};

const TOKEN_2022_ASSETS: readonly AssetKey[] = ["nvdax", "tslax", "googlx", "aaplx"];

export function tokenProgramFor(asset: AssetKey): PublicKey {
  return TOKEN_2022_ASSETS.includes(asset) ? TOKEN_2022_PROGRAM_ID : TOKEN_PROGRAM_ID;
}

export const PYTH_FEED_IDS = {
  usdc: "eaa020c61cc479712813461ce153894a96a6c00b21ed0cfc2798d1f9a9e9c94a",
  usdt: "2b89b9dc8fdf9f34709a5b106b472f0f39bb6ca9ce04b0fd7f2e971688e2e53b",
  wsol: "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d",
  jupsolRate: "f8d8d6b6c866c8b2624fb5b679ae846738725e5fc887fa8e927c8d8645018a2b",
  jupusd: "8ed858a2214e892c9371694fb6c8a9037b6ed4052c4edf209f8cb988484e81d9",
  skr: "38846ec4d0dbe808091817f5c0d6ab8058e25422348ddf97db52b6c378a93bf9",
} as const;
export type PythFeedKey = keyof typeof PYTH_FEED_IDS;

export interface AssetOracle {
  scope?: { chain: number[]; twap: number[] };
  pyth?: PythFeedKey;
  pythFactor?: PythFeedKey;
  maxAgeSecs: number;
  maxTwapDivergenceBps: number;
  maxConfidenceBps: number;
}

export const ASSET_ORACLES: Record<AssetKey, AssetOracle> = {
  usdc: { scope: { chain: chain(13), twap: chain(456) }, pyth: "usdc", maxAgeSecs: 180, maxTwapDivergenceBps: 300, maxConfidenceBps: 200 },
  usdt: { scope: { chain: chain(16), twap: chain(457) }, pyth: "usdt", maxAgeSecs: 300, maxTwapDivergenceBps: 300, maxConfidenceBps: 200 },
  wsol: { scope: { chain: chain(3), twap: chain(455) }, pyth: "wsol", maxAgeSecs: 120, maxTwapDivergenceBps: 1000, maxConfidenceBps: 200 },
  jitosol: { scope: { chain: chain(210, 3), twap: chain(210, 455) }, maxAgeSecs: 120, maxTwapDivergenceBps: 1000, maxConfidenceBps: 200 },
  jupsol: {
    scope: { chain: chain(224, 3), twap: chain(224, 455) },
    pyth: "jupsolRate",
    pythFactor: "wsol",
    maxAgeSecs: 120,
    maxTwapDivergenceBps: 1000,
    maxConfidenceBps: 200,
  },
  jupusd: { pyth: "jupusd", maxAgeSecs: 180, maxTwapDivergenceBps: 300, maxConfidenceBps: 200 },
  nvdax: { scope: { chain: chain(332), twap: chain(269) }, maxAgeSecs: 300, maxTwapDivergenceBps: 500, maxConfidenceBps: 200 },
  tslax: { scope: { chain: chain(338), twap: chain(273) }, maxAgeSecs: 300, maxTwapDivergenceBps: 500, maxConfidenceBps: 200 },
  // Scope entries read from Kamino's GOOGLx / AAPLx reserves (4wg6rEkG…, CKJbqakb…), as for NVDAx / TSLAx.
  googlx: { scope: { chain: chain(326), twap: chain(265) }, maxAgeSecs: 300, maxTwapDivergenceBps: 500, maxConfidenceBps: 200 },
  aaplx: { scope: { chain: chain(317), twap: chain(259) }, maxAgeSecs: 300, maxTwapDivergenceBps: 500, maxConfidenceBps: 200 },
  // Pyth Crypto.SKR/USD only (no Scope entry).
  skr: { pyth: "skr", maxAgeSecs: 180, maxTwapDivergenceBps: 300, maxConfidenceBps: 200 },
};

/** The accounts the oracle reads to price `asset`: Scope prices, then its Pyth feed and factor. */
export function oracleAccountsFor(asset: AssetKey): PublicKey[] {
  const o = ASSET_ORACLES[asset];
  return [
    ...(o.scope ? [SCOPE_PRICES] : []),
    ...(o.pyth ? [pythFeedAccount(PYTH_FEED_IDS[o.pyth])] : []),
    ...(o.pythFactor ? [pythFeedAccount(PYTH_FEED_IDS[o.pythFactor])] : []),
  ];
}

const ASSET_ALIASES: Record<string, AssetKey> = { sol: "wsol" };

export function assetKeyFromString(value: string): AssetKey {
  const v = value.toLowerCase();
  const key = (ASSET_ALIASES[v] ?? v) as AssetKey;
  if (key in ASSET_MINTS) return key;
  throw new Error(`unknown asset "${value}" — expected ${Object.keys(ASSET_MINTS).join("|")}`);
}

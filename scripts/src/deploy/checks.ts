/**
 * Checks a network config before anything is sent: the two lines and the token limit within the program's bounds,
 * the worst-case liquidation within the network's account limit, and every Pyth account the config reads live.
 */
import { ASSOCIATED_TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { ComputeBudgetProgram, Keypair, PublicKey, SystemProgram } from "@solana/web3.js";
import { chainTime, PUBLISH_TIME_OFFSET, pythFeedAccount } from "../lib/chain";
import { ata } from "../lib/cli";
import { AssetSpec, NetworkConfig, resolveOracle, tokenProgramOf } from "../lib/config";
import { assetConfigPda, debtPositionPda, eventAuthorityPda, ORACLE, priceBookPda, PROGRAM_ID, protocolConfigPda, reservePda } from "../lib/pda";
import { Ctx, DEFAULT_BORROW_LINE_BPS, MAX_ASSETS, MAX_HEALTH_LINE_BPS, MAX_TOTAL_POSITIONS, MIN_HEALTH_LINE_BPS } from "./context";
import { oracleOf } from "./sources";

/**
 * Mirrors `ProtocolConfig::set_health_line` and `set_borrow_line`: each 10,500 to 20,000 bps, the liquidation line
 * under the borrow line. Both required: `initialize_protocol` takes them.
 */
export function lines(cfg: NetworkConfig): { line: number; borrowLine: number } {
  const check = (key: "healthLineBps" | "borrowLineBps") => {
    const bps = cfg.protocol[key];
    if (!Number.isInteger(bps) || bps < MIN_HEALTH_LINE_BPS || bps > MAX_HEALTH_LINE_BPS) {
      throw new Error(`protocol.${key} must be a whole number from ${MIN_HEALTH_LINE_BPS} to ${MAX_HEALTH_LINE_BPS}, got ${bps}`);
    }
    return bps;
  };
  const line = check("healthLineBps");
  const borrowLine = check("borrowLineBps");
  if (line >= borrowLine) throw new Error(`protocol.healthLineBps (${line}) must be under protocol.borrowLineBps (${borrowLine})`);
  return { line, borrowLine };
}

/** Mirrors `ProtocolConfig::borrow_line`: a config from before the borrow line reads 0 and gets the default. */
export function liveBorrowLineBps(config: any): number {
  return config.borrowLineBps === 0 ? Math.max(DEFAULT_BORROW_LINE_BPS, config.healthLineBps) : config.borrowLineBps;
}

/** The largest position a borrow line allows, as a multiple of the collateral: line / (line - 1). */
export function maxLeverage(borrowLineBps: number): string {
  return (borrowLineBps / (borrowLineBps - 10_000)).toFixed(2).replace(/\.?0+$/, "");
}

/** As `ProtocolConfig::set_token_limit`: 1 to `MAX_ASSETS`. The program refuses 0: the limit cannot be switched off. */
export function maxTokensPerMargin(cfg: NetworkConfig): number {
  const max = cfg.protocol.maxTokensPerMargin;
  if (!Number.isInteger(max) || max < 1 || max > MAX_ASSETS) {
    throw new Error(`protocol.maxTokensPerMargin must be a whole number from 1 to ${MAX_ASSETS} (6 on mainnet): it bounds what a liquidation close-out has to list, got ${max}`);
  }
  return max;
}

/** n choose k (a float; only compared with `EXACT_SEARCH_LIMIT`). */
function binomial(n: number, k: number): number {
  let r = 1;
  for (let i = 1; i <= k; i++) r = (r * (n - k + i)) / i;
  return r;
}

function* combinations<T>(items: T[], count: number, start = 0, picked: T[] = []): Generator<T[]> {
  if (picked.length === count) {
    yield picked;
    return;
  }
  for (let i = start; i <= items.length - (count - picked.length); i++) yield* combinations(items, count, i + 1, [...picked, items[i]]);
}

/** Past this many (held tokens, debts) choices the worst case is estimated greedily instead of searched. */
const EXACT_SEARCH_LIMIT = 2_000_000;

function pickWorst(keys: Set<string>, lists: string[][], count: number): void {
  const left = [...lists];
  for (let n = 0; n < count && left.length > 0; n++) {
    const fresh = (list: string[]) => new Set(list.filter((k) => !keys.has(k))).size;
    left.sort((a, b) => fresh(b) - fresh(a));
    left.shift()!.forEach((k) => keys.add(k));
  }
}

/**
 * The most distinct accounts `base` plus `held` of the token lists and `owed` of the debt lists can make: every choice
 * is tried while there are at most `EXACT_SEARCH_LIMIT`, otherwise the lists adding the most new accounts are taken one
 * at a time. Accounts two positions share (a token program, Scope prices, a Pyth feed, a mint held and owed) count once,
 * as in the transaction.
 */
function worstUnion(base: string[], tokens: string[][], held: number, debts: string[][], owed: number): number {
  if (binomial(tokens.length, held) * binomial(debts.length, owed) > EXACT_SEARCH_LIMIT) {
    const keys = new Set(base);
    pickWorst(keys, tokens, held);
    pickWorst(keys, debts, owed);
    return keys.size;
  }
  const debtChoices = [...combinations(debts, owed)].map((choice) => [...new Set(choice.flat())]);
  let worst = 0;
  for (const choice of combinations(tokens, held)) {
    const keys = new Set([...base, ...choice.flat()]);
    for (const debt of debtChoices) worst = Math.max(worst, keys.size + debt.filter((k) => !keys.has(k)).length);
  }
  return worst;
}

/**
 * The most accounts one close-out transaction can lock (`public_liquidate`, as `devnet liquidate` sends it), to hold
 * against the network's account limit. The transaction: a compute budget; the liquidator's token accounts created
 * idempotently (the associated token and System programs); then the close-out: the liquidator, protocol config, margin,
 * event authority and the program; per held token its asset config and the margin's vault, and to receive it its mint,
 * token program and the liquidator's account; per debt its asset config, reserve and debt position, and to repay it its
 * mint, token program, the liquidator's account and the reserve's vault; and the oracle program, its price book and
 * every account each position's price reads (Scope prices, Pyth price and factor, a Kamino reserve or Perena share).
 */
export function worstLiquidationAccounts(cfg: NetworkConfig): number {
  const margin = Keypair.generate().publicKey;
  const liquidator = Keypair.generate().publicKey;
  const base = [
    liquidator,
    margin,
    ComputeBudgetProgram.programId,
    ASSOCIATED_TOKEN_PROGRAM_ID,
    SystemProgram.programId,
    PROGRAM_ID,
    protocolConfigPda()[0],
    eventAuthorityPda(),
    ORACLE,
    priceBookPda(),
  ];
  const receive = (spec: AssetSpec) => {
    const mint = new PublicKey(spec.mint);
    const program = tokenProgramOf(spec);
    return [mint, program, ata(liquidator, mint, program), ...oracleOf(cfg, spec.oracle).accounts];
  };
  const keys = (list: PublicKey[]) => list.map((k) => k.toBase58());
  const tokens = Object.values(cfg.assets)
    .filter((spec) => spec.collateral)
    .map((spec) => {
      const mint = new PublicKey(spec.mint);
      return keys([assetConfigPda(mint)[0], ata(margin, mint, tokenProgramOf(spec)), ...receive(spec)]);
    });
  // Only an asset with a pool can be borrowed.
  const debts = Object.entries(cfg.assets)
    .filter(([symbol]) => cfg.pools[symbol])
    .map(([, spec]) => {
      const mint = new PublicKey(spec.mint);
      const [reserve] = reservePda(mint);
      return keys([assetConfigPda(mint)[0], reserve, debtPositionPda(margin, reserve)[0], ata(reserve, mint, tokenProgramOf(spec)), ...receive(spec)]);
    });
  // A margin lists only the tokens it holds, at most `maxTokensPerMargin`: the worst of them. A debt may be in a token
  // the margin no longer holds.
  const held = Math.min(maxTokensPerMargin(cfg), tokens.length);
  const owed = Math.min(cfg.protocol.maxDebtsPerMargin, debts.length);
  return worstUnion(keys(base), tokens, held, debts, owed);
}

/** Refuses a config the program or the network cannot run (`--force` accepts a liquidation over the account limit). */
export function checkLimits(cfg: NetworkConfig, force: boolean): void {
  const tokens = Object.values(cfg.assets).filter((a) => a.collateral).length;
  const p = cfg.protocol;
  lines(cfg);
  const worst = worstLiquidationAccounts(cfg);
  console.log(`collateral tokens ${tokens} (${p.maxTokensPerMargin} held at once), debts ${p.maxDebtsPerMargin}: worst-case liquidation close-out ≈ ${worst} of ${cfg.accountLimit} accounts`);
  if (tokens + p.maxDebtsPerMargin > p.maxAssetsPerMargin) {
    throw new Error(`${tokens} tokens + ${p.maxDebtsPerMargin} debts exceed maxAssetsPerMargin ${p.maxAssetsPerMargin}`);
  }
  if (worst > cfg.accountLimit && !force) {
    throw new Error(`a liquidation could need ${worst} accounts, above this network's ${cfg.accountLimit}; remove collateral or pass --force`);
  }
  if (p.maxAssetsPerMargin > MAX_TOTAL_POSITIONS) {
    throw new Error(`maxAssetsPerMargin ${p.maxAssetsPerMargin} is above ${MAX_TOTAL_POSITIONS}, the most one oracle answer holds (R2-17)`);
  }
}

/**
 * Every Pyth account the config's prices read, checked before anything is sent. Registering an asset or setting its
 * price source reads its Pyth accounts, so a missing one fails that step: on mainnet `npm run pyth-pusher` must have
 * created it first. A stale one registers, but the asset counts nothing until the pusher keeps it fresh.
 */
export async function checkPrices(ctx: Ctx, sending: boolean, force: boolean): Promise<void> {
  const feeds: { symbol: string; feed: string; maxAge: number }[] = [];
  for (const [symbol, spec] of Object.entries(ctx.cfg.assets)) {
    const oracle = resolveOracle(ctx.cfg, spec.oracle);
    for (const feed of [oracle.pyth, oracle.pythFactor]) if (feed) feeds.push({ symbol, feed, maxAge: oracle.maxAgeSecs ?? 0 });
  }
  const accounts = await ctx.conn.getMultipleAccountsInfo(feeds.map(({ feed }) => pythFeedAccount(feed)));
  const now = await chainTime(ctx.conn);
  const missing: string[] = [];
  feeds.forEach(({ symbol, feed, maxAge }, n) => {
    const label = `${symbol} (Pyth ${feed.slice(0, 8)}…, ${pythFeedAccount(feed).toBase58()})`;
    const account = accounts[n];
    if (!account) return missing.push(label);
    const age = now - Number(account.data.readBigInt64LE(PUBLISH_TIME_OFFSET));
    if (maxAge > 0 && age > maxAge) console.warn(`stale price: ${label}: ${age}s old, max ${maxAge}s`);
  });
  for (const line of missing) console.warn(`MISSING price account: ${line}`);
  if (missing.length > 0 && sending && !force) {
    throw new Error(`${missing.length} Pyth price accounts do not exist yet; start \`npm run pyth-pusher -- --network ${ctx.cfg.fork ? "fork" : "mainnet"}\` first (or pass --force)`);
  }
}

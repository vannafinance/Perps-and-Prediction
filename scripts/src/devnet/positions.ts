import * as anchor from "@coral-xyz/anchor";
import { createAssociatedTokenAccountIdempotentInstruction, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { AccountInfo, AccountMeta, PublicKey, TransactionInstruction } from "@solana/web3.js";
import { loadIdl } from "../lib/chain";
import { ata } from "../lib/cli";
import { oracleSegment } from "../lib/oracle";
import { assetConfigPda, debtPositionPda, priceBookPda, protocolConfigPda, reservePda } from "../lib/pda";
import { AssetKey, ASSET_DECIMALS, ASSET_MINTS, oracleAccountsFor, tokenProgramFor } from "../lib/tokens";
import { CTOKEN_DECIMALS, KAMINO_RECEIPTS, KaminoReceipt, ReceiptKey } from "../protocols/kamino";
import { PERENA_SHARE_DECIMALS, PERENA_SHARES, PerenaShare, PerenaShareKey } from "../protocols/perena";

export const EMPTY_ASSET_INDEX = 65535;

export type PositionKey = AssetKey | ReceiptKey | PerenaShareKey;

export interface AssetIndexInfo {
  key: PositionKey;
  priceKey: AssetKey;
  index: number;
  mint: PublicKey;
  assetConfig: PublicKey;
  tokenProgram: PublicKey;
  decimals: number;
  receipt: KaminoReceipt | null;
  share: PerenaShare | null;
  oracleAccounts: PublicKey[];
}

function positionAssets(): Omit<AssetIndexInfo, "index" | "assetConfig">[] {
  const plain = (Object.keys(ASSET_MINTS) as AssetKey[]).map((key) => ({
    key,
    priceKey: key,
    mint: ASSET_MINTS[key],
    tokenProgram: tokenProgramFor(key),
    decimals: ASSET_DECIMALS[key],
    receipt: null,
    share: null,
    oracleAccounts: oracleAccountsFor(key),
  }));
  const receipts = (Object.keys(KAMINO_RECEIPTS) as ReceiptKey[]).map((key) => {
    const receipt = KAMINO_RECEIPTS[key];
    return {
      key,
      priceKey: receipt.underlying,
      mint: receipt.collateralMint,
      tokenProgram: TOKEN_PROGRAM_ID,
      decimals: CTOKEN_DECIMALS,
      receipt,
      share: null,
      oracleAccounts: [...oracleAccountsFor(receipt.underlying), receipt.reserve],
    };
  });
  const shares = (Object.keys(PERENA_SHARES) as PerenaShareKey[]).map((key) => {
    const share = PERENA_SHARES[key];
    return {
      key,
      priceKey: "usdc" as AssetKey,
      mint: share.mint,
      tokenProgram: TOKEN_PROGRAM_ID,
      decimals: PERENA_SHARE_DECIMALS,
      receipt: null,
      share,
      oracleAccounts: [share.account],
    };
  });
  return [...plain, ...receipts, ...shares];
}

/** The assets this CLI knows by name (devnet-env, Kamino and Perena tables) that are registered on chain. */
export async function getAssetIndexMap(program: anchor.Program): Promise<Partial<Record<PositionKey, AssetIndexInfo>>> {
  const entries = await Promise.all(
    positionAssets().map(async (asset) => {
      const [assetConfig] = assetConfigPda(asset.mint);
      const account = await (
        program.account as Record<string, { fetchNullable(a: PublicKey): Promise<{ assetIndex: number } | null> }>
      ).assetConfig.fetchNullable(assetConfig);
      if (!account) return null;
      return [asset.key, { ...asset, index: account.assetIndex, assetConfig }] as const;
    }),
  );
  return Object.fromEntries(entries.filter((e): e is NonNullable<typeof e> => e !== null));
}

interface MarginAccountData {
  debtAssetIndexes: number[];
  eventSequence: anchor.BN;
  heldTokenBits: anchor.BN[];
}

interface ProtocolConfigData {
  treasury: PublicKey;
  allowedTokens: number[];
  maxTokensPerMargin: number;
}

export async function fetchMargin(program: anchor.Program, margin: PublicKey): Promise<MarginAccountData> {
  return (program.account as Record<string, { fetch(a: PublicKey): Promise<MarginAccountData> }>).marginAccount.fetch(margin);
}

async function fetchProtocolConfig(program: anchor.Program): Promise<ProtocolConfigData> {
  return (program.account as Record<string, { fetch(a: PublicKey): Promise<ProtocolConfigData> }>).protocolConfig.fetch(protocolConfigPda()[0]);
}

export async function fetchAllowedTokens(program: anchor.Program): Promise<number[]> {
  return (await fetchProtocolConfig(program)).allowedTokens.filter((index) => index !== EMPTY_ASSET_INDEX);
}

/** Whether a token's balance counts for this margin, as `MarginAccount::held_tokens` decides: one bit per asset index. */
function heldTokens(account: MarginAccountData): (index: number) => boolean {
  const bits = account.heldTokenBits.map((word) => BigInt(new anchor.BN(word).toString()));
  return (index) => index < 256 && (((bits[index >> 6] ?? 0n) >> BigInt(index & 63)) & 1n) === 1n;
}

export async function countedTokens(_program: anchor.Program, marginAccount: MarginAccountData): Promise<(index: number) => boolean> {
  return heldTokens(marginAccount);
}

/** A registered asset as its `AssetConfig` records it. */
export interface ChainAsset {
  index: number;
  assetConfig: PublicKey;
  mint: PublicKey;
  tokenProgram: PublicKey;
  decimals: number;
}

/**
 * Every registered asset, by index, and the accounts the oracle reads to price each mint (its price book entry:
 * Scope prices, Pyth price and factor, receipt account). Read from the chain, as the Rust tests' `registered_assets`
 * does, so any asset the deploy registered works here, not only the ones this CLI's tables name.
 */
/** Where a Kamino reserve keeps its liquidity mint (`vanna_oracle::kamino::LIQUIDITY_MINT`). */
const KAMINO_RESERVE_LIQUIDITY_MINT = 128;

interface Book {
  asset(index: number): ChainAsset;
  priceAccounts(mint: PublicKey): PublicKey[] | undefined;
}

async function readBook(program: anchor.Program): Promise<Book> {
  const oracle = new anchor.Program(loadIdl("vanna_oracle"), program.provider);
  const [configs, book] = await Promise.all([
    (program.account as Record<string, { all(): Promise<{ publicKey: PublicKey; account: any }[]> }>).assetConfig.all(),
    (oracle.account as Record<string, { fetchNullable(a: PublicKey): Promise<any> }>).priceBook.fetchNullable(priceBookPda()),
  ]);
  const assets = new Map<number, ChainAsset>();
  for (const { publicKey, account } of configs) {
    assets.set(account.assetIndex, { index: account.assetIndex, assetConfig: publicKey, mint: account.mint, tokenProgram: account.tokenProgram, decimals: account.decimals });
  }
  const prices = new Map<string, PublicKey[]>();
  const sources = book ? book.sources.slice(0, book.count) : [];
  for (const source of sources) {
    const c = source.config;
    const keys: PublicKey[] = [c.scopePrices, c.pythPrice, c.pythFactor, c.receiptAccount];
    prices.set(source.mint.toBase58(), keys.filter((key) => !key.equals(PublicKey.default)));
  }
  // A Kamino receipt (kind 2) is priced through its reserve's liquidity token, so it also needs that token's accounts.
  const receipts = sources.filter((source: any) => source.kind === 2);
  const reserves = await program.provider.connection.getMultipleAccountsInfo(receipts.map((source: any) => source.config.receiptAccount));
  receipts.forEach((source: any, n: number) => {
    const reserve = reserves[n];
    if (!reserve) return;
    const liquidityMint = new PublicKey(reserve.data.subarray(KAMINO_RESERVE_LIQUIDITY_MINT, KAMINO_RESERVE_LIQUIDITY_MINT + 32));
    const own = prices.get(source.mint.toBase58()) ?? [];
    prices.set(source.mint.toBase58(), [...own, ...(prices.get(liquidityMint.toBase58()) ?? [])]);
  });
  return {
    asset(index) {
      const found = assets.get(index);
      if (!found) throw new Error(`asset index ${index} has no AssetConfig on chain`);
      return found;
    },
    priceAccounts: (mint) => prices.get(mint.toBase58()),
  };
}

function priced(book: Book, asset: ChainAsset): PublicKey[] {
  const accounts = book.priceAccounts(asset.mint);
  if (!accounts) throw new Error(`${asset.mint.toBase58()} (asset index ${asset.index}) has no price source in the oracle's price book`);
  return accounts;
}

function activeDebts(account: MarginAccountData): number[] {
  return account.debtAssetIndexes.filter((index) => index !== EMPTY_ASSET_INDEX);
}

function amountOf(info: AccountInfo<Buffer> | null): bigint {
  return info && info.data.length >= 72 ? info.data.readBigUInt64LE(64) : 0n;
}

export interface RemainingOptions {
  excludeToken?: PositionKey;
  excludeDebt?: AssetKey;
  priced?: PositionKey[];
  writable?: PositionKey[];
  validator?: AccountMeta[];
}

export const ALL_TOKENS = 255;

export async function ownerAccounts(program: anchor.Program, margin: PublicKey, opts: RemainingOptions = {}): Promise<{ metas: AccountMeta[]; tokens: number }> {
  return remainingAccounts(program, margin, opts, true);
}

function mintOf(key: PositionKey): PublicKey {
  const found = positionAssets().find((asset) => asset.key === key);
  if (!found) throw new Error(`unknown position "${key}"`);
  return found.mint;
}

const readonly = (pubkey: PublicKey): AccountMeta => ({ pubkey, isWritable: false, isSigner: false });
const writable = (pubkey: PublicKey): AccountMeta => ({ pubkey, isWritable: true, isSigner: false });

/**
 * An owner instruction's positions (`Tokens::Listed` when `heldOnly`): the allowed tokens whose vaults hold a
 * balance (or that the instruction prices or writes), then the debts, then the oracle segment.
 */
async function remainingAccounts(
  program: anchor.Program,
  margin: PublicKey,
  opts: RemainingOptions,
  heldOnly: boolean,
): Promise<{ metas: AccountMeta[]; tokens: number }> {
  const [marginAccount, config, book] = await Promise.all([fetchMargin(program, margin), fetchProtocolConfig(program), readBook(program)]);
  const allowed = config.allowedTokens.filter((index) => index !== EMPTY_ASSET_INDEX).map((index) => book.asset(index));
  const debts = activeDebts(marginAccount).map((index) => book.asset(index));
  const writableMints = (opts.writable ?? []).map(mintOf);
  const kept = [...(opts.priced ?? []), ...(opts.writable ?? [])].map(mintOf);
  const excludedToken = opts.excludeToken ? mintOf(opts.excludeToken) : null;
  const excludedDebt = opts.excludeDebt ? mintOf(opts.excludeDebt) : null;
  const vaults = await program.provider.connection.getMultipleAccountsInfo(allowed.map((asset) => ata(margin, asset.mint, asset.tokenProgram)));
  const tokens = allowed.filter((asset, k) => !heldOnly || amountOf(vaults[k]) > 0n || kept.some((mint) => mint.equals(asset.mint)));

  const metas: AccountMeta[] = [];
  // A priced position the margin does not hold yet (a swap's output, a borrow's token) still needs its price.
  const oracles: PublicKey[] = (opts.priced ?? []).flatMap((key) => book.priceAccounts(mintOf(key)) ?? []);
  let listed = 0;
  for (const asset of tokens) {
    oracles.push(...priced(book, asset));
    if (excludedToken?.equals(asset.mint)) continue;
    const vault = ata(margin, asset.mint, asset.tokenProgram);
    metas.push(readonly(asset.assetConfig), writableMints.some((mint) => mint.equals(asset.mint)) ? writable(vault) : readonly(vault));
    listed += 1;
  }
  for (const asset of debts) {
    oracles.push(...priced(book, asset));
    if (excludedDebt?.equals(asset.mint)) continue;
    const [reserve] = reservePda(asset.mint);
    metas.push(readonly(asset.assetConfig), readonly(reserve), readonly(debtPositionPda(margin, reserve)[0]));
  }
  return { metas: [...metas, ...oracleSegment(unique(oracles)), ...(opts.validator ?? [])], tokens: heldOnly ? listed : ALL_TOKENS };
}

function unique(keys: PublicKey[]): PublicKey[] {
  return keys.filter((key, i) => keys.findIndex((other) => other.equals(key)) === i);
}

/**
 * The positions a liquidation passes (`Tokens::Held`), in the program's order: the tokens the margin holds
 * (allow-list order), then the active debts, whose reserves and positions are writable.
 */
async function heldPositions(program: anchor.Program, margin: PublicKey) {
  const [marginAccount, config, book] = await Promise.all([fetchMargin(program, margin), fetchProtocolConfig(program), readBook(program)]);
  const counts = heldTokens(marginAccount);
  const tokens = config.allowedTokens.filter((index) => index !== EMPTY_ASSET_INDEX && counts(index)).map((index) => book.asset(index));
  const debts = activeDebts(marginAccount).map((index) => book.asset(index));
  const vaults = tokens.map((asset) => ata(margin, asset.mint, asset.tokenProgram));
  const debtGroups = debts.flatMap((asset) => {
    const [reserve] = reservePda(asset.mint);
    return [readonly(asset.assetConfig), writable(reserve), writable(debtPositionPda(margin, reserve)[0])];
  });
  const oracles = unique([...tokens, ...debts].flatMap((asset) => priced(book, asset)));
  return { config, book, tokens, debts, vaults, debtGroups, oracles };
}

/**
 * What `user_deposit_collateral` reads when a token joins a margin that owes something: the held positions, as a
 * close-out lists them, then the oracle segment with the joining token's prices. None when the margin owes nothing or
 * already holds the token: no check runs then.
 */
export async function depositAccounts(program: anchor.Program, margin: PublicKey, mint: PublicKey): Promise<AccountMeta[]> {
  const { book, tokens, debts, vaults, oracles } = await heldPositions(program, margin);
  if (debts.length === 0 || tokens.some((asset) => asset.mint.equals(mint))) return [];
  const groups = tokens.flatMap((asset, k) => [readonly(asset.assetConfig), readonly(vaults[k])]);
  const debtGroups = debts.flatMap((asset) => {
    const [reserve] = reservePda(asset.mint);
    return [readonly(asset.assetConfig), readonly(reserve), readonly(debtPositionPda(margin, reserve)[0])];
  });
  const prices = unique([...oracles, ...(book.priceAccounts(mint) ?? [])]);
  return [...groups, ...debtGroups, ...oracleSegment(prices)];
}

export interface CloseOutAccounts {
  /** The margin's positions, each token vault, reserve and debt position writable. */
  groups: AccountMeta[];
  /** What the close-out looks up by address; its length is `settlement_len`. */
  settlement: AccountMeta[];
  /** The oracle program, the price book, then every price account the positions need. */
  oracles: AccountMeta[];
  /** The liquidator's token account for every token it receives or repays, created if missing. */
  createAccounts: TransactionInstruction[];
  seized: ChainAsset[];
  debts: ChainAsset[];
}

/**
 * Everything `public_liquidate` (the close-out) needs, as the Rust tests' `close_out_groups` / `close_out_accounts` /
 * `close_out_ixs` build it: the held positions; then, each once, every seized token's mint, token program and the
 * liquidator's account for it, every debt's mint, token program, the liquidator's account and the reserve's
 * liquidity vault, and the treasury's account for the first debt's mint (passed even when it does not exist: the
 * fee is then skipped); then the oracle segment.
 */
export async function buildCloseOutAccounts(program: anchor.Program, margin: PublicKey, liquidator: PublicKey): Promise<CloseOutAccounts> {
  const conn = program.provider.connection;
  const { tokens, debts, vaults, debtGroups, oracles } = await heldPositions(program, margin);
  if (debts.length === 0) throw new Error("the margin has no debt to liquidate");
  const [vaultInfos, reserves] = await Promise.all([
    conn.getMultipleAccountsInfo(vaults),
    Promise.all(debts.map((asset) => (program.account as any).reserve.fetch(reservePda(asset.mint)[0]))),
  ]);

  const groups = [...tokens.flatMap((asset, k) => [readonly(asset.assetConfig), writable(vaults[k])]), ...debtGroups];
  const settlement: AccountMeta[] = [];
  const add = (meta: AccountMeta) => {
    if (!settlement.some((m) => m.pubkey.equals(meta.pubkey))) settlement.push(meta);
  };
  const liquidatorAccount = (asset: ChainAsset) => ata(liquidator, asset.mint, asset.tokenProgram);
  const seized = tokens.filter((_, k) => amountOf(vaultInfos[k]) > 0n);
  for (const asset of seized) {
    add(readonly(asset.mint));
    add(readonly(asset.tokenProgram));
    add(writable(liquidatorAccount(asset)));
  }
  debts.forEach((asset, k) => {
    add(readonly(asset.mint));
    add(readonly(asset.tokenProgram));
    add(writable(liquidatorAccount(asset)));
    add(writable(reserves[k].liquidityVault));
  });

  const receivers = [...seized, ...debts].filter((asset, i, all) => all.findIndex((other) => other.mint.equals(asset.mint)) === i);
  const createAccounts = receivers.map((asset) =>
    createAssociatedTokenAccountIdempotentInstruction(liquidator, liquidatorAccount(asset), liquidator, asset.mint, asset.tokenProgram),
  );
  return { groups, settlement, oracles: oracleSegment(oracles), createAccounts, seized, debts };
}

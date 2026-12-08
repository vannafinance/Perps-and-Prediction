#!/usr/bin/env node
/**
 * A gamma vault's shares as Vanna margin collateral, end to end on Vanna's hosted fork, with real contract calls: the
 * credit layer, oracle and validator the fork runs (built from the `vanna-credit-layer` repo, with the gamma pricing
 * in its oracle and the gamma rules in its validator's rule book), the vault program and Phoenix as `hosted.ts` uses
 * them.
 *
 *   check          what the run needs, read only: the share registered as collateral, the oracle's price for it, the
 *                  vault program's integration and its rule book
 *   run [usdc]     the whole flow (default 100 USDC), each step simulated before it is sent:
 *                    1. a test wallet (live-test/keys/margin-user[-SYMBOL].json) funded by the admin
 *                    2. its margin, and the USDC in as collateral
 *                    3. `gamma_deposit` through `margin_execute`: the margin's USDC for shares, in the margin
 *                    4. a borrow past the shares' LTV, refused; then one within it, against the shares alone
 *                    5. the repay (a 1 USDC top-up pays the interest)
 *                    6. `gamma_withdraw` through `margin_execute`: the shares for USDC, in the margin
 *                    7. the USDC back to the wallet
 *   report         the test margin: its USDC, its shares and their price, its debt
 *
 * Environment: KEEPER_KEYPAIR (the admin's key file: it funds the test wallet; required for `run`), KEEPER_RPC_URL
 * (default the hosted fork), CREDIT_REPO (default ../vanna-credit-layer: the credit layer's IDL, and the oracle's
 * account lists from its scripts), GAMMA_SYMBOL (ETH or BTC, default ETH; SOL's shares are not registered: the
 * fork's 24 token slots are full).
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, createAssociatedTokenAccountIdempotentInstruction, createTransferCheckedInstruction, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import {
  AccountMeta,
  ComputeBudgetProgram,
  Connection,
  Keypair,
  LAMPORTS_PER_SOL,
  PublicKey,
  SystemProgram,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { core, remaining } from "../bot/src/actions";
import { programError, RpcChain } from "../bot/src/io";
import { fetchTraderIndex, TraderIndex } from "../bot/src/phoenix";
import { configPda, gammaVaultPda, loadKeypair, OPTIONS_NAME, programAs, ROOT, VAULT_NAME, VAULT_PROGRAM } from "../bot/src/programs";
import { readVault, VaultState } from "../bot/src/state";

const RPC = process.env.KEEPER_RPC_URL ?? "https://rpc-devnet.solana.vanna.finance";
const HERE = path.join(ROOT, "live-test");
const CREDIT = path.resolve(process.env.CREDIT_REPO ?? path.join(ROOT, "..", "vanna-credit-layer"));
const ASSETS = {
  ETH: new PublicKey("7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs"),
  BTC: new PublicKey("cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij"),
};
const SYMBOL = (process.env.GAMMA_SYMBOL ?? "ETH").toUpperCase() as keyof typeof ASSETS;
if (!(SYMBOL in ASSETS)) throw new Error(`GAMMA_SYMBOL must be ETH or BTC, not ${SYMBOL}: SOL's shares are not Vanna collateral on the fork`);
const GAMMA_VAULT = gammaVaultPda(VAULT_PROGRAM, ASSETS[SYMBOL]);
const perSymbol = (dir: string, name: string, ext: string) => path.join(dir, SYMBOL === "ETH" ? `${name}.${ext}` : `${name}-${SYMBOL}.${ext}`);
const WALLET_FILE = perSymbol(path.join(HERE, "keys"), "margin-user", "json");
// The wallet's own lookup table: `margin_execute` names the vault call's ~35 accounts and the oracle's.
const WALLET_STATE = perSymbol(path.join(HERE, "keys"), "margin-user-state", "json");
const LEDGER = perSymbol(HERE, "margin-ledger", "json");

/* THE CREDIT LAYER, AS THE FORK RUNS IT */

const creditIdl = JSON.parse(fs.readFileSync(path.join(CREDIT, "target", "idl", "vanna_credit_layer.json"), "utf8"));
const oracleIdl = JSON.parse(fs.readFileSync(path.join(CREDIT, "target", "idl", "vanna_oracle.json"), "utf8"));
const CREDIT_LAYER = new PublicKey(creditIdl.address);
const ORACLE = new PublicKey(oracleIdl.address);
const VALIDATOR = new PublicKey("6fND3vhtstp486iE6rsSNVUox3kcjNNRsSLAN7ZPs7th");
const GET_PRICE = Buffer.from(oracleIdl.instructions.find((i: any) => i.name === "get_price").discriminator);
const enc = (s: string) => Buffer.from(s, "utf8");
const pda = (program: PublicKey, ...seeds: Buffer[]) => PublicKey.findProgramAddressSync(seeds, program)[0];
const protocolPda = pda(CREDIT_LAYER, enc("protocol"));
const assetPda = (mint: PublicKey) => pda(CREDIT_LAYER, enc("asset"), mint.toBuffer());
const reservePda = (mint: PublicKey) => pda(CREDIT_LAYER, enc("reserve"), mint.toBuffer());
const marginPda = (authority: PublicKey) => pda(CREDIT_LAYER, enc("margin"), authority.toBuffer());
const debtPda = (margin: PublicKey, reserve: PublicKey) => pda(CREDIT_LAYER, enc("debt"), margin.toBuffer(), reserve.toBuffer());
const integrationPda = (program: PublicKey) => pda(CREDIT_LAYER, enc("integration"), program.toBuffer());
const eventAuthority = pda(CREDIT_LAYER, enc("__event_authority"));
const priceBookPda = pda(ORACLE, enc("price_book"));
const ruleBookPda = (program: PublicKey) => pda(VALIDATOR, enc("rules"), program.toBuffer());
const EMPTY_ASSET_INDEX = 65535;
const U128_MAX = (1n << 128n) - 1n;
/** The oracle's USD values have 9 decimals (`USD_VALUE_DECIMALS`). */
const USD_VALUE_DECIMALS = 9;
/** What the run keeps on the side to pay the borrow's interest at the repay. */
const INTEREST_TOP_UP = 1_000_000n;

/**
 * The oracle's account list for a vault share, from the credit layer repo's own scripts (`scripts/src/gamma.ts`, what
 * its deploy script and the app use), so the run checks that list too. Its modules load their own `@solana/web3.js`:
 * they get their own connection, and their keys come back as this script's.
 */
async function vaultPriceAccounts(vault: PublicKey): Promise<PublicKey[]> {
  const scripts = path.join(CREDIT, "scripts");
  const web3 = require(require.resolve("@solana/web3.js", { paths: [scripts] }));
  const gamma = require(path.join(scripts, "src", "gamma.ts"));
  const basis = require(path.join(scripts, "src", "basis.ts"));
  if (basis.BASIS.toBase58() !== VAULT_PROGRAM.toBase58()) fail(`the credit layer scripts' vault program ${basis.BASIS.toBase58()} is not ${VAULT_PROGRAM.toBase58()}`);
  const keys: { toBase58(): string }[] = await gamma.vaultPriceAccounts(new web3.Connection(RPC, "confirmed"), new web3.PublicKey(vault.toBase58()));
  return keys.map((k) => new PublicKey(k.toBase58()));
}

const BN = (value: bigint | number) => new anchor.BN(value.toString());
const usd = (micro: bigint | number) => `$${(Number(micro) / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 })}`;
const usdValue = (value: bigint) => `$${(Number(value) / 10 ** USD_VALUE_DECIMALS).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 })}`;
const key = (d: Buffer, at: number) => new PublicKey(d.subarray(at, at + 32));
const unique = (keys: PublicKey[]) => keys.filter((k, i) => keys.findIndex((o) => o.equals(k)) === i);
const readonly = (pubkey: PublicKey): AccountMeta => ({ pubkey, isSigner: false, isWritable: false });

function fail(message: string): never {
  throw new Error(message);
}

/* WHAT THE RUN READS */

interface Ctx {
  conn: Connection;
  index: TraderIndex;
  /** Pays the simulations: the vault program's keeper, which the fork funds. */
  payer: PublicKey;
  admin?: Keypair;
}

async function context(needsAdmin: boolean): Promise<Ctx> {
  const conn = new Connection(RPC, "confirmed");
  const admin = process.env.KEEPER_KEYPAIR ? loadKeypair(process.env.KEEPER_KEYPAIR) : undefined;
  if (needsAdmin && !admin) fail("set KEEPER_KEYPAIR to the admin's key file: it funds the test wallet");
  const vaultConfig = await (programAs(conn, admin ?? Keypair.generate(), VAULT_NAME).account as any).config.fetch(configPda(VAULT_PROGRAM));
  return { conn, index: await fetchTraderIndex(), payer: admin?.publicKey ?? (vaultConfig.keeper as PublicKey), admin };
}

async function read(c: Ctx): Promise<VaultState> {
  const signer = c.admin ?? Keypair.generate();
  const programs = { vault: programAs(c.conn, signer, VAULT_NAME), options: programAs(c.conn, signer, OPTIONS_NAME) };
  return readVault({ io: new RpcChain(c.conn, 0, undefined, false), programs, payer: signer, index: c.index, symbol: SYMBOL, currency: SYMBOL, assetMint: ASSETS[SYMBOL] });
}

function credit(conn: Connection, wallet: Keypair): anchor.Program {
  return new anchor.Program(creditIdl, new anchor.AnchorProvider(conn, new anchor.Wallet(wallet), { commitment: "confirmed" }));
}

/** A price source in the oracle's price book, with every account its price reads. */
interface Source {
  mint: PublicKey;
  decimals: number;
  receipt: PublicKey;
  receiptProgram: PublicKey;
  accounts: PublicKey[];
}

/** The price book's source for `mint`: its entries (mint, decimals, config) from byte 12, 220 bytes each. */
async function priceSource(conn: Connection, mint: PublicKey): Promise<Source> {
  const book = await conn.getAccountInfo(priceBookPda);
  if (!book || !book.owner.equals(ORACLE)) fail("the oracle's price book is not open");
  const d = book.data;
  for (let i = 0; i < d[9]; i++) {
    const at = 12 + 220 * i;
    if (!key(d, at).equals(mint)) continue;
    const c = at + 36;
    const listed = [c, c + 48, c + 80, c + 112].map((o) => key(d, o)).filter((k) => !k.equals(PublicKey.default));
    const receipt = key(d, c + 112);
    const receiptProgram = key(d, c + 144);
    const extra = receiptProgram.equals(VAULT_PROGRAM) ? await vaultPriceAccounts(receipt) : [];
    return { mint, decimals: d[at + 32], receipt, receiptProgram, accounts: unique([...listed, ...extra]) };
  }
  fail(`the oracle's price book has no source for ${mint.toBase58()}`);
}

interface Price {
  value: bigint;
  borrowValue: bigint;
  checks: number;
}

/** The oracle's `get_price` for `amount` of each source, simulated: what the credit layer would read. */
async function prices(c: Ctx, queries: { source: Source; amount: bigint }[]): Promise<Price[]> {
  const data = Buffer.alloc(12 + 73 * queries.length);
  GET_PRICE.copy(data, 0);
  data.writeUInt32LE(queries.length, 8);
  queries.forEach((q, i) => {
    const at = 12 + 73 * i;
    q.source.mint.toBuffer().copy(data, at);
    data.writeBigUInt64LE(q.amount, at + 32);
  });
  const accounts = unique([priceBookPda, ...queries.flatMap((q) => q.source.accounts)]);
  const ix = new TransactionInstruction({ programId: ORACLE, keys: accounts.map(readonly), data });
  const { blockhash } = await c.conn.getLatestBlockhash("confirmed");
  const message = new TransactionMessage({ payerKey: c.payer, recentBlockhash: blockhash, instructions: [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }), ix] });
  const sim = await c.conn.simulateTransaction(new VersionedTransaction(message.compileToV0Message()), { sigVerify: false, replaceRecentBlockhash: true });
  if (sim.value.err) {
    const why = (sim.value.logs ?? []).find((l) => /Error|failed/.test(l)) ?? JSON.stringify(sim.value.err);
    fail(`the oracle refused the price: ${why}`);
  }
  const ret = Buffer.from(sim.value.returnData!.data[0], "base64");
  const u128 = (o: number) => ret.readBigUInt64LE(o) + (ret.readBigUInt64LE(o + 8) << 64n);
  return queries.map((_, i) => {
    const at = 4 + 34 * i;
    return { value: u128(at), borrowValue: u128(at + 16), checks: ret[at + 32] };
  });
}

interface Setup {
  st: VaultState;
  usdcMint: PublicKey;
  shareMint: PublicKey;
  usdcAsset: any;
  shareAsset: any;
  usdcSource: Source;
  shareSource: Source;
  /** The two token groups' order: the protocol's allow list. */
  allowed: number[];
}

/** Everything the run needs on the fork, checked; with what it found printed. */
async function preflight(c: Ctx): Promise<Setup> {
  const st = await read(c);
  const program = credit(c.conn, Keypair.generate());
  const accounts = program.account as any;
  const usdcMint = st.config.usdcMint;
  const shareMint = st.vault.shareMint;
  const [protocol, usdcAsset, shareAsset, integration] = await Promise.all([
    accounts.protocolConfig.fetch(protocolPda),
    accounts.assetConfig.fetchNullable(assetPda(usdcMint)),
    accounts.assetConfig.fetchNullable(assetPda(shareMint)),
    accounts.integration.fetchNullable(integrationPda(VAULT_PROGRAM)),
  ]);
  const allowed: number[] = (protocol.allowedTokens as number[]).filter((i) => i !== EMPTY_ASSET_INDEX);
  if (!usdcAsset) fail("USDC is not registered in the credit layer");
  if (!shareAsset) fail(`the ${SYMBOL} gamma share ${shareMint.toBase58()} is not registered: the credit layer repo's \`deploy.ts apply\` registers it`);
  if (!shareAsset.collateralEnabled || !allowed.includes(shareAsset.assetIndex)) fail(`the ${SYMBOL} gamma share is registered (index ${shareAsset.assetIndex}) but not an allowed collateral`);
  if (!usdcAsset.borrowEnabled) fail("USDC is not borrowable");
  if (!integration?.enabled) fail(`the vault program ${VAULT_PROGRAM.toBase58()} is not an enabled integration of the credit layer`);
  if (!integration.validator.equals(VALIDATOR)) fail(`the vault program's integration names validator ${integration.validator.toBase58()}, not ${VALIDATOR.toBase58()}`);
  if (!(await c.conn.getAccountInfo(ruleBookPda(VAULT_PROGRAM)))) fail("the validator has no rule book for the vault program");
  const [usdcSource, shareSource] = await Promise.all([priceSource(c.conn, usdcMint), priceSource(c.conn, shareMint)]);
  if (!shareSource.receipt.equals(GAMMA_VAULT) || !shareSource.receiptProgram.equals(VAULT_PROGRAM)) {
    fail(`the share's price source is not the ${SYMBOL} gamma vault: receipt ${shareSource.receipt.toBase58()} of ${shareSource.receiptProgram.toBase58()}`);
  }
  const [share] = await prices(c, [{ source: shareSource, amount: 10n ** BigInt(shareSource.decimals) }]);
  if (share.value === 0n) fail("the oracle prices the share at 0: the fork's oracle does not have the gamma pricing yet");
  console.log(
    JSON.stringify(
      {
        rpc: RPC,
        vault: { symbol: SYMBOL, address: GAMMA_VAULT.toBase58(), shareMint: shareMint.toBase58(), supply: st.supply.toString(), idleUsdc: usd(st.idle) },
        share: { assetIndex: shareAsset.assetIndex, ltvBps: shareAsset.ltvBps, liquidationThresholdBps: shareAsset.liquidationThresholdBps, oneShare: usdValue(share.value), checks: share.checks, oracleAccounts: shareSource.accounts.length },
        usdc: { assetIndex: usdcAsset.assetIndex, oracleAccounts: usdcSource.accounts.length },
        protocol: { allowedTokens: allowed.length, maxTokensPerMargin: protocol.maxTokensPerMargin, healthLineBps: protocol.healthLineBps },
        integration: { program: VAULT_PROGRAM.toBase58(), validator: integration.validator.toBase58(), ruleBook: ruleBookPda(VAULT_PROGRAM).toBase58() },
      },
      null,
      2,
    ),
  );
  return { st, usdcMint, shareMint, usdcAsset, shareAsset, usdcSource, shareSource, allowed };
}

/* THE TEST WALLET AND ITS MARGIN */

function wallet(): Keypair {
  if (!fs.existsSync(WALLET_FILE)) {
    fs.mkdirSync(path.dirname(WALLET_FILE), { recursive: true });
    fs.writeFileSync(WALLET_FILE, JSON.stringify([...Keypair.generate().secretKey]), { mode: 0o600 });
  }
  return loadKeypair(WALLET_FILE);
}

/** The wallet's transactions, through a lookup table of its own. */
function walletChain(c: Ctx): RpcChain {
  const state = fs.existsSync(WALLET_STATE) ? JSON.parse(fs.readFileSync(WALLET_STATE, "utf8")) : {};
  return new RpcChain(c.conn, 0, state.lookupTable ? new PublicKey(state.lookupTable) : undefined, true, (address) => fs.writeFileSync(WALLET_STATE, JSON.stringify({ lookupTable: address.toBase58() })));
}

type Ledger = { wallet: string; margin: string; symbol: string; events: { at: string; step: string; signature?: string; detail?: unknown }[] };
const readLedger = (w: PublicKey): Ledger =>
  fs.existsSync(LEDGER) ? JSON.parse(fs.readFileSync(LEDGER, "utf8")) : { wallet: w.toBase58(), margin: marginPda(w).toBase58(), symbol: SYMBOL, events: [] };

async function balance(conn: Connection, account: PublicKey): Promise<bigint> {
  return conn
    .getTokenAccountBalance(account)
    .then((b) => BigInt(b.value.amount))
    .catch(() => 0n);
}

interface Holdings {
  walletUsdc: bigint;
  marginUsdc: bigint;
  shares: bigint;
  debt: bigint;
}

async function holdings(c: Ctx, s: Setup, w: PublicKey): Promise<Holdings> {
  const margin = marginPda(w);
  const reserve = reservePda(s.usdcMint);
  const program = credit(c.conn, Keypair.generate());
  const [walletUsdc, marginUsdc, shares, position, reserveAccount] = await Promise.all([
    balance(c.conn, getAssociatedTokenAddressSync(s.usdcMint, w)),
    balance(c.conn, getAssociatedTokenAddressSync(s.usdcMint, margin, true)),
    balance(c.conn, getAssociatedTokenAddressSync(s.shareMint, margin, true)),
    (program.account as any).debtPosition.fetchNullable(debtPda(margin, reserve)),
    (program.account as any).reserve.fetch(reserve),
  ]);
  const borrowShares = position ? BigInt(position.borrowShares.toString()) : 0n;
  const totalShares = BigInt(reserveAccount.totalBorrowShares.toString());
  const totalAssets = BigInt(reserveAccount.totalBorrowAssets.toString());
  const debt = borrowShares === 0n || totalShares === 0n ? 0n : (borrowShares * totalAssets + totalShares - 1n) / totalShares;
  return { walletUsdc, marginUsdc, shares, debt };
}

function show(h: Holdings, share?: Price): string {
  const value = share ? `, worth ${usdValue(share.value)}` : "";
  return `wallet USDC ${usd(h.walletUsdc)}; margin USDC ${usd(h.marginUsdc)}, shares ${Number(h.shares) / 1e6}${value}, debt ${usd(h.debt)}`;
}

/* THE ACCOUNTS THE CREDIT LAYER'S HEALTH CHECKS READ */

/** A margin's account of a token, after its asset config: `COLLATERAL_GROUP_LEN` accounts. */
function tokenGroups(s: Setup, margin: PublicKey, mints: PublicKey[]): AccountMeta[] {
  const byIndex = new Map<number, PublicKey>();
  for (const mint of mints) {
    const asset = mint.equals(s.usdcMint) ? s.usdcAsset : mint.equals(s.shareMint) ? s.shareAsset : fail(`no asset for ${mint.toBase58()}`);
    byIndex.set(asset.assetIndex, mint);
  }
  // Listed tokens go in the allow list's order (`Tokens::Listed`).
  return s.allowed
    .filter((i) => byIndex.has(i))
    .flatMap((i) => {
      const mint = byIndex.get(i)!;
      return [readonly(assetPda(mint)), readonly(getAssociatedTokenAddressSync(mint, margin, true))];
    });
}

/** The oracle, its price book and every account the two prices read: one agent segment. */
function oracleSegment(s: Setup): AccountMeta[] {
  return [ORACLE, priceBookPda, ...unique([...s.usdcSource.accounts, ...s.shareSource.accounts])].map(readonly);
}

/** The vault program's call through `margin_execute`, the margin as its user. */
async function executeIx(c: Ctx, s: Setup, w: Keypair, call: TransactionInstruction): Promise<TransactionInstruction> {
  const margin = marginPda(w.publicKey);
  const callAccounts = call.keys.map((m) => ({ pubkey: m.pubkey, isSigner: false, isWritable: m.isWritable }));
  const validator = [VALIDATOR, ruleBookPda(VAULT_PROGRAM)].map(readonly);
  return credit(c.conn, w)
    .methods.marginExecute(call.data, callAccounts.length, 2)
    .accountsPartial({
      authority: w.publicKey,
      protocolConfig: protocolPda,
      marginAccount: margin,
      integration: integrationPda(VAULT_PROGRAM),
      targetProgram: VAULT_PROGRAM,
      validator: VALIDATOR,
      venueAsset: null,
      eventAuthority,
      program: CREDIT_LAYER,
    } as any)
    .remainingAccounts([...callAccounts, ...tokenGroups(s, margin, [s.usdcMint, s.shareMint]), ...oracleSegment(s), ...validator])
    .instruction();
}

/** `gamma_deposit` or `gamma_withdraw` for the margin: its USDC account pays or is paid, its share account the same. */
async function vaultCall(c: Ctx, s: Setup, w: Keypair, what: "deposit" | "withdraw", amount: bigint): Promise<TransactionInstruction> {
  const st = await read(c);
  const margin = marginPda(w.publicKey);
  const vault = programAs(c.conn, w, VAULT_NAME);
  const gti = c.index.globalTraderIndex.length;
  const atb = c.index.activeTraderBuffer.length;
  const userShares = getAssociatedTokenAddressSync(s.shareMint, margin, true);
  const userUsdc = getAssociatedTokenAddressSync(s.usdcMint, margin, true);
  const common = { user: margin, core: core(VAULT_PROGRAM, st), userShares, userUsdc, tokenProgram: TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId };
  const method =
    what === "deposit"
      ? vault.methods.gammaDeposit(gti, atb, BN(amount), BN(0)).accountsPartial({ ...common, associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID } as any)
      : vault.methods.gammaWithdraw(gti, atb, BN(amount), BN(0)).accountsPartial(common as any);
  return method.remainingAccounts(remaining(c.index, st)).instruction();
}

/** A step: simulated, then sent; a refusal stops the run with the program's error and its last logs. */
async function step(c: Ctx, w: Keypair, name: string, ixs: TransactionInstruction[], detail?: unknown): Promise<string> {
  const chain = walletChain(c);
  const sim = await chain.simulate(ixs, w);
  if (!sim.ok) fail(`${name} refused: ${programError(sim)}\n${sim.logs.slice(-12).join("\n")}`);
  const signature = await chain.send(ixs, w);
  const ledger = readLedger(w.publicKey);
  ledger.events.push({ at: new Date().toISOString(), step: name, signature, detail });
  fs.writeFileSync(LEDGER, JSON.stringify(ledger, null, 2));
  return signature;
}

/** A step that must be refused: simulated only. */
async function refused(c: Ctx, w: Keypair, name: string, ixs: TransactionInstruction[]): Promise<string> {
  const sim = await walletChain(c).simulate(ixs, w);
  if (sim.ok) fail(`${name} went through: the credit layer should have refused it`);
  return programError(sim);
}

/* THE RUN */

async function run(usdc: bigint): Promise<void> {
  const c = await context(true);
  const s = await preflight(c);
  const w = wallet();
  const margin = marginPda(w.publicKey);
  const program = credit(c.conn, w);
  console.log(`\ntest wallet ${w.publicKey.toBase58()} (key in ${path.relative(ROOT, WALLET_FILE)}), margin ${margin.toBase58()}`);

  // 1. SOL and USDC from the admin, as much as the run lacks.
  const admin = c.admin!;
  const walletUsdc = getAssociatedTokenAddressSync(s.usdcMint, w.publicKey);
  const need = usdc + INTEREST_TOP_UP;
  const [lamports, held] = await Promise.all([c.conn.getBalance(w.publicKey), balance(c.conn, walletUsdc)]);
  const funding: TransactionInstruction[] = [];
  if (lamports < 0.5 * LAMPORTS_PER_SOL) funding.push(SystemProgram.transfer({ fromPubkey: admin.publicKey, toPubkey: w.publicKey, lamports: LAMPORTS_PER_SOL }));
  if (held < need) {
    funding.push(
      createAssociatedTokenAccountIdempotentInstruction(admin.publicKey, walletUsdc, w.publicKey, s.usdcMint),
      createTransferCheckedInstruction(getAssociatedTokenAddressSync(s.usdcMint, admin.publicKey), s.usdcMint, walletUsdc, admin.publicKey, need - held, 6),
    );
  }
  if (funding.length > 0) {
    const signature = await new RpcChain(c.conn, 0, undefined, true).send(funding, admin);
    console.log(`1. funded by the admin: ${signature}`);
  } else console.log("1. the wallet already has its SOL and USDC");

  // 2. The margin, the USDC in, and the margin's share account (the vault call's `user_shares`, made beforehand: the
  //    margin cannot pay for it inside the call).
  if (!(await c.conn.getAccountInfo(margin))) {
    const ix = await program.methods.userCreateMargin().accountsPartial({ authority: w.publicKey, payer: w.publicKey, marginAccount: margin, systemProgram: SystemProgram.programId } as any).instruction();
    console.log(`2. margin created: ${await step(c, w, "user_create_margin", [ix])}`);
  }
  const deposit = await program.methods
    .userDepositCollateral(BN(usdc))
    .accountsPartial({
      authority: w.publicKey,
      protocolConfig: protocolPda,
      marginAccount: margin,
      assetConfig: assetPda(s.usdcMint),
      mint: s.usdcMint,
      sourceTokenAccount: walletUsdc,
      marginVault: getAssociatedTokenAddressSync(s.usdcMint, margin, true),
      tokenProgram: TOKEN_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    } as any)
    .instruction();
  const shareAccount = createAssociatedTokenAccountIdempotentInstruction(w.publicKey, getAssociatedTokenAddressSync(s.shareMint, margin, true), margin, s.shareMint);
  console.log(`2. ${usd(usdc)} USDC in as collateral: ${await step(c, w, "user_deposit_collateral", [deposit, shareAccount], { usdc: usdc.toString() })}`);
  const before = await holdings(c, s, w.publicKey);
  console.log(`   ${show(before)}`);

  // 3. The margin's USDC for shares, through the credit layer and its validator.
  const marginUsdc = before.marginUsdc;
  const depositCall = await vaultCall(c, s, w, "deposit", marginUsdc);
  const signature3 = await step(c, w, "margin_execute gamma_deposit", [await executeIx(c, s, w, depositCall)], { usdc: marginUsdc.toString() });
  const afterDeposit = await holdings(c, s, w.publicKey);
  const [shareValue] = await prices(c, [{ source: s.shareSource, amount: afterDeposit.shares }]);
  console.log(`3. gamma_deposit through margin_execute: ${signature3}\n   ${show(afterDeposit, shareValue)}`);
  if (afterDeposit.shares === 0n) fail("the margin got no shares");

  // 4. A borrow past the shares' LTV is refused; one at half of it goes through, the shares the only collateral.
  const reserve = reservePda(s.usdcMint);
  // The pool's USDC is in the reserve's own liquidity vault (`Reserve::liquidity_vault`).
  const reserveVault: PublicKey = (await (program.account as any).reserve.fetch(reserve)).liquidityVault;
  const borrowIx = (assets: bigint) =>
    program.methods
      .userBorrow(BN(assets), BN(U128_MAX), 1)
      .accountsPartial({
        authority: w.publicKey,
        protocolConfig: protocolPda,
        marginAccount: margin,
        assetConfig: assetPda(s.usdcMint),
        reserve,
        debtPosition: debtPda(margin, reserve),
        mint: s.usdcMint,
        reserveVault,
        marginVault: getAssociatedTokenAddressSync(s.usdcMint, margin, true),
        tokenProgram: TOKEN_PROGRAM_ID,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      } as any)
      .remainingAccounts([...tokenGroups(s, margin, [s.shareMint]), ...oracleSegment(s)])
      .instruction();
  // The oracle's value has 9 decimals, USDC 6.
  const ltvMicro = (shareValue.value * BigInt(s.shareAsset.ltvBps)) / 10_000n / 10n ** BigInt(USD_VALUE_DECIMALS - 6);
  const tooMuch = (ltvMicro * 12n) / 10n;
  console.log(`4. a borrow of ${usd(tooMuch)} (120% of the shares' LTV, ${usd(ltvMicro)}) refused: ${await refused(c, w, "user_borrow past the LTV", [await borrowIx(tooMuch)])}`);
  const borrowed = ltvMicro / 2n;
  const signature4 = await step(c, w, "user_borrow", [await borrowIx(borrowed)], { usdc: borrowed.toString() });
  const afterBorrow = await holdings(c, s, w.publicKey);
  console.log(`   a borrow of ${usd(borrowed)} against the shares: ${signature4}\n   ${show(afterBorrow)}`);

  // 5. The repay, all of it: a 1 USDC top-up pays the interest; what is left stays in the margin until step 7.
  const topUp = await program.methods
    .userDepositCollateral(BN(INTEREST_TOP_UP))
    .accountsPartial({
      authority: w.publicKey,
      protocolConfig: protocolPda,
      marginAccount: margin,
      assetConfig: assetPda(s.usdcMint),
      mint: s.usdcMint,
      sourceTokenAccount: walletUsdc,
      marginVault: getAssociatedTokenAddressSync(s.usdcMint, margin, true),
      tokenProgram: TOKEN_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    } as any)
    .instruction();
  const repay = await program.methods
    .userRepayFromMargin(BN(afterBorrow.debt + INTEREST_TOP_UP), true)
    .accountsPartial({
      authority: w.publicKey,
      marginAccount: margin,
      assetConfig: assetPda(s.usdcMint),
      reserve,
      debtPosition: debtPda(margin, reserve),
      mint: s.usdcMint,
      marginVault: getAssociatedTokenAddressSync(s.usdcMint, margin, true),
      reserveVault,
      tokenProgram: TOKEN_PROGRAM_ID,
    } as any)
    .instruction();
  const signature5 = await step(c, w, "user_repay_from_margin", [topUp, repay]);
  const afterRepay = await holdings(c, s, w.publicKey);
  console.log(`5. repaid: ${signature5}\n   ${show(afterRepay)}`);
  if (afterRepay.debt !== 0n) fail(`the debt is ${usd(afterRepay.debt)} after the repay`);

  // 6. The shares back for USDC, through the credit layer and its validator.
  const withdrawCall = await vaultCall(c, s, w, "withdraw", afterRepay.shares);
  const signature6 = await step(c, w, "margin_execute gamma_withdraw", [await executeIx(c, s, w, withdrawCall)], { shares: afterRepay.shares.toString() });
  const afterWithdraw = await holdings(c, s, w.publicKey);
  console.log(`6. gamma_withdraw through margin_execute: ${signature6}\n   ${show(afterWithdraw)}`);

  // 7. The margin's USDC back to the wallet (no debt: no health check).
  const out = await program.methods
    .userWithdrawCollateral(BN(afterWithdraw.marginUsdc), BN(0), 0)
    .accountsPartial({
      authority: w.publicKey,
      protocolConfig: protocolPda,
      marginAccount: margin,
      assetConfig: assetPda(s.usdcMint),
      mint: s.usdcMint,
      destinationTokenAccount: walletUsdc,
      marginVault: getAssociatedTokenAddressSync(s.usdcMint, margin, true),
      tokenProgram: TOKEN_PROGRAM_ID,
    } as any)
    .instruction();
  const signature7 = await step(c, w, "user_withdraw_collateral", [out], { usdc: afterWithdraw.marginUsdc.toString() });
  const end = await holdings(c, s, w.publicKey);
  console.log(`7. the USDC back to the wallet: ${signature7}\n   ${show(end)}`);
  const made = end.walletUsdc - (held < need ? need : held);
  console.log(`\nthe round trip cost ${usd(-made)} (the vault's entry and exit at its share price, and the borrow's interest)`);
}

async function report(): Promise<void> {
  const c = await context(false);
  const s = await preflight(c);
  if (!fs.existsSync(WALLET_FILE)) return console.log("no test wallet yet: `run` makes it");
  const w = loadKeypair(WALLET_FILE).publicKey;
  const h = await holdings(c, s, w);
  const [share] = h.shares > 0n ? await prices(c, [{ source: s.shareSource, amount: h.shares }]) : [undefined];
  console.log(`\ntest wallet ${w.toBase58()}, margin ${marginPda(w).toBase58()}\n${show(h, share)}`);
}

async function main(): Promise<void> {
  const [command, arg] = process.argv.slice(2);
  switch (command) {
    case "check":
      await preflight(await context(false));
      return;
    case "run":
      return run(BigInt(Math.round(Number(arg ?? "100") * 1e6)));
    case "report":
      return report();
    default:
      console.log("usage: tsx live-test/margin-e2e.ts check | run [usdc] | report");
  }
}

main().catch((error) => {
  console.error((error as Error).message);
  process.exit(1);
});

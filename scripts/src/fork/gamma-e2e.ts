#!/usr/bin/env node
/**
 * `npm run gamma-e2e-fork`: a gamma vault (weekly calls written on Vanna's options venue, a long Phoenix perp at their
 * delta) end to end on a local mainnet fork, with the deployed programs, Phoenix's mainnet markets and order books,
 * and Derive's live option chain. The keeper is the bot itself (`src/gamma/keeper`, signing with the vault program's
 * keeper key). This script plays the parts nobody plays on a fork:
 * - Phoenix's onboarding of the vault's trader (Phoenix's own instruction, which only its risk authority may sign);
 * - the venue's operator: it lists Derive's calls for the weekly expiry, posts Derive's marks, and fills the vault's
 *   orders at Derive's bid (or ask) as though its hedge on Derive were done;
 * - Pyth's publisher: the vault's feed is kept at Derive's index, and at expiry set to the settlement price;
 * - Phoenix's oracle and makers: the market's marks, book and splines copied from mainnet, and the marks and splines
 *   restamped to the fork clock before every transaction that touches Phoenix.
 *
 * Run it on a fork the deploy has set up (README, "End to end on a mainnet fork"), with surfpool 1.9 or later (it runs
 * Phoenix's SBPF v3 program):
 *   npm run deploy-fork && npm run deploy -- apply --network fork
 *   npm run basis-vaults -- apply --network fork --basis-config <a copy naming --keeper as keeper>
 *   npm run options-venue-fork -- --operator <the --operator key's address>
 *   npm run gamma-vaults -- apply --network fork
 *   npm run gamma-e2e-fork -- --keeper keeper.json --operator operator.json
 *
 * Flags: --vault SYMBOL (default ETH), --keeper path, --operator path, --keypair path (the admin, pays for the users),
 * --deposit usd (the holder's deposit, default 20000), --settle-move pct (settle each series this far from its strike,
 * 2 for 2% in the money; default: at Derive's index, where Phoenix and Pyth are), --skip-expiry (stop before travelling
 * to expiry: the fork's clock cannot go back, and Derive's chain is today's).
 */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID, getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { AccountMeta, ComputeBudgetProgram, Connection, Keypair, LAMPORTS_PER_SOL, PublicKey, SystemProgram, TransactionInstruction } from "@solana/web3.js";
import { configPda, PHOENIX_GLOBAL_CONFIG, PHOENIX_LOG_AUTHORITY, PHOENIX_PROGRAM_ID, readPhoenix, SHARE_DECIMALS, VAULT_NAME } from "../basis/deploy";
import { priceSources } from "../deploy/assets";
import { createContext, Ctx } from "../deploy/context";
import { indexAccounts, loadGammaConfig, OPTIONS_PROGRAM, OPTIONS_VENUE, shareOracleAccounts } from "../gamma/deploy";
import { loadKeeperConfig, phoenixApi, vaultSpecs } from "../gamma/keeper/config";
import { RpcChain } from "../gamma/keeper/io";
import { Keeper, VaultReport, VaultSpec } from "../gamma/keeper/keeper";
import { DeriveMarket, OptionQuote, parseTicker } from "../gamma/keeper/market";
import { EMBER_PROGRAM_ID, emberState, emberVault, fetchTraderIndex, HAWKEYE_PROGRAM_ID, TraderIndex } from "../gamma/keeper/phoenix";
import { withdrawalRequestPda } from "../gamma/keeper/actions";
import { Programs, VaultState } from "../gamma/keeper/state";
import { capital } from "../gamma/keeper/strategy";
import { seriesAddress } from "../gamma/keeper/venue";
import { agentAs, chainTime, CONF_OFFSET, EMA_CONF_OFFSET, EMA_PRICE_OFFSET, EXPONENT_OFFSET, forkConnection, MAINNET_RPC_URL, loadKeypair, PREV_PUBLISH_TIME_OFFSET, PRICE_OFFSET, PUBLISH_TIME_OFFSET, pythFeedAccount } from "../lib/chain";
import { optionalArg, parseArgs, requireArg } from "../lib/cli";
import { loadConfig } from "../lib/config";
import { oracleMetas } from "../lib/oracle";
import { priceBookPda } from "../lib/pda";
import { PYTH_FEED_IDS, USDC_MINT } from "../lib/tokens";
import { callForkCheatcode, configTargets, refreshPriceFeed, refreshTargetsOnFork } from "./pyth";

const BN = (value: bigint | number) => new anchor.BN(value.toString());
const usd = (micro: bigint | number) => `$${(Number(micro) / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
const contracts = (amount: bigint) => (Number(amount) / 1e6).toLocaleString("en-US", { maximumFractionDigits: 6 });
const DERIVE_API = process.env.DERIVE_API ?? "https://api.derive.xyz/v3";

/** Phoenix's trader header: the capability flags sit after the discriminant, sequence number, key, authority and collateral. */
const TRADER_FLAGS_OFFSET = 8 + 16 + 32 + 32 + 8;
const TRADER_AUTHORITY_OFFSET = 8 + 16 + 32;
/** The capabilities Phoenix's onboarding grants: limit and market orders, risk up and down, deposits and withdrawals. */
const TRADER_CAPABLE = 0x3e;
/** Phoenix's global config: its discriminant and key, then the authorities (root, risk, ...). */
const RISK_AUTHORITY_OFFSET = 8 + 32 + 32;
/** `set_trader_capabilities_delegated`, and the toggles of Phoenix's own onboarding (`phoenix_rise_ix`): each capability on. */
const SET_TRADER_CAPABILITIES_DELEGATED = Buffer.from("cfaa111535235897", "hex");
const ENABLE_ALL_CAPABILITIES = [0, 1, 1, 1, 3, 1, 2, 1, 4, 1, 5, 1];

/* WHAT THE RUN RECORDS */

const results: { name: string; ok: boolean; note?: string }[] = [];

async function scenario(name: string, body: () => Promise<void>): Promise<void> {
  console.log(`\n=== ${name}`);
  try {
    await body();
    results.push({ name, ok: true });
    console.log(`PASS  ${name}`);
  } catch (error) {
    const message = (error as Error).message;
    results.push({ name, ok: false, note: message.split("\n")[0].slice(0, 300) });
    console.log(`FAIL  ${name}\n${message}`);
    throw error;
  }
}

function expect(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

/* THE FORK'S STAND-INS */

/**
 * The fork answers a read with "Internal error" now and then (surfpool merges its accounts with mainnet's, and
 * mainnet's public RPC drops some requests): each request is tried again a few times before it fails.
 */
function retrying(conn: Connection): Connection {
  const c = conn as any;
  const request = c._rpcRequest.bind(c);
  c._rpcRequest = async (method: string, params: unknown[]) => {
    for (let attempt = 1; ; attempt++) {
      try {
        const response = await request(method, params);
        if (!/internal error/i.test(response?.error?.message ?? "") || attempt >= 6) return response;
      } catch (error) {
        if (attempt >= 6) throw error;
      }
      await new Promise((r) => setTimeout(r, 400 * attempt));
    }
  };
  return conn;
}

async function fundSol(conn: Connection, to: PublicKey, sol: number): Promise<void> {
  await callForkCheatcode(conn.rpcEndpoint, "surfnet_setAccount", [to.toBase58(), { lamports: sol * LAMPORTS_PER_SOL }]);
}

async function setUsdc(conn: Connection, owner: PublicKey, amount: bigint): Promise<PublicKey> {
  await callForkCheatcode(conn.rpcEndpoint, "surfnet_setTokenAccount", [owner.toBase58(), USDC_MINT.toBase58(), { amount: Number(amount) }, TOKEN_PROGRAM_ID.toBase58()]);
  return getAssociatedTokenAddressSync(USDC_MINT, owner, true);
}

async function tokenBalance(conn: Connection, account: PublicKey): Promise<bigint> {
  return conn.getTokenAccountBalance(account).then((b) => BigInt(b.value.amount)).catch(() => 0n);
}

/**
 * The keeper's RPC chain, with Phoenix's oracle standing by: every transaction that touches Phoenix, simulated or
 * sent, first has the marks restamped, as Phoenix's oracle keeps them fresh on mainnet.
 */
class ForkChain extends RpcChain {
  constructor(
    conn: Connection,
    private readonly beforePhoenix: () => Promise<void>,
  ) {
    super(conn);
  }

  private static touchesPhoenix(ixs: TransactionInstruction[]): boolean {
    return ixs.some((ix) => ix.programId.equals(PHOENIX_PROGRAM_ID) || ix.keys.some((k) => k.pubkey.equals(PHOENIX_PROGRAM_ID)));
  }

  async simulate(ixs: TransactionInstruction[], signer: Keypair) {
    if (ForkChain.touchesPhoenix(ixs)) await this.beforePhoenix();
    return super.simulate(ixs, signer);
  }

  async send(ixs: TransactionInstruction[], signer: Keypair) {
    if (ForkChain.touchesPhoenix(ixs)) await this.beforePhoenix();
    return super.send(ixs, signer);
  }
}

/** Writes an account's data on the fork, keeping its owner and lamports. */
async function setData(conn: Connection, address: PublicKey, data: Buffer): Promise<void> {
  const info = await conn.getAccountInfo(address);
  expect(info, `no account ${address.toBase58()}`);
  await callForkCheatcode(conn.rpcEndpoint, "surfnet_setAccount", [
    address.toBase58(),
    { lamports: info.lamports, data: data.toString("hex"), owner: info.owner.toBase58(), executable: false, rentEpoch: 0 },
  ]);
}

/**
 * Phoenix onboards a trader with `set_trader_capabilities_delegated` signed by its risk authority, which grants the
 * capabilities a trader needs (it is loaded into the active trader buffer on its first deposit). The fork has no such
 * key, so the risk authority in Phoenix's global config is the admin for that one transaction, then mainnet's again.
 * Returns the trader's capability flags before.
 */
async function onboardTrader(conn: Connection, admin: Keypair, index: TraderIndex, trader: PublicKey, authority: PublicKey): Promise<number> {
  const info = await conn.getAccountInfo(trader);
  expect(info && info.owner.equals(PHOENIX_PROGRAM_ID), `the vault's trader ${trader.toBase58()} is not a Phoenix account`);
  const data = Buffer.from(info.data);
  expect(new PublicKey(data.subarray(TRADER_AUTHORITY_OFFSET, TRADER_AUTHORITY_OFFSET + 32)).equals(authority), "the trader's authority is not the vault's");
  const before = data.readUInt32LE(TRADER_FLAGS_OFFSET);
  if ((before & TRADER_CAPABLE) === TRADER_CAPABLE) return before;

  const config = Buffer.from((await conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG))!.data);
  const riskAuthority = Buffer.from(config.subarray(RISK_AUTHORITY_OFFSET, RISK_AUTHORITY_OFFSET + 32));
  admin.publicKey.toBuffer().copy(config, RISK_AUTHORITY_OFFSET);
  await setData(conn, PHOENIX_GLOBAL_CONFIG, config);
  try {
    const ix = new TransactionInstruction({
      programId: PHOENIX_PROGRAM_ID,
      keys: [
        { pubkey: PHOENIX_PROGRAM_ID, isSigner: false, isWritable: false },
        { pubkey: PHOENIX_LOG_AUTHORITY, isSigner: false, isWritable: false },
        { pubkey: PHOENIX_GLOBAL_CONFIG, isSigner: false, isWritable: false },
        { pubkey: admin.publicKey, isSigner: true, isWritable: false },
        // The permission account: the risk authority itself, as Phoenix's own onboarding names it.
        { pubkey: admin.publicKey, isSigner: false, isWritable: true },
        { pubkey: trader, isSigner: false, isWritable: true },
        ...[...index.globalTraderIndex, ...index.activeTraderBuffer].map((pubkey) => ({ pubkey, isSigner: false, isWritable: true })),
      ],
      data: Buffer.concat([SET_TRADER_CAPABILITIES_DELEGATED, Buffer.from([ENABLE_ALL_CAPABILITIES.length / 2, 0, 0, 0]), Buffer.from(ENABLE_ALL_CAPABILITIES)]),
    });
    const { blockhash } = await conn.getLatestBlockhash("confirmed");
    const tx = new anchor.web3.VersionedTransaction(new anchor.web3.TransactionMessage({ payerKey: admin.publicKey, recentBlockhash: blockhash, instructions: [ix] }).compileToV0Message());
    tx.sign([admin]);
    const signature = await conn.sendTransaction(tx);
    const result = await conn.confirmTransaction(signature, "confirmed");
    expect(!result.value.err, `Phoenix refused to onboard the trader: ${JSON.stringify(result.value.err)}`);
  } finally {
    const restored = Buffer.from((await conn.getAccountInfo(PHOENIX_GLOBAL_CONFIG))!.data);
    riskAuthority.copy(restored, RISK_AUTHORITY_OFFSET);
    await setData(conn, PHOENIX_GLOBAL_CONFIG, restored);
  }
  return before;
}

/* Phoenix's perp asset map (`phoenix_rise_accounts::perp_asset_map`): a 48-byte header, then 1,584-byte entries,
 * each its symbol (16 bytes) and its metadata, which opens with the market's `PriceComponent` (a sequence number,
 * then the `MarkPrice`). */
const ASSET_MAP_SLOTS_USED = 32;
const ASSET_MAP_HEADER = 48;
const ASSET_MAP_ENTRY = 1_584;
const PRICE_COMPONENT = 888;
/** In a `MarkPrice`: the slot of the mark, of each exchange's spot and perp price, of the spot component, of the book's
 * mid, best bid, best ask and last trade, and the slots it was last validated at; then the oracles' unix times. */
const MARK_SLOTS = [0, ...[0, 1, 2, 3, 4].map((k) => 16 + 16 * k), 112, ...[0, 1, 2, 3, 4].map((k) => 152 + 16 * k), 248, 288, 304, 320, 800, 808, 816, 824];
const MARK_TIMES = [832, 840, 848, 856, 864];

/**
 * Phoenix's oracle authority pushes each market's mark every few slots (its spot and perp prices go stale after 50);
 * the fork has no such feed, so Phoenix would refuse every order. With `fromMainnet`, each market's price component is
 * copied from mainnet (its live prices); either way its slots and times are restamped to the fork clock: Phoenix's
 * counterpart of the Pyth and Scope restamps.
 */
async function refreshPhoenixMarks(conn: Connection, perpAssetMap: PublicKey, fromMainnet = true): Promise<void> {
  const fork = await conn.getAccountInfo(perpAssetMap);
  expect(fork, "no Phoenix perp asset map on the fork");
  const live = fromMainnet ? await new Connection(MAINNET_RPC_URL, "confirmed").getAccountInfo(perpAssetMap).catch(() => null) : null;
  const data = Buffer.from(fork.data);
  const [slot, now] = [BigInt(await conn.getSlot("confirmed")), BigInt(await chainTime(conn))];
  const used = data.readUInt32LE(ASSET_MAP_SLOTS_USED);
  for (let i = 0; i < used; i++) {
    const entry = ASSET_MAP_HEADER + i * ASSET_MAP_ENTRY;
    const component = entry + 16;
    if (live && live.data.length === data.length && live.data.subarray(entry, entry + 16).equals(data.subarray(entry, entry + 16))) {
      live.data.copy(data, component, component, component + PRICE_COMPONENT);
    }
    const mark = component + 16;
    for (const at of MARK_SLOTS) if (data.readBigUInt64LE(mark + at) !== 0n) data.writeBigUInt64LE(slot, mark + at);
    for (const at of MARK_TIMES) if (data.readBigUInt64LE(mark + at) !== 0n) data.writeBigUInt64LE(now, mark + at);
  }
  await setData(conn, perpAssetMap, data);
}

/* Phoenix's spline collection: a 112-byte header (its spline count at 72), then 1,336-byte splines, each a maker's
 * curve around its mid price, live while `user_update_slot + lifespan` has not passed. */
const SPLINE_COUNT = 72;
const SPLINE_HEADER = 112;
const SPLINE = 1_336;
const SPLINE_UPDATE_SLOT = 64;

/** A spline updated within this many slots of mainnet's slot is one its maker keeps live (about 7 minutes). */
const LIVE_SPLINE_SLOTS = 1_000n;

/** The splines of `data` (a spline collection as mainnet has it at `mainnetSlot`) whose makers keep them live. */
function liveSplines(data: Buffer, mainnetSlot: bigint): number[] {
  const live: number[] = [];
  for (let i = 0; i < data.readUInt32LE(SPLINE_COUNT); i++) {
    const at = SPLINE_HEADER + i * SPLINE + SPLINE_UPDATE_SLOT;
    if (at + 8 > data.length) break;
    const updated = data.readBigUInt64LE(at);
    if (updated <= mainnetSlot + LIVE_SPLINE_SLOTS && mainnetSlot - updated <= LIVE_SPLINE_SLOTS) live.push(i);
  }
  return live;
}

/** The live makers' splines restamped to the fork's slot, as each maker refreshes its own every few slots on mainnet. */
async function restampSplines(conn: Connection, splineCollection: PublicKey, live: number[]): Promise<void> {
  const info = await conn.getAccountInfo(splineCollection);
  expect(info, "no Phoenix spline collection on the fork");
  const data = Buffer.from(info.data);
  const slot = BigInt(await conn.getSlot("confirmed"));
  for (const i of live) data.writeBigUInt64LE(slot, SPLINE_HEADER + i * SPLINE + SPLINE_UPDATE_SLOT);
  await setData(conn, splineCollection, data);
}

/**
 * Phoenix's book for the vault's market (resting orders and the makers' splines), copied from mainnet. Surfpool keeps
 * the copy it took when first asked, whose quotes drift away from the mark until the vault's orders, limited to
 * `keeper_band_bps` around it, find nothing to fill. The vault sends only immediate-or-cancel orders, so it has
 * nothing resting there to lose.
 */
async function refreshPhoenixBook(conn: Connection, orderbook: PublicKey, splineCollection: PublicKey): Promise<number[]> {
  const mainnet = new Connection(MAINNET_RPC_URL, "confirmed");
  const [live, mainnetSlot] = await Promise.all([mainnet.getMultipleAccountsInfo([orderbook, splineCollection]), mainnet.getSlot("confirmed")]);
  for (const [i, address] of [orderbook, splineCollection].entries()) {
    const fork = await conn.getAccountInfo(address);
    const copy = live[i];
    if (!fork || !copy || !copy.owner.equals(fork.owner) || copy.data.length !== fork.data.length) throw new Error(`could not copy Phoenix's ${address.toBase58()} from mainnet`);
    await setData(conn, address, Buffer.from(copy.data));
  }
  return liveSplines(Buffer.from(live[1]!.data), BigInt(mainnetSlot));
}

/**
 * A Pyth feed set to `price` (USD), published at `publishTime` with the update before it at `prevPublishTime`: Pyth's
 * publisher at a chosen moment (the venue settles on the first update after expiry, so the one before must precede it).
 */
async function setPythPrice(conn: Connection, feed: string, price: number, publishTime: number, prevPublishTime = publishTime - 1): Promise<void> {
  const address = pythFeedAccount(feed);
  const info = await conn.getAccountInfo(address);
  expect(info, `no Pyth account for ${feed}`);
  const data = Buffer.from(info.data);
  const raw = BigInt(Math.round(price * 10 ** -data.readInt32LE(EXPONENT_OFFSET)));
  data.writeBigInt64LE(raw, PRICE_OFFSET);
  data.writeBigUInt64LE(raw / 5_000n, CONF_OFFSET);
  data.writeBigInt64LE(BigInt(publishTime), PUBLISH_TIME_OFFSET);
  data.writeBigInt64LE(BigInt(prevPublishTime), PREV_PUBLISH_TIME_OFFSET);
  data.writeBigInt64LE(raw, EMA_PRICE_OFFSET);
  data.writeBigUInt64LE(raw / 5_000n, EMA_CONF_OFFSET);
  await callForkCheatcode(conn.rpcEndpoint, "surfnet_setAccount", [
    address.toBase58(),
    { lamports: info.lamports, data: data.toString("hex"), owner: info.owner.toBase58(), executable: false, rentEpoch: 0 },
  ]);
}

/* DERIVE */

async function derive(method: string, params: unknown): Promise<any> {
  const response = await fetch(`${DERIVE_API}/${method}`, {
    method: "POST",
    headers: { "content-type": "application/json", "user-agent": "vanna-gamma-e2e" },
    body: JSON.stringify(params),
    signal: AbortSignal.timeout(20_000),
  });
  const body: any = await response.json();
  if (body.error) throw new Error(`Derive ${method}: ${body.error.message ?? JSON.stringify(body.error)}`);
  return body.result;
}

/** Derive's spot index for `currency` (its perp's index price), in USD. */
async function deriveIndex(currency: string): Promise<number> {
  const t = await derive("public/get_ticker", { instrument_name: `${currency}-PERP` });
  const index = Number(t?.index_price ?? t?.I);
  expect(index > 0, `Derive has no ${currency} index`);
  return index;
}

interface DeriveCall {
  name: string;
  expiry: number;
  strike: bigint;
}

/**
 * Derive's live calls on `currency` for the first weekly (Friday) expiry at least a day and at most `maxExpirySecs`
 * away, strikes in [lo, hi]: the weekly calls the vault writes.
 */
async function deriveCalls(currency: string, now: number, maxExpirySecs: number, lo: number, hi: number): Promise<DeriveCall[]> {
  const result = await derive("public/get_all_instruments", { currency, instrument_type: "option", expired: false, page_size: 1000 });
  const calls: DeriveCall[] = [];
  for (const i of result.instruments ?? []) {
    const d = i.option_details ?? {};
    const expiry = Number(d.expiry);
    const strike = Number(d.strike);
    if (!i.is_active || d.option_type !== "C" || expiry <= now + 86_400 || expiry > now + maxExpirySecs) continue;
    if (new Date(expiry * 1000).getUTCDay() !== 5) continue;
    if (strike < lo || strike > hi) continue;
    calls.push({ name: i.instrument_name, expiry, strike: BigInt(Math.round(strike * 1e6)) });
  }
  const first = Math.min(...calls.map((c) => c.expiry));
  return calls.filter((c) => c.expiry === first).sort((a, b) => Number(a.strike - b.strike));
}

/* THE VAULT'S INSTRUCTIONS FOR A HOLDER */

/** `GammaCore`, as the vault program names its accounts on Phoenix and the venue. */
function gammaCore(program: PublicKey, st: VaultState) {
  const v = st.vault;
  return {
    config: configPda(program),
    gammaVault: v.address,
    authority: v.authority,
    shareMint: v.shareMint,
    usdcMint: st.config.usdcMint,
    phoenixMint: st.config.phoenixMint,
    vaultUsdc: v.usdcAccount,
    vaultPhoenix: v.phoenixAccount,
    traderAccount: v.traderAccount,
    phoenix: {
      phoenixProgram: PHOENIX_PROGRAM_ID,
      logAuthority: PHOENIX_LOG_AUTHORITY,
      globalConfig: PHOENIX_GLOBAL_CONFIG,
      hawkeyeProgram: HAWKEYE_PROGRAM_ID,
      emberProgram: EMBER_PROGRAM_ID,
      emberState: emberState(PHOENIX_PROGRAM_ID),
      emberVault: emberVault(PHOENIX_PROGRAM_ID),
    },
    perpAssetMap: st.config.perpAssetMap,
    orderbook: v.orderbook,
    splineCollection: v.splineCollection,
    withdrawQueue: st.config.withdrawQueue,
    globalVault: st.config.globalVault,
    optionsPosition: v.optionsPosition,
    options: { optionsProgram: OPTIONS_PROGRAM, venue: OPTIONS_VENUE, priceUpdate: st.priceUpdate },
  };
}

/** Phoenix's trader index, then every series the position holds a leg in. */
function indexAndLegs(index: TraderIndex, st: VaultState): AccountMeta[] {
  const series: PublicKey[] = [];
  for (const leg of st.position.legs) if (!series.some((s) => s.equals(leg.series))) series.push(leg.series);
  return [
    ...[...index.globalTraderIndex, ...index.activeTraderBuffer].map((pubkey) => ({ pubkey, isSigner: false, isWritable: true })),
    ...series.map((pubkey) => ({ pubkey, isSigner: false, isWritable: false })),
  ];
}

async function depositIx(vault: anchor.Program, index: TraderIndex, st: VaultState, user: PublicKey, amount: bigint, minShares = 0n): Promise<TransactionInstruction> {
  return vault.methods
    .gammaDeposit(index.globalTraderIndex.length, index.activeTraderBuffer.length, BN(amount), BN(minShares))
    .accountsPartial({
      user,
      core: gammaCore(vault.programId, st),
      userShares: getAssociatedTokenAddressSync(st.vault.shareMint, user, true),
      userUsdc: getAssociatedTokenAddressSync(st.config.usdcMint, user, true),
      tokenProgram: TOKEN_PROGRAM_ID,
      associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    } as any)
    .remainingAccounts(indexAndLegs(index, st))
    .instruction();
}

async function withdrawIx(vault: anchor.Program, index: TraderIndex, st: VaultState, user: PublicKey, shares: bigint, minUsdc = 0n): Promise<TransactionInstruction> {
  return vault.methods
    .gammaWithdraw(index.globalTraderIndex.length, index.activeTraderBuffer.length, BN(shares), BN(minUsdc))
    .accountsPartial({
      user,
      core: gammaCore(vault.programId, st),
      userShares: getAssociatedTokenAddressSync(st.vault.shareMint, user, true),
      userUsdc: getAssociatedTokenAddressSync(st.config.usdcMint, user, true),
      tokenProgram: TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    } as any)
    .remainingAccounts(indexAndLegs(index, st))
    .instruction();
}

/** The event a vault instruction emitted, decoded from the transaction's logs. */
async function eventOf(conn: Connection, program: anchor.Program, signature: string, name: string): Promise<any> {
  const tx = await conn.getTransaction(signature, { commitment: "confirmed", maxSupportedTransactionVersion: 0 });
  const parser = new anchor.EventParser(program.programId, new anchor.BorshCoder(program.idl));
  for (const event of parser.parseLogs(tx?.meta?.logMessages ?? [])) if (event.name.toLowerCase() === name.toLowerCase()) return event.data;
  return undefined;
}

/* THE VALUATION */

/** An event's fields, one line. */
const plain = (event: Record<string, any>) => Object.entries(event).map(([k, v]) => `${k} ${v?.toString?.() ?? v}`).join(", ");

const shortOf = (st: VaultState) => st.position.legs.filter((l) => l.short).reduce((a, l) => a + l.amount, 0n);

/** The vault in one line: idle cash, the options book, Phoenix, and the exit value its instructions price shares at. */
function ledger(st: VaultState): string {
  const legs = st.position.legs.map((l) => `${contracts(l.amount)} calls (collateral ${usd(l.collateral)})`).join(", ") || "no legs";
  const intents = st.position.intents.filter((i) => i.kind !== "none").map((i) => `${i.kind} #${i.id} ${contracts(i.amount)}`).join(", ") || "no orders";
  const perp = st.perp ? `perp ${st.perp.positionLots} lots, Phoenix equity ${usd(st.perp.equity)}` : `perp unread${st.perpError ? ` (${st.perpError})` : ""}`;
  const c = capital(st);
  const exit = typeof c === "string" ? `exit value unknown (${c})` : `exit value ${usd(c.exit)}`;
  return `idle ${usd(st.idle)}, ${legs}, ${intents}, ${perp}, ${contracts(st.supply)} shares, ${exit}`;
}

/** One share's price from Vanna's oracle (`get_price`, simulated), in USD, and the checks it passed. */
async function oracleSharePrice(core: Ctx, payer: Keypair, accounts: PublicKey[]): Promise<number> {
  const [shareMint] = accounts.slice(1, 2);
  const query = { asset: shareMint, amount: BN(10n ** BigInt(SHARE_DECIMALS)), liability: false };
  const ix = await core.oracle.methods.getPrice([query]).remainingAccounts(oracleMetas([priceBookPda(), ...accounts])).instruction();
  const { blockhash } = await core.conn.getLatestBlockhash("confirmed");
  const message = new anchor.web3.TransactionMessage({ payerKey: payer.publicKey, recentBlockhash: blockhash, instructions: [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }), ix] }).compileToV0Message();
  const sim = await core.conn.simulateTransaction(new anchor.web3.VersionedTransaction(message), { sigVerify: false, replaceRecentBlockhash: true });
  if (sim.value.err) throw new Error(`get_price failed: ${JSON.stringify(sim.value.err)}\n${(sim.value.logs ?? []).slice(-12).join("\n")}`);
  const data = Buffer.from(sim.value.returnData!.data[0], "base64");
  const value = data.readBigUInt64LE(4) + (data.readBigUInt64LE(12) << 64n);
  return Number(value) / 1e9;
}

/* THE RUN */

async function main(): Promise<number> {
  const args = parseArgs(process.argv.slice(2), ["skip-expiry"]);
  const symbol = optionalArg(args, "vault", "ETH");
  const conn = retrying(forkConnection());
  const admin = loadKeypair(args.keypair);
  const keeperKey = loadKeypair(requireArg(args, "keeper"));
  const operator = loadKeypair(requireArg(args, "operator"));
  const depositUsd = Number(optionalArg(args, "deposit", "20000"));
  const settleMove = args["settle-move"] === undefined ? undefined : Number(args["settle-move"]) / 100;
  const cfg = loadConfig("fork");
  const gammaCfg = loadGammaConfig(args["gamma-config"]);
  const spec = gammaCfg.vaults[symbol];
  expect(spec, `config/gamma-vaults.json has no ${symbol} vault`);
  const keeperCfg = loadKeeperConfig(args["keeper-config"]);
  const [vaultSpec]: VaultSpec[] = vaultSpecs(keeperCfg, gammaCfg, symbol);
  const core = createContext(cfg, conn, admin);
  const alice = Keypair.generate();

  let phoenix: { perpAssetMap: PublicKey; orderbook: PublicKey; splines: PublicKey; live: number[] } | undefined;
  // Each signer keeps its own lookup table for the vault's wide instructions.
  const chains = new Map<string, RpcChain>();
  const restampPhoenix = async () => {
    if (!phoenix) return;
    await refreshPhoenixMarks(conn, phoenix.perpAssetMap, false);
    await restampSplines(conn, phoenix.splines, phoenix.live);
  };
  const chainOf = (signer: Keypair) =>
    chains.get(signer.publicKey.toBase58()) ?? chains.set(signer.publicKey.toBase58(), new ForkChain(conn, restampPhoenix)).get(signer.publicKey.toBase58())!;
  const programsFor = (signer: Keypair): Programs => ({ vault: agentAs(conn, signer, VAULT_NAME), options: agentAs(conn, signer, "vanna_options") });
  const keeperPrograms = programsFor(keeperKey);
  const operatorOptions = agentAs(conn, operator, "vanna_options");
  const index = await fetchTraderIndex(phoenixApi(keeperCfg));
  const bot = new Keeper({ io: chainOf(keeperKey), programs: keeperPrograms, keeper: keeperKey, index, market: new DeriveMarket(DERIVE_API), vaults: [vaultSpec], send: true, log: (line) => console.log(`  [keeper] ${line}`) });
  const read = () => bot.read(vaultSpec);

  /** Sends as `signer`, after simulating, so a refusal shows the program's logs. */
  const send = async (signer: Keypair, ixs: TransactionInstruction[], what: string): Promise<string> => {
    const io = chainOf(signer);
    const sim = await io.simulate(ixs, signer);
    if (!sim.ok) throw new Error(`${what} refused: ${sim.error}\n${sim.logs.filter((l) => !l.includes("consumed")).slice(-14).join("\n")}`);
    return io.send(ixs, signer);
  };

  console.log(`fork ${conn.rpcEndpoint}, ${symbol} gamma vault, keeper ${keeperKey.publicKey.toBase58()}, operator ${operator.publicKey.toBase58()}`);
  // Pyth's publisher: Hermes needs a key and mainnet's push account for the asset can be days old, so the asset's
  // feed is set to Derive's index (the market the venue hedges on), and USDC's to mainnet's, now.
  // Phoenix's market as it is on mainnet now: its book and splines copied, its marks copied and restamped.
  const freshPrices = async () => {
    await setPythPrice(conn, spec.feed, await deriveIndex(vaultSpec.currency), await chainTime(conn));
    await refreshPriceFeed(conn, new anchor.Wallet(admin), PYTH_FEED_IDS.usdc);
    if (!phoenix) {
      const s = await read();
      phoenix = { perpAssetMap: s.config.perpAssetMap, orderbook: s.vault.orderbook, splines: s.vault.splineCollection, live: [] };
    }
    phoenix.live = await refreshPhoenixBook(conn, phoenix.orderbook, phoenix.splines);
    await refreshPhoenixMarks(conn, phoenix.perpAssetMap);
    await restampSplines(conn, phoenix.splines, phoenix.live);
  };

  let listed: (DeriveCall & { address: PublicKey })[] = [];
  const quotes = async (): Promise<Map<string, OptionQuote>> => {
    const expiry = listed[0].expiry;
    const day = new Date(expiry * 1000).toISOString().slice(0, 10).replace(/-/g, "");
    const result = await derive("public/get_tickers", { instrument_type: "option", currency: vaultSpec.currency, expiry_date: day });
    const tickers: Record<string, any> = result?.tickers ?? result ?? {};
    const years = Math.max(0, expiry - Date.now() / 1000) / (365 * 86_400);
    const out = new Map<string, OptionQuote>();
    for (const call of listed) if (tickers[call.name]) out.set(call.address.toBase58(), parseTicker(call.name, tickers[call.name], years));
    return out;
  };
  /** The operator's marks: Derive's, posted on every listed series still trading. */
  const postMarks = async () => {
    const q = await quotes();
    const ixs: TransactionInstruction[] = [];
    const now = await chainTime(conn);
    for (const call of listed) {
      if (call.expiry <= now) continue;
      const quote = q.get(call.address.toBase58());
      if (!quote || !(quote.mark > 0)) continue;
      ixs.push(await operatorOptions.methods.postMark(BN(Math.round(quote.mark * 1e6))).accountsPartial({ operator: operator.publicKey, config: OPTIONS_VENUE, series: call.address } as any).instruction());
    }
    for (let i = 0; i < ixs.length; i += 6) await send(operator, ixs.slice(i, i + 6), "post marks");
    return q;
  };
  /** The operator fills the vault's resting order of `kind` at Derive's bid (a write) or ask (a buy-back). */
  const fill = async (kind: "openShort" | "closeShort") => {
    const st = await read();
    const q = await quotes();
    const filled = [];
    for (const intent of st.position.intents.filter((i) => i.kind === kind)) {
      const quote = q.get(intent.series.toBase58());
      expect(quote, `no Derive quote for ${intent.series.toBase58()}`);
      const price = kind === "openShort" ? quote.bid : quote.ask;
      const hedge = BigInt(Math.round(price * 1e6)) * intent.amount / 1_000_000n;
      const accounts: any = {
        operator: operator.publicKey,
        config: OPTIONS_VENUE,
        series: intent.series,
        position: st.vault.optionsPosition,
        marginUsdc: st.vault.usdcAccount,
        escrow: st.venue.escrow,
        buffer: st.venue.buffer,
        usdcMint: st.config.usdcMint,
        tokenProgram: TOKEN_PROGRAM_ID,
      };
      const ref = Array.from(Buffer.alloc(32, kind === "openShort" ? 7 : 8));
      const ix =
        kind === "openShort"
          ? await operatorOptions.methods.fillShort(BN(intent.id), BN(hedge), ref).accountsPartial({ ...accounts, priceUpdate: st.priceUpdate }).instruction()
          : await operatorOptions.methods.fillCover(BN(intent.id), BN(hedge), ref).accountsPartial(accounts).instruction();
      const sig = await send(operator, [ix], `fill ${kind} #${intent.id}`);
      filled.push({ intent, price, hedge, sig });
    }
    return filled;
  };
  const tick = async (label: string): Promise<VaultReport> => {
    console.log(`  -- keeper tick: ${label}`);
    await freshPrices();
    await postMarks();
    const report = await bot.tickVault(vaultSpec);
    expect(!report.error, `the keeper failed: ${report.error}`);
    return report;
  };
  const sent = (r: VaultReport) => r.steps.filter((s) => s.status === "sent").map((s) => s.action.kind);
  const refused = (r: VaultReport) => r.steps.filter((s) => s.status === "refused").map((s) => `${s.action.kind}: ${s.error}`);

  let st!: VaultState;
  let aliceShares = 0n;
  let aliceIn = 0n;
  let aliceOut = 0n;

  await scenario(`setup: Phoenix onboards the ${symbol} vault's trader; prices fresh; the operator lists Derive's weekly calls`, async () => {
    st = await read();
    expect(st.config.keeper.equals(keeperKey.publicKey), `the vault program's keeper is ${st.config.keeper.toBase58()}, not --keeper`);
    expect(st.venue.operator.equals(operator.publicKey), `the venue's operator is ${st.venue.operator.toBase58()}, not --operator`);
    const before = await onboardTrader(conn, admin, index, st.vault.traderAccount, st.vault.authority);
    const after = (await conn.getAccountInfo(st.vault.traderAccount))!.data.readUInt32LE(TRADER_FLAGS_OFFSET);
    console.log(`  trader ${st.vault.traderAccount.toBase58()}: capability flags ${before.toString(2)} -> ${after.toString(2)}`);
    expect((after & TRADER_CAPABLE) === TRADER_CAPABLE, "Phoenix did not grant the trader its capabilities");
    for (const k of [keeperKey, operator]) await fundSol(conn, k.publicKey, 100);
    await refreshTargetsOnFork(conn, new anchor.Wallet(admin), configTargets(cfg));
    await freshPrices();
    st = await read();
    expect(st.spot?.live, `the venue's ${symbol} price is not live`);
    const spot = Number(st.spot.usdc) / 1e6;
    const p = st.vault.params;
    const lo = spot * (1 + Number(p.minStrikeBps) / 10_000);
    const hi = spot * (1 + Number(p.maxStrikeBps) / 10_000);
    const now = await chainTime(conn);
    const calls = await deriveCalls(vaultSpec.currency, now, p.maxExpirySecs, lo, hi);
    expect(calls.length > 0, `Derive lists no ${vaultSpec.currency} call between $${lo.toFixed(0)} and $${hi.toFixed(0)} expiring within ${p.maxExpirySecs / 86_400} days`);
    console.log(`  spot ${usd(st.spot.usdc)}; Derive's ${new Date(calls[0].expiry * 1000).toISOString()} expiry: ${calls.map((c) => usd(c.strike)).join(", ")}`);
    for (const call of calls) {
      const address = seriesAddress(OPTIONS_PROGRAM, spec.underlying, true, call.expiry, call.strike);
      listed.push({ ...call, address });
      if (await conn.getAccountInfo(address)) continue;
      const ix = await operatorOptions.methods
        .listSeries(spec.underlying, true, BN(call.expiry), BN(call.strike), BN(1_000_000_000n))
        .accountsPartial({ operator: operator.publicKey, config: OPTIONS_VENUE, series: address, systemProgram: SystemProgram.programId } as any)
        .instruction();
      await send(operator, [ix], `list ${call.name}`);
    }
    const q = await postMarks();
    for (const call of listed) {
      const quote = q.get(call.address.toBase58());
      console.log(`  ${call.name.padEnd(22)} ${call.address.toBase58()}  bid ${quote?.bid ?? "-"} ask ${quote?.ask ?? "-"} mark ${quote?.mark ?? "-"} delta ${quote?.delta?.toFixed(3) ?? "-"} iv ${quote?.iv?.toFixed(2) ?? "-"}`);
    }
  });

  await scenario(`a holder deposits $${depositUsd.toLocaleString("en-US")} of USDC and gets shares at the vault's value`, async () => {
    await fundSol(conn, alice.publicKey, 10);
    const amount = BigInt(Math.round(depositUsd * 1e6));
    const aliceUsdc = await setUsdc(conn, alice.publicKey, amount);
    st = await read();
    const idleBefore = st.idle;
    const ix = await depositIx(programsFor(alice).vault, index, st, alice.publicKey, amount);
    const sig = await send(alice, [ix], "gamma_deposit");
    const event = await eventOf(conn, keeperPrograms.vault, sig, "gammaDeposited");
    aliceShares = await tokenBalance(conn, getAssociatedTokenAddressSync(st.vault.shareMint, alice.publicKey));
    aliceIn = amount;
    st = await read();
    console.log(`  ${usd(amount)} in: ${contracts(aliceShares)} shares${event ? ` (GammaDeposited: ${plain(event)})` : ""}`);
    console.log(`  vault: ${ledger(st)}`);
    expect(aliceShares > 0n, "no shares minted");
    expect((await tokenBalance(conn, aliceUsdc)) === 0n, "the USDC did not move");
    expect(st.idle - idleBefore === amount, `idle grew by ${usd(st.idle - idleBefore)}, not the deposit`);
  });

  let written = 0n;
  let premium = 0n;
  await scenario("the keeper bot writes calls on the venue (the existing escrow), and the operator fills them at Derive's bid", async () => {
    st = await read();
    const shortBefore = shortOf(st);
    const report = await tick("write");
    expect(sent(report).includes("write"), `the keeper wrote nothing: ${JSON.stringify({ sent: sent(report), refused: refused(report), notes: report.notes })}`);
    const idleBefore = (await read()).idle;
    const fills = await fill("openShort");
    expect(fills.length > 0, "no write order rested on the venue");
    st = await read();
    for (const f of fills) {
      written += f.intent.amount;
      console.log(`  filled #${f.intent.id}: ${contracts(f.intent.amount)} calls at Derive's bid $${f.price} (hedge ${usd(f.hedge)}) — ${f.sig}`);
    }
    expect(shortOf(st) - shortBefore === written, `the vault's written calls grew by ${contracts(shortOf(st) - shortBefore)}, not the ${contracts(written)} filled`);
    // The fill pays the premium into idle; the order's escrow became the leg's collateral.
    premium = st.idle - idleBefore;
    const collateral = st.position.legs.reduce((a, l) => a + l.collateral, 0n);
    console.log(`  premium received ${usd(premium)} (Derive's bid less the venue's $0.20 a call); collateral in the venue's escrow ${usd(collateral)}`);
    console.log(`  vault: ${ledger(st)}`);
    expect(premium > 0n, "no premium reached the vault");
  });

  await scenario("the keeper bot holds a long Phoenix perp at the calls' delta, bought on Phoenix's mainnet order book", async () => {
    const report = await tick("perp");
    console.log(`  sent ${JSON.stringify(sent(report))}${refused(report).length ? `, refused ${JSON.stringify(refused(report))}` : ""}`);
    st = await read();
    console.log(`  vault: ${ledger(st)}`);
    expect(st.perp && st.perp.positionLots > 0n, `no long perp on Phoenix: ${JSON.stringify({ refused: refused(report), notes: report.notes })}`);
  });

  await scenario("Vanna's oracle prices a share from the vault's own accounts, about where the vault values it", async () => {
    await freshPrices();
    await postMarks();
    st = await read();
    const phoenix = await readPhoenix(conn);
    const sources = await priceSources(core);
    const stored = (mint: PublicKey) => {
      const source: any = sources.get(mint.toBase58());
      expect(source, `${mint.toBase58()} has no price source`);
      return [source.config.scopePrices, source.config.pythPrice, source.config.pythFactor].filter((k: PublicKey) => !k.equals(PublicKey.default));
    };
    const v = { symbol, gammaVault: st.vault.address, authority: st.vault.authority, shareMint: st.vault.shareMint, usdcAccount: st.vault.usdcAccount, trader: st.vault.traderAccount, optionsPosition: st.vault.optionsPosition, orderbook: st.vault.orderbook };
    const legs = [...new Set(st.position.legs.map((l) => l.series.toBase58()))].map((k) => new PublicKey(k));
    const accounts = shareOracleAccounts(v, phoenix, spec.feed, indexAccounts(core, spec), stored(st.config.phoenixMint), stored(st.config.usdcMint), legs);
    const price = await oracleSharePrice(core, admin, accounts);
    const c = capital(st);
    const vaultPrice = typeof c === "string" ? NaN : Number(c.exit) / Number(st.supply);
    console.log(`  oracle: $${price.toFixed(6)} a share; the vault's own exit value: $${vaultPrice.toFixed(6)} a share`);
    expect(price > 0.9 && price < 1.1, `a share is $${price}, far from $1`);
    expect(Math.abs(price - vaultPrice) / vaultPrice < 0.01, "the oracle and the vault disagree by more than 1%");
  });

  await scenario("the holder takes part out at once, from idle cash, at the vault's exit value", async () => {
    await freshPrices();
    await postMarks();
    st = await read();
    const c = capital(st);
    expect(typeof c !== "string", `the vault cannot be valued: ${c}`);
    // What idle cash pays now: idle above the queue's and the instant-withdrawal reserve, at most a quarter.
    const fromFree = (((c.free * 8n) / 10n) * st.supply) / c.exit;
    const shares = fromFree < aliceShares / 4n ? fromFree : aliceShares / 4n;
    const expected = (shares * c.exit) / st.supply;
    const aliceUsdc = getAssociatedTokenAddressSync(USDC_MINT, alice.publicKey);
    const before = await tokenBalance(conn, aliceUsdc);
    const sig = await send(alice, [await withdrawIx(programsFor(alice).vault, index, st, alice.publicKey, shares)], "gamma_withdraw");
    const paid = (await tokenBalance(conn, aliceUsdc)) - before;
    aliceShares -= shares;
    aliceOut += paid;
    st = await read();
    console.log(`  ${contracts(shares)} shares out for ${usd(paid)} (free idle ${usd(c.free)}) — ${sig}`);
    console.log(`  vault: ${ledger(st)}`);
    expect(paid * 1000n >= expected * 995n, `paid ${usd(paid)}, under the ${usd(expected)} the exit value gives`);
  });

  if (args["skip-expiry"] === undefined) {
    await scenario("expiry: each series settles at Pyth's first price after it, and the keeper settles the vault's legs and unwinds its perp", async () => {
      st = await read();
      const expired = [...new Set(st.position.legs.map((l) => l.series.toBase58()))].map((k) => st.series.get(k)!);
      expect(expired.length > 0, "the vault holds no legs");
      const expiry = Math.max(...expired.map((s) => s.expiry));
      // The price at expiry: Derive's index now (what Phoenix and Pyth show), or `--settle-move` against the strike.
      const index = await deriveIndex(vaultSpec.currency);
      // Travel to just past expiry; Pyth publishes the settlement price two seconds after it.
      await callForkCheatcode(conn.rpcEndpoint, "surfnet_timeTravel", [{ absoluteTimestamp: (expiry + 5) * 1000 }]);
      console.log(`  fork clock ${new Date((await chainTime(conn)) * 1000).toISOString()} (expiry ${new Date(expiry * 1000).toISOString()})`);
      const idleBefore = st.idle;
      for (const series of expired) {
        const strike = Number(series.strike) / 1e6;
        const settlement = settleMove === undefined ? index : Math.round(strike * (1 + settleMove) * 100) / 100;
        await setPythPrice(conn, spec.feed, settlement, series.expiry + 2, series.expiry - 1);
        const settle = await operatorOptions.methods
          .settleSeries(BN(Math.round(settlement * 1e6)))
          .accountsPartial({ caller: operator.publicKey, config: OPTIONS_VENUE, series: series.address, priceUpdate: pythFeedAccount(spec.feed) } as any)
          .instruction();
        const sig = await send(operator, [settle], "settle_series");
        const leg = st.position.legs.find((l) => l.series.equals(series.address))!;
        const owed = settlement > strike ? (BigInt(Math.round((settlement - strike) * 1e6)) * leg.amount) / 1_000_000n : 0n;
        console.log(`  ${usd(series.strike)} call settled at $${settlement.toFixed(2)}: ${contracts(leg.amount)} calls owe ${usd(owed)} of their ${usd(leg.collateral)} collateral — ${sig}`);
      }
      const actions: string[] = [];
      for (let i = 0; i < 4; i++) {
        const report = await tick(`after expiry ${i + 1}`);
        actions.push(...sent(report));
        if (refused(report).length) console.log(`  refused ${JSON.stringify(refused(report))}`);
        st = await read();
        if (st.position.legs.length === 0 && (st.perp?.positionLots ?? 0n) === 0n) break;
      }
      console.log(`  keeper sent ${JSON.stringify(actions)}; idle ${usd(idleBefore)} -> ${usd(st.idle)}`);
      console.log(`  vault: ${ledger(st)}`);
      expect(actions.includes("settle"), "the keeper did not settle the legs");
      expect(st.position.legs.length === 0, "a leg is still open");
      expect((st.perp?.positionLots ?? 0n) === 0n, "the perp is still open with no calls to hedge");
    });

    await scenario("the holder queues the rest; the keeper brings the perp's margin back and pays the queue", async () => {
      st = await read();
      const vaultProgram = programsFor(alice).vault;
      const request = withdrawalRequestPda(vaultProgram.programId, st.vault.address, alice.publicKey);
      const queue = await vaultProgram.methods
        .requestGammaWithdrawal(BN(aliceShares))
        .accountsPartial({
          user: alice.publicKey,
          gammaVault: st.vault.address,
          userShares: getAssociatedTokenAddressSync(st.vault.shareMint, alice.publicKey),
          queueShares: getAssociatedTokenAddressSync(st.vault.shareMint, st.vault.authority, true),
          request,
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .instruction();
      console.log(`  ${contracts(aliceShares)} shares queued — ${await send(alice, [queue], "request_gamma_withdrawal")}`);
      const aliceUsdc = getAssociatedTokenAddressSync(USDC_MINT, alice.publicKey);
      const before = await tokenBalance(conn, aliceUsdc);
      const actions: string[] = [];
      for (let i = 0; i < 4 && (await conn.getAccountInfo(request)); i++) {
        const report = await tick(`queue ${i + 1}`);
        actions.push(...sent(report));
        if (refused(report).length) console.log(`  refused ${JSON.stringify(refused(report))}`);
      }
      const paid = (await tokenBalance(conn, aliceUsdc)) - before;
      aliceOut += paid;
      st = await read();
      console.log(`  keeper sent ${JSON.stringify(actions)}; the holder was paid ${usd(paid)}`);
      console.log(`  vault: ${ledger(st)}`);
      // With no perp held the keeper brings all of Phoenix's margin back, to the cent, so the queue is paid in full.
      const left = await (vaultProgram.account as any).withdrawalRequest.fetchNullable(request);
      expect(!left, `${left ? contracts(BigInt(left.shares.toString())) : ""} shares are still queued after the keeper's ticks`);
      expect(!st.perp || st.perp.equity === 0n, `${usd(st.perp?.equity ?? 0n)} is left on Phoenix with no perp held`);
      expect((await tokenBalance(conn, getAssociatedTokenAddressSync(st.vault.shareMint, alice.publicKey))) === 0n, "the holder still has shares");
      const pnl = aliceOut - aliceIn;
      console.log(`  the holder put in ${usd(aliceIn)} and took out ${usd(aliceOut)}: ${pnl >= 0n ? "+" : "-"}${usd(pnl < 0n ? -pnl : pnl)}`);
    });
  }
  return 0;
}

main()
  .catch(() => 1)
  .then((code) => {
    console.log("\n=== summary");
    for (const r of results) console.log(`${r.ok ? "PASS" : "FAIL"}  ${r.name}${r.note ? `\n      ${r.note}` : ""}`);
    process.exit(results.every((r) => r.ok) && code === 0 ? 0 : 1);
  });

/**
 * The gamma vaults' deploy, end to end, on the chain the basis deploy test uses:
 * - the mainnet stand-in with Vanna deployed from `config/mainnet.json`;
 * - Phoenix, Ember and Hawkeye with their three markets;
 * - the vault program deployed and set up by the basis deploy (`config/basis-vaults.json`);
 * - Vanna's options venue (`vanna_options`) initialized by its own admin with ETH, BTC and SOL listed.
 *
 * Then the gamma deploy from `config/gamma-vaults.json`. The test checks:
 * - every vault against Phoenix's listing, the venue and the config;
 * - that the oracle prices every share (`PhoenixGamma`) and the shares are registered as collateral;
 * - that a second run finds nothing to do, and that a live vault is updated only where the config differs;
 * - that the deploy refuses a venue that is missing or lists another feed, and a protocol with no room for the shares.
 *
 *   npm test          (needs the programs built (target/deploy/*.so, with vanna_options.so from
 *                      programs/vanna_options), their IDLs (target/idl), and the Phoenix chain:
 *                      cd tests/basis_vault && cargo test --test margin deploy_chain)
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { ComputeBudgetProgram, Keypair, PublicKey, SystemProgram, TransactionInstruction, TransactionMessage, VersionedTransaction } from "@solana/web3.js";
import { LiteSVM } from "litesvm";
import { FailedTransactionMetadata } from "litesvm-kit";
import { agentAs, REPO_DIR } from "../src/lib/chain";
import { loadConfig, NetworkConfig, pythFeedsOf } from "../src/lib/config";
import { oracleMetas } from "../src/lib/oracle";
import { assetConfigPda, priceBookPda, protocolConfigPda } from "../src/lib/pda";
import { protocolProgram } from "../src/protocols";
import { configIx, createContext, Ctx, fetchCore } from "../src/deploy/context";
import { Mode, run as runCore } from "../src/deploy/run";
import { LOADER, programDataPda, upgradeableProgramAccounts } from "../src/prediction/deploy";
import { configPda, createBasisContext, loadBasisConfig, readMarkets, readPhoenix, run as runBasis, SHARE_DECIMALS, shareMintPda, traderPda, VAULT_ELF, vaultId, marketOf, PHOENIX_PROGRAM_ID } from "../src/basis/deploy";
import {
  checkGammaConfig,
  createGammaContext,
  GammaConfig,
  gammaParams,
  gammaPlan,
  gammaStatus,
  gammaVaultPda,
  indexAccounts,
  loadGammaConfig,
  OPTIONS_PROGRAM,
  OPTIONS_VENUE,
  positionPda,
  run,
  shareOracleAccounts,
} from "../src/gamma/deploy";
import { KitLiteSVM } from "./litesvm-kit";
import { mainnetStandIn } from "./svm";

const SEND: Mode = { send: true, confirmed: true, keepGoing: false };
const CHAIN = path.join(REPO_DIR, "target", "basis-vault", "phoenix-chain.json.gz");
const OPTIONS_ELF = path.join(REPO_DIR, "target", "deploy", "vanna_options.so");

/** Phoenix and its markets, as `tests/basis_vault` wrote them; the stand-in keeps its own mainnet copy of any account it has. */
function loadPhoenix(svm: KitLiteSVM): void {
  if (!fs.existsSync(CHAIN)) {
    throw new Error(`${path.relative(REPO_DIR, CHAIN)} is missing: write it with \`cargo test --test margin deploy_chain\` in tests/basis_vault`);
  }
  const chain = JSON.parse(zlib.gunzipSync(fs.readFileSync(CHAIN)).toString("utf8"));
  for (const account of chain.accounts) {
    const key = new PublicKey(account.pubkey);
    if (svm.getAccount(key)) continue;
    svm.setAccount(key, { owner: new PublicKey(account.owner), lamports: account.lamports, executable: account.executable, data: Buffer.from(account.data, "base64"), rentEpoch: 0 });
  }
  svm.warpToSlot(BigInt(Math.max(Number(svm.getClock().slot), chain.slot)) + 1n);
}

/** A program as `solana program deploy` leaves it: upgradeable, `authority` its upgrade authority. */
function deployUpgradeable(svm: KitLiteSVM, program: PublicKey, authority: PublicKey, elf: string): void {
  const { programData, dataAccount, programAccount } = upgradeableProgramAccounts(program, authority, fs.readFileSync(elf));
  const rent = (data: Buffer) => Number(svm.minimumBalanceForRentExemption(BigInt(data.length)));
  svm.setAccount(programData, { owner: LOADER, lamports: rent(dataAccount), executable: false, data: dataAccount, rentEpoch: 0 });
  svm.setAccount(program, { owner: LOADER, lamports: rent(programAccount), executable: true, data: programAccount, rentEpoch: 0 });
  svm.warpToSlot(svm.getClock().slot + 1n);
}

function signed(svm: KitLiteSVM, payer: Keypair, ixs: TransactionInstruction[]): VersionedTransaction {
  const message = new TransactionMessage({ payerKey: payer.publicKey, recentBlockhash: svm.latestBlockhash(), instructions: ixs }).compileToV0Message();
  const tx = new VersionedTransaction(message);
  tx.sign([payer]);
  return tx;
}

/** Vanna's options venue as its own admin sets it up: initialized, and each gamma vault's underlying listed on its feed. */
async function setUpVenue(chain: ReturnType<typeof mainnetStandIn>, svm: KitLiteSVM, cfg: NetworkConfig, gammaCfg: GammaConfig) {
  const venueAdmin = chain.funded();
  const operator = Keypair.generate().publicKey;
  deployUpgradeable(svm, OPTIONS_PROGRAM, venueAdmin.publicKey, OPTIONS_ELF);
  const options = agentAs(chain.conn, venueAdmin, "vanna_options");
  const pda = (seed: string) => PublicKey.findProgramAddressSync([Buffer.from(seed)], OPTIONS_PROGRAM)[0];
  const limits = {
    openPaused: false,
    closePaused: false,
    intentTtlSecs: 60,
    cutoffSecs: 3_600,
    maxIntentUsdc: new anchor.BN(100_000_000_000),
    hourlyOpenUsdc: new anchor.BN(1_000_000_000_000),
    hourlyCloseUsdc: new anchor.BN(1_000_000_000_000),
    settlementBandBps: 200,
    settlementWindowSecs: 600,
    settlementFallbackSecs: 86_400,
    spreadPerContract: new anchor.BN(200_000),
    markTtlSecs: 120,
    priceMaxAgeSecs: 120,
    liquidationDiscountBps: 1_000,
    shortInitialBps: 2_500,
    shortMaintenanceBps: 1_500,
  };
  const init = await options.methods
    .initialize(operator, limits)
    .accountsPartial({
      admin: venueAdmin.publicKey,
      payer: venueAdmin.publicKey,
      programData: programDataPda(OPTIONS_PROGRAM),
      config: OPTIONS_VENUE,
      usdcMint: new PublicKey(cfg.assets.usdc.mint),
      escrow: pda("escrow"),
      buffer: pda("buffer"),
      tokenProgram: TOKEN_PROGRAM_ID,
      systemProgram: SystemProgram.programId,
    })
    .instruction();
  await chain.conn.sendTransaction(signed(svm, venueAdmin, [init]));
  const list = async (index: number, feed: string) => {
    const ix = await options.methods
      .setUnderlying(index, [...Buffer.from(feed, "hex")], 200, true)
      .accountsPartial({ admin: venueAdmin.publicKey, config: OPTIONS_VENUE })
      .instruction();
    await chain.conn.sendTransaction(signed(svm, venueAdmin, [ix]));
  };
  return { venueAdmin, list };
}

/** One share's price from the oracle (`get_price`, simulated), in dollars, with the checks it passed. */
async function sharePrice(svm: KitLiteSVM, payer: Keypair, core: Ctx, shareMint: PublicKey, accounts: PublicKey[]) {
  const query = { asset: shareMint, amount: new anchor.BN(10 ** SHARE_DECIMALS), liability: false };
  const ix = await core.oracle.methods.getPrice([query]).remainingAccounts(oracleMetas([priceBookPda(), ...accounts])).instruction();
  const tx = signed(svm, payer, [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }), ix]);
  const result = svm.simulateTransaction(tx);
  if (result instanceof FailedTransactionMetadata) throw new Error(`get_price failed: ${result.meta().logs().join("\n")}`);
  const data = Buffer.alloc(4 + 33);
  Buffer.from(result.meta().returnData().data()).copy(data);
  assert.equal(data.readUInt32LE(0), 1);
  const value = data.readBigUInt64LE(4) + (data.readBigUInt64LE(12) << 64n);
  return { usd: Number(value) / 1e9, checks: data[36] };
}

const steps = (plan: { phase: string; steps: unknown[] }[]) => plan.map(({ phase, steps }) => [phase, steps.length]);
const count = (plan: { steps: unknown[] }[]) => plan.flatMap((p) => p.steps).length;

/** The source's accounts as the price book stores them: Scope prices and Pyth feeds. */
const stored = (source: any) =>
  [source.config.scopePrices, source.config.pythPrice, source.config.pythFactor].filter((k: PublicKey) => !k.equals(PublicKey.default));

test("the gamma vaults deploy from config/gamma-vaults.json onto the options venue, every share is priced and registered, and a second run has nothing to do", async () => {
  // Mainnet as the gamma deploy finds it: Vanna, Phoenix, the vault program and its basis vaults.
  const svm = new KitLiteSVM();
  const chain = mainnetStandIn(svm as unknown as LiteSVM);
  const admin = chain.funded();
  chain.setUpgradeAuthority(admin.publicKey);
  const cfg: NetworkConfig = loadConfig("mainnet");
  cfg.protocol.treasury = Keypair.generate().publicKey.toBase58();
  const keeper = chain.funded();
  const basisCfg = { ...loadBasisConfig(), keeper: keeper.publicKey.toBase58() };
  const gammaCfg = loadGammaConfig();
  const feeds = [
    ...Object.values(basisCfg.vaults).flatMap((v) => (v.index.pyth ? [v.index.pyth] : [])),
    ...Object.values(gammaCfg.vaults).map((v) => v.feed),
  ];
  chain.pushPrices([...new Set([...pythFeedsOf(cfg).map((feed) => feed.id), ...feeds])]);
  for (const name of cfg.integrations) chain.markExecutable(protocolProgram(name));
  const core = createContext(cfg, chain.conn, admin);
  assert.equal(await runCore(core, SEND), 0, "Vanna deploys from config/mainnet.json");
  loadPhoenix(svm);
  const basis = createBasisContext(basisCfg, chain.conn, admin);
  const program = vaultId(basis);
  deployUpgradeable(svm, program, admin.publicKey, VAULT_ELF);
  assert.equal(await runBasis(basis, core, SEND), 0, "the basis deploy initializes the vault program");

  const gamma = createGammaContext(gammaCfg, chain.conn, admin);
  // The venue must be live, and list each vault's underlying on the feed the config names.
  await assert.rejects(gammaPlan(gamma, core), /options venue .* is not live/);
  const { list } = await setUpVenue(chain, svm, cfg, gammaCfg);
  await assert.rejects(gammaPlan(gamma, core), /underlying 2 is not listed/);
  for (const spec of Object.values(gammaCfg.vaults)) await list(spec.underlying, spec.feed);
  const wrongFeed: GammaConfig = structuredClone(gammaCfg);
  wrongFeed.vaults.ETH.feed = gammaCfg.vaults.BTC.feed;
  await assert.rejects(gammaPlan(createGammaContext(wrongFeed, chain.conn, admin), core), /ETH: the venue's underlying 0 is listed with feed ff61/);
  // Only the vault program's admin.
  const stranger = chain.funded();
  await assert.rejects(gammaPlan(createGammaContext(gammaCfg, chain.conn, stranger), createContext(cfg, chain.conn, stranger)), /admin is/);

  // No room for three more tokens on a margin: refused before anything is sent.
  const protocol = await fetchCore(core, "protocolConfig", protocolConfigPda()[0]);
  const allowed = protocol.allowedTokens.filter((i: number) => i !== 65535).length;
  const tight = await configIx(core, { marginLimits: { maxAssets: allowed + protocol.maxDebtsPerMargin, maxDebts: protocol.maxDebtsPerMargin } });
  await chain.conn.sendTransaction(signed(svm, admin, [tight]));
  await assert.rejects(gammaPlan(gamma, core), /do not fit/);
  const restore = await configIx(core, { marginLimits: { maxAssets: protocol.maxAssetsPerMargin, maxDebts: protocol.maxDebtsPerMargin } });
  await chain.conn.sendTransaction(signed(svm, admin, [restore]));

  const vaults = Object.keys(gammaCfg.vaults).length;
  const first = await gammaPlan(gamma, core);
  // The integration is the basis deploy's already: each share's price and registration only.
  assert.deepEqual(steps(first), [["vaults", vaults], ["vanna", vaults]]);
  assert.equal(await run(gamma, core, SEND), 0);

  const phoenix = await readPhoenix(chain.conn);
  const markets = await readMarkets(chain.conn, phoenix.perpAssetMap);
  const config: any = await (gamma.vault.account as any).config.fetch(configPda(program));
  const book: any = await (core.oracle.account as any).priceBook.fetch(priceBookPda());
  const sources = new Map(book.sources.slice(0, book.count).map((s: any) => [s.mint.toBase58(), s]));
  const usdcKeys = stored(sources.get(config.usdcMint.toBase58()));
  const phusdKeys = stored(sources.get(config.phoenixMint.toBase58()));
  const after = await fetchCore(core, "protocolConfig", protocolConfigPda()[0]);
  for (const [symbol, spec] of Object.entries(gammaCfg.vaults)) {
    const assetMint = new PublicKey(spec.assetMint);
    const gammaVault = gammaVaultPda(program, assetMint);
    const v: any = await (gamma.vault.account as any).gammaVault.fetch(gammaVault);
    const market = marketOf(markets, symbol);
    assert.ok(v.assetMint.equals(assetMint), `${symbol} asset`);
    assert.equal(v.underlying, spec.underlying, `${symbol} on the venue's underlying ${spec.underlying}`);
    assert.equal(v.assetId, market.assetId, `${symbol} market`);
    assert.ok(v.orderbook.equals(market.orderbook));
    assert.equal(v.tickSize.toString(), market.tickSize.toString());
    assert.equal(v.baseLotDecimals, market.baseLotDecimals);
    assert.ok(v.shareMint.equals(shareMintPda(program, gammaVault)));
    assert.ok(v.usdcAccount.equals(getAssociatedTokenAddressSync(config.usdcMint, v.authority, true)), `${symbol}: its idle USDC is its authority's USDC account`);
    assert.ok(v.traderAccount.equals(traderPda(v.authority)));
    assert.ok((await chain.conn.getAccountInfo(v.traderAccount))?.owner.equals(PHOENIX_PROGRAM_ID), `${symbol}: its Phoenix trader is registered`);
    assert.ok(v.optionsPosition.equals(positionPda(v.authority)));
    assert.ok((await chain.conn.getAccountInfo(v.optionsPosition))?.owner.equals(OPTIONS_PROGRAM), `${symbol}: its position on the venue is open`);
    const params = gammaParams(spec.params);
    for (const [name, value] of Object.entries(params)) assert.equal(v.params[name].toString(), value.toString(), `${symbol} ${name}`);

    // Vanna: the share is priced by the vault itself and is collateral, up to its cap, arriving only through the vault.
    const source: any = sources.get(v.shareMint.toBase58());
    assert.equal(source?.kind, 5, `${symbol} shares priced as a gamma vault's`);
    assert.ok(source.config.receiptAccount.equals(gammaVault) && source.config.receiptProgram.equals(program));
    const asset: any = await fetchCore(core, "assetConfig", assetConfigPda(v.shareMint)[0]);
    assert.ok(asset?.collateralEnabled, `${symbol} shares are collateral`);
    assert.equal(asset.depositsEnabled, spec.share.deposit ?? true);
    assert.equal(asset.maxCollateralPerMargin.toString(), (BigInt(spec.share.maxCollateralPerMargin!) * 10n ** BigInt(SHARE_DECIMALS)).toString());
    assert.ok(after.allowedTokens.includes(asset.assetIndex), `${symbol} shares on the allow-list`);

    // The oracle prices a share before the first deposit at the vault's virtual dollar.
    const accounts = shareOracleAccounts(
      { symbol, gammaVault, authority: v.authority, shareMint: v.shareMint, usdcAccount: v.usdcAccount, trader: v.traderAccount, optionsPosition: v.optionsPosition, orderbook: v.orderbook },
      phoenix,
      spec.feed,
      indexAccounts(core, spec),
      phusdKeys,
      usdcKeys,
    );
    const price = await sharePrice(svm, admin, core, v.shareMint, accounts);
    assert.ok(Math.abs(price.usd - 1) < 1e-6, `${symbol}: one share is $1 before the first deposit, not $${price.usd}`);
  }

  assert.equal(count(await gammaPlan(gamma, core)), 0, "a second run has nothing to do");
  await gammaStatus(gamma, core);

  // The keeper closes ETH deposits: the deploy leaves that to the keeper.
  const eth = gammaVaultPda(program, new PublicKey(gammaCfg.vaults.ETH.assetMint));
  const close = await gamma.vault.methods.setGammaDepositsOpen(false).accountsPartial({ signer: keeper.publicKey, config: configPda(program), gammaVault: eth }).instruction();
  await chain.conn.sendTransaction(signed(svm, keeper, [close]));
  assert.equal(count(await gammaPlan(gamma, core)), 0, "the keeper's deposit switch is not drift");

  // A changed cap updates that vault alone, and keeps deposits as the keeper left them.
  const changed: GammaConfig = structuredClone(gammaCfg);
  changed.vaults.ETH.params.maxCalls = "50";
  changed.vaults.ETH.params.minIdleBps = 1_500;
  const update = createGammaContext(changed, chain.conn, admin);
  const plan = await gammaPlan(update, core);
  assert.deepEqual(steps(plan), [["vaults", 1], ["vanna", 0]]);
  assert.match((plan[0].steps[0] as any).what, /update the ETH gamma vault's caps/);
  assert.equal(await run(update, core, SEND), 0);
  const ethVault: any = await (gamma.vault.account as any).gammaVault.fetch(eth);
  assert.equal(ethVault.params.maxCalls.toString(), (50n * 1_000_000n).toString());
  assert.equal(ethVault.params.minIdleBps, 1_500);
  assert.equal(ethVault.params.depositsOpen, false, "still closed by the keeper");
  assert.equal(count(await gammaPlan(update, core)), 0);
});

test("the gamma vault config is checked before anything is sent", () => {
  const cfg = loadGammaConfig();
  checkGammaConfig(cfg);
  const variant = (change: (c: GammaConfig) => void) => {
    const c: GammaConfig = structuredClone(cfg);
    change(c);
    return () => checkGammaConfig(c);
  };
  assert.throws(variant((c) => (c.vaults.COPY = c.vaults.ETH)), /listed twice/);
  assert.throws(variant((c) => (c.vaults.ETH.assetMint = "not-a-key")));
  assert.throws(variant((c) => (c.vaults.ETH.underlying = c.vaults.BTC.underlying)), /another vault's/);
  assert.throws(variant((c) => (c.vaults.ETH.feed = "abc")), /Pyth feed/);
  assert.throws(variant((c) => (c.vaults.ETH.index = {})), /no price account/);
  assert.throws(variant((c) => (c.vaults.ETH.params.callCollateralBps = 2_000)), /callCollateralBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.maxStrikeBps = 6_000)), /strike range/);
  assert.throws(variant((c) => (c.vaults.ETH.params.minStrikeBps = 3_000)), /strike range/);
  assert.throws(variant((c) => (c.vaults.ETH.params.maxExpirySecs = 9 * 86_400)), /maxExpirySecs/);
  assert.throws(variant((c) => (c.vaults.ETH.params.minPremiumBps = 10_000)), /minPremiumBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.optionBandBps = 2_500)), /optionBandBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.minIdleBps = 10_001)), /minIdleBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.keeperBandBps = 60)), /keeperBandBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.marginBps = 500)), /marginBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.maxCalls = "lots")));
});

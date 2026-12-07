/**
 * The Phoenix basis vaults' deploy, end to end: the mainnet stand-in with Vanna deployed from `config/mainnet.json`,
 * Phoenix, Ember and Hawkeye with their three markets (the chain `tests/basis_vault` writes from Phoenix's own LiteSVM
 * fixture), then the vault program deployed and set up from `config/basis-vaults.json`. The test checks every vault
 * against Phoenix's listing and the config, that the oracle prices every share, that a second run finds nothing to
 * do, and that a live vault is updated only where the config differs.
 *
 *   npm test          (needs the programs built, target/deploy/*.so, and the Phoenix chain:
 *                      cd tests/basis_vault && cargo test --test margin deploy_chain)
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync } from "@solana/spl-token";
import { ComputeBudgetProgram, Keypair, PublicKey, TransactionMessage, VersionedTransaction } from "@solana/web3.js";
import { LiteSVM } from "litesvm";
import { FailedTransactionMetadata } from "litesvm-kit";
import { REPO_DIR } from "../src/lib/chain";
import { loadConfig, NetworkConfig, pythFeedsOf } from "../src/lib/config";
import { oracleMetas } from "../src/lib/oracle";
import { assetConfigPda, integrationPda, priceBookPda, protocolConfigPda, VALIDATOR } from "../src/lib/pda";
import { protocolProgram } from "../src/protocols";
import { createContext, Ctx, fetchCore } from "../src/deploy/context";
import { Mode, run as runCore } from "../src/deploy/run";
import { LOADER, programState, upgradeableProgramAccounts } from "../src/prediction/deploy";
import {
  basisPlan,
  basisStatus,
  basisVaultPda,
  BasisConfig,
  checkBasisConfig,
  configPda,
  createBasisContext,
  indexAccounts,
  JUPITER_PROGRAM_ID,
  loadBasisConfig,
  marketOf,
  NATIVE_MINT,
  PHOENIX_PROGRAM_ID,
  readMarkets,
  readPhoenix,
  run,
  SHARE_DECIMALS,
  shareMintPda,
  shareOracleAccounts,
  splinePda,
  traderPda,
  VAULT_ELF,
  vaultId,
  vaultParams,
} from "../src/basis/deploy";
import { KitLiteSVM } from "./litesvm-kit";
import { mainnetStandIn } from "./svm";

const SEND: Mode = { send: true, confirmed: true, keepGoing: false };
const CHAIN = path.join(REPO_DIR, "target", "basis-vault", "phoenix-chain.json.gz");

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
  // Programs are invocable from the slot after the one they were written in.
  svm.warpToSlot(BigInt(Math.max(Number(svm.getClock().slot), chain.slot)) + 1n);
}

/** The vault program, as `deploy-program` writes it on a fork: upgradeable, with `authority` able to upgrade it. */
function deployVault(svm: KitLiteSVM, program: PublicKey, authority: PublicKey): void {
  const { programData, dataAccount, programAccount } = upgradeableProgramAccounts(program, authority, fs.readFileSync(VAULT_ELF));
  const rent = (data: Buffer) => Number(svm.minimumBalanceForRentExemption(BigInt(data.length)));
  svm.setAccount(programData, { owner: LOADER, lamports: rent(dataAccount), executable: false, data: dataAccount, rentEpoch: 0 });
  svm.setAccount(program, { owner: LOADER, lamports: rent(programAccount), executable: true, data: programAccount, rentEpoch: 0 });
  svm.warpToSlot(svm.getClock().slot + 1n);
}

/** Mainnet as the basis deploy finds it: Vanna live from `config/mainnet.json`, Phoenix and its markets, fresh prices. */
async function setUp() {
  // Phoenix's mainnet programs are SBPF v3, which only LiteSVM 1.x runs.
  const svm = new KitLiteSVM();
  const chain = mainnetStandIn(svm as unknown as LiteSVM);
  const admin = chain.funded();
  chain.setUpgradeAuthority(admin.publicKey);
  const cfg: NetworkConfig = loadConfig("mainnet");
  cfg.protocol.treasury = Keypair.generate().publicKey.toBase58();
  const basisCfg: BasisConfig = loadBasisConfig();
  const indexFeeds = Object.values(basisCfg.vaults).flatMap((v) => (v.index.pyth ? [v.index.pyth] : []));
  chain.pushPrices([...new Set([...pythFeedsOf(cfg).map((feed) => feed.id), ...indexFeeds])]);
  for (const name of cfg.integrations) chain.markExecutable(protocolProgram(name));
  const core = createContext(cfg, chain.conn, admin);
  assert.equal(await runCore(core, SEND), 0, "Vanna deploys from config/mainnet.json");
  loadPhoenix(svm);
  const keeper = chain.funded();
  return { chain, svm, admin, cfg, core, keeper, basisCfg: { ...basisCfg, keeper: keeper.publicKey.toBase58() } };
}

/** One share's price from the oracle (`get_price`, simulated), in dollars, with the checks it passed. */
async function sharePrice(svm: KitLiteSVM, payer: Keypair, core: Ctx, shareMint: PublicKey, accounts: PublicKey[]) {
  const query = { asset: shareMint, amount: new anchor.BN(10 ** SHARE_DECIMALS), liability: false };
  const ix = await core.oracle.methods.getPrice([query]).remainingAccounts(oracleMetas([priceBookPda(), ...accounts])).instruction();
  const message = new TransactionMessage({
    payerKey: payer.publicKey,
    recentBlockhash: svm.latestBlockhash(),
    instructions: [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }), ix],
  }).compileToV0Message();
  const tx = new VersionedTransaction(message);
  tx.sign([payer]);
  const result = svm.simulateTransaction(tx);
  if (result instanceof FailedTransactionMetadata) throw new Error(`get_price failed: ${result.meta().logs().join("\n")}`);
  // `Vec<PriceResult>`: its length (u32), then value (u128), borrow value (u128) and checks (u8); trailing zeros are cut.
  const data = Buffer.alloc(4 + 33);
  Buffer.from(result.meta().returnData().data()).copy(data);
  assert.equal(data.readUInt32LE(0), 1);
  const value = data.readBigUInt64LE(4) + (data.readBigUInt64LE(12) << 64n);
  return { usd: Number(value) / 1e9, checks: data[36] };
}

const steps = (plan: { phase: string; steps: unknown[] }[]) => plan.map(({ phase, steps }) => [phase, steps.length]);

test("the basis vaults deploy from config/basis-vaults.json, every share is priced and registered, and a second run has nothing to do", async () => {
  const { chain, svm, admin, cfg, core, keeper, basisCfg } = await setUp();
  const basis = createBasisContext(basisCfg, chain.conn, admin);
  const program = vaultId(basis);
  deployVault(svm, program, admin.publicKey);
  assert.ok((await programState(chain.conn, program)).authority?.equals(admin.publicKey));

  // The keeper must be set, and only the upgrade authority can initialize the program.
  await assert.rejects(basisPlan(createBasisContext(loadBasisConfig(), chain.conn, admin), core), /keeper.*REPLACE/);
  const stranger = chain.funded();
  await assert.rejects(basisPlan(createBasisContext(basisCfg, chain.conn, stranger), createContext(cfg, chain.conn, stranger)), /upgrade authority/);

  const vaults = Object.keys(basisCfg.vaults).length;
  const first = await basisPlan(basis, core);
  // Vanna: PHUSD's price, each share's price and registration, the integration.
  assert.deepEqual(steps(first), [["config", 1], ["vaults", vaults], ["vanna", 1 + vaults + 1]]);
  assert.equal(await run(basis, core, SEND), 0);

  // The program's config: Phoenix's own accounts, read from its global config.
  const phoenix = await readPhoenix(chain.conn);
  const config: any = await (basis.vault.account as any).config.fetch(configPda(program));
  assert.ok(config.admin.equals(admin.publicKey) && config.keeper.equals(keeper.publicKey));
  assert.ok(config.usdcMint.equals(new PublicKey(cfg.assets.usdc.mint)));
  assert.ok(config.phoenixMint.equals(phoenix.collateralMint), "PHUSD, Phoenix's collateral");
  assert.ok(config.perpAssetMap.equals(phoenix.perpAssetMap) && config.withdrawQueue.equals(phoenix.withdrawQueue));
  assert.ok(config.globalVault.equals(phoenix.globalVault));
  assert.ok(config.swapProgram.equals(JUPITER_PROGRAM_ID));
  assert.equal(config.paused, false);

  // Each vault: at its asset's address, on the Phoenix market of its symbol, at the config's parameters.
  const markets = await readMarkets(chain.conn, phoenix.perpAssetMap);
  const book: any = await (core.oracle.account as any).priceBook.fetch(priceBookPda());
  const sources = new Map(book.sources.slice(0, book.count).map((s: any) => [s.mint.toBase58(), s]));
  const protocol = await fetchCore(core, "protocolConfig", protocolConfigPda()[0]);
  // PHUSD is priced as USDC, from the same accounts: the stored setting, read back, gives the accounts a price needs.
  const phusd: any = sources.get(phoenix.collateralMint.toBase58());
  const usdcSource: any = sources.get(cfg.assets.usdc.mint);
  assert.equal(phusd?.kind, 1);
  assert.equal(JSON.stringify(phusd.config), JSON.stringify(usdcSource.config));
  const phusdKeys = [phusd.config.scopePrices, phusd.config.pythPrice, phusd.config.pythFactor].filter((k: PublicKey) => !k.equals(PublicKey.default));
  for (const [symbol, spec] of Object.entries(basisCfg.vaults)) {
    const assetMint = new PublicKey(spec.assetMint);
    const basisVault = basisVaultPda(program, assetMint);
    const v: any = await (basis.vault.account as any).basisVault.fetch(basisVault);
    const market = marketOf(markets, symbol);
    assert.equal(v.assetId, market.assetId, `${symbol} market`);
    assert.ok(v.orderbook.equals(market.orderbook) && v.splineCollection.equals(splinePda(market.orderbook)), `${symbol} order book`);
    assert.equal(v.tickSize.toString(), market.tickSize.toString());
    assert.equal(v.baseLotDecimals, market.baseLotDecimals);
    assert.ok(v.assetMint.equals(assetMint));
    assert.equal(Object.keys(v.kind)[0], assetMint.equals(NATIVE_MINT) ? "nativeSol" : "spot", `${symbol} kind`);
    const mint = await chain.conn.getAccountInfo(assetMint);
    assert.ok(v.assetTokenProgram.equals(mint!.owner), `${symbol} token program, from its mint`);
    assert.ok(v.shareMint.equals(shareMintPda(program, basisVault)));
    assert.ok(v.traderAccount.equals(traderPda(v.authority)), `${symbol} trader`);
    const trader = await chain.conn.getAccountInfo(v.traderAccount);
    assert.ok(trader?.owner.equals(PHOENIX_PROGRAM_ID), `${symbol}: its Phoenix trader is registered`);
    if (assetMint.equals(NATIVE_MINT)) assert.ok(v.assetAccount.equals(PublicKey.default));
    else assert.ok(v.assetAccount.equals(getAssociatedTokenAddressSync(assetMint, v.authority, true, v.assetTokenProgram)));
    const params = vaultParams(spec.params, v.assetDecimals);
    for (const [name, value] of Object.entries(params)) assert.equal(v[name].toString(), value.toString(), `${symbol} ${name}`);

    // Vanna: the share is priced by the vault itself and is collateral, up to its cap, arriving only through the vault.
    const source: any = sources.get(v.shareMint.toBase58());
    assert.equal(source?.kind, 4, `${symbol} shares priced as a basis vault's`);
    assert.ok(source.config.receiptAccount.equals(basisVault) && source.config.receiptProgram.equals(program));
    const asset: any = await fetchCore(core, "assetConfig", assetConfigPda(v.shareMint)[0]);
    assert.ok(asset?.collateralEnabled, `${symbol} shares are collateral`);
    assert.equal(asset.depositsEnabled, spec.share.deposit ?? true);
    assert.equal(asset.maxCollateralPerMargin.toString(), (BigInt(spec.share.maxCollateralPerMargin!) * 10n ** BigInt(SHARE_DECIMALS)).toString());
    assert.ok(protocol.allowedTokens.includes(asset.assetIndex), `${symbol} shares on the allow-list`);

    // The oracle prices a share before the first deposit at the vault's virtual dollar.
    const accounts = shareOracleAccounts(
      { symbol, basisVault, assetMint, assetTokenProgram: v.assetTokenProgram, authority: v.authority, shareMint: v.shareMint, trader: v.traderAccount, assetAccount: assetMint.equals(NATIVE_MINT) ? null : v.assetAccount, orderbook: v.orderbook },
      phoenix,
      indexAccounts(core, spec),
      phusdKeys,
    );
    const price = await sharePrice(svm, admin, core, v.shareMint, accounts);
    assert.ok(Math.abs(price.usd - 1) < 1e-6, `${symbol}: one share is $1 before the first deposit, not $${price.usd}`);
  }

  const integration = await fetchCore(core, "integration", integrationPda(program)[0]);
  assert.ok(integration?.enabled && integration.validator.equals(VALIDATOR), "the vault program's calls are checked by vanna_validator");

  assert.equal((await basisPlan(basis, core)).flatMap((p) => p.steps).length, 0, "a second run has nothing to do");
  await basisStatus(basis, core);

  // The keeper closes ETH deposits: the deploy leaves that to the keeper.
  const eth = basisVaultPda(program, new PublicKey(basisCfg.vaults.ETH.assetMint));
  const close = await basis.vault.methods.setDepositsOpen(false).accountsPartial({ signer: keeper.publicKey, config: configPda(program), basisVault: eth }).instruction();
  await chain.conn.sendTransaction(signed(svm, keeper, [close]));
  assert.equal((await basisPlan(basis, core)).flatMap((p) => p.steps).length, 0, "the keeper's deposit switch is not drift");

  // A changed cap updates that vault alone, and keeps deposits as the keeper left them.
  const changed: BasisConfig = structuredClone(basisCfg);
  changed.vaults.ETH.params.maxDepositUsd = "200000";
  const newKeeper = Keypair.generate().publicKey;
  changed.keeper = newKeeper.toBase58();
  const update = createBasisContext(changed, chain.conn, admin);
  const plan = await basisPlan(update, core);
  assert.deepEqual(steps(plan), [["config", 1], ["vaults", 1], ["vanna", 0]]);
  assert.match((plan[1].steps[0] as any).what, /update the ETH vault/);
  assert.equal(await run(update, core, SEND), 0);
  const ethVault: any = await (basis.vault.account as any).basisVault.fetch(eth);
  assert.equal(ethVault.maxDepositUsd.toString(), (200_000n * 1_000_000n).toString());
  assert.equal(ethVault.depositsOpen, false, "still closed by the keeper");
  const updated: any = await (basis.vault.account as any).config.fetch(configPda(program));
  assert.ok(updated.keeper.equals(newKeeper) && updated.admin.equals(admin.publicKey) && updated.paused === false);
  assert.equal((await basisPlan(update, core)).flatMap((p) => p.steps).length, 0);
});

function signed(svm: KitLiteSVM, payer: Keypair, ixs: anchor.web3.TransactionInstruction[]): VersionedTransaction {
  const message = new TransactionMessage({ payerKey: payer.publicKey, recentBlockhash: svm.latestBlockhash(), instructions: ixs }).compileToV0Message();
  const tx = new VersionedTransaction(message);
  tx.sign([payer]);
  return tx;
}

test("the basis vault config is checked before anything is sent", () => {
  const cfg = loadBasisConfig();
  checkBasisConfig(cfg);
  const variant = (change: (c: BasisConfig) => void) => {
    const c: BasisConfig = structuredClone(cfg);
    change(c);
    return () => checkBasisConfig(c);
  };
  assert.throws(variant((c) => (c.vaults.COPY = c.vaults.ETH)), /listed twice/);
  assert.throws(variant((c) => (c.vaults.ETH.assetMint = "not-a-key")));
  assert.throws(variant((c) => (c.vaults.ETH.index = { pyth: "abc" })), /Pyth feed/);
  assert.throws(variant((c) => (c.vaults.ETH.index = {})), /no price account/);
  assert.throws(variant((c) => (c.vaults.ETH.params.slippageBps = 5)), /slippageBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.keeperBandBps = 200)), /keeperBandBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.marginBps = 500)), /marginBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.maxOiShareBps = 0)), /maxOiShareBps/);
  assert.throws(variant((c) => (c.vaults.ETH.params.targetMarginBps = 5_000)), /targetMarginBps/);
  // The SOL vault's SOL is its own margin: no target above the floor.
  assert.doesNotThrow(variant((c) => (c.vaults.SOL.params.targetMarginBps = 0)));
  assert.throws(variant((c) => (c.vaults.ETH.params.maxDepositUsd = "lots")));
});

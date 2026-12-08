/**
 * The Prediction Earn Vault deploy, end to end: Vanna deployed from `config/mainnet.json` in the mainnet stand-in,
 * World's prediCt and its snapshotted markets beside it (`tests/fixtures/prediction/world`), then the vault deployed
 * and set up from `config/prediction-vault.json`. The test checks that every market's pool lends in Vanna's USDC
 * reserve, that a second run finds nothing to do, and that a policy change is one step.
 *
 *   npm test          (needs the Vanna programs and outcome_yield_pool built: target/deploy/*.so)
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import { BN } from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync, TOKEN_2022_PROGRAM_ID } from "@solana/spl-token";
import { Keypair, PublicKey } from "@solana/web3.js";
import { LiteSVM } from "litesvm";
import { REPO_DIR } from "../src/lib/chain";
import { loadConfig, NetworkConfig, pythFeedsOf } from "../src/lib/config";
import { protocolConfigPda, reservePda, shareMintPda } from "../src/lib/pda";
import { protocolProgram } from "../src/protocols";
import { createContext, fetchCore } from "../src/deploy/context";
import { execute, Mode, plan } from "../src/deploy/run";
import {
  allowedMarketPda,
  CASH_MINT,
  checkVaultConfig,
  configPda,
  createVaultContext,
  LOADER,
  lossBudgetUsedAt,
  loadVaultConfig,
  MAX_SWAP_LOSS_BPS_CAP,
  MERGE_LOSS_BUDGET_PPB,
  MERGE_LOSS_WINDOW_SECS,
  poolAccounts,
  PREDICT_PROGRAM_ID,
  programState,
  readMarket,
  run,
  upgradeableProgramAccounts,
  USDC_MINT,
  VANNA_PROGRAM_ID,
  VAULT_ELF,
  vaultId,
  vaultPlan,
  vaultStatus,
} from "../src/prediction/deploy";
import { mainnetStandIn } from "./svm";

const SEND: Mode = { send: true, confirmed: true, keepGoing: false };
const WORLD = path.join(REPO_DIR, "tests", "fixtures", "prediction", "world");

/** World's prediCt program and the market accounts snapshotted with it. */
function loadWorld(svm: LiteSVM): void {
  svm.addProgram(PREDICT_PROGRAM_ID, zlib.gunzipSync(fs.readFileSync(path.join(WORLD, "predict.so.gz"))));
  for (const file of fs.readdirSync(path.join(WORLD, "accounts")).filter((f) => f.endsWith(".json"))) {
    const doc = JSON.parse(fs.readFileSync(path.join(WORLD, "accounts", file), "utf8"));
    svm.setAccount(new PublicKey(doc.pubkey), {
      owner: new PublicKey(doc.owner),
      lamports: doc.lamports,
      executable: doc.executable,
      data: Buffer.from(doc.data, "base64"),
      rentEpoch: 0,
    });
  }
}

/** The vault's program, as `deploy-program` writes it on a fork: upgradeable, with `authority` able to upgrade it. */
function deployVault(svm: LiteSVM, program: PublicKey, authority: PublicKey): void {
  const { programData, dataAccount, programAccount } = upgradeableProgramAccounts(program, authority, fs.readFileSync(VAULT_ELF));
  const rent = (data: Buffer) => Number(svm.minimumBalanceForRentExemption(BigInt(data.length)));
  svm.setAccount(programData, { owner: LOADER, lamports: rent(dataAccount), executable: false, data: dataAccount, rentEpoch: 0 });
  svm.setAccount(program, { owner: LOADER, lamports: rent(programAccount), executable: true, data: programAccount, rentEpoch: 0 });
  // A program is invocable from the slot after the one it was deployed in.
  svm.warpToSlot(svm.getClock().slot + 1n);
}

/** Vanna live from `config/mainnet.json`, with World beside it: what the vault deploys onto. */
async function setUp() {
  const chain = mainnetStandIn();
  const admin = chain.funded();
  chain.setUpgradeAuthority(admin.publicKey);
  const cfg: NetworkConfig = loadConfig("mainnet");
  cfg.protocol.treasury = Keypair.generate().publicKey.toBase58();
  chain.pushPrices(pythFeedsOf(cfg).map((feed) => feed.id));
  for (const name of cfg.integrations) chain.markExecutable(protocolProgram(name));
  const ctx = createContext(cfg, chain.conn, admin);
  assert.equal(await execute(ctx, await plan(ctx), SEND), 0, "Vanna deploys from config/mainnet.json");
  loadWorld(chain.svm);
  return { chain, admin, ctx };
}

test("the vault deploys from config/prediction-vault.json, every pool lends in Vanna's USDC reserve, and a second run has nothing to do", async () => {
  const { chain, admin, ctx } = await setUp();
  const vaultCfg = loadVaultConfig();
  const vault = createVaultContext(vaultCfg, chain.conn, admin);
  const program = vaultId(vault);
  deployVault(chain.svm, program, admin.publicKey);
  assert.ok((await programState(chain.conn, program)).authority?.equals(admin.publicKey));

  // Only the upgrade authority can bootstrap the vault's admin.
  await assert.rejects(vaultPlan(createVaultContext(vaultCfg, chain.conn, chain.funded())), /upgrade authority/);

  const markets = Object.keys(vaultCfg.markets).length;
  const first = await vaultPlan(vault);
  assert.deepEqual(first.map(({ phase, steps }) => [phase, steps.length]), [["config", 1], ["markets", markets], ["pools", markets]]);
  assert.equal(await run(vault, ctx, SEND), 0);

  const config: any = await (vault.vault.account as any).config.fetch(configPda(program));
  assert.ok(config.admin.equals(admin.publicKey));
  assert.ok(config.resolver.equals(admin.publicKey), "resolver \"admin\" is the signing admin");
  assert.ok(config.keeper.equals(admin.publicKey), "keeper \"admin\" is the signing admin");
  assert.equal(config.maxSwapLossBps, vaultCfg.maxSwapLossBps);
  assert.ok(config.pendingAdmin.equals(PublicKey.default), "no admin handover is open");

  const usdcReserve = reservePda(USDC_MINT)[0];
  const reserve = await fetchCore(ctx, "reserve", usdcReserve);
  assert.ok(ctx.core.programId.equals(VANNA_PROGRAM_ID), "the vault is built for this Vanna");
  for (const [name, spec] of Object.entries(vaultCfg.markets)) {
    const market = new PublicKey(spec.market);
    const view = await readMarket(chain.conn, name, market);
    assert.ok(await chain.conn.getAccountInfo(allowedMarketPda(program, market)), `${name} is allowed`);
    const a = poolAccounts(program, market, view);
    const pool: any = await (vault.vault.account as any).pool.fetch(a.pool);
    assert.ok(pool.market.equals(market));
    assert.ok(pool.vannaReserve.equals(usdcReserve), `the ${name} pool lends in Vanna's USDC reserve`);
    assert.ok(pool.vannaProtocolConfig.equals(protocolConfigPda()[0]));
    assert.ok(pool.vannaLiquidityVault.equals(reserve.liquidityVault));
    assert.ok(pool.vannaShareMint.equals(shareMintPda(USDC_MINT)[0]));
    assert.ok(pool.yesMint.equals(view.yesMint) && pool.noMint.equals(view.noMint), `${name} outcome mints`);
    for (const key of ["poolCash", "poolYes", "poolNo", "poolUsdc", "poolVannaShares", "yesShareMint", "noShareMint"] as const) {
      assert.ok(pool[key].equals(a[key]), `${name} ${key}`);
      assert.ok(await chain.conn.getAccountInfo(a[key]), `${name} ${key} exists`);
    }
    assert.ok(a.poolCash.equals(getAssociatedTokenAddressSync(CASH_MINT, a.pool, true, TOKEN_2022_PROGRAM_ID)), `${name} CASH account`);
    assert.deepEqual(Object.keys(pool.status), ["open"]);
    assert.equal(lossBudgetUsedAt(pool.lossBudget, 0n), 0n, `${name} starts with its whole loss budget`);
    assert.equal(pool.lossBudget.totalLoss.toString(), "0");
  }

  assert.equal((await vaultPlan(vault)).flatMap((p) => p.steps).length, 0, "a second run has nothing to do");

  // A new keeper and loss cap are one `set_swap_policy`.
  const keeper = Keypair.generate().publicKey;
  vaultCfg.keeper = keeper.toBase58();
  vaultCfg.maxSwapLossBps = 25;
  const change = await vaultPlan(vault);
  assert.deepEqual(change.flatMap((p) => p.steps.map((s) => s.what.split(":")[0])), ["set the swap policy"]);
  assert.equal(await execute(ctx, change, SEND), 0);
  const updated: any = await (vault.vault.account as any).config.fetch(configPda(program));
  assert.ok(updated.keeper.equals(keeper));
  assert.equal(updated.maxSwapLossBps, 25);

  await vaultStatus(vault);
});

test("the vault config is checked against the program's bounds before anything is sent", () => {
  const cfg = loadVaultConfig();
  assert.equal(MAX_SWAP_LOSS_BPS_CAP, 100, "read from the vault's IDL");
  checkVaultConfig({ ...cfg, maxSwapLossBps: MAX_SWAP_LOSS_BPS_CAP });
  assert.throws(() => checkVaultConfig({ ...cfg, maxSwapLossBps: MAX_SWAP_LOSS_BPS_CAP + 1 }), /maxSwapLossBps/);
  assert.throws(() => checkVaultConfig({ ...cfg, maxSwapLossBps: -1 }), /maxSwapLossBps/);
  assert.throws(() => checkVaultConfig({ ...cfg, maxSwapLossBps: 1.5 }), /maxSwapLossBps/);
  const [first] = Object.values(cfg.markets);
  assert.throws(() => checkVaultConfig({ ...cfg, markets: { a: first, b: first } }), /listed twice/);
  assert.throws(() => checkVaultConfig({ ...cfg, keeper: "not-a-key" }));
});

test("the loss budget a status shows refills as the program's does", () => {
  // 10 bp of a pool is 1,000,000 ppb; it refills linearly over the window (`LossBudget::used_at`).
  assert.equal(MERGE_LOSS_BUDGET_PPB, 1_000_000n);
  const full = { usedPpb: new BN(MERGE_LOSS_BUDGET_PPB.toString()), updatedAt: new BN(1_000) };
  assert.equal(lossBudgetUsedAt(full, 1_000n), MERGE_LOSS_BUDGET_PPB);
  assert.equal(lossBudgetUsedAt(full, 1_000n + MERGE_LOSS_WINDOW_SECS / 2n), MERGE_LOSS_BUDGET_PPB / 2n);
  assert.equal(lossBudgetUsedAt(full, 1_000n + MERGE_LOSS_WINDOW_SECS), 0n);
  assert.equal(lossBudgetUsedAt(full, 0n), MERGE_LOSS_BUDGET_PPB, "a clock behind updated_at refills nothing");
});

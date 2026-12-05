/**
 * The Prediction Earn Vault deploy, end to end: World's prediCt and its snapshotted markets
 * (`tests/fixtures/prediction/world`) in the mainnet stand-in, then the vault deployed and set up from
 * `config/prediction-vault.json`. The test checks that every market gets its pool and that a second run finds nothing
 * to do.
 *
 *   npm test          (needs the Vanna programs and outcome_yield_pool built: target/deploy/*.so)
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import * as fs from "node:fs";
import * as path from "node:path";
import * as zlib from "node:zlib";
import { getAssociatedTokenAddressSync, TOKEN_2022_PROGRAM_ID } from "@solana/spl-token";
import { PublicKey } from "@solana/web3.js";
import { LiteSVM } from "litesvm";
import { REPO_DIR } from "../src/lib/chain";
import { loadConfig } from "../src/lib/config";
import { createContext } from "../src/deploy/context";
import { Mode } from "../src/deploy/run";
import {
  allowedMarketPda,
  CASH_MINT,
  checkVaultConfig,
  configPda,
  createVaultContext,
  LOADER,
  loadVaultConfig,
  poolAccounts,
  PREDICT_PROGRAM_ID,
  programState,
  readMarket,
  run,
  upgradeableProgramAccounts,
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

/** World's markets in the mainnet stand-in: what the vault deploys onto. `ctx` sends, as for `npm run deploy`. */
async function setUp() {
  const chain = mainnetStandIn();
  const admin = chain.funded();
  const ctx = createContext(loadConfig("mainnet"), chain.conn, admin);
  loadWorld(chain.svm);
  return { chain, admin, ctx };
}

test("the vault deploys from config/prediction-vault.json, every market gets its pool, and a second run has nothing to do", async () => {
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
  assert.ok(config.pendingAdmin.equals(PublicKey.default), "no admin handover is open");

  for (const [name, spec] of Object.entries(vaultCfg.markets)) {
    const market = new PublicKey(spec.market);
    const view = await readMarket(chain.conn, name, market);
    assert.ok(await chain.conn.getAccountInfo(allowedMarketPda(program, market)), `${name} is allowed`);
    const a = poolAccounts(program, market, view);
    const pool: any = await (vault.vault.account as any).pool.fetch(a.pool);
    assert.ok(pool.market.equals(market));
    assert.ok(pool.yesMint.equals(view.yesMint) && pool.noMint.equals(view.noMint), `${name} outcome mints`);
    for (const key of ["poolCash", "poolYes", "poolNo", "yesShareMint", "noShareMint"] as const) {
      assert.ok(pool[key].equals(a[key]), `${name} ${key}`);
      assert.ok(await chain.conn.getAccountInfo(a[key]), `${name} ${key} exists`);
    }
    assert.ok(a.poolCash.equals(getAssociatedTokenAddressSync(CASH_MINT, a.pool, true, TOKEN_2022_PROGRAM_ID)), `${name} CASH account`);
  }

  assert.equal((await vaultPlan(vault)).flatMap((p) => p.steps).length, 0, "a second run has nothing to do");

  await vaultStatus(vault);
});

test("the vault config is checked before anything is sent", () => {
  const cfg = loadVaultConfig();
  checkVaultConfig(cfg);
  const [first] = Object.values(cfg.markets);
  assert.throws(() => checkVaultConfig({ ...cfg, markets: { a: first, b: first } }), /listed twice/);
  assert.throws(() => checkVaultConfig({ ...cfg, markets: { a: { market: "not-a-key" } } }));
});

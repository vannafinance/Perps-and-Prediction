/**
 * The Prediction Earn Vault deploy, end to end: World's prediCt and its snapshotted markets
 * (`tests/fixtures/prediction/world`) in the mainnet stand-in, then the vault deployed and its pool created for the
 * market in `config/prediction-vault.json`. The test checks the pool and that a second run finds nothing to do.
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
  checkVaultConfig,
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

test("the vault deploys from config/prediction-vault.json, its pool is created for the config's market, and a second run has nothing to do", async () => {
  const { chain, admin, ctx } = await setUp();
  const vaultCfg = loadVaultConfig();
  const vault = createVaultContext(vaultCfg, chain.conn, admin);
  const program = vaultId(vault);
  deployVault(chain.svm, program, admin.publicKey);
  assert.ok((await programState(chain.conn, program)).authority?.equals(admin.publicKey));

  // Only the upgrade authority can create the pool, and so pick its market.
  await assert.rejects(vaultPlan(createVaultContext(vaultCfg, chain.conn, chain.funded())), /upgrade authority/);

  const first = await vaultPlan(vault);
  assert.deepEqual(first.map(({ phase, steps }) => [phase, steps.length]), [["pool", 1]]);
  assert.equal(await run(vault, ctx, SEND), 0);

  const market = new PublicKey(vaultCfg.market);
  const view = await readMarket(chain.conn, "in the config", market);
  const a = poolAccounts(program, view);
  const pool: any = await (vault.vault.account as any).pool.fetch(a.pool);
  assert.ok(pool.market.equals(market));
  assert.ok(pool.yesMint.equals(view.yesMint) && pool.noMint.equals(view.noMint), "outcome mints");
  for (const key of ["poolYes", "poolNo", "yesShareMint", "noShareMint"] as const) {
    assert.ok(pool[key].equals(a[key]), key);
    assert.ok(await chain.conn.getAccountInfo(a[key]), `${key} exists`);
  }
  assert.ok(a.poolYes.equals(getAssociatedTokenAddressSync(view.yesMint, a.pool, true, TOKEN_2022_PROGRAM_ID)), "YES account");

  assert.equal((await vaultPlan(vault)).flatMap((p) => p.steps).length, 0, "a second run has nothing to do");
  // The pool serves one market: a config naming another is refused, not ignored.
  await assert.rejects(vaultPlan(createVaultContext({ market: PublicKey.unique().toBase58() }, chain.conn, admin)), /pool is for market/);

  await vaultStatus(vault);
});

test("the vault config is checked before anything is sent", () => {
  const cfg = loadVaultConfig();
  checkVaultConfig(cfg);
  assert.throws(() => checkVaultConfig({ ...cfg, market: "not-a-key" }));
  assert.throws(() => checkVaultConfig({} as any), /names no market/);
});

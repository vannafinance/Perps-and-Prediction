/**
 * The deploy, end to end, as a Solidity deploy script's test: `setUp` stands in for mainnet (LiteSVM with the
 * programs and the mainnet accounts `config/mainnet.json` reads), `run()` deploys from that config, and the test
 * checks what is live, that a second run finds nothing to do, and that the admin can be handed over.
 *
 *   npm test          (needs the three programs built: target/deploy/*.so)
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { Keypair, PublicKey } from "@solana/web3.js";
import { ata } from "../src/lib/cli";
import { capUnits, loadConfig, NetworkConfig, pythFeedsOf, tokenProgramOf } from "../src/lib/config";
import { assetConfigPda, integrationPda, priceBookPda, protocolConfigPda, reservePda } from "../src/lib/pda";
import { protocolProgram } from "../src/protocols";
import { checkLimits, checkPrices } from "../src/deploy/checks";
import { createContext, Ctx, fetchCore, STATUS } from "../src/deploy/context";
import { acceptAdminSteps, proposeAdminSteps } from "../src/deploy/manage";
import { execute, Mode, plan, run } from "../src/deploy/run";
import { mainnetStandIn } from "./svm";

const SEND: Mode = { send: true, confirmed: true, keepGoing: false };

/** `setUp()`: the stand-in for mainnet, the admin as the core's upgrade authority, and fresh prices for every feed. */
function setUp() {
  const chain = mainnetStandIn();
  const admin = chain.funded();
  chain.setUpgradeAuthority(admin.publicKey);
  const cfg: NetworkConfig = loadConfig("mainnet");
  cfg.protocol.treasury = Keypair.generate().publicKey.toBase58();
  chain.pushPrices(pythFeedsOf(cfg).map((feed) => feed.id));
  for (const name of cfg.integrations) chain.markExecutable(protocolProgram(name));
  return { chain, admin, cfg, ctx: createContext(cfg, chain.conn, admin) };
}

/** Everything `config/mainnet.json` sets is live: the protocol, every asset and its price source, pools, integrations. */
async function assertMatchesConfig(ctx: Ctx, cfg: NetworkConfig, admin: PublicKey): Promise<void> {
  const protocol = await fetchCore(ctx, "protocolConfig", protocolConfigPda()[0]);
  assert.ok(protocol, "the protocol is initialized");
  assert.ok(protocol.admin.equals(admin));
  assert.ok(protocol.treasury.equals(new PublicKey(cfg.protocol.treasury)));
  assert.equal(protocol.healthLineBps, cfg.protocol.healthLineBps);
  assert.equal(protocol.borrowLineBps, cfg.protocol.borrowLineBps);
  assert.equal(protocol.maxTokensPerMargin, cfg.protocol.maxTokensPerMargin);
  assert.equal(protocol.maxAssetsPerMargin, cfg.protocol.maxAssetsPerMargin);
  assert.equal(protocol.maxDebtsPerMargin, cfg.protocol.maxDebtsPerMargin);

  const book: any = await (ctx.oracle.account as any).priceBook.fetch(priceBookPda());
  const kinds = new Map(book.sources.slice(0, book.count).map((s: any) => [s.mint.toBase58(), s.kind]));
  const allowed: number[] = protocol.allowedTokens;
  for (const [symbol, spec] of Object.entries(cfg.assets)) {
    const asset = await fetchCore(ctx, "assetConfig", assetConfigPda(new PublicKey(spec.mint))[0]);
    assert.ok(asset, `${symbol} is registered`);
    assert.equal(asset.collateralEnabled, spec.collateral, `${symbol} collateral`);
    assert.equal(asset.depositsEnabled, spec.deposit ?? true, `${symbol} direct deposits`);
    assert.equal(asset.maxCollateralPerMargin.toString(), capUnits(spec.maxCollateralPerMargin, spec.decimals).toString(), `${symbol} cap`);
    assert.equal(allowed.includes(asset.assetIndex), spec.collateral, `${symbol} on the allow-list`);
    const receipt = spec.oracle.receipt?.program;
    assert.equal(kinds.get(spec.mint), receipt === "perena" ? 3 : receipt ? 2 : 1, `${symbol} price source kind`);
  }

  for (const [symbol, spec] of Object.entries(cfg.pools)) {
    const asset = cfg.assets[symbol];
    const mint = new PublicKey(asset.mint);
    const pool = await fetchCore(ctx, "reserve", reservePda(mint)[0]);
    assert.ok(pool, `the ${symbol} pool is open`);
    assert.equal(pool.status, STATUS[spec.status ?? "active"]);
    assert.equal(pool.reserveFactorBps, spec.reserveFactorBps);
    assert.equal(pool.borrowCap.toString(), capUnits(spec.borrowCap, asset.decimals).toString());
    assert.ok(await ctx.conn.getAccountInfo(ata(new PublicKey(cfg.protocol.treasury), mint, tokenProgramOf(asset))), `the treasury's ${symbol} fee account`);
  }

  for (const name of cfg.integrations) {
    const integration = await fetchCore(ctx, "integration", integrationPda(protocolProgram(name))[0]);
    assert.ok(integration?.enabled, `${name} is registered and enabled`);
  }
}

test("config/mainnet.json deploys from scratch, a second run has nothing to do, and the admin hands over", async () => {
  const { chain, admin, cfg, ctx } = setUp();
  checkLimits(cfg, false);
  await checkPrices(ctx, true, false);

  // `run()`: every phase in order, then what is live.
  assert.equal(await run(ctx, SEND), 0, "every step lands");
  await assertMatchesConfig(ctx, cfg, admin.publicKey);

  // Re-running is safe: the chain matches the config, so nothing is planned.
  const again = await plan(ctx);
  assert.deepEqual(again.flatMap((phase) => phase.steps.map((step) => step.what)), []);

  // The handover: the admin proposes a multisig, which takes over by accepting.
  const multisig = chain.funded();
  assert.equal(await execute(ctx, [{ phase: "propose-admin", steps: await proposeAdminSteps(ctx, multisig.publicKey) }], SEND), 0);
  const asMultisig = createContext(cfg, chain.conn, multisig);
  assert.equal(await execute(asMultisig, [{ phase: "accept-admin", steps: await acceptAdminSteps(asMultisig) }], SEND), 0);
  const protocol = await fetchCore(ctx, "protocolConfig", protocolConfigPda()[0]);
  assert.ok(protocol.admin.equals(multisig.publicKey), "the multisig is the admin");
  assert.ok(protocol.pendingAdmin.equals(PublicKey.default));
});

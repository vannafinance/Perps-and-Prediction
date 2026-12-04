/** What is live, next to the config: the protocol's settings, every asset and pool, and every integration. */
import { PublicKey } from "@solana/web3.js";
import { ata } from "../lib/cli";
import { tokenProgramOf } from "../lib/config";
import { assetConfigPda, integrationPda, protocolConfigPda, reservePda } from "../lib/pda";
import { protocolProgram } from "../protocols";
import { allowedTokens } from "./assets";
import { lines, liveBorrowLineBps, maxLeverage, maxTokensPerMargin } from "./checks";
import { Ctx, fetchCore, STATUS } from "./context";
import { MODES } from "./manage";
import { treasuryOf } from "./protocol";

export async function status(ctx: Ctx): Promise<void> {
  const { cfg } = ctx;
  const allowed = await allowedTokens(ctx);
  const protocol = await fetchCore(ctx, "protocolConfig", protocolConfigPda()[0]);
  const treasury = treasuryOf(ctx);
  if (protocol) {
    const live: PublicKey = protocol.treasury;
    const wanted = lines(cfg);
    const borrowLine = liveBorrowLineBps(protocol);
    const differs = (live: number, wanted: number) => (live === wanted ? "" : ` ≠ config ${wanted}`);
    const pending = protocol.pendingAdmin.equals(PublicKey.default) ? "" : `, pending admin ${protocol.pendingAdmin.toBase58()}`;
    console.log(`treasury ${live.toBase58()}${live.equals(treasury) ? "" : ` ≠ config ${treasury.toBase58()}`}`);
    console.log(`liquidation line ${protocol.healthLineBps / 10_000} (${protocol.healthLineBps} bps; config ${wanted.line})`);
    console.log(`borrow line ${borrowLine / 10_000} (${borrowLine} bps, at most ${maxLeverage(borrowLine)}x; config ${wanted.borrowLine})`);
    console.log(`admin ${protocol.admin.toBase58()}${pending}, operating mode ${MODES[protocol.operatingMode] ?? protocol.operatingMode}`);
    console.log(
      `per margin: ${protocol.maxTokensPerMargin} tokens at once${differs(protocol.maxTokensPerMargin, maxTokensPerMargin(cfg))}, ` +
        `${protocol.maxAssetsPerMargin} positions${differs(protocol.maxAssetsPerMargin, cfg.protocol.maxAssetsPerMargin)}, ` +
        `${protocol.maxDebtsPerMargin} debts${differs(protocol.maxDebtsPerMargin, cfg.protocol.maxDebtsPerMargin)}`,
    );
  } else {
    console.log("the protocol is not initialized yet");
  }
  console.log("asset        registered  allowed  collateral  deposits  pool          treasury fee account");
  const yes = (v: boolean) => (v ? "yes" : "no");
  for (const [symbol, spec] of Object.entries(cfg.assets)) {
    const mint = new PublicKey(spec.mint);
    const asset = await fetchCore(ctx, "assetConfig", assetConfigPda(mint)[0]);
    const reserve = await fetchCore(ctx, "reserve", reservePda(mint)[0]);
    const pool = reserve ? Object.keys(STATUS).find((k) => STATUS[k as keyof typeof STATUS] === reserve.status) : cfg.pools[symbol] ? "missing" : "-";
    const fees = cfg.pools[symbol] ? ((await ctx.conn.getAccountInfo(ata(treasury, mint, tokenProgramOf(spec)))) ? "yes" : "MISSING: interest fees cannot be collected") : "-";
    const deposits = asset ? `${yes(!!asset.depositsEnabled)}${!!asset.depositsEnabled !== (spec.deposit ?? true) ? "*" : ""}` : "-";
    console.log(
      `${symbol.padEnd(12)} ${yes(!!asset).padEnd(11)} ${yes(!!asset && allowed.includes(asset.assetIndex)).padEnd(8)} ${yes(!!asset?.collateralEnabled).padEnd(11)} ${deposits.padEnd(9)} ${String(pool).padEnd(13)} ${fees}`,
    );
  }
  for (const name of cfg.integrations) {
    const integration = await fetchCore(ctx, "integration", integrationPda(protocolProgram(name))[0]);
    console.log(`protocol ${name.padEnd(8)} ${integration ? (integration.enabled ? "enabled" : "disabled") : "not registered"}`);
  }
}

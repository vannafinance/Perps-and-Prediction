/**
 * Phase 1, the protocol: `initialize_protocol` with the limits and both lines, every other setting one
 * `admin_update_config`, and the oracle's price book. A fresh deploy sends the settings in the transaction that
 * initializes the protocol; a live protocol gets one step per setting that differs.
 */
import { PublicKey, SystemProgram } from "@solana/web3.js";
import { configKey } from "../lib/config";
import { priceBookPda, programDataPda, protocolConfigPda } from "../lib/pda";
import { lines, liveBorrowLineBps, maxLeverage, maxTokensPerMargin } from "./checks";
import { configIx, Ctx, fetchCore, Step } from "./context";

/** The configured treasury ("admin" names the admin itself). */
export function treasuryOf(ctx: Ctx): PublicKey {
  const configured = ctx.cfg.protocol.treasury;
  return configured === "admin" ? ctx.admin : configKey(configured, "protocol.treasury");
}

export async function protocolSteps(ctx: Ctx): Promise<Step[]> {
  const { cfg, core, oracle, admin, conn } = ctx;
  const p = cfg.protocol;
  const [protocolConfig] = protocolConfigPda();
  const current = await fetchCore(ctx, "protocolConfig", protocolConfig);
  const treasury = treasuryOf(ctx);
  const tokenLimit = maxTokensPerMargin(cfg);
  const { line, borrowLine } = lines(cfg);
  const update = (value: object) => configIx(ctx, value);
  const steps: Step[] = [];

  if (!current) {
    const init = await core.methods
      .initializeProtocol(treasury, p.maxAssetsPerMargin, p.maxDebtsPerMargin, tokenLimit, line, borrowLine)
      .accounts({ payer: admin, admin, protocolConfig, programData: programDataPda(), systemProgram: SystemProgram.programId } as any)
      .instruction();
    const what = `initialize the protocol (limits ${p.maxAssetsPerMargin} positions / ${p.maxDebtsPerMargin} debts / ${tokenLimit} tokens per margin, liquidation line ${line / 10_000}, borrow line ${borrowLine / 10_000}, at most ${maxLeverage(borrowLine)}x)`;
    steps.push({ what, ixs: [init] });
  } else {
    if (current.maxAssetsPerMargin !== p.maxAssetsPerMargin || current.maxDebtsPerMargin !== p.maxDebtsPerMargin) {
      const ix = await update({ marginLimits: { maxAssets: p.maxAssetsPerMargin, maxDebts: p.maxDebtsPerMargin } });
      steps.push({ what: `set margin limits to ${p.maxAssetsPerMargin} positions / ${p.maxDebtsPerMargin} debts`, ixs: [ix] });
    }
    if (current.maxTokensPerMargin !== tokenLimit) {
      steps.push({ what: `limit each margin to ${tokenLimit} tokens at once`, ixs: [await update({ tokenLimit: { maxTokens: tokenLimit } })] });
    }
    if (!current.treasury.equals(treasury)) {
      steps.push({ what: `move the treasury from ${current.treasury.toBase58()} to ${treasury.toBase58()}`, ixs: [await update({ treasury: { treasury } })] });
    }
    const liveBorrowLine = liveBorrowLineBps(current);
    const moves: Step[] = [];
    if (current.healthLineBps !== line) {
      const warning = line > current.healthLineBps ? " (margins between the old and the new line become liquidatable at once)" : "";
      moves.push({ what: `move the liquidation line from ${current.healthLineBps / 10_000} to ${line / 10_000}${warning}`, ixs: [await update({ healthLine: { bps: line } })] });
    }
    if (liveBorrowLine !== borrowLine || current.borrowLineBps === 0) {
      const what = `move the borrow line from ${liveBorrowLine / 10_000} to ${borrowLine / 10_000} (at most ${maxLeverage(borrowLine)}x)`;
      moves.push({ what, ixs: [await update({ borrowLine: { bps: borrowLine } })] });
    }
    // The program keeps the liquidation line under the borrow line after every update: when the new liquidation line
    // is not under the live borrow line, the borrow line moves first.
    if (moves.length === 2 && line >= liveBorrowLine) moves.reverse();
    steps.push(...moves);
  }

  if (!(await conn.getAccountInfo(priceBookPda()))) {
    const ix = await oracle.methods
      .openPriceBook()
      .accounts({ admin, payer: admin, protocolConfig, priceBook: priceBookPda(), systemProgram: SystemProgram.programId } as any)
      .instruction();
    steps.push({ what: "open the price book", ixs: [ix] });
  }
  return steps;
}

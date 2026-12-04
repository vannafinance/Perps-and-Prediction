/** A margin account's life: open, deposit, borrow, withdraw, repay, reclaim rent, close, and a liquidation close-out. */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { ComputeBudgetProgram, PublicKey, SystemProgram } from "@solana/web3.js";
import { log } from "../lib/chain";
import { ata, optionalArg, requireArg, toBaseUnits } from "../lib/cli";
import { formatHealthFactorWad } from "../lib/math";
import { assetConfigPda, debtPositionPda, eventAuthorityPda, marginPda, PROGRAM_ID, protocolConfigPda, reservePda } from "../lib/pda";
import { sendV0 } from "../lib/send";
import { AssetKey, ASSET_DECIMALS, ASSET_MINTS, assetKeyFromString, tokenProgramFor } from "../lib/tokens";
import { Command, computePositionHealth, refreshOracles, U128_MAX, warnIfShort } from "./context";
import { buildCloseOutAccounts, depositAccounts, ownerAccounts } from "./positions";

/** `--asset` and `--amount` (in whole tokens) with the token's mint, program and the margin's vault for it. */
function tokenArgs(args: Record<string, string>, owner: PublicKey, withAmount = true) {
  const asset: AssetKey = assetKeyFromString(requireArg(args, "asset"));
  const mint = ASSET_MINTS[asset];
  const tokenProgram = tokenProgramFor(asset);
  const [margin] = marginPda(owner);
  const amount = withAmount ? toBaseUnits(requireArg(args, "amount"), ASSET_DECIMALS[asset]) : new anchor.BN(0);
  return { asset, mint, tokenProgram, margin, amount, marginVault: ata(margin, mint, tokenProgram), assetConfig: assetConfigPda(mint)[0] };
}

const computeBudget = (units: number) => ComputeBudgetProgram.setComputeUnitLimit({ units });

export const MARGIN: Record<string, Command> = {
  "create-margin": async ({ wallet, program }) => {
    const [margin] = marginPda(wallet.publicKey);
    const sig = await program.methods
      .userCreateMargin()
      .accounts({ authority: wallet.publicKey, payer: wallet.publicKey, marginAccount: margin, systemProgram: SystemProgram.programId })
      .rpc();
    log("user_create_margin", `margin=${margin.toBase58()} tx=${sig}`);
  },

  "close-margin": async ({ wallet, program }) => {
    const [margin] = marginPda(wallet.publicKey);
    const sig = await program.methods.userCloseMargin().accounts({ authority: wallet.publicKey, marginAccount: margin }).rpc();
    log("user_close_margin", `margin=${margin.toBase58()} rent reclaimed tx=${sig}`);
  },

  "deposit-collateral": async ({ args, wallet, program }) => {
    const { asset, mint, tokenProgram, margin, amount, marginVault, assetConfig } = tokenArgs(args, wallet.publicKey);
    const sig = await program.methods
      .userDepositCollateral(amount)
      .accounts({
        authority: wallet.publicKey,
        protocolConfig: protocolConfigPda()[0],
        marginAccount: margin,
        assetConfig,
        mint,
        sourceTokenAccount: ata(wallet.publicKey, mint, tokenProgram),
        marginVault,
        tokenProgram,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .remainingAccounts(await depositAccounts(program, margin, mint))
      .rpc();
    log("user_deposit_collateral", `${asset} amount=${amount.toString()} marginVault=${marginVault.toBase58()} tx=${sig}`);
  },

  "withdraw-collateral": async (ctx) => {
    const { args, wallet, program } = ctx;
    const { asset, mint, tokenProgram, margin, amount, marginVault, assetConfig } = tokenArgs(args, wallet.publicKey);
    const minHealthFactor = new anchor.BN(optionalArg(args, "min-health-factor", "0"));
    await refreshOracles(ctx);
    const { metas, tokens } = await ownerAccounts(program, margin, { excludeToken: asset, priced: [asset] });
    const ix = await program.methods
      .userWithdrawCollateral(amount, minHealthFactor, tokens)
      .accounts({
        authority: wallet.publicKey,
        protocolConfig: protocolConfigPda()[0],
        marginAccount: margin,
        assetConfig,
        mint,
        destinationTokenAccount: ata(wallet.publicKey, mint, tokenProgram),
        marginVault,
        tokenProgram,
      })
      .remainingAccounts(metas)
      .instruction();
    const sig = await sendV0(ctx.conn, wallet, [computeBudget(1_000_000), ix]);
    log("user_withdraw_collateral", `${asset} amount=${amount.toString()} tx=${sig}`);
  },

  "reclaim-rent": async ({ args, wallet, program, conn }) => {
    const { asset, mint, tokenProgram, margin, marginVault, assetConfig } = tokenArgs(args, wallet.publicKey, false);
    const [debtPosition] = debtPositionPda(margin, reservePda(mint)[0]);
    const vault = await conn.getTokenAccountBalance(marginVault, "confirmed").catch(() => null);
    const debt: any = await (program.account as any).debtPosition.fetchNullable(debtPosition);
    const closeVault = vault?.value.amount === "0";
    const closeDebt = !!debt && debt.borrowShares.isZero();
    const sig = await program.methods
      .userReclaimRent()
      .accounts({
        authority: wallet.publicKey,
        marginAccount: margin,
        assetConfig,
        mint,
        marginVault: closeVault ? marginVault : null,
        debtPosition: closeDebt ? debtPosition : null,
        tokenProgram,
      } as any)
      .rpc();
    log("user_reclaim_rent", `${asset} vault=${closeVault} debtPosition=${closeDebt} tx=${sig}`);
  },

  borrow: async (ctx) => {
    const { args, wallet, program } = ctx;
    const { asset, mint, tokenProgram, margin, amount, marginVault, assetConfig } = tokenArgs(args, wallet.publicKey);
    const maxDebtShares = args["max-debt-shares"] ? new anchor.BN(args["max-debt-shares"]) : U128_MAX;
    const [reserve] = reservePda(mint);
    await refreshOracles(ctx);
    const { metas, tokens } = await ownerAccounts(program, margin, { excludeToken: asset, excludeDebt: asset, priced: [asset] });
    const ix = await program.methods
      .userBorrow(amount, maxDebtShares, tokens)
      .accounts({
        authority: wallet.publicKey,
        protocolConfig: protocolConfigPda()[0],
        marginAccount: margin,
        assetConfig,
        reserve,
        debtPosition: debtPositionPda(margin, reserve)[0],
        mint,
        reserveVault: ata(reserve, mint, tokenProgram),
        marginVault,
        tokenProgram,
        associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .remainingAccounts(metas)
      .instruction();
    const sig = await sendV0(ctx.conn, wallet, [computeBudget(1_000_000), ix]);
    log("user_borrow", `${asset} amount=${amount.toString()} tx=${sig}`);
  },

  "repay-from-margin": async ({ args, wallet, program }) => {
    const repayAll = args["repay-all"] === "true";
    const { asset, mint, tokenProgram, margin, amount, marginVault, assetConfig } = tokenArgs(args, wallet.publicKey, !repayAll);
    const [reserve] = reservePda(mint);
    const sig = await program.methods
      .userRepayFromMargin(amount, repayAll)
      .accounts({
        authority: wallet.publicKey,
        marginAccount: margin,
        assetConfig,
        reserve,
        debtPosition: debtPositionPda(margin, reserve)[0],
        mint,
        marginVault,
        reserveVault: ata(reserve, mint, tokenProgram),
        tokenProgram,
      })
      .rpc();
    log("user_repay_from_margin", `${asset} ${repayAll ? "repay_all" : `amount=${amount.toString()}`} tx=${sig}`);
  },

  liquidate: async (ctx) => {
    const { args, wallet, program, conn } = ctx;
    const marginOwner = new PublicKey(requireArg(args, "margin-owner"));
    const [margin] = marginPda(marginOwner);
    await refreshOracles(ctx);
    const { health } = await computePositionHealth(program, conn, marginOwner);
    log("health factor", formatHealthFactorWad(health.liquidationHealthFactorWad));

    // The close-out: the liquidator takes every token the margin holds and repays every debt in full. Its token
    // accounts must exist, so they are created first.
    const closeOut = await buildCloseOutAccounts(program, margin, wallet.publicKey);
    await warnIfShort(ctx, margin, closeOut.debts);
    const ix = await program.methods
      .publicLiquidate(closeOut.settlement.length)
      .accounts({ liquidator: wallet.publicKey, protocolConfig: protocolConfigPda()[0], marginAccount: margin, eventAuthority: eventAuthorityPda(), program: PROGRAM_ID } as any)
      .remainingAccounts([...closeOut.groups, ...closeOut.settlement, ...closeOut.oracles])
      .instruction();
    const sig = await sendV0(conn, wallet, [computeBudget(1_400_000), ...closeOut.createAccounts, ix]);
    const names = (assets: { mint: PublicKey }[]) => assets.map((a) => a.mint.toBase58().slice(0, 6)).join(",") || "none";
    log("public_liquidate", `margin_owner=${marginOwner.toBase58()} seized [${names(closeOut.seized)}] repaid [${names(closeOut.debts)}] tx=${sig}`);
  },
};

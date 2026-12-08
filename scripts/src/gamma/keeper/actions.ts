/**
 * The keeper's actions as instructions: the vault program's keeper instructions (`gamma_keeper.rs`), its withdrawal
 * claim, and the two venue instructions anyone may call (settling a leg, cancelling an expired order). Every account
 * comes from the state just read; Phoenix's trader index and the legs' series go in `remaining_accounts`, in the order
 * the program reads them (index, then series).
 */
import * as anchor from "@coral-xyz/anchor";
import { getAssociatedTokenAddressSync, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { AccountMeta, PublicKey, SystemProgram, TransactionInstruction } from "@solana/web3.js";
import { configPda, PHOENIX_GLOBAL_CONFIG, PHOENIX_LOG_AUTHORITY, PHOENIX_PROGRAM_ID } from "../../basis/deploy";
import { OPTIONS_PROGRAM, OPTIONS_VENUE } from "../deploy";
import { EMBER_PROGRAM_ID, emberState, emberVault, HAWKEYE_PROGRAM_ID, TraderIndex } from "./phoenix";
import { Programs, VaultState } from "./state";
import { Action } from "./strategy";

const BN = (value: bigint | number) => new anchor.BN(value.toString());
const WITHDRAWAL_SEED = Buffer.from("withdrawal");

export const withdrawalRequestPda = (program: PublicKey, gammaVault: PublicKey, user: PublicKey) =>
  PublicKey.findProgramAddressSync([WITHDRAWAL_SEED, gammaVault.toBuffer(), user.toBuffer()], program)[0];

/** `GammaCore`: the vault's accounts on Phoenix and the venue. */
function core(program: PublicKey, st: VaultState) {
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

/** Phoenix's trader index (writable, as Phoenix takes it), then every leg's series. */
function remaining(index: TraderIndex, st: VaultState): AccountMeta[] {
  const series: PublicKey[] = [];
  for (const leg of st.position.legs) if (!series.some((s) => s.equals(leg.series))) series.push(leg.series);
  return [
    ...[...index.globalTraderIndex, ...index.activeTraderBuffer].map((pubkey) => ({ pubkey, isSigner: false, isWritable: true })),
    ...series.map((pubkey) => ({ pubkey, isSigner: false, isWritable: false })),
  ];
}

/** `GammaOptions`: what a buy-back or a top-up names. */
function optionsAccounts(program: PublicKey, keeper: PublicKey, st: VaultState, series: PublicKey) {
  return {
    keeper,
    config: configPda(program),
    gammaVault: st.vault.address,
    authority: st.vault.authority,
    vaultUsdc: st.vault.usdcAccount,
    usdcMint: st.config.usdcMint,
    optionsPosition: st.vault.optionsPosition,
    options: { optionsProgram: OPTIONS_PROGRAM, venue: OPTIONS_VENUE, priceUpdate: st.priceUpdate },
    series,
    escrow: st.venue.escrow,
    tokenProgram: TOKEN_PROGRAM_ID,
  };
}

export async function instructionFor(action: Action, programs: Programs, index: TraderIndex, keeper: PublicKey, st: VaultState, ttlSecs = 0): Promise<TransactionInstruction> {
  const vault = programs.vault;
  const program = vault.programId;
  const gti = index.globalTraderIndex.length;
  const atb = index.activeTraderBuffer.length;
  const perpAccounts = { keeper, core: core(program, st), tokenProgram: TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId };
  switch (action.kind) {
    case "settle":
      return programs.options.methods
        .settlePosition()
        .accountsPartial({
          config: OPTIONS_VENUE,
          series: action.series,
          position: st.vault.optionsPosition,
          marginUsdc: st.vault.usdcAccount,
          escrow: st.venue.escrow,
          buffer: st.venue.buffer,
          usdcMint: st.config.usdcMint,
          tokenProgram: TOKEN_PROGRAM_ID,
        } as any)
        .instruction();
    case "cancelExpired":
      return programs.options.methods
        .cancelIntent(BN(action.intentId))
        .accountsPartial({
          caller: keeper,
          config: OPTIONS_VENUE,
          position: st.vault.optionsPosition,
          marginUsdc: st.vault.usdcAccount,
          escrow: st.venue.escrow,
          usdcMint: st.config.usdcMint,
          tokenProgram: TOKEN_PROGRAM_ID,
        } as any)
        .instruction();
    case "requestCancel":
      return vault.methods
        .gammaCancelOrder(BN(action.intentId))
        .accountsPartial({ keeper, config: configPda(program), gammaVault: st.vault.address, authority: st.vault.authority, optionsProgram: OPTIONS_PROGRAM, optionsPosition: st.vault.optionsPosition } as any)
        .instruction();
    case "claim":
      return vault.methods
        .claimGammaWithdrawal(gti, atb)
        .accountsPartial({
          caller: keeper,
          core: core(program, st),
          request: action.request,
          user: action.user,
          userUsdc: getAssociatedTokenAddressSync(st.config.usdcMint, action.user, true),
          queueShares: getAssociatedTokenAddressSync(st.vault.shareMint, st.vault.authority, true),
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
    case "addCollateral":
      return vault.methods.gammaAddCallCollateral(BN(action.amount)).accountsPartial(optionsAccounts(program, keeper, st, action.series) as any).instruction();
    case "cover":
      return vault.methods.gammaCoverCalls(BN(action.amount), BN(action.maxUsdc), ttlSecs).accountsPartial(optionsAccounts(program, keeper, st, action.series) as any).instruction();
    case "moveMargin":
      return vault.methods.gammaMoveMargin(gti, atb, action.intoPhoenix, BN(action.amount)).accountsPartial(perpAccounts as any).remainingAccounts(remaining(index, st)).instruction();
    case "hedge":
      return vault.methods.gammaHedge(gti, atb, action.buy, BN(action.lots)).accountsPartial(perpAccounts as any).remainingAccounts(remaining(index, st)).instruction();
    case "write":
      return vault.methods
        .gammaWriteCalls(gti, atb, BN(action.amount), BN(action.minUsdc), BN(action.collateral), ttlSecs)
        .accountsPartial({
          keeper,
          core: core(program, st),
          series: action.series,
          escrow: st.venue.escrow,
          tokenProgram: TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .remainingAccounts(remaining(index, st))
        .instruction();
  }
}

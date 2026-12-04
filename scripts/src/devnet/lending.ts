/** The Earn pools: supply, redeem, refresh a pool, and collect its interest fees into the treasury. */
import * as anchor from "@coral-xyz/anchor";
import { ASSOCIATED_TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { SystemProgram } from "@solana/web3.js";
import { log } from "../lib/chain";
import { ata, optionalArg, requireArg, toBaseUnits } from "../lib/cli";
import { protocolConfigPda, reservePda, shareMintPda } from "../lib/pda";
import { AssetKey, ASSET_DECIMALS, ASSET_MINTS, assetKeyFromString, tokenProgramFor } from "../lib/tokens";
import { Command, fetchAccount } from "./context";

/** A pool's accounts for `asset`, as the lender instructions take them. */
function poolAccounts(asset: AssetKey, lender: anchor.web3.PublicKey) {
  const mint = ASSET_MINTS[asset];
  const tokenProgram = tokenProgramFor(asset);
  const [reserve] = reservePda(mint);
  const [shareMint] = shareMintPda(mint);
  return {
    lender,
    protocolConfig: protocolConfigPda()[0],
    reserve,
    underlyingMint: mint,
    lenderTokenAccount: ata(lender, mint, tokenProgram),
    liquidityVault: ata(reserve, mint, tokenProgram),
    shareMint,
    lenderShareAccount: ata(lender, shareMint),
    tokenProgram,
  };
}

export const LENDING: Record<string, Command> = {
  "supply-liquidity": async ({ args, wallet, program }) => {
    const asset = assetKeyFromString(requireArg(args, "asset"));
    const amount = toBaseUnits(requireArg(args, "amount"), ASSET_DECIMALS[asset]);
    const minShares = new anchor.BN(optionalArg(args, "min-shares", "1"));
    const sig = await program.methods
      .lenderSupply(amount, minShares)
      .accounts({ ...poolAccounts(asset, wallet.publicKey), associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID, systemProgram: SystemProgram.programId })
      .rpc();
    log("lender_supply", `${asset} amount=${amount.toString()} tx=${sig}`);
  },

  "redeem-liquidity": async ({ args, wallet, program }) => {
    const asset = assetKeyFromString(requireArg(args, "asset"));
    const shares = new anchor.BN(requireArg(args, "shares"));
    const minAssets = new anchor.BN(optionalArg(args, "min-assets", "1"));
    const sig = await program.methods.lenderRedeem(shares, minAssets).accounts(poolAccounts(asset, wallet.publicKey)).rpc();
    log("lender_redeem", `${asset} shares=${shares.toString()} tx=${sig}`);
  },

  "refresh-reserve": async ({ args, program }) => {
    const asset = assetKeyFromString(requireArg(args, "asset"));
    const [reserve] = reservePda(ASSET_MINTS[asset]);
    const sig = await program.methods.publicRefreshReserve().accounts({ reserve }).rpc();
    const reserveAccount = await fetchAccount(program, "reserve", reserve);
    log("public_refresh_reserve", `${asset} total_borrow_assets=${reserveAccount.totalBorrowAssets.toString()} tx=${sig}`);
  },

  "collect-protocol-fees": async ({ args, wallet, program }) => {
    const asset = assetKeyFromString(requireArg(args, "asset"));
    const mint = ASSET_MINTS[asset];
    const amount = toBaseUnits(requireArg(args, "amount"), ASSET_DECIMALS[asset]);
    const [protocolConfig] = protocolConfigPda();
    const [reserve] = reservePda(mint);
    const tokenProgram = tokenProgramFor(asset);
    const treasuryAta = ata((await fetchAccount(program, "protocolConfig", protocolConfig)).treasury, mint, tokenProgram);
    const sig = await program.methods
      .adminCollectProtocolFees(amount)
      .accounts({ admin: wallet.publicKey, protocolConfig, underlyingMint: mint, reserve, liquidityVault: ata(reserve, mint, tokenProgram), treasuryAta, tokenProgram })
      .rpc();
    log("admin_collect_protocol_fees", `${asset} amount=${amount.toString()} treasuryAta=${treasuryAta.toBase58()} tx=${sig}`);
  },
};

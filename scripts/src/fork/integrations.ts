#!/usr/bin/env node
import * as anchor from "@coral-xyz/anchor";
import { createAssociatedTokenAccountIdempotentInstruction, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import {
  AddressLookupTableAccount,
  ComputeBudgetProgram,
  Connection,
  PublicKey,
  TransactionInstruction,
} from "@solana/web3.js";
import { ownerAccounts } from "../devnet/positions";
import { forkConnection, loadKeypair, log, programAs } from "../lib/chain";
import { ata, optionalArg, parseArgs, requireArg, toBaseUnits } from "../lib/cli";
import { eventAuthorityPda, integrationPda, marginPda, PROGRAM_ID, protocolConfigPda, VALIDATOR } from "../lib/pda";
import { sendV0 } from "../lib/send";
import { ASSET_DECIMALS, ASSET_MINTS, AssetKey, assetKeyFromString, tokenProgramFor, USDC_MINT } from "../lib/tokens";
import { JUPITER, jupiterRouteForMargin } from "../protocols/jupiter";
import { CTOKEN_DECIMALS, KAMINO_RECEIPTS, KaminoCall, kaminoCallAccounts, kaminoCallData, KLEND, receiptKeyFromString } from "../protocols/kamino";
import { PERENA, PERENA_SHARE_DECIMALS, PERENA_SHARES, PerenaCall, perenaCallAccounts, perenaCallData, perenaShareKeyFromString } from "../protocols/perena";
import { callForkCheatcode, refreshOraclesOnFork } from "./pyth";

type Ctx = {
  args: Record<string, string>;
  conn: Connection;
  wallet: anchor.web3.Keypair;
  program: anchor.Program;
};

function method(program: anchor.Program, snake: string, camel: string) {
  const methods = program.methods as Record<string, (...args: unknown[]) => any>;
  if (typeof methods[camel] === "function") return methods[camel].bind(methods);
  if (typeof methods[snake] === "function") return methods[snake].bind(methods);
  throw new Error(`IDL is missing ${camel} / ${snake} — rebuild the program and refresh the IDL`);
}

const commands: Record<string, (ctx: Ctx) => Promise<void>> = {
  "fund-sol": async ({ args, conn }) => {
    const to = new PublicKey(requireArg(args, "to"));
    const amount = Number(optionalArg(args, "amount", "10"));
    const sig = await conn.requestAirdrop(to, amount * 1e9);
    await conn.confirmTransaction(sig, "confirmed");
    log("fund-sol", `${amount} SOL → ${to.toBase58()} tx=${sig}`);
  },

  fund: async ({ args, conn }) => {
    const asset = assetKeyFromString(requireArg(args, "asset"));
    const to = new PublicKey(requireArg(args, "to"));
    const amount = requireArg(args, "amount");
    const raw = toBaseUnits(amount, ASSET_DECIMALS[asset]);
    await callForkCheatcode(conn.rpcEndpoint, "surfnet_setTokenAccount", [
      to.toBase58(),
      ASSET_MINTS[asset].toBase58(),
      { amount: Number(raw.toString()) },
      tokenProgramFor(asset).toBase58(),
    ]);
    log("fund", `${amount} ${asset} → ${to.toBase58()}`);
  },

  "fund-usdc": async (ctx) => commands.fund({ ...ctx, args: { asset: "usdc", amount: "1000", ...ctx.args } }),

  "kamino-deposit": async (ctx) => kaminoCall(ctx, "deposit"),
  "kamino-redeem": async (ctx) => kaminoCall(ctx, "redeem"),

  "jupiter-swap": async ({ args, wallet, program, conn }) => {
    const from = assetKeyFromString(requireArg(args, "from"));
    const to = assetKeyFromString(requireArg(args, "to"));
    const amount = BigInt(toBaseUnits(requireArg(args, "amount"), ASSET_DECIMALS[from]).toString());
    const [margin] = marginPda(wallet.publicKey);
    const swap = await jupiterRouteForMargin({
      inputMint: ASSET_MINTS[from],
      outputMint: ASSET_MINTS[to],
      amount,
      margin,
      slippageBps: Number(optionalArg(args, "slippage-bps", "50")),
      dexes: args.dexes,
    });
    await refreshAllOracles(conn, wallet);
    const { metas: rest, tokens } = await ownerAccounts(program, margin, { priced: [from, to] });
    const ix = await method(program, "margin_execute", "marginExecute")(swap.data, swap.accounts.length, tokens)
      .accounts(executeAccounts(wallet.publicKey, margin, JUPITER))
      .remainingAccounts([...swap.accounts, ...rest])
      .instruction();
    const vault = createVault(wallet.publicKey, margin, ASSET_MINTS[to], tokenProgramFor(to));

    const tables = await Promise.all(swap.lookupTables.map((t) => conn.getAddressLookupTable(t)));
    const jupiterTables = tables.map((t) => t.value).filter((t): t is AddressLookupTableAccount => t !== null);
    const sig = await sendV0(conn, wallet, [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_000_000 }), vault, ix], jupiterTables);
    log("jupiter-swap", `${args.amount} ${from} -> ${to} (quoted ${swap.quotedOut}) tx=${sig}`);
  },
};

const perenaCommands: Record<string, (ctx: Ctx) => Promise<void>> = {
  "perena-deposit": async (ctx) => perenaCall(ctx, "deposit"),
  "perena-withdraw": async (ctx) => perenaCall(ctx, "withdraw"),
};

Object.assign(commands, perenaCommands);

async function perenaCall({ args, wallet, program, conn }: Ctx, call: PerenaCall): Promise<void> {
  const key = perenaShareKeyFromString(requireArg(args, "vault"));
  const share = PERENA_SHARES[key];
  const amount = BigInt(toBaseUnits(requireArg(args, "amount"), call === "deposit" ? ASSET_DECIMALS.usdc : PERENA_SHARE_DECIMALS).toString());
  const [margin] = marginPda(wallet.publicKey);
  await refreshAllOracles(conn, wallet);
  const { metas: rest, tokens } = await ownerAccounts(program, margin, { priced: ["usdc", key] });
  const cpiAccounts = perenaCallAccounts(share, call, margin);
  const ix = await method(program, "margin_execute", "marginExecute")(perenaCallData(share, call, amount), cpiAccounts.length, tokens)
    .accounts(executeAccounts(wallet.publicKey, margin, PERENA))
    .remainingAccounts([...cpiAccounts, ...rest])
    .instruction();
  const vaults = [createVault(wallet.publicKey, margin, USDC_MINT, TOKEN_PROGRAM_ID), createVault(wallet.publicKey, margin, share.mint, TOKEN_PROGRAM_ID)];
  const sig = await sendV0(conn, wallet, [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_000_000 }), ...vaults, ix]);
  log(`perena-${call}`, `${key} amount=${args.amount} tx=${sig}`);
}

async function refreshAllOracles(conn: Connection, wallet: anchor.web3.Keypair): Promise<void> {
  await refreshOraclesOnFork(conn, new anchor.Wallet(wallet), Object.keys(ASSET_MINTS) as AssetKey[]);
}

function executeAccounts(authority: PublicKey, margin: PublicKey, target: PublicKey) {
  return {
    authority,
    protocolConfig: protocolConfigPda()[0],
    marginAccount: margin,
    integration: integrationPda(target)[0],
    targetProgram: target,
    validator: VALIDATOR,
    eventAuthority: eventAuthorityPda(),
    program: PROGRAM_ID,
  } as any;
}

function createVault(payer: PublicKey, owner: PublicKey, mint: PublicKey, tokenProgram: PublicKey): TransactionInstruction {
  return createAssociatedTokenAccountIdempotentInstruction(payer, ata(owner, mint, tokenProgram), owner, mint, tokenProgram);
}

async function kaminoCall({ args, wallet, program, conn }: Ctx, call: KaminoCall): Promise<void> {
  const key = receiptKeyFromString(requireArg(args, "symbol"));
  const receipt = KAMINO_RECEIPTS[key];
  const underlying = receipt.underlying;
  const spentDecimals = call === "deposit" ? ASSET_DECIMALS[underlying] : CTOKEN_DECIMALS;
  const amount = BigInt(toBaseUnits(requireArg(args, "amount"), spentDecimals).toString());
  const [margin] = marginPda(wallet.publicKey);
  const received = call === "deposit"
    ? { mint: receipt.collateralMint, tokenProgram: TOKEN_PROGRAM_ID }
    : { mint: ASSET_MINTS[underlying], tokenProgram: tokenProgramFor(underlying) };

  await refreshAllOracles(conn, wallet);
  const { metas: rest, tokens } = await ownerAccounts(program, margin, { priced: [underlying, key] });
  const cpiAccounts = kaminoCallAccounts(call, receipt, margin);
  const ix = await method(program, "margin_execute", "marginExecute")(kaminoCallData(call, amount), cpiAccounts.length, tokens)
    .accounts(executeAccounts(wallet.publicKey, margin, KLEND))
    .remainingAccounts([...cpiAccounts, ...rest])
    .instruction();
  const vault = createVault(wallet.publicKey, margin, received.mint, received.tokenProgram);
  const sig = await sendV0(conn, wallet, [ComputeBudgetProgram.setComputeUnitLimit({ units: 1_000_000 }), vault, ix]);
  log(`kamino-${call}`, `${key} amount=${args.amount} tx=${sig}`);
}

async function main() {
  const argv = process.argv.slice(2);
  const command = argv[0];
  if (!command || !commands[command]) {
    console.log("Usage: npm run integrations-fork -- <command> [--flag value]   (open a margin with `npm run devnet -- create-margin`)");
    console.log("Commands:", Object.keys(commands).join(", "));
    process.exit(command ? 1 : 0);
  }
  const args = parseArgs(argv.slice(1));
  const wallet = loadKeypair(args.wallet);
  const conn = forkConnection();
  const program = programAs(conn, wallet);
  await commands[command]({ args, conn, wallet, program });
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : err);
  process.exit(1);
});

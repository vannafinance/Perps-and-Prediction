#!/usr/bin/env node
/**
 * Every address a frontend needs for the gamma vaults on a network, read from the chain: the programs, the vault
 * program's config, and each gamma vault with its share mint and the accounts it names. Writes
 * live-test/fork-addresses.json and prints it.
 *
 *   KEEPER_RPC_URL=https://rpc-devnet.solana.vanna.finance npx tsx live-test/addresses.ts
 *
 * Reads only. KEEPER_KEYPAIR is not needed: the reads go through a throwaway wallet.
 */
import { Connection, Keypair, PublicKey } from "@solana/web3.js";
import * as fs from "node:fs";
import * as path from "node:path";
import { EMBER_PROGRAM_ID, emberState, emberVault, fetchTraderIndex, HAWKEYE_PROGRAM_ID } from "../bot/src/phoenix";
import { configPda, gammaVaultPda, OPTIONS_PROGRAM, OPTIONS_VENUE, PHOENIX_GLOBAL_CONFIG, PHOENIX_LOG_AUTHORITY, PHOENIX_PROGRAM_ID, programAs, pythFeedAccount, ROOT, VAULT_NAME, VAULT_PROGRAM } from "../bot/src/programs";

const RPC = process.env.KEEPER_RPC_URL ?? "https://rpc-devnet.solana.vanna.finance";
/** Each vault's asset mint and the Pyth feed its venue underlying is priced by (the venue's `priceUpdate`). */
const ASSETS: Record<string, { mint: string; feed: string }> = {
  SOL: { mint: "So11111111111111111111111111111111111111112", feed: "ef0d8b6fda2ceba41da15d4095d1da392a0d2f8ed0c6c7bc0f4cfac8c280b56d" },
  ETH: { mint: "7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs", feed: "ff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace" },
  BTC: { mint: "cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij", feed: "e62df6c8b4a85fe1a67db44dc12de5db330f7ac66b72dc658afedf0f4a415b43" },
};
const str = (v: any): any =>
  v instanceof PublicKey ? v.toBase58() : v?.toString && typeof v === "object" && "words" in v ? v.toString() : Array.isArray(v) ? v.map(str) : v && typeof v === "object" ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, str(x)])) : v;

async function main() {
  const conn = new Connection(RPC, "confirmed");
  const vault = programAs(conn, Keypair.generate(), VAULT_NAME);
  const config: any = await (vault.account as any).config.fetch(configPda(VAULT_PROGRAM));
  const index = await fetchTraderIndex();
  const vaults: Record<string, unknown> = {};
  for (const [symbol, { mint, feed }] of Object.entries(ASSETS)) {
    const address = gammaVaultPda(VAULT_PROGRAM, new PublicKey(mint));
    const v: any = await (vault.account as any).gammaVault.fetchNullable(address);
    if (!v) continue;
    vaults[symbol] = {
      gammaVault: address.toBase58(),
      shareMint: v.shareMint.toBase58(),
      authority: v.authority.toBase58(),
      usdcAccount: v.usdcAccount.toBase58(),
      optionsPosition: v.optionsPosition.toBase58(),
      phoenixTrader: v.traderAccount.toBase58(),
      phoenixAccount: v.phoenixAccount.toBase58(),
      assetMint: v.assetMint.toBase58(),
      venueUnderlying: v.underlying,
      phoenixAssetId: v.assetId.toString(),
      orderbook: v.orderbook.toBase58(),
      splineCollection: v.splineCollection.toBase58(),
      priceUpdate: pythFeedAccount(feed).toBase58(),
      params: str(v.params),
    };
  }
  const out = {
    network: RPC,
    readAt: new Date().toISOString(),
    programs: {
      vannaHedgingVault: VAULT_PROGRAM.toBase58(),
      vannaOptions: OPTIONS_PROGRAM.toBase58(),
      phoenix: PHOENIX_PROGRAM_ID.toBase58(),
    },
    vaultProgramConfig: {
      address: configPda(VAULT_PROGRAM).toBase58(),
      admin: config.admin.toBase58(),
      keeper: config.keeper.toBase58(),
      usdcMint: config.usdcMint.toBase58(),
      phoenixMint: config.phoenixMint.toBase58(),
      paused: config.paused,
    },
    optionsVenue: OPTIONS_VENUE.toBase58(),
    // What every vault's `GammaCore` names besides the vault's own accounts (bot/src/actions.ts, `core`).
    gammaCoreShared: {
      config: configPda(VAULT_PROGRAM).toBase58(),
      usdcMint: config.usdcMint.toBase58(),
      phoenixMint: config.phoenixMint.toBase58(),
      perpAssetMap: config.perpAssetMap.toBase58(),
      withdrawQueue: config.withdrawQueue.toBase58(),
      globalVault: config.globalVault.toBase58(),
      phoenix: {
        phoenixProgram: PHOENIX_PROGRAM_ID.toBase58(),
        logAuthority: PHOENIX_LOG_AUTHORITY.toBase58(),
        globalConfig: PHOENIX_GLOBAL_CONFIG.toBase58(),
        hawkeyeProgram: HAWKEYE_PROGRAM_ID.toBase58(),
        emberProgram: EMBER_PROGRAM_ID.toBase58(),
        emberState: emberState(PHOENIX_PROGRAM_ID).toBase58(),
        emberVault: emberVault(PHOENIX_PROGRAM_ID).toBase58(),
      },
      options: { optionsProgram: OPTIONS_PROGRAM.toBase58(), venue: OPTIONS_VENUE.toBase58() },
    },
    // remaining_accounts, writable, in this order, then every leg's series (read-only); the instruction's `gti` and
    // `atb` are the two counts. Phoenix's own API serves them (`/v1/view/exchange/keys`); they change only when
    // Phoenix grows its index.
    phoenixTraderIndex: { globalTraderIndex: index.globalTraderIndex.map((k) => k.toBase58()), activeTraderBuffer: index.activeTraderBuffer.map((k) => k.toBase58()) },
    phoenixGlobalConfig: PHOENIX_GLOBAL_CONFIG.toBase58(),
    idl: {
      vannaHedgingVault: "vanna-gamma-keeper/idl/vanna_hedging_vault.json",
      vannaOptions: "vanna-gamma-keeper/idl/vanna_options.json",
    },
    gammaVaults: vaults,
  };
  const file = path.join(ROOT, "live-test", "fork-addresses.json");
  fs.writeFileSync(file, JSON.stringify(out, null, 2) + "\n");
  console.log(JSON.stringify(out, null, 2));
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : err);
  process.exit(1);
});

/**
 * Read-only check of a network config against the chain it targets, before `deploy apply`:
 *
 *   npm run check-config -- --network mainnet
 *
 * For every asset: the mint exists under the configured token program with the configured decimals, and its issuer
 * controls (a freeze authority, or a Token-2022 extension with an authority) are accepted in the config, as
 * `admin_register_asset` requires. For every price source: the Pyth push account exists and is fresher than the
 * asset's `maxAgeSecs` (otherwise `pyth-pusher` must keep it fresh), each Scope entry is fresh, and every receipt
 * account belongs to the program the config names. Each asset's `deposit` setting is reported: a farm receipt is
 * registered with direct deposits off (it only arrives through `margin_execute`). Then pools name borrowable assets
 * and integrations are live.
 * Exits 1 when anything would make a deploy step fail.
 */
import { Connection, PublicKey } from "@solana/web3.js";
import { PUBLISH_TIME_OFFSET, pythFeedAccount, scopeEntryOffset } from "../lib/chain";
import { parseArgs } from "../lib/cli";
import { AssetSpec, configFile, loadConfig, NetworkConfig, resolveOracle } from "../lib/config";
import { protocolProgram } from "../protocols";

const TOKEN = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const TOKEN_2022 = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";

/** Mirrors `token.rs`: the Token-2022 extensions that carry an issuer control, and its authority field. */
const CONTROLLED: Record<string, string> = {
  transferFeeConfig: "transferFeeConfigAuthority",
  interestBearingConfig: "rateAuthority",
  scaledUiAmountConfig: "authority",
  mintCloseAuthority: "closeAuthority",
  permanentDelegate: "delegate",
  pausableConfig: "authority",
  transferHook: "authority",
};
const HARMLESS = new Set([
  "metadataPointer",
  "tokenMetadata",
  "groupPointer",
  "tokenGroup",
  "groupMemberPointer",
  "tokenGroupMember",
  "confidentialTransferMint",
  "confidentialTransferFeeConfig",
  "confidentialMintBurn",
  "defaultAccountState",
]);

type Level = "ok" | "push" | "warn" | "error";
const findings: { level: Level; what: string }[] = [];
const note = (level: Level, what: string): void => {
  findings.push({ level, what });
};

async function checkMint(conn: Connection, symbol: string, spec: AssetSpec): Promise<void> {
  const info = await conn.getParsedAccountInfo(new PublicKey(spec.mint));
  const account = info.value;
  if (!account) return note("error", `${symbol}: mint ${spec.mint} does not exist`);
  const program = spec.tokenProgram === "token-2022" ? TOKEN_2022 : TOKEN;
  if (account.owner.toBase58() !== program) {
    return note("error", `${symbol}: mint is owned by ${account.owner.toBase58()}, the config says ${spec.tokenProgram ?? "token"}`);
  }
  const parsed = (account.data as { parsed?: { info?: Record<string, unknown> } }).parsed?.info ?? {};
  if (parsed.decimals !== spec.decimals) note("error", `${symbol}: ${parsed.decimals} decimals on chain, ${spec.decimals} in the config`);
  const controls: string[] = parsed.freezeAuthority ? ["freeze authority"] : [];
  for (const ext of (parsed.extensions as { extension: string; state?: Record<string, unknown> }[] | undefined) ?? []) {
    if (ext.extension === "transferHook" && ext.state?.programId) {
      note("error", `${symbol}: a transfer hook program is set; the core refuses the mint (UnsupportedTokenExtension)`);
    } else if (ext.extension === "defaultAccountState" && ext.state?.accountState === "frozen") {
      note("error", `${symbol}: new accounts start frozen; the core refuses the mint`);
    } else if (ext.extension in CONTROLLED) {
      if (ext.state?.[CONTROLLED[ext.extension]]) controls.push(ext.extension);
      if (ext.extension === "scaledUiAmountConfig") checkMultiplier(symbol, ext.state ?? {});
    } else if (!HARMLESS.has(ext.extension)) {
      note("error", `${symbol}: extension ${ext.extension} is not supported by the core`);
    }
  }
  if (controls.length && !spec.acceptIssuerControls) {
    note("error", `${symbol}: issuer controls (${controls.join(", ")}) need "acceptIssuerControls": true, or registration fails`);
  } else {
    note("ok", `${symbol}: mint, ${spec.decimals} decimals${controls.length ? `, issuer controls accepted (${controls.join(", ")})` : ""}`);
  }
}

async function checkPyth(conn: Connection, symbol: string, feed: string, maxAge: number, now: number): Promise<void> {
  const address = pythFeedAccount(feed);
  const account = await conn.getAccountInfo(address);
  if (!account) return note("push", `${symbol}: Pyth feed ${feed.slice(0, 8)}… has no push account (${address.toBase58()}); pyth-pusher must create and refresh it`);
  const age = now - Number(account.data.readBigInt64LE(PUBLISH_TIME_OFFSET));
  if (age > maxAge) return note("push", `${symbol}: Pyth feed ${feed.slice(0, 8)}… is ${age}s old (max ${maxAge}s); pyth-pusher must refresh it`);
  note("ok", `${symbol}: Pyth feed ${feed.slice(0, 8)}… ${age}s old`);
}

/**
 * The oracle values a token's raw amount at its feed's price and never reads the mint's multiplier. That is exact while
 * the multiplier is 1; any other value, or a scheduled change (a split), needs a look at what the feed quotes.
 */
function checkMultiplier(symbol: string, state: Record<string, unknown>): void {
  const now = Math.floor(Date.now() / 1000);
  const multiplier = Number(state.multiplier);
  const next = Number(state.newMultiplier);
  const at = Number(state.newMultiplierEffectiveTimestamp ?? 0);
  if (next !== multiplier && at > now) {
    return note("warn", `${symbol}: multiplier ${multiplier} becomes ${next} at ${new Date(at * 1000).toISOString()}; the oracle does not apply it`);
  }
  const live = at <= now ? next : multiplier;
  if (live !== 1) return note("warn", `${symbol}: scaled UI multiplier is ${live}; the oracle prices raw amounts at the feed's price, unscaled`);
  note("ok", `${symbol}: scaled UI multiplier 1`);
}

async function checkReceipt(conn: Connection, symbol: string, receipt: { account: string; program: string }): Promise<void> {
  const account = await conn.getAccountInfo(new PublicKey(receipt.account));
  if (!account) return note("error", `${symbol}: receipt account ${receipt.account} does not exist`);
  if (receipt.program === "token-2022") {
    return note("error", `${symbol}: a token-2022 mint is no receipt (the oracle reads only Kamino and Perena); price the token by its own feed`);
  }
  const program = receipt.program.length >= 32 ? new PublicKey(receipt.program) : protocolProgram(receipt.program);
  if (!account.owner.equals(program)) return note("error", `${symbol}: receipt account is owned by ${account.owner.toBase58()}, not ${receipt.program}`);
  note("ok", `${symbol}: ${receipt.program} receipt account`);
}

/** Direct deposits: on unless `"deposit": false`. A collateral asset with deposits off only arrives through a farm. */
function checkDeposit(symbol: string, spec: AssetSpec, borrowable: boolean): void {
  const deposits = spec.deposit ?? true;
  if (!deposits && !spec.collateral) return note("warn", `${symbol}: deposits off and not collateral: nothing can bring it into a margin`);
  if (!deposits && borrowable) return note("warn", `${symbol}: deposits off but borrowable: owners cannot deposit it to repay from the margin`);
  if (deposits && spec.oracle.receipt && spec.oracle.receipt.program !== "token-2022") {
    return note("warn", `${symbol}: a ${spec.oracle.receipt.program} receipt with direct deposits on; farm receipts are usually "deposit": false`);
  }
  note("ok", `${symbol}: direct deposits ${deposits ? "on" : "off (arrives through margin_execute only)"}`);
}

async function main(): Promise<void> {
  const args = parseArgs();
  const network = args.network ?? "mainnet";
  const file = configFile(network, args.config);
  const cfg: NetworkConfig = loadConfig(network, args.config);
  const conn = new Connection(process.env.RPC_URL ?? cfg.rpc, "confirmed");
  const now = Math.floor(Date.now() / 1000);
  const scope = Object.values(cfg.assets).some((a) => resolveOracle(cfg, a.oracle).scope) ? await conn.getAccountInfo(new PublicKey(cfg.scopePrices)) : null;

  for (const [symbol, spec] of Object.entries(cfg.assets)) {
    await checkMint(conn, symbol, spec);
    const oracle = resolveOracle(cfg, spec.oracle);
    const maxAge = oracle.maxAgeSecs || 60;
    for (const feed of [oracle.pyth, oracle.pythFactor].filter((f): f is string => !!f)) await checkPyth(conn, symbol, feed, maxAge, now);
    for (const entry of [...(oracle.scope?.chain ?? []), ...(oracle.scope?.twap ?? [])]) {
      if (!scope) {
        note("error", `${symbol}: Scope prices account ${cfg.scopePrices} does not exist`);
        break;
      }
      const age = now - Number(scope.data.readBigUInt64LE(scopeEntryOffset(entry) + 24));
      note(age > maxAge ? "warn" : "ok", `${symbol}: Scope entry ${entry} ${age}s old${age > maxAge ? ` (max ${maxAge}s): only the other source can price it` : ""}`);
    }
    if (spec.oracle.receipt) await checkReceipt(conn, symbol, spec.oracle.receipt);
    checkDeposit(symbol, spec, symbol in cfg.pools);
  }
  for (const pool of Object.keys(cfg.pools)) {
    if (!cfg.assets[pool]) note("error", `pool ${pool}: not an asset in the config`);
  }
  for (const name of cfg.integrations) {
    const program = protocolProgram(name);
    const account = await conn.getAccountInfo(program);
    note(account?.executable ? "ok" : "error", `integration ${name}: ${program.toBase58()} ${account?.executable ? "is live" : "is not a program on this cluster"}`);
  }

  const mark: Record<Level, string> = { ok: "  ok  ", push: " PUSH ", warn: " WARN ", error: "ERROR " };
  for (const { level, what } of findings) console.log(`${mark[level]} ${what}`);
  const count = (level: Level) => findings.filter((f) => f.level === level).length;
  console.log(`\n${count("error")} errors, ${count("push")} feeds that need pyth-pusher, ${count("warn")} warnings (${file})`);
  if (count("error")) process.exitCode = 1;
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});

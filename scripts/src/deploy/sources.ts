/** The oracle's setting for a token (`set_price_source`): which source prices it, and the accounts it reads. */
import { PublicKey } from "@solana/web3.js";
import { chain, pythFeedAccount } from "../lib/chain";
import { NetworkConfig, OracleSpec, resolveOracle } from "../lib/config";
import { protocolProgram } from "../protocols";
import { PERENA } from "../protocols/perena";

/** Which source prices a token (`SourceKind`), and the byte the price book stores for it. */
export type SourceKind =
  | { market: Record<string, never> }
  | { kamino: Record<string, never> }
  | { perena: Record<string, never> }
  | { phoenixBasis: Record<string, never> }
  | { phoenixGamma: Record<string, never> };
const SOURCE_KIND_BYTE = { market: 1, kamino: 2, perena: 3, phoenixBasis: 4, phoenixGamma: 5 } as const;

export function kindByte(kind: SourceKind): number {
  return SOURCE_KIND_BYTE[Object.keys(kind)[0] as keyof typeof SOURCE_KIND_BYTE];
}

/** A receipt is a Kamino reserve or a Perena share account; an xStock is priced by its own token feed, not its mint. */
export function receiptProgram(name: string): PublicKey {
  if (name === "token-2022") throw new Error(`a token-2022 mint is no receipt: price the token by its own feed`);
  return name.length >= 32 ? new PublicKey(name) : protocolProgram(name);
}

/** An `OracleConfig` with nothing set; each source fills in only its own fields. */
export function emptyOracleConfig() {
  return {
    scopePrices: PublicKey.default,
    scopeChain: chain(),
    scopeTwapChain: chain(),
    pythPrice: PublicKey.default,
    pythFactor: PublicKey.default,
    receiptAccount: PublicKey.default,
    receiptProgram: PublicKey.default,
    maxAgeSecs: 0,
    maxTwapDivergenceBps: 0,
    maxConfidenceBps: 0,
  };
}

/** A market price on Scope and/or Pyth. */
function marketSource(cfg: NetworkConfig, spec: OracleSpec) {
  const scope = spec.scope ? new PublicKey(cfg.scopePrices) : PublicKey.default;
  const pyth = spec.pyth ? pythFeedAccount(spec.pyth) : PublicKey.default;
  const factor = spec.pythFactor ? pythFeedAccount(spec.pythFactor) : PublicKey.default;
  const config = {
    ...emptyOracleConfig(),
    scopePrices: scope,
    scopeChain: spec.scope ? chain(...spec.scope.chain) : chain(),
    scopeTwapChain: spec.scope?.twap ? chain(...spec.scope.twap) : chain(),
    pythPrice: pyth,
    pythFactor: factor,
    maxAgeSecs: spec.maxAgeSecs ?? 0,
    maxTwapDivergenceBps: spec.maxTwapDivergenceBps ?? 0,
    maxConfidenceBps: spec.maxConfidenceBps ?? 0,
  };
  const accounts = [scope, pyth, factor].filter((k) => !k.equals(PublicKey.default));
  return { kind: { market: {} } as SourceKind, config, accounts };
}

/**
 * A Kamino receipt: the setting names only the reserve; the oracle prices it through its liquidity token's source.
 * `same` names that token, whose accounts every call pricing the receipt must also pass.
 */
function kaminoSource(cfg: NetworkConfig, raw: OracleSpec) {
  const receipt = raw.receipt!;
  if (!raw.same) throw new Error(`a Kamino receipt (${receipt.account}) names its liquidity token with "same"`);
  const underlying = cfg.assets[raw.same];
  if (!underlying) throw new Error(`price "same": "${raw.same}" is not an asset in the network config`);
  if (underlying.oracle.receipt) throw new Error(`"${raw.same}" is a receipt itself: a receipt is priced through a market price`);
  const reserve = new PublicKey(receipt.account);
  const config = { ...emptyOracleConfig(), receiptAccount: reserve, receiptProgram: receiptProgram(receipt.program) };
  return { kind: { kamino: {} } as SourceKind, config, accounts: [reserve, ...marketSource(cfg, underlying.oracle).accounts] };
}

/** A Perena share, priced by the share price in its vault or tranche state. */
function perenaSource(raw: OracleSpec) {
  const account = new PublicKey(raw.receipt!.account);
  const config = { ...emptyOracleConfig(), receiptAccount: account, receiptProgram: PERENA, maxAgeSecs: raw.maxAgeSecs ?? 0 };
  return { kind: { perena: {} } as SourceKind, config, accounts: [account] };
}

/** The oracle, setting and accounts the config gives a token. */
export function oracleOf(cfg: NetworkConfig, raw: OracleSpec) {
  if (!raw.receipt) return marketSource(cfg, resolveOracle(cfg, raw));
  return receiptProgram(raw.receipt.program).equals(PERENA) ? perenaSource(raw) : kaminoSource(cfg, raw);
}

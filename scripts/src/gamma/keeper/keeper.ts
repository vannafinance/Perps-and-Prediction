/**
 * The gamma vaults' keeper: each tick, for each vault, the strategy's four phases (`strategy.ts`) in order, each on a
 * fresh read of the chain and Derive's quotes. Every action is simulated first and sent only if the chain accepts it:
 * a refusal (a cap the market moved past since the read, a mark gone stale) is reported with the program's error and
 * never sent. The keeper key can only do what the vault's caps allow; settling a leg, cancelling an expired order and
 * paying the withdrawal queue are open to anyone and run with any key.
 */
import { Keypair, PublicKey } from "@solana/web3.js";
import { instructionFor } from "./actions";
import { ChainIO, programError } from "./io";
import { instrumentName, MarketData, TickMarket } from "./market";
import { TraderIndex } from "./phoenix";
import { Programs, readVault, VaultState } from "./state";
import { Action, Phase, PHASES, planPhase, Quotes, seriesToQuote, Strategy } from "./strategy";

export interface VaultSpec {
  /** The vault's Phoenix market symbol (`config/gamma-vaults.json`). */
  symbol: string;
  assetMint: PublicKey;
  /** Derive's currency for the asset. */
  currency: string;
  strategy: Strategy;
}

export interface KeeperOptions {
  io: ChainIO;
  programs: Programs;
  keeper: Keypair;
  index: TraderIndex;
  market: MarketData;
  vaults: VaultSpec[];
  /** false: plan and simulate, send nothing. */
  send: boolean;
  log?: (line: string) => void;
}

export interface StepResult {
  phase: Phase;
  action: Action;
  status: "sent" | "simulated" | "refused" | "skipped";
  signature?: string;
  error?: string;
}

export interface VaultReport {
  symbol: string;
  steps: StepResult[];
  notes: string[];
  error?: string;
}

/** Actions any key may send: the rest need the vault's keeper. */
const OPEN_TO_ANYONE = new Set<Action["kind"]>(["settle", "cancelExpired", "claim"]);

export class Keeper {
  constructor(private readonly o: KeeperOptions) {}

  private log(line: string) {
    (this.o.log ?? console.log)(line);
  }

  async read(spec: VaultSpec): Promise<VaultState> {
    return readVault({ io: this.o.io, programs: this.o.programs, payer: this.o.keeper, index: this.o.index, symbol: spec.symbol, currency: spec.currency, assetMint: spec.assetMint });
  }

  /** Derive's quotes for the series a phase looks at. */
  async quotes(phase: Phase, state: VaultState, market: TickMarket): Promise<Quotes> {
    const quotes: Quotes = new Map();
    await Promise.all(
      seriesToQuote(phase, state).map(async (s) => quotes.set(s.address.toBase58(), await market.quote(state.currency, s.expiry, instrumentName(state.currency, s.expiry, s.strike, s.isCall)))),
    );
    return quotes;
  }

  async tickVault(spec: VaultSpec): Promise<VaultReport> {
    const report: VaultReport = { symbol: spec.symbol, steps: [], notes: [] };
    const market = new TickMarket(this.o.market);
    try {
      for (const phase of PHASES) {
        const state = await this.read(spec);
        const isKeeper = state.config.keeper.equals(this.o.keeper.publicKey);
        const plan = planPhase(phase, state, await this.quotes(phase, state, market), spec.strategy);
        report.notes.push(...plan.notes.map((n) => `${phase}: ${n}`));
        for (const action of plan.actions) {
          const step: StepResult = { phase, action, status: "skipped" };
          report.steps.push(step);
          if (!isKeeper && !OPEN_TO_ANYONE.has(action.kind)) {
            step.error = `${this.o.keeper.publicKey.toBase58()} is not the vault's keeper (${state.config.keeper.toBase58()})`;
            this.show(spec.symbol, step);
            continue;
          }
          const ix = await instructionFor(action, this.o.programs, this.o.index, this.o.keeper.publicKey, state, spec.strategy.orderTtlSecs);
          const sim = await this.o.io.simulate([ix], this.o.keeper);
          if (!sim.ok) {
            step.status = "refused";
            step.error = programError(sim);
            this.show(spec.symbol, step);
            continue;
          }
          if (this.o.send) {
            step.signature = await this.o.io.send([ix], this.o.keeper);
            step.status = "sent";
          } else {
            step.status = "simulated";
          }
          this.show(spec.symbol, step);
        }
      }
      for (const failure of market.failures) report.notes.push(`Derive: ${failure}`);
    } catch (error) {
      report.error = (error as Error).message;
      this.log(`${spec.symbol.padEnd(4)} error: ${report.error}`);
    }
    for (const note of report.notes) this.log(`${spec.symbol.padEnd(4)} · ${note}`);
    return report;
  }

  private show(symbol: string, step: StepResult) {
    const mark = { sent: "✔ sent", simulated: "○ would send", refused: "✘ refused", skipped: "– skipped" }[step.status];
    const tail = step.signature ? ` ${step.signature}` : step.error ? ` (${step.error})` : "";
    this.log(`${symbol.padEnd(4)} ${step.phase.padEnd(12)} ${mark}${tail}: ${step.action.reason}`);
  }

  async tick(): Promise<VaultReport[]> {
    const reports: VaultReport[] = [];
    for (const spec of this.o.vaults) reports.push(await this.tickVault(spec));
    return reports;
  }
}

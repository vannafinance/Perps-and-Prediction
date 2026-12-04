/** Phase 3, the Earn pools: `admin_initialize_reserve` for a new pool, one settings update when the config differs. */
import { ASSOCIATED_TOKEN_PROGRAM_ID, TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { PublicKey, SystemProgram } from "@solana/web3.js";
import { ata, toBaseUnits } from "../lib/cli";
import { capUnits, tokenProgramOf } from "../lib/config";
import { assetConfigPda, protocolConfigPda, reservePda, shareMintPda } from "../lib/pda";
import { configIx, Ctx, fetchCore, same, STATUS, Step } from "./context";

export async function poolSteps(ctx: Ctx, symbols: string[]): Promise<Step[]> {
  const { cfg, core, admin } = ctx;
  const steps: Step[] = [];
  for (const symbol of symbols) {
    const spec = cfg.pools[symbol];
    const asset = cfg.assets[symbol];
    if (!spec || !asset) throw new Error(`pool "${symbol}" needs both a pool and an asset entry`);
    const mint = new PublicKey(asset.mint);
    const tokenProgram = tokenProgramOf(asset);
    const [reserve] = reservePda(mint);
    const rateCurve = {
      linearCoeffWad: toBaseUnits(spec.rateCurve.linear, 18),
      jumpCoeffWad: toBaseUnits(spec.rateCurve.jump, 18),
      rateMultiplierWad: toBaseUnits(spec.rateCurve.multiplier, 18),
    };
    const supplyCap = capUnits(spec.supplyCap, asset.decimals);
    const borrowCap = capUnits(spec.borrowCap, asset.decimals);
    const status = STATUS[spec.status ?? "active"];
    const current = await fetchCore(ctx, "reserve", reserve);
    if (!current) {
      const ix = await core.methods
        .adminInitializeReserve(rateCurve, spec.reserveFactorBps, supplyCap, borrowCap, status)
        .accounts({
          admin,
          payer: admin,
          protocolConfig: protocolConfigPda()[0],
          assetConfig: assetConfigPda(mint)[0],
          underlyingMint: mint,
          reserve,
          liquidityVault: ata(reserve, mint, tokenProgram),
          shareMint: shareMintPda(mint)[0],
          tokenProgram,
          shareTokenProgram: TOKEN_PROGRAM_ID,
          associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
          systemProgram: SystemProgram.programId,
        } as any)
        .instruction();
      steps.push({ what: `open the ${symbol} lending pool`, ixs: [ix] });
      continue;
    }
    const wanted = [rateCurve, spec.reserveFactorBps, supplyCap, borrowCap, status];
    if (!same(wanted, [current.rateCurve, current.reserveFactorBps, current.supplyCap, current.borrowCap, current.status])) {
      const ix = await configIx(ctx, { reserve: { rateCurve, reserveFactorBps: spec.reserveFactorBps, supplyCap, borrowCap, status } }, { reserve });
      steps.push({ what: `update the ${symbol} pool settings`, ixs: [ix] });
    }
  }
  return steps;
}

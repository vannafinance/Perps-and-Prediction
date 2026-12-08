//! The chain the keeper bot is tested on (`scripts/test/gamma-keeper.test.ts`): this suite's world, a week into the
//! ETH gamma vault's life, written to `target/basis-vault/gamma-keeper-chain.json.gz` for the bot to run against:
//! - Alice and Bob in the ETH vault with $60,000 and $40,000;
//! - last week's calls written, filled, expired and settled out of the money, the leg not settled yet (its collateral
//!   still at the venue);
//! - a quarter of Bob's shares in the withdrawal queue;
//! - this week's ETH chain listed on the venue (calls $3,600 to $4,500 a week out, unmarked: the test's operator
//!   marks them from its own Derive quotes);
//! - every price fresh, Phoenix's maker quoting ETH at $3,500.
//!
//! The bot's test takes over the vault program's keeper and the venue's operator with keys of its own; nothing
//! secret is written.
use crate::env::Asset;
use crate::harness::*;
use anchor_lang::prelude::*;
use base64::Engine;
use solana_account::ReadableAccount;
use std::io::Write;
use vanna_options::state::CONTRACT;

const CHAIN_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/basis-vault/gamma-keeper-chain.json.gz");
/// This week's strikes: Derive lists ETH on $100 steps this far out.
const STRIKES: [u64; 10] = [3_600, 3_700, 3_800, 3_900, 4_000, 4_100, 4_200, 4_300, 4_400, 4_500];

#[test]
fn writes_the_chain_the_keeper_bot_is_tested_on() {
    let mut g = GammaWorld::new();
    let asset = Asset::Eth;
    let a = g.gamma(asset).clone();
    for (name, usdc) in [("alice", 60_000.0), ("bob", 40_000.0)] {
        g.holder(name, usd(usdc));
        g.deposit(asset, name, usd(usdc)).unwrap_or_else(|l| panic!("{name} deposits:\n{}", l.join("\n")));
    }

    // Last week: ten calls of the weekly series, filled, and settled out of the money at expiry.
    g.post_mark(a.call, usd(20.0));
    let collateral = g.collateral_for(3_500.0, 10 * CONTRACT);
    g.write_calls(asset, a.call, 10 * CONTRACT, usd(180.0), collateral).unwrap_or_else(|l| panic!("write:\n{}", l.join("\n")));
    g.fill_short(asset, a.call, usd(200.0)).unwrap_or_else(|l| panic!("fill:\n{}", l.join("\n")));
    g.warp_to_expiry();
    g.settle_series(asset, a.call, usd(3_500.0)).unwrap_or_else(|l| panic!("settle:\n{}", l.join("\n")));
    assert_eq!(g.position(asset).legs.iter().filter(|leg| !leg.is_empty()).count(), 1, "the leg waits for settle_position");

    // Bob asks for a quarter of his shares through the queue.
    let bob = g.w.v.ctx.signer_pubkey("bob");
    let queued = g.shares(asset, bob) / 4;
    g.request_withdrawal(asset, "bob", queued).unwrap_or_else(|l| panic!("request:\n{}", l.join("\n")));

    // This week's chain, a week out.
    let expiry = g.now() + 7 * DAY;
    let series: Vec<Pubkey> = STRIKES.iter().map(|strike| g.list_series(asset, true, expiry, usd(*strike as f64))).collect();
    g.move_price(asset, 3_500.0);

    let runtime = [
        pubkey!("Sysvar1111111111111111111111111111111111111"),
        pubkey!("NativeLoader1111111111111111111111111111111"),
        pubkey!("Feature111111111111111111111111111111111111"),
    ];
    let svm = &g.w.v.ctx.svm;
    let mut accounts: Vec<_> = svm.accounts_db().inner.iter().filter(|(_, account)| !runtime.contains(account.owner())).collect();
    // Program data before its program: a program is loaded from its data as it is written.
    accounts.sort_by_key(|(key, account)| (account.executable(), key.to_string()));
    let written: Vec<_> = accounts
        .iter()
        .map(|(key, account)| {
            serde_json::json!({
                "pubkey": key.to_string(),
                "owner": account.owner().to_string(),
                "lamports": account.lamports(),
                "executable": account.executable(),
                "data": base64::engine::general_purpose::STANDARD.encode(account.data()),
            })
        })
        .collect();
    let clock: Clock = svm.get_sysvar();
    let keys = |list: &[Pubkey]| list.iter().map(|k| k.to_string()).collect::<Vec<_>>();
    let feed: String = feed_id(asset).iter().map(|b| format!("{b:02x}")).collect();
    let chain = serde_json::json!({
        "slot": clock.slot,
        "unixTimestamp": clock.unix_timestamp,
        "accounts": written,
        "gamma": {
            "symbol": "ETH",
            "assetMint": a.asset_mint.to_string(),
            "gammaVault": a.gamma_vault.to_string(),
            "underlying": a.underlying,
            "feed": feed,
            "spot": 3_500.0,
            "keeper": g.w.v.keeper.to_string(),
            "operator": g.operator.to_string(),
            "globalTraderIndex": keys(&g.w.v.gti),
            "activeTraderBuffer": keys(&g.w.v.atb),
            "settledSeries": a.call.to_string(),
            "expiry": expiry,
            "strikes": STRIKES,
            "series": keys(&series),
            "queued": { "user": bob.to_string(), "shares": queued },
        },
    });

    let path = std::path::Path::new(CHAIN_FILE);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut out = flate2::write::GzEncoder::new(std::fs::File::create(path).unwrap(), flate2::Compression::default());
    out.write_all(serde_json::to_string(&chain).unwrap().as_bytes()).unwrap();
    out.finish().unwrap();
    eprintln!("{} accounts to {}", accounts.len(), path.display());
}

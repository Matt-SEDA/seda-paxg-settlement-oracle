use anyhow::Result;
use seda_sdk_rs::{http_fetch, log, Process};
use serde::{Deserialize, Serialize};

/// Derive Options Settlement Oracle — Execution Phase
///
/// Fetches spot price from multiple approved sources and computes a
/// per-source price that feeds into the tally-phase TWAP median.
///
/// Each executor independently queries Pyth, Coinbase, and Kraken for the
/// requested asset, returning all source prices so the tally phase can
/// compute the multi-source median TWAP.
///
/// Input:  { "asset": "ETH-USD", "pyth_feed_id": "0xff61...",
///           "twap_window_secs": 1800, "settlement_timestamp": 17xxxxx,
///           "variance_threshold_bps": 75,
///           "strike": 3500.0, "cap": 4000.0 }
///
/// Output: { "src": [...source prices], "a": "ETH-USD", "t": timestamp }

// ── Endpoints ───────────────────────────────────────────────────────
const PYTH_HERMES: &str = "https://hermes.pyth.network/v2/updates/price/latest";
const COINBASE_URL: &str = "https://api.coinbase.com/v2/prices";
const KRAKEN_URL: &str = "https://api.kraken.com/0/public/Ticker";

// ── Asset mapping for exchange APIs ─────────────────────────────────
fn coinbase_pair(asset: &str) -> Option<&'static str> {
    match asset.to_uppercase().as_str() {
        "ETH-USD" => Some("ETH-USD"),
        "BTC-USD" => Some("BTC-USD"),
        "SOL-USD" => Some("SOL-USD"),
        "AVAX-USD" => Some("AVAX-USD"),
        "LINK-USD" => Some("LINK-USD"),
        "ARB-USD" => Some("ARB-USD"),
        "OP-USD" => Some("OP-USD"),
        "MATIC-USD" => Some("MATIC-USD"),
        // RWA — tokenized gold
        "PAXG-USD" => Some("PAXG-USD"),
        // Forex
        "EUR-USD" => Some("EUR-USD"),
        "GBP-USD" => Some("GBP-USD"),
        "AUD-USD" => Some("AUD-USD"),
        _ => None,
    }
}

fn kraken_pair(asset: &str) -> Option<&'static str> {
    match asset.to_uppercase().as_str() {
        "ETH-USD" => Some("XETHZUSD"),
        "BTC-USD" => Some("XXBTZUSD"),
        "SOL-USD" => Some("SOLUSD"),
        "AVAX-USD" => Some("AVAXUSD"),
        "LINK-USD" => Some("LINKUSD"),
        // RWA — tokenized gold
        "PAXG-USD" => Some("PAXGUSD"),
        // Forex
        "EUR-USD" => Some("ZEURZUSD"),
        "GBP-USD" => Some("ZGBPZUSD"),
        "AUD-USD" => Some("AUDUSD"),
        _ => None,
    }
}

#[derive(Deserialize)]
pub struct OracleInput {
    /// Asset pair, e.g. "ETH-USD"
    pub asset: String,
    /// Pyth Hermes price feed ID (hex)
    #[serde(default)]
    pub pyth_feed_id: String,
    /// TWAP window in seconds (default 1800 = 30 min)
    #[serde(default = "default_twap_window")]
    pub twap_window_secs: u64,
    /// Unix timestamp of intended settlement
    #[serde(default)]
    pub settlement_timestamp: u64,
    /// Max allowed cross-source dispersion in bps (default 75)
    #[serde(default = "default_variance_bps")]
    pub variance_threshold_bps: u64,
    /// Optional strike for bounded payoff
    #[serde(default)]
    pub strike: Option<f64>,
    /// Optional cap for bounded payoff
    #[serde(default)]
    pub cap: Option<f64>,
}

fn default_twap_window() -> u64 { 1800 }
fn default_variance_bps() -> u64 { 75 }

/// Per-source price observation
#[derive(Serialize, Deserialize, Clone)]
pub struct SourcePrice {
    /// Source name
    pub n: String,
    /// Price in USD micro-cents (price * 1_000_000) for precision
    pub p: u64,
    /// Whether fetch succeeded
    pub ok: bool,
}

/// Compact execution result — must stay under 1024 bytes
#[derive(Serialize, Deserialize)]
pub struct ExecutionResult {
    /// Source prices
    pub src: Vec<SourcePrice>,
    /// Asset
    pub a: String,
    /// Executor timestamp (from Pyth publish_time or fallback)
    pub t: u64,
    /// TWAP window requested
    pub tw: u64,
    /// Variance threshold bps
    pub vt: u64,
    /// Strike (micro-cents, 0 if not set)
    pub sk: u64,
    /// Cap (micro-cents, 0 if not set)
    pub cp: u64,
}

/// Fetch price from Pyth Hermes
fn fetch_pyth(feed_id: &str) -> SourcePrice {
    if feed_id.is_empty() {
        return SourcePrice { n: "Pyth".into(), p: 0, ok: false };
    }

    let clean_id = feed_id.trim_start_matches("0x");
    let url = format!("{}?ids[]=0x{}&parsed=true", PYTH_HERMES, clean_id);

    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        log!("Pyth fetch failed");
        return SourcePrice { n: "Pyth".into(), p: 0, ok: false };
    }

    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v,
        Err(_) => return SourcePrice { n: "Pyth".into(), p: 0, ok: false },
    };

    let feed = &v["parsed"][0];
    let price_obj = &feed["price"];

    let raw_price = match price_obj["price"].as_str().and_then(|s| s.parse::<i64>().ok()) {
        Some(p) => p,
        None => return SourcePrice { n: "Pyth".into(), p: 0, ok: false },
    };
    let expo = match price_obj["expo"].as_i64() {
        Some(e) => e,
        None => return SourcePrice { n: "Pyth".into(), p: 0, ok: false },
    };

    let price_usd = raw_price as f64 * 10f64.powi(expo as i32);
    let price_micro = (price_usd * 1_000_000.0).round() as u64;

    log!("Pyth: ${:.2}", price_usd);
    SourcePrice { n: "Pyth".into(), p: price_micro, ok: true }
}

/// Fetch price from Coinbase
fn fetch_coinbase(asset: &str) -> SourcePrice {
    let pair = match coinbase_pair(asset) {
        Some(p) => p,
        None => {
            log!("Coinbase: no mapping for {}", asset);
            return SourcePrice { n: "Coinbase".into(), p: 0, ok: false };
        }
    };

    let url = format!("{}/{}/spot", COINBASE_URL, pair);
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        log!("Coinbase fetch failed");
        return SourcePrice { n: "Coinbase".into(), p: 0, ok: false };
    }

    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v,
        Err(_) => return SourcePrice { n: "Coinbase".into(), p: 0, ok: false },
    };

    let price_str = match v["data"]["amount"].as_str() {
        Some(s) => s,
        None => return SourcePrice { n: "Coinbase".into(), p: 0, ok: false },
    };

    let price_usd: f64 = match price_str.parse() {
        Ok(p) => p,
        Err(_) => return SourcePrice { n: "Coinbase".into(), p: 0, ok: false },
    };

    let price_micro = (price_usd * 1_000_000.0).round() as u64;
    log!("Coinbase: ${:.2}", price_usd);
    SourcePrice { n: "Coinbase".into(), p: price_micro, ok: true }
}

/// Fetch price from Kraken
fn fetch_kraken(asset: &str) -> SourcePrice {
    let pair = match kraken_pair(asset) {
        Some(p) => p,
        None => {
            log!("Kraken: no mapping for {}", asset);
            return SourcePrice { n: "Kraken".into(), p: 0, ok: false };
        }
    };

    let url = format!("{}?pair={}", KRAKEN_URL, pair);
    let resp = http_fetch(&url, None);
    if !resp.is_ok() {
        log!("Kraken fetch failed");
        return SourcePrice { n: "Kraken".into(), p: 0, ok: false };
    }

    let v: serde_json::Value = match serde_json::from_slice(&resp.bytes) {
        Ok(v) => v,
        Err(_) => return SourcePrice { n: "Kraken".into(), p: 0, ok: false },
    };

    // Kraken: { "result": { "XETHZUSD": { "c": ["3500.00", ...] } } }
    // "c" = last trade closed [price, lot-volume]
    let result = &v["result"];
    let ticker = &result[pair];
    let last_price_str = match ticker["c"][0].as_str() {
        Some(s) => s,
        None => return SourcePrice { n: "Kraken".into(), p: 0, ok: false },
    };

    let price_usd: f64 = match last_price_str.parse() {
        Ok(p) => p,
        Err(_) => return SourcePrice { n: "Kraken".into(), p: 0, ok: false },
    };

    let price_micro = (price_usd * 1_000_000.0).round() as u64;
    log!("Kraken: ${:.2}", price_usd);
    SourcePrice { n: "Kraken".into(), p: price_micro, ok: true }
}

pub fn execution_phase() -> Result<()> {
    let raw_input = String::from_utf8(Process::get_inputs())?;
    let input: OracleInput = serde_json::from_str(raw_input.trim())?;

    log!(
        "Derive settlement oracle: {} (TWAP {}s, threshold {}bps)",
        input.asset, input.twap_window_secs, input.variance_threshold_bps
    );

    // Fetch from all approved sources
    let sources = vec![
        fetch_pyth(&input.pyth_feed_id),
        fetch_coinbase(&input.asset),
        fetch_kraken(&input.asset),
    ];

    let valid_count = sources.iter().filter(|s| s.ok).count();
    log!("{}/{} sources returned valid prices", valid_count, sources.len());

    if valid_count == 0 {
        Process::error(b"No sources returned valid prices");
    }

    // Use Pyth publish_time as timestamp if available, otherwise 0
    let timestamp = if !input.pyth_feed_id.is_empty() {
        let clean_id = input.pyth_feed_id.trim_start_matches("0x");
        let url = format!("{}?ids[]=0x{}&parsed=true", PYTH_HERMES, clean_id);
        let resp = http_fetch(&url, None);
        if resp.is_ok() {
            let v: serde_json::Value = serde_json::from_slice(&resp.bytes).unwrap_or_default();
            v["parsed"][0]["price"]["publish_time"].as_u64().unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    let strike_micro = input.strike.map(|s| (s * 1_000_000.0).round() as u64).unwrap_or(0);
    let cap_micro = input.cap.map(|c| (c * 1_000_000.0).round() as u64).unwrap_or(0);

    let result = ExecutionResult {
        src: sources,
        a: input.asset,
        t: timestamp,
        tw: input.twap_window_secs,
        vt: input.variance_threshold_bps,
        sk: strike_micro,
        cp: cap_micro,
    };

    let json_bytes = serde_json::to_vec(&result)?;
    Process::success(&json_bytes);

    #[allow(unreachable_code)]
    Ok(())
}

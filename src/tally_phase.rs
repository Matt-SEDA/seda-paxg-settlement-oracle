use anyhow::Result;
use seda_sdk_rs::{elog, get_reveals, log, Process};
use serde::Serialize;

use crate::execution_phase::{ExecutionResult, SourcePrice};

/// Derive Options Settlement Oracle — Tally Phase
///
/// Multi-source median TWAP with outlier rejection and settle-or-defer consensus.
///
/// 1. Collect all valid source prices across all executor reveals
/// 2. Per source: compute median across executors (executor-level outlier resistance)
/// 3. Cross-source: compute median of per-source medians (source-level resistance)
/// 4. MAD outlier rejection: remove sources >2× MAD from median
/// 5. Dispersion check: if post-filter dispersion > variance_threshold_bps → DEFER
/// 6. If dispersion OK → SETTLE with median TWAP as settlement price
/// 7. Optional: bounded payoff ratio if strike/cap provided

/// Compact tally output — stays under 1024 bytes
#[derive(Serialize)]
struct TallyOutput {
    /// Status: "SETTLE" or "DEFER"
    st: String,
    /// Settlement price in USD micro-cents (price * 1_000_000)
    p: u64,
    /// Settlement price as float string for readability
    pf: String,
    /// Payoff ratio 0.0–1.0 (only if strike/cap provided, else -1)
    pr: f64,
    /// Number of sources used (post-filter)
    su: usize,
    /// Source names used
    sn: Vec<String>,
    /// Cross-source dispersion in bps
    db: u64,
    /// Variance threshold in bps
    vt: u64,
    /// Asset
    a: String,
    /// Total executors
    ex: usize,
    /// Valid reveals
    ok: usize,
}

/// Compute median of a sorted slice
fn median(sorted: &[u64]) -> u64 {
    let len = sorted.len();
    if len == 0 {
        return 0;
    }
    if len % 2 == 0 {
        let mid = len / 2;
        (sorted[mid - 1] + sorted[mid]) / 2
    } else {
        sorted[len / 2]
    }
}

/// Compute Median Absolute Deviation
fn mad(values: &[u64], med: u64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut deviations: Vec<u64> = values
        .iter()
        .map(|v| if *v > med { *v - med } else { med - *v })
        .collect();
    deviations.sort();
    median(&deviations)
}

/// Compute dispersion in basis points between min and max relative to median
fn dispersion_bps(values: &[u64], med: u64) -> u64 {
    if values.is_empty() || med == 0 {
        return 0;
    }
    let min_v = *values.iter().min().unwrap();
    let max_v = *values.iter().max().unwrap();
    let spread = max_v - min_v;
    // spread / median * 10000
    (spread as u128 * 10000 / med as u128) as u64
}

/// Compute bounded payoff ratio: clamp(settlement - strike, 0, cap - strike) / (cap - strike)
fn bounded_payoff(settlement_micro: u64, strike_micro: u64, cap_micro: u64) -> f64 {
    if cap_micro <= strike_micro {
        return -1.0; // invalid
    }
    let range = (cap_micro - strike_micro) as f64;
    if settlement_micro <= strike_micro {
        return 0.0;
    }
    if settlement_micro >= cap_micro {
        return 1.0;
    }
    (settlement_micro - strike_micro) as f64 / range
}

pub fn tally_phase() -> Result<()> {
    let reveals = get_reveals()?;
    let num_executors = reveals.len();

    log!("Derive settlement tally: {} executor reveals", num_executors);

    // ── 1. Parse all reveals ────────────────────────────────────────
    let mut results: Vec<ExecutionResult> = Vec::new();

    for reveal in reveals {
        match serde_json::from_slice::<ExecutionResult>(&reveal.body.reveal) {
            Ok(r) => results.push(r),
            Err(e) => {
                elog!("Failed to parse reveal: {}", e);
            }
        }
    }

    if results.is_empty() {
        Process::error(b"No valid reveals");
    }

    let num_valid = results.len();
    let ref_result = &results[0];
    let asset = ref_result.a.clone();
    let variance_threshold = ref_result.vt;
    let strike_micro = ref_result.sk;
    let cap_micro = ref_result.cp;

    // ── 2. Collect per-source prices across all executors ────────────
    // Build a map: source_name -> Vec<price_micro>
    let mut source_map: std::collections::BTreeMap<String, Vec<u64>> = std::collections::BTreeMap::new();

    for result in &results {
        for src in &result.src {
            if src.ok && src.p > 0 {
                source_map
                    .entry(src.n.clone())
                    .or_default()
                    .push(src.p);
            }
        }
    }

    if source_map.is_empty() {
        Process::error(b"No valid source prices across any executor");
    }

    log!("{} distinct sources across {} executors", source_map.len(), num_valid);

    // ── 3. Per-source median (executor-level outlier resistance) ─────
    let mut source_medians: Vec<(String, u64)> = Vec::new();

    for (name, prices) in &mut source_map {
        prices.sort();
        let med = median(prices);
        log!("  {}: median ${:.2} (n={})", name, med as f64 / 1_000_000.0, prices.len());
        source_medians.push((name.clone(), med));
    }

    // ── 4. Cross-source median ──────────────────────────────────────
    let mut cross_prices: Vec<u64> = source_medians.iter().map(|(_, p)| *p).collect();
    cross_prices.sort();
    let cross_median = median(&cross_prices);

    log!("Cross-source median: ${:.2}", cross_median as f64 / 1_000_000.0);

    // ── 5. MAD-based outlier rejection ──────────────────────────────
    let mad_value = mad(&cross_prices, cross_median);
    let mad_threshold = mad_value * 2; // reject if > 2× MAD from median

    let mut filtered: Vec<(String, u64)> = Vec::new();
    for (name, price) in &source_medians {
        let deviation = if *price > cross_median {
            *price - cross_median
        } else {
            cross_median - *price
        };

        if mad_threshold > 0 && deviation > mad_threshold {
            log!(
                "  REJECT {}: ${:.2} (deviation {} > 2×MAD {})",
                name, *price as f64 / 1_000_000.0, deviation, mad_threshold
            );
        } else {
            filtered.push((name.clone(), *price));
        }
    }

    // If all sources were rejected, fall back to full set
    if filtered.is_empty() {
        log!("All sources rejected by MAD filter — using full set");
        filtered = source_medians.clone();
    }

    // ── 6. Final settlement price (median of filtered sources) ──────
    let mut filtered_prices: Vec<u64> = filtered.iter().map(|(_, p)| *p).collect();
    filtered_prices.sort();
    let settlement_price = median(&filtered_prices);
    let source_names: Vec<String> = filtered.iter().map(|(n, _)| n.clone()).collect();

    // ── 7. Dispersion check → SETTLE or DEFER ───────────────────────
    let disp_bps = dispersion_bps(&filtered_prices, settlement_price);

    log!(
        "Final: ${:.2} from {} sources, dispersion {}bps (threshold {}bps)",
        settlement_price as f64 / 1_000_000.0,
        filtered.len(),
        disp_bps,
        variance_threshold
    );

    let status = if disp_bps > variance_threshold {
        log!("DEFER: dispersion {}bps exceeds threshold {}bps", disp_bps, variance_threshold);
        "DEFER"
    } else {
        "SETTLE"
    };

    // ── 8. Bounded payoff (optional) ────────────────────────────────
    let payoff_ratio = if strike_micro > 0 && cap_micro > 0 {
        let pr = bounded_payoff(settlement_price, strike_micro, cap_micro);
        log!("Payoff ratio: {:.4} (strike ${:.2}, cap ${:.2})",
            pr, strike_micro as f64 / 1_000_000.0, cap_micro as f64 / 1_000_000.0);
        pr
    } else {
        -1.0
    };

    // ── 9. Emit result ──────────────────────────────────────────────
    let price_f = format!("{:.2}", settlement_price as f64 / 1_000_000.0);

    let output = TallyOutput {
        st: status.to_string(),
        p: settlement_price,
        pf: price_f,
        pr: ((payoff_ratio * 10000.0).round()) / 10000.0,
        su: filtered.len(),
        sn: source_names,
        db: disp_bps,
        vt: variance_threshold,
        a: asset,
        ex: num_executors,
        ok: num_valid,
    };

    let json_bytes = serde_json::to_vec(&output)?;
    log!("Derive settlement: {} @ ${}", output.st, output.pf);
    Process::success(&json_bytes);

    #[allow(unreachable_code)]
    Ok(())
}

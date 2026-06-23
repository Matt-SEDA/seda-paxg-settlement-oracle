# SEDA × PAXG — Tokenized Gold Settlement Oracle

Multi-source, manipulation-resistant settlement oracle for **PAXG (Paxos Gold)** — a tokenized real-world asset backed 1:1 by London Good Delivery gold bars held in Brink's vaults.

This oracle fetches PAXG/USD spot from three independent sources (Pyth, Coinbase, Kraken), computes a median, rejects outliers, and returns a settlement price or defers if sources disagree. Purpose-built for RWA settlement where the price print must be unimpeachable.

## Try It — SEDA Fast Testnet

**Oracle Program ID:** `60858a1a019361e2b788348126d1219c9fd15129173e485f96363cd469fa3a63`

```bash
curl -X POST "https://fast-api.testnet.seda.xyz/execute?includeDebugInfo=true&encoding=json" \
  -H "Authorization: Bearer YOUR_SEDA_FAST_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "execProgramId": "60858a1a019361e2b788348126d1219c9fd15129173e485f96363cd469fa3a63",
    "execInputs": {
      "asset": "PAXG-USD",
      "pyth_feed_id": "0x273717b49430906f4b0c230e99aa1007f83758e3199edbc887c0d06c3e332494",
      "twap_window_secs": 1800,
      "variance_threshold_bps": 75
    }
  }'
```

No API keys needed for the data sources — Pyth Hermes, Coinbase, and Kraken are all public endpoints.

## Why PAXG

PAXG is the ideal RWA oracle demo:

- **Real-world backing** — each token is redeemable for one fine troy ounce of gold
- **Regulated issuer** — Paxos Trust Company, NYDFS-regulated
- **Multi-source availability** — verified live on Pyth, Coinbase, and Kraken simultaneously
- **Settlement stakes** — gold-backed tokens used in DeFi lending, options, and structured products need a reliable settlement print

## How It Works

### Execution phase (each SEDA executor)

Fetches PAXG/USD spot price from three approved sources in parallel:

| Source | Endpoint | Auth |
|--------|----------|------|
| **Pyth Hermes** | `hermes.pyth.network/v2/updates/price/latest` | None |
| **Coinbase** | `api.coinbase.com/v2/prices/PAXG-USD/spot` | None |
| **Kraken** | `api.kraken.com/0/public/Ticker?pair=PAXGUSD` | None |

Returns all three prices so the tally phase has full cross-source visibility.

### Tally phase (consensus)

1. **Per-source median** across executor reports (executor-level outlier resistance)
2. **Cross-source median** of the per-source medians (source-level resistance)
3. **MAD outlier rejection** — removes any source >2× Median Absolute Deviation from the median
4. **Dispersion check** — if post-filter spread > `variance_threshold_bps`, returns `DEFER` instead of settling
5. **Optional bounded payoff** — if `strike` and `cap` provided, maps settlement to 0.0–1.0 ratio

### Output

```json
{
  "st": "SETTLE",
  "p": 4099960000,
  "pf": "4099.96",
  "pr": -1,
  "su": 3,
  "sn": ["Pyth", "Coinbase", "Kraken"],
  "db": 2,
  "vt": 75,
  "a": "PAXG-USD",
  "ex": 1,
  "ok": 1
}
```

| Field | Description |
|-------|-------------|
| `st` | `SETTLE` (safe to use) or `DEFER` (sources disagree — do not settle) |
| `p` | Settlement price in micro-cents (price × 1,000,000) |
| `pf` | Settlement price in USD (human-readable) |
| `pr` | Bounded payoff ratio 0.0–1.0 (-1 if not applicable) |
| `su` | Number of sources used after outlier rejection |
| `sn` | Which sources passed the filter |
| `db` | Cross-source dispersion (basis points) |
| `vt` | Configured variance threshold (basis points) |

## Input Parameters

```json
{
  "asset": "PAXG-USD",
  "pyth_feed_id": "0x273717b49430906f4b0c230e99aa1007f83758e3199edbc887c0d06c3e332494",
  "twap_window_secs": 1800,
  "variance_threshold_bps": 75,
  "strike": 4000.0,
  "cap": 4200.0
}
```

| Parameter | Required | Default | Description |
|-----------|----------|---------|-------------|
| `asset` | Yes | — | `PAXG-USD` |
| `pyth_feed_id` | No | — | Pyth Hermes feed ID for PAXG |
| `twap_window_secs` | No | 1800 | TWAP window (30 min) |
| `variance_threshold_bps` | No | 75 | Max cross-source dispersion before DEFER |
| `strike` | No | — | Strike price for bounded payoff |
| `cap` | No | — | Cap price for bounded payoff |

## Also Supports

This oracle program supports any asset with Pyth + Coinbase + Kraken coverage:

| Asset | Type | Pyth Feed ID |
|-------|------|-------------|
| **PAXG-USD** | Tokenized gold (RWA) | `0x273717b4...` |
| **EUR-USD** | Forex | `0xa995d00b...` |
| **GBP-USD** | Forex | `0x84c2dde9...` |
| **AUD-USD** | Forex | `0x67a6f930...` |
| **ETH-USD** | Crypto | `0xff614919...` |
| **BTC-USD** | Crypto | `0xe62df6c8...` |

## Build & Test

```bash
bun install
make build
bun test tests/
```

## Architecture

```
src/
  main.rs              — SEDA oracle program entry point
  execution_phase.rs   — Multi-source price fetch (Pyth, Coinbase, Kraken)
  tally_phase.rs       — Median aggregation, MAD filter, SETTLE/DEFER
tests/
  index.test.ts        — 7 test cases (settle, outlier rejection, defer, bounded payoff)
```

Built on [SEDA](https://seda.xyz) — custom oracle logic, any data, one endpoint.

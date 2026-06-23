import { afterEach, describe, it, expect, mock } from "bun:test";
import { file } from "bun";
import { testOracleProgramExecution, testOracleProgramTally } from "@seda-protocol/dev-tools";

const WASM_PATH = "target/wasm32-wasip1/release-wasm/paxg-settlement-oracle.wasm";

const fetchMock = mock();

afterEach(() => {
  fetchMock.mockRestore();
});

// --- Mock API responses ---

function pythResponse(price: string, conf: string, expo: number, publishTime: number) {
  return {
    parsed: [
      {
        price: {
          price,
          conf,
          expo,
          publish_time: publishTime,
        },
      },
    ],
  };
}

function coinbaseResponse(amount: string) {
  return { data: { amount } };
}

function krakenResponse(pair: string, lastPrice: string) {
  return { result: { [pair]: { c: [lastPrice, "1.0"] } } };
}

// ETH at ~$3,500 from all three sources
const ETH_PYTH = pythResponse("350025000000", "5000000", -8, 1750000000);
const ETH_COINBASE = coinbaseResponse("3500.50");
const ETH_KRAKEN = krakenResponse("XETHZUSD", "3500.75");

// One outlier source — Kraken reporting $3,600 (2.8% away)
const ETH_KRAKEN_OUTLIER = krakenResponse("XETHZUSD", "3600.00");

// High dispersion — sources disagree significantly
const ETH_PYTH_HIGH = pythResponse("360000000000", "5000000", -8, 1750000000);
const ETH_COINBASE_LOW = coinbaseResponse("3400.00");
const ETH_KRAKEN_MID = krakenResponse("XETHZUSD", "3500.00");

function mockMultiSource(pyth = ETH_PYTH, coinbase = ETH_COINBASE, kraken = ETH_KRAKEN) {
  fetchMock.mockImplementation((...args: any[]) => {
    const urlStr = String(args[0] || "");
    if (urlStr.includes("hermes.pyth.network")) {
      return new Response(JSON.stringify(pyth));
    }
    if (urlStr.includes("api.coinbase.com") || urlStr.includes("coinbase")) {
      return new Response(JSON.stringify(coinbase));
    }
    if (urlStr.includes("api.kraken.com") || urlStr.includes("kraken")) {
      return new Response(JSON.stringify(kraken));
    }
    // Default: return Pyth response as fallback
    return new Response(JSON.stringify(pyth));
  });
}

function makeInput(overrides: Record<string, any> = {}) {
  return JSON.stringify({
    asset: "ETH-USD",
    pyth_feed_id: "0xff61491a931112ddf1bd8147cd1b641375f79f5825126d665480874634fd0ace",
    twap_window_secs: 1800,
    settlement_timestamp: 1750000000,
    variance_threshold_bps: 75,
    ...overrides,
  });
}

// --- Execution Phase Tests ---

describe("Derive Settlement Oracle - execution phase", () => {
  it("should fetch prices from all three approved sources", async () => {
    mockMultiSource();

    const oracleProgram = await file(WASM_PATH).arrayBuffer();
    const input = makeInput();

    const vmResult = await testOracleProgramExecution(
      Buffer.from(oracleProgram),
      Buffer.from(input),
      fetchMock,
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    expect(result.a).toBe("ETH-USD");
    expect(result.src).toHaveLength(3);

    const validSources = result.src.filter((s: any) => s.ok);
    expect(validSources.length).toBe(3);

    // All prices should be close to $3,500 (in micro-cents)
    for (const src of validSources) {
      expect(src.p).toBeGreaterThan(3400_000_000); // > $3,400
      expect(src.p).toBeLessThan(3600_000_000);    // < $3,600
    }

    console.log("Multi-source execution:", JSON.stringify(result, null, 2));
  });

  it("should handle missing Pyth feed gracefully", async () => {
    mockMultiSource();

    const oracleProgram = await file(WASM_PATH).arrayBuffer();
    const input = makeInput({ pyth_feed_id: "" }); // No Pyth

    const vmResult = await testOracleProgramExecution(
      Buffer.from(oracleProgram),
      Buffer.from(input),
      fetchMock,
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    // Pyth should be !ok, Coinbase and Kraken should be ok
    const pyth = result.src.find((s: any) => s.n === "Pyth");
    expect(pyth.ok).toBe(false);

    const validSources = result.src.filter((s: any) => s.ok);
    expect(validSources.length).toBe(2);

    console.log("Missing Pyth result:", JSON.stringify(result, null, 2));
  });

  it("should pass through strike and cap for bounded payoff", async () => {
    mockMultiSource();

    const oracleProgram = await file(WASM_PATH).arrayBuffer();
    const input = makeInput({ strike: 3400.0, cap: 3600.0 });

    const vmResult = await testOracleProgramExecution(
      Buffer.from(oracleProgram),
      Buffer.from(input),
      fetchMock,
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    expect(result.sk).toBe(3400_000_000); // $3,400 in micro-cents
    expect(result.cp).toBe(3600_000_000); // $3,600 in micro-cents

    console.log("Bounded payoff passthrough:", JSON.stringify(result, null, 2));
  });
});

// --- Tally Phase Tests ---

describe("Derive Settlement Oracle - tally phase", () => {
  it("should SETTLE when sources agree (normal case)", async () => {
    const oracleProgram = await file(WASM_PATH).arrayBuffer();

    // Three executors, all reporting similar prices from 3 sources
    const reveal1 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_250_000, ok: true },
        { n: "Coinbase", p: 3500_500_000, ok: true },
        { n: "Kraken", p: 3500_750_000, ok: true },
      ],
      a: "ETH-USD", t: 1750000000, tw: 1800, vt: 75, sk: 0, cp: 0,
    });

    const reveal2 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_300_000, ok: true },
        { n: "Coinbase", p: 3500_450_000, ok: true },
        { n: "Kraken", p: 3500_800_000, ok: true },
      ],
      a: "ETH-USD", t: 1750000001, tw: 1800, vt: 75, sk: 0, cp: 0,
    });

    const reveal3 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_200_000, ok: true },
        { n: "Coinbase", p: 3500_550_000, ok: true },
        { n: "Kraken", p: 3500_700_000, ok: true },
      ],
      a: "ETH-USD", t: 1750000002, tw: 1800, vt: 75, sk: 0, cp: 0,
    });

    const vmResult = await testOracleProgramTally(
      Buffer.from(oracleProgram),
      Buffer.from("tally-inputs"),
      [
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal1) },
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal2) },
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal3) },
      ],
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    expect(result.st).toBe("SETTLE");
    expect(result.su).toBeGreaterThanOrEqual(2);   // at least 2 sources
    expect(result.ex).toBe(3);
    expect(result.ok).toBe(3);
    expect(result.db).toBeLessThanOrEqual(75);     // within threshold

    console.log("SETTLE result:", JSON.stringify(result, null, 2));
  });

  it("should reject outlier source via MAD filter", async () => {
    const oracleProgram = await file(WASM_PATH).arrayBuffer();

    // Two executors: Pyth and Coinbase agree, Kraken is 3% off
    const reveal1 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_000_000, ok: true },
        { n: "Coinbase", p: 3500_500_000, ok: true },
        { n: "Kraken", p: 3605_000_000, ok: true }, // ~3% outlier
      ],
      a: "ETH-USD", t: 1750000000, tw: 1800, vt: 75, sk: 0, cp: 0,
    });

    const reveal2 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_100_000, ok: true },
        { n: "Coinbase", p: 3500_400_000, ok: true },
        { n: "Kraken", p: 3604_000_000, ok: true }, // ~3% outlier
      ],
      a: "ETH-USD", t: 1750000001, tw: 1800, vt: 75, sk: 0, cp: 0,
    });

    const vmResult = await testOracleProgramTally(
      Buffer.from(oracleProgram),
      Buffer.from("tally-inputs"),
      [
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal1) },
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal2) },
      ],
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    // Kraken should be rejected by MAD filter, settlement uses Pyth + Coinbase
    expect(result.st).toBe("SETTLE");
    // Settlement price should be close to $3,500 (not pulled toward $3,600)
    expect(result.p).toBeLessThan(3510_000_000);

    console.log("Outlier rejected:", JSON.stringify(result, null, 2));
  });

  it("should DEFER when dispersion exceeds threshold", async () => {
    const oracleProgram = await file(WASM_PATH).arrayBuffer();

    // All three sources wildly disagree — even after MAD filter
    const reveal1 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3400_000_000, ok: true },     // $3,400
        { n: "Coinbase", p: 3550_000_000, ok: true },  // $3,550
        { n: "Kraken", p: 3500_000_000, ok: true },    // $3,500
      ],
      a: "ETH-USD", t: 1750000000, tw: 1800, vt: 30, sk: 0, cp: 0, // tight 30bps threshold
    });

    const vmResult = await testOracleProgramTally(
      Buffer.from(oracleProgram),
      Buffer.from("tally-inputs"),
      [
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal1) },
      ],
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    expect(result.st).toBe("DEFER");
    expect(result.db).toBeGreaterThan(30); // dispersion exceeds 30bps

    console.log("DEFER result:", JSON.stringify(result, null, 2));
  });

  it("should compute bounded payoff ratio when strike/cap provided", async () => {
    const oracleProgram = await file(WASM_PATH).arrayBuffer();

    // ETH settles at ~$3,500 with strike=$3,400, cap=$3,600
    // Expected payoff: (3500-3400)/(3600-3400) = 100/200 = 0.5
    const reveal1 = JSON.stringify({
      src: [
        { n: "Pyth", p: 3500_000_000, ok: true },
        { n: "Coinbase", p: 3500_000_000, ok: true },
        { n: "Kraken", p: 3500_000_000, ok: true },
      ],
      a: "ETH-USD", t: 1750000000, tw: 1800, vt: 75,
      sk: 3400_000_000, // strike $3,400
      cp: 3600_000_000, // cap $3,600
    });

    const vmResult = await testOracleProgramTally(
      Buffer.from(oracleProgram),
      Buffer.from("tally-inputs"),
      [
        { exitCode: 0, gasUsed: 0, inConsensus: true, result: Buffer.from(reveal1) },
      ],
    );

    expect(vmResult.exitCode).toBe(0);

    const result = JSON.parse(Buffer.from(vmResult.result).toString("utf-8"));
    expect(result.st).toBe("SETTLE");
    expect(result.pr).toBe(0.5); // 50% payoff
    expect(result.p).toBe(3500_000_000);

    console.log("Bounded payoff:", JSON.stringify(result, null, 2));
  });
});

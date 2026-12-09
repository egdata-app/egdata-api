import { afterEach, describe, expect, it, vi } from "vitest";
import {
  ScryClient,
  ScryClientError,
  computeShadowMetrics,
  getScryConfig,
  getSearchBackend,
  mapScryFacetsToOpenSearch,
  maybeShadowCompare,
  scryChangelogCursorToTuple,
  tupleToScryChangelogCursor,
} from "../src/clients/scry.js";
import { embedQuery } from "../src/clients/vectorize.js";

describe("Node Scry client & helpers", () => {
  const originalEnv = { ...process.env };

  afterEach(() => {
    vi.unstubAllGlobals();
    process.env = { ...originalEnv };
  });

  it("parses SEARCH_BACKEND and Scry config from env", () => {
    expect(getSearchBackend({})).toBe("opensearch");
    expect(getSearchBackend({ SEARCH_BACKEND: "SCRY" })).toBe("scry");
    expect(getSearchBackend({ SEARCH_BACKEND: "shadow" })).toBe("shadow");
    expect(() => getSearchBackend({ SEARCH_BACKEND: "invalid" })).toThrow(
      "Invalid SEARCH_BACKEND",
    );

    expect(getScryConfig({})).toEqual({
      url: "http://scry:9205",
      shadowSampleRate: 0.1,
      shadowTimeoutMs: 200,
      primaryTimeoutMs: 1500,
    });

    expect(
      getScryConfig({
        SCRY_URL: "http://localhost:9205/",
        SCRY_SHADOW_SAMPLE_RATE: "2.5",
        SCRY_SHADOW_TIMEOUT_MS: "350",
        SCRY_PRIMARY_TIMEOUT_MS: "2500",
      }),
    ).toEqual({
      url: "http://localhost:9205",
      shadowSampleRate: 1,
      shadowTimeoutMs: 350,
      primaryTimeoutMs: 2500,
    });
  });

  it("maps Scry facets to OpenSearch aggregations", () => {
    const os = mapScryFacetsToOpenSearch({
      offerType: [{ key: "BASE_GAME", docCount: 10 }],
      technologies: [{ key: "Denuvo", docCount: 3 }],
      priceStats: { count: 10, min: 0, max: 5999, avg: 1200, sum: 12000 },
    });

    expect(os).toEqual({
      offerType: { buckets: [{ key: "BASE_GAME", doc_count: 10 }] },
      technologies: { buckets: [{ key: "Denuvo", doc_count: 3 }] },
      priceStats: { count: 10, min: 0, max: 5999, avg: 1200, sum: 12000 },
    });
  });

  it("round-trips 4-tuple changelog cursors", () => {
    const scryCursor = {
      timestamp: 1767312000000,
      contextId: "offer-1",
      contextType: "offer",
      id: "log-2",
    };
    const tuple = scryChangelogCursorToTuple(scryCursor);
    expect(tuple).toEqual([1767312000000, "offer-1", "offer", "log-2"]);
    expect(tupleToScryChangelogCursor(tuple)).toEqual(scryCursor);
  });

  it("computes shadow metrics and isolates shadow errors", async () => {
    const metrics = computeShadowMetrics(
      { total: 10, tookMs: 45, topIds: ["a", "b", "c"] },
      { total: 10, tookMs: 4, hits: [{ id: "b" }, { id: "a" }, { id: "d" }] },
    );
    expect(metrics.os_total).toBe(10);
    expect(metrics.scry_total).toBe(10);
    expect(metrics.top_10_jaccard).toBeCloseTo(0.5);
    expect(metrics.exact_top_n_order).toBe(false);
    expect(metrics.os_took_ms).toBe(45);
    expect(metrics.scry_took_ms).toBe(4);

    const skipped = maybeShadowCompare(
      "search.offers",
      { total: 1, tookMs: 10, topIds: ["a"] },
      async () => {
        throw new Error("should not execute");
      },
      { sampleRate: 0 },
    );
    expect(skipped).toBeNull();

    const failed = await maybeShadowCompare(
      "search.offers",
      { total: 1, tookMs: 10, topIds: ["a"] },
      async () => {
        throw new Error("timeout");
      },
      { sampleRate: 1 },
    );
    expect(failed).toBeNull();
  });

  it("sends POST/GET requests with ScryClient and surfaces HTTP errors", async () => {
    const client = new ScryClient({
      url: "http://scry.test:9205",
      timeoutMs: 500,
      fetchImpl: async (input) => {
        if (String(input).includes("/v1/search/offers")) {
          return Response.json({ total: 1, hits: [{ id: "o-1" }], tookMs: 2 });
        }
        return new Response("bad request", { status: 400 });
      },
    });

    const ok = await client.searchOffers({ region: "US" });
    expect(ok.total).toBe(1);
    await expect(client.autocomplete("witcher")).rejects.toThrow(ScryClientError);
  });

  it("exports embedQuery from vectorize client", async () => {
    process.env.CLOUDFLARE_ACCOUNT_ID = "acct";
    process.env.CLOUDFLARE_API_TOKEN = "tok";
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValueOnce(
        Response.json({
          success: true,
          result: { data: [[0.25, 0.5, 0.75]] },
        }),
      ),
    );

    await expect(embedQuery("action rpg")).resolves.toEqual([0.25, 0.5, 0.75]);
  });
});

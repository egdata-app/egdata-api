import { afterEach, describe, expect, it, vi } from "vitest";
import { UNATTRIBUTED_LEGACY_ID } from "../worker/analytics-types";
import worker from "../worker/index";
import type { CachedKeyMetadata, DashboardEnv } from "../worker/types";
import { quotaNamespace } from "./fixtures/quota";

const ctx = { waitUntil: vi.fn() } as unknown as ExecutionContext;
function environment(overrides: Partial<DashboardEnv> = {}) {
  const writeDataPoint = vi.fn();
  const env = {
    UPSTREAM_API_ORIGIN: "https://origin-api.egdata.app",
    API_PROXY_HOST: "api.egdata.app",
    ORIGIN_AUTH_TOKEN: "test-origin-token",
    REQUIRE_API_KEY: "false",
    ALLOW_FIRST_PARTY_ORIGINS: "https://egdata.app",
    FIRST_PARTY_SERVICE_TOKEN: "test-first-party-secret",
    ANALYTICS: { writeDataPoint },
    API_KEYS_KV: { get: vi.fn(async () => null) },
    DB: {
      prepare: () => ({
        bind: () => ({ first: async () => null, run: async () => ({}) }),
      }),
    },
    RATE_LIMITER_FREE: { limit: vi.fn(async () => ({ success: true })) },
    ASSETS: { fetch: vi.fn(async () => new Response("dashboard")) },
    ...overrides,
  } as unknown as DashboardEnv;
  return { env, writeDataPoint };
}
afterEach(() => vi.unstubAllGlobals());

describe("legacy gateway telemetry", () => {
  it.each([
    [
      "/offers/0123456789abcdef01234567/reviews/permissions?country=ES",
      "GET",
      "false",
      "",
    ],
    [
      "/offers/0123456789abcdef01234567/reviews/permissions",
      "HEAD",
      "false",
      "",
    ],
    ["/offers/0123456789abcdef01234567/reviews", "POST", "false", ""],
    ["/push/vapid-public-key", "GET", "true", "https://egdata.app"],
    ["/offers/123", "OPTIONS", "true", "https://example.com"],
    ["/health", "GET", "true", ""],
    ["/robots.txt", "GET", "true", ""],
    ["/auth/discord/callback?code=secret", "GET", "true", ""],
    ["/items-sitemap.xml", "GET", "true", ""],
    ["/offers/0123456789abcdef01234567/og.webp", "GET", "true", ""],
  ])("records bypassed %s %s exactly once", async (path, method, requireKey, origin) => {
    const { env, writeDataPoint } = environment({
      REQUIRE_API_KEY: requireKey,
    });
    const response = new Response(null, {
      headers: { ETag: '"unchanged"', "CF-Cache-Status": "HIT" },
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => response),
    );
    const result = await worker.fetch(
      new Request(`https://api.egdata.app${path}`, {
        method,
        headers: {
          ...(origin ? { origin } : {}),
          ...(origin === "https://egdata.app" && requireKey === "true"
            ? { "x-egdata-first-party-token": "test-first-party-secret" }
            : {}),
          "cf-connecting-ip": "192.0.2.4",
          "user-agent": "Legacy client",
          "x-egdata-key-project": "spoofed-project",
        },
      }),
      env,
      ctx,
    );
    expect(result).toBe(response);
    expect(result.headers.get("etag")).toBe('"unchanged"');
    expect(writeDataPoint).toHaveBeenCalledOnce();
    const point = writeDataPoint.mock.calls[0][0];
    expect(point.indexes).toEqual([UNATTRIBUTED_LEGACY_ID]);
    expect(point.blobs).toEqual([
      UNATTRIBUTED_LEGACY_ID,
      UNATTRIBUTED_LEGACY_ID,
      path.split("?")[0].replace("0123456789abcdef01234567", "{id}"),
      method,
      "200",
      "HIT",
      "ok",
      origin ? "(present)" : "(direct)",
      "",
      "other",
      "XX",
      "privacy-v1",
      "",
      "",
      "",
    ]);
    expect(point.doubles).toEqual([1, expect.any(Number), 0, 1, 0, 0, 0]);
    expect(env.API_KEYS_KV.get).not.toHaveBeenCalled();
    expect(env.RATE_LIMITER_FREE.limit).not.toHaveBeenCalled();
  });

  it.each([
    ["/offers/0123456789abcdef01234567?country=ES", "GET"],
    ["/graphql", "POST"],
    ["/search/v2/search?query=game", "GET"],
    ["/free-games", "GET"],
    ["/ping", "GET"],
  ])("records retired legacy %s %s edge blocks once without calling origin", async (path, method) => {
    const { env, writeDataPoint } = environment();
    const upstream = vi.fn();
    vi.stubGlobal("fetch", upstream);
    const result = await worker.fetch(
      new Request(`https://api.egdata.app${path}`, {
        method,
        headers: {
          "cf-connecting-ip": "192.0.2.4",
          "user-agent": "Legacy scraper",
        },
      }),
      env,
      ctx,
    );
    expect(result.status).toBe(410);
    expect(upstream).not.toHaveBeenCalled();
    expect(writeDataPoint).toHaveBeenCalledOnce();
    const point = writeDataPoint.mock.calls[0][0];
    expect(point.indexes).toEqual([UNATTRIBUTED_LEGACY_ID]);
    expect(point.blobs.slice(2, 7)).toEqual([
      path.split("?")[0].replace("0123456789abcdef01234567", "{id}"),
      method,
      "410",
      "EDGE_BLOCK",
      "legacy_endpoint_retired",
    ]);
  });

  it("uses origin route templates, strips the local proxy prefix, and preserves conditional responses", async () => {
    const { env, writeDataPoint } = environment();
    const response = new Response(null, {
      status: 304,
      headers: {
        "X-Route-Template": "/offers/{id}/reviews/permissions",
        ETag: '"etag"',
      },
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => response),
    );
    expect(
      await worker.fetch(
        new Request(
          "http://localhost:4002/proxy/offers/slug/reviews/permissions?secret=omitted",
        ),
        env,
        ctx,
      ),
    ).toBe(response);
    expect(writeDataPoint).toHaveBeenCalledOnce();
    expect(writeDataPoint.mock.calls[0][0].blobs.slice(2, 7)).toEqual([
      "/offers/{id}/reviews/permissions",
      "GET",
      "304",
      "REVALIDATED",
      "ok",
    ]);
  });

  it.each([
    false,
    true,
  ])("records missing or invalid key denials (key supplied: %s)", async (hasKey) => {
    const { env, writeDataPoint } = environment({ REQUIRE_API_KEY: "true" });
    const upstream = vi.fn();
    vi.stubGlobal("fetch", upstream);
    const response = await worker.fetch(
      new Request("https://api.egdata.app/offers/123/reviews/permissions", {
        headers: hasKey ? { "x-api-key": "egk_invalid-legacy-analytics" } : {},
      }),
      env,
      ctx,
    );
    expect(response.status).toBe(401);
    expect(upstream).not.toHaveBeenCalled();
    expect(writeDataPoint).toHaveBeenCalledOnce();
    const point = writeDataPoint.mock.calls[0][0];
    expect(point.indexes).toEqual([UNATTRIBUTED_LEGACY_ID]);
    expect(point.blobs.slice(4, 7)).toEqual([
      "401",
      "EDGE_BLOCK",
      hasKey ? "invalid_api_key" : "missing_api_key",
    ]);
  });

  it.each([
    404, 429, 500, 502, 503,
  ])("records upstream HTTP %s and connection/configuration errors", async (status) => {
    const { env, writeDataPoint } = environment(
      status === 503 ? { ORIGIN_AUTH_TOKEN: "" } : {},
    );
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => {
        if (status === 502) throw new Error("connection failed");
        return new Response("upstream error", { status });
      }),
    );
    const response = await worker.fetch(
      new Request("https://api.egdata.app/offers/123/reviews/permissions"),
      env,
      ctx,
    );
    expect(response.status).toBe(status);
    expect(writeDataPoint).toHaveBeenCalledOnce();
    const point = writeDataPoint.mock.calls[0][0];
    expect(point.blobs[4]).toBe(String(status));
    expect(point.doubles.slice(2, 5)).toEqual([status === 429 ? 1 : 0, 0, 1]);
    expect(point.doubles[5]).toEqual(expect.any(Number));
    expect(point.doubles[6]).toEqual(expect.any(Number));
  });

  it.each([
    "allowed",
    "policy",
    "quota",
  ])("retains verified-key attribution without double counting: %s", async (outcome) => {
    const meta: CachedKeyMetadata = {
      keyId: "key_legacy_analytics",
      projectId: "prj_legacy_analytics",
      ownerEpicId: "alice",
      name: "Legacy key",
      tier: "free",
      active: true,
      scopes: ["offers:read"],
      allowedIps: [],
      allowedOrigins: [],
      allowedPaths: [],
      allowedMethods: outcome === "policy" ? ["POST"] : ["GET"],
      customRpm: 1,
      expiresAt: null,
    };
    const namespace = quotaNamespace();
    if (outcome === "quota") {
      await namespace.get(`account:production:${meta.ownerEpicId}`).admit({
        keyId: meta.keyId,
        projectId: meta.projectId,
        ownerEpicId: meta.ownerEpicId,
        policies: [{ name: "global", limit: 1 }],
      });
    }
    const { env, writeDataPoint } = environment({
      API_KEYS_KV: {
        get: vi.fn(async () => ({
          ...meta,
          cacheExpiresAt: Date.now() + 60_000,
        })),
      } as unknown as KVNamespace,
      API_KEY_RATE_LIMITER:
        namespace as unknown as DashboardEnv["API_KEY_RATE_LIMITER"],
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("ok")),
    );
    const response = await worker.fetch(
      new Request("https://api.egdata.app/offers/123/reviews/permissions", {
        headers: { "x-api-key": `egk_legacy_analytics_${outcome}` },
      }),
      env,
      ctx,
    );
    expect(response.status).toBe(
      outcome === "policy" ? 403 : outcome === "quota" ? 429 : 200,
    );
    expect(writeDataPoint).toHaveBeenCalledOnce();
    expect(writeDataPoint.mock.calls[0][0].indexes).toEqual(["alice"]);
    expect(writeDataPoint.mock.calls[0][0].blobs.slice(0, 2)).toEqual([
      meta.keyId,
      meta.projectId,
    ]);
  });

  it("does not record dashboard assets as legacy API hits and tolerates unavailable analytics", async () => {
    const { env, writeDataPoint } = environment();
    await worker.fetch(
      new Request("https://devs.egdata.app/analytics"),
      env,
      ctx,
    );
    expect(writeDataPoint).not.toHaveBeenCalled();
    writeDataPoint.mockImplementation(() => {
      throw new Error("analytics unavailable");
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("ok")),
    );
    const response = await worker.fetch(
      new Request("https://api.egdata.app/push/vapid-public-key"),
      env,
      ctx,
    );
    expect(await response.text()).toBe("ok");
  });
});

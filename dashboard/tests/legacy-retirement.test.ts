import { afterEach, describe, expect, it, vi } from "vitest";
import {
  isActiveLegacyRoute,
  resolveRetiredLegacySuccessor,
} from "../worker/legacy-retirement";
import { handleEdgeApiProxy } from "../worker/proxy";
import type { DashboardEnv } from "../worker/types";

const ctx = { waitUntil: vi.fn() } as unknown as ExecutionContext;

function makeEnv(overrides: Partial<DashboardEnv> = {}): DashboardEnv {
  return {
    UPSTREAM_API_ORIGIN: "https://origin-api.egdata.app",
    API_PROXY_HOST: "api.egdata.app",
    ORIGIN_AUTH_TOKEN: "test-origin-token",
    REQUIRE_API_KEY: "false",
    FIRST_PARTY_SERVICE_TOKEN: "test-first-party-secret",
    API_KEYS_KV: { get: vi.fn(async () => null) },
    ANALYTICS: { writeDataPoint: vi.fn() },
    ...overrides,
  } as unknown as DashboardEnv;
}

afterEach(() => vi.unstubAllGlobals());

describe("legacy endpoint retirement at the edge gateway", () => {
  it.each([
    ["GET", "/search", "/v1/search"],
    ["POST", "/search", "/v1/search"],
    ["GET", "/search/v2/search?query=fortnite&limit=20", "/v1/search"],
    ["POST", "/search/v2/search", "/v1/search"],
    ["GET", "/search/tags?raw=true", "/v1/search/tags"],
    ["GET", "/autocomplete?query=fort", "/v1/autocomplete"],
    ["GET", "/multisearch/offers?query=fort", "/v1/multisearch/offers"],
    ["GET", "/multisearch/items?query=fort", "/v1/multisearch/items"],
    ["GET", "/multisearch/sellers?query=epic", "/v1/multisearch/sellers"],
    ["GET", "/offers?limit=10", "/v1/offers"],
    ["GET", "/offers/top-sellers", "/v1/offers/top-sellers"],
    ["GET", "/offers/0123456789abcdef01234567", "/v1/offers/0123456789abcdef01234567"],
    [
      "GET",
      "/offers/0123456789abcdef01234567/price?country=US",
      "/v1/offers/0123456789abcdef01234567/price",
    ],
    [
      "GET",
      "/offers/0123456789abcdef01234567/price-history",
      "/v1/offers/0123456789abcdef01234567/price-history",
    ],
    [
      "GET",
      "/offers/0123456789abcdef01234567/reviews",
      "/v1/offers/0123456789abcdef01234567/reviews",
    ],
    ["GET", "/items/0123456789abcdef01234567", "/v1/items/0123456789abcdef01234567"],
    ["POST", "/items/bulk", "/v1/items/bulk"],
    [
      "GET",
      "/sandboxes/0123456789abcdef01234567/achievements",
      "/v1/sandboxes/0123456789abcdef01234567/achievements",
    ],
    ["GET", "/builds", "/v1/builds"],
    ["POST", "/builds/resolve-launcher-records", "/v1/builds/resolve-launcher-records"],
    ["POST", "/catalog/hydrate", "/v1/catalog/hydrate"],
    ["GET", "/sales", "/v1/sales"],
    ["GET", "/free-games", "/v1/free-games"],
    ["GET", "/free-games/history", "/v1/free-games/history"],
    ["GET", "/tags", "/v1/tags"],
    ["GET", "/sellers/o-123/stats", "/v1/sellers/o-123/stats"],
    ["GET", "/promotions/123", "/v1/promotions/123"],
    ["GET", "/stats", "/v1/stats"],
    ["GET", "/countries", "/v1/countries"],
    ["GET", "/profiles/epic123", "/v1/profiles/epic123"],
    ["GET", "/doc", "/v1/open-api.json"],
    ["GET", "/open-api.json", "/v1/open-api.json"],
    ["GET", "/graphql", null],
    ["POST", "/graphql", null],
    ["GET", "/", null],
    ["GET", "/ui", null],
    ["GET", "/ping", null],
    ["POST", "/ping", null],
    ["GET", "/multisearch", null],
    ["GET", "/accounts", null],
    ["GET", "/users", null],
    ["POST", "/users-service/ownership", null],
    ["GET", "/launcher/sandbox/fn/offers", null],
    ["GET", "/admin", null],
    ["PATCH", "/refresh/offers", null],
    ["PATCH", "/free-games/index", null],
    ["GET", "/auth", null],
    ["POST", "/auth/persist", null],
    ["GET", "/auth/refresh", null],
    ["GET", "/donate/key/ABC123", null],
    ["GET", "/profiles/me", null],
    ["GET", "/offers/0123456789abcdef01234567/ownership", null],
    ["POST", "/push/send-to-user", null],
    ["GET", "/push/topics/stats", null],
  ])("returns 410 Gone at the edge for retired %s %s", async (method, path, expectedSuccessor) => {
    const upstream = vi.fn();
    vi.stubGlobal("fetch", upstream);
    const env = makeEnv();

    const response = await handleEdgeApiProxy(
      new Request(`https://api.egdata.app${path}`, {
        method,
        headers: {
          Origin: "https://example.com",
          "X-API-Key": "egk_any_key",
          "X-Egdata-First-Party-Token": "test-first-party-secret",
        },
        ...(method === "POST" || method === "PATCH"
          ? { body: "{}", headers: { "Content-Type": "application/json", Origin: "https://example.com" } }
          : {}),
      }),
      env,
      ctx,
    );

    expect(response.status).toBe(410);
    expect(upstream).not.toHaveBeenCalled();
    expect(env.API_KEYS_KV.get).not.toHaveBeenCalled();
    expect(response.headers.get("deprecation")).toBe("true");
    expect(response.headers.get("link")).toBe(
      '<https://devs.egdata.app>; rel="successor-version"',
    );
    expect(response.headers.get("access-control-allow-origin")).toBe(
      "https://example.com",
    );
    const body = (await response.json()) as {
      error: { code: string; developerPortal: string; successor?: string };
    };
    expect(body.error.code).toBe("LEGACY_ENDPOINT_RETIRED");
    expect(body.error.developerPortal).toBe("https://devs.egdata.app");
    if (expectedSuccessor) {
      expect(body.error.successor).toBe(expectedSuccessor);
    } else {
      expect(body.error.successor).toBeUndefined();
    }
  });

  it.each([
    ["GET", "/health"],
    ["HEAD", "/health"],
    ["GET", "/robots.txt"],
    ["GET", "/sitemap.xml"],
    ["GET", "/blog/sitemap.xml"],
    ["GET", "/items/sitemap.xml"],
    ["GET", "/items-sitemap.xml"],
    ["GET", "/profiles/sitemap.xml"],
    ["GET", "/promotions-sitemap.xml"],
    ["GET", "/sandboxes/sitemap.xml"],
    ["GET", "/free-games/og"],
    ["GET", "/game-awards/og"],
    ["GET", "/offers/0123456789abcdef01234567/og"],
    ["GET", "/offers/0123456789abcdef01234567/og.webp?country=US"],
    ["GET", "/sandboxes/abc123/og"],
    ["GET", "/sandboxes/abc123/og.webp"],
    ["GET", "/collections/top-sellers/2026W51/og?direct=true"],
    ["POST", "/auth/challenge"],
    ["POST", "/auth/avatar"],
    ["GET", "/auth/discord/link"],
    ["GET", "/auth/discord/callback?code=abc"],
    ["GET", "/auth/logout"],
    ["POST", "/auth/v2/save-state"],
    ["POST", "/auth/v2/validate-state"],
    ["POST", "/auth/v2/persist"],
    ["PATCH", "/auth/refresh-admin"],
    ["GET", "/offers/0123456789abcdef01234567/reviews/permissions"],
    ["POST", "/offers/0123456789abcdef01234567/reviews"],
    ["PATCH", "/offers/0123456789abcdef01234567/reviews"],
    ["DELETE", "/offers/0123456789abcdef01234567/reviews"],
    ["POST", "/donate/key/ABCDE-12345"],
    ["PUT", "/profiles/epic123/refresh"],
    ["GET", "/profiles/epic123/refresh-status"],
    ["GET", "/push/vapid-public-key"],
    ["GET", "/push/subscribe"],
    ["POST", "/push/subscribe"],
    ["DELETE", "/push/unsubscribe/sub_123"],
    ["GET", "/push/subscriptions"],
    ["POST", "/push/topics/subscribe"],
    ["POST", "/push/topics/unsubscribe"],
    ["POST", "/push/send"],
    ["PUT", "/offers/regen/my-game-slug"],
    ["PUT", "/offers/regen-by-id/0123456789abcdef01234567"],
    ["POST", "/offers/bulk-regen"],
  ])("keeps active legacy route %s %s open and forwards to origin", async (method, path) => {
    const upstream = vi.fn(async () => new Response("ok", { status: 200 }));
    vi.stubGlobal("fetch", upstream);
    const env = makeEnv();

    const response = await handleEdgeApiProxy(
      new Request(`https://api.egdata.app${path}`, {
        method,
        ...(method === "POST" || method === "PUT" || method === "PATCH"
          ? { body: "{}", headers: { "Content-Type": "application/json" } }
          : {}),
      }),
      env,
      ctx,
    );

    expect(response.status).toBe(200);
    expect(upstream).toHaveBeenCalledOnce();
  });

  it("blocks encoded traversal attempts and exposes empty body for HEAD 410", async () => {
    expect(isActiveLegacyRoute("/offers/..%2Fhealth", "GET")).toBe(false);
    expect(isActiveLegacyRoute("//attacker.example/health", "GET")).toBe(false);
    expect(resolveRetiredLegacySuccessor("/offers/..%2Fhealth")).toBeNull();

    const upstream = vi.fn();
    vi.stubGlobal("fetch", upstream);
    const response = await handleEdgeApiProxy(
      new Request("https://api.egdata.app/offers/top-sellers", {
        method: "HEAD",
      }),
      makeEnv(),
      ctx,
    );
    expect(response.status).toBe(410);
    expect(await response.text()).toBe("");
    expect(upstream).not.toHaveBeenCalled();
  });
});

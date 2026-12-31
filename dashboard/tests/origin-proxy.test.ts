import { afterEach, describe, expect, it, vi } from "vitest";
import worker from "../worker/index";
import { handleEdgeApiProxy } from "../worker/proxy";
import type { DashboardEnv } from "../worker/types";
import { type CfProperties, forwardToUpstream } from "../worker/upstream";
import { handleV1ApiProxy } from "../worker/v1";

function environment(overrides: Partial<DashboardEnv> = {}): DashboardEnv {
  return {
    UPSTREAM_API_ORIGIN: "https://origin-api.egdata.app",
    API_PROXY_HOST: "api.egdata.app",
    ORIGIN_AUTH_TOKEN: "test-worker-origin-token",
    REQUIRE_API_KEY: "false",
    ASSETS: { fetch: vi.fn(async () => new Response("dashboard")) },
    ...overrides,
  } as DashboardEnv;
}
const ctx = { waitUntil: vi.fn() } as unknown as ExecutionContext;
afterEach(() => vi.unstubAllGlobals());

describe("dedicated API origin proxy", () => {
  it.each([
    "/health",
    "/auth/logout?x=1",
    "/push/vapid-public-key?country=ES",
    "/offers/123/og.webp?country=ES",
  ])("preserves the full API-host path %s", async (path) => {
    const upstream = vi.fn(async () => new Response("upstream"));
    vi.stubGlobal("fetch", upstream);
    const env = environment();
    const res = await worker.fetch(
      new Request(`https://api.egdata.app${path}`),
      env,
      ctx,
    );
    expect(await res.text()).toBe("upstream");
    expect(upstream).toHaveBeenCalledWith(
      `https://origin-api.egdata.app${path}`,
      expect.anything(),
    );
    expect(env.ASSETS.fetch).not.toHaveBeenCalled();
  });

  it.each([
    "/_dashboard/api/auth/session?x=1",
    "/proxy/offers?country=ES",
  ])("routes API-host path %s through edge retirement without hitting dashboard assets or origin", async (path) => {
    const upstream = vi.fn(async () => new Response("upstream"));
    vi.stubGlobal("fetch", upstream);
    const env = environment();
    const res = await worker.fetch(
      new Request(`https://api.egdata.app${path}`),
      env,
      ctx,
    );
    expect(res.status).toBe(410);
    expect(upstream).not.toHaveBeenCalled();
    expect(env.ASSETS.fetch).not.toHaveBeenCalled();
  });

  it("keeps dashboard routes and local /proxy prefix handling", async () => {
    const upstream = vi.fn(async () => new Response("upstream"));
    vi.stubGlobal("fetch", upstream);
    const env = environment();
    expect(
      await (
        await worker.fetch(
          new Request("https://developers.egdata.app/"),
          env,
          ctx,
        )
      ).text(),
    ).toBe("dashboard");
    await worker.fetch(
      new Request("http://localhost:4002/proxy/health?test=1"),
      env,
      ctx,
    );
    expect(upstream).toHaveBeenCalledWith(
      "https://origin-api.egdata.app/health?test=1",
      expect.anything(),
    );
  });

  it("overwrites internal credentials and streams POST bodies while preserving user authentication", async () => {
    const upstream = vi.fn(async (_url: string, init: RequestInit) => {
      const headers = new Headers(init.headers);
      expect(headers.get("x-egdata-origin-token")).toBe(
        "test-worker-origin-token",
      );
      expect(headers.get("authorization")).toBe("Bearer user-jwt");
      expect(headers.has("host")).toBe(false);
      expect(headers.has("x-api-key")).toBe(false);
      expect(headers.has("x-egdata-edge-secret")).toBe(false);
      expect(headers.has("x-egdata-tls-version")).toBe(false);
      expect(headers.get("x-forwarded-host")).toBe("api.egdata.app");
      expect(init.redirect).toBe("manual");
      expect(await new Response(init.body).text()).toBe(
        '{"rating":5,"title":"Great"}',
      );
      return new Response(null, {
        status: 307,
        headers: { Location: "https://example.com/login" },
      });
    });
    vi.stubGlobal("fetch", upstream);
    const res = await handleEdgeApiProxy(
      new Request("https://api.egdata.app/offers/123/reviews?locale=es-ES", {
        method: "POST",
        headers: {
          Authorization: "Bearer user-jwt",
          "X-Egdata-Origin-Token": "spoof",
          "X-Egdata-Edge-Secret": "spoof",
          "X-Egdata-Tls-Version": "spoof",
          Host: "api.egdata.app",
        },
        body: '{"rating":5,"title":"Great"}',
      }),
      environment(),
      ctx,
    );
    expect(res.status).toBe(307);
    expect(upstream).toHaveBeenCalledOnce();
  });

  it.each([
    "GET",
    "HEAD",
    "OPTIONS",
  ])("authenticates public %s requests and preserves empty/conditional responses", async (method) => {
    const upstream = vi.fn(async (_url: string, init: RequestInit) => {
      expect(new Headers(init.headers).get("x-egdata-origin-token")).toBe(
        "test-worker-origin-token",
      );
      expect(new Headers(init.headers).has("x-api-key")).toBe(false);
      expect(new Headers(init.headers).has("authorization")).toBe(false);
      expect(new Headers(init.headers).get("if-none-match")).toBe('"v1"');
      return new Response(null, { status: 304, headers: { ETag: '"v1"' } });
    });
    vi.stubGlobal("fetch", upstream);
    const res = await handleEdgeApiProxy(
      new Request("https://api.egdata.app/health", {
        method,
        headers: {
          "X-API-Key": "egk_unused",
          Authorization: "Bearer egk_unused",
          "If-None-Match": '"v1"',
        },
      }),
      environment(),
      ctx,
    );
    expect(res.status).toBe(304);
    expect(res.headers.get("etag")).toBe('"v1"');
  });

  it.each([
    "//attacker.example/path",
    "/%2f%2fattacker.example/path",
  ])("blocks untrusted traversal/scheme-relative path %s at the edge without forwarding", async (path) => {
    const upstream = vi.fn(async () => new Response("ok"));
    vi.stubGlobal("fetch", upstream);
    const res = await handleEdgeApiProxy(
      new Request(`https://api.egdata.app${path}`),
      environment(),
      ctx,
    );
    expect(res.status).toBe(410);
    expect(upstream).not.toHaveBeenCalled();
  });

  it.each([
    { ORIGIN_AUTH_TOKEN: "" },
    { UPSTREAM_API_ORIGIN: "" },
    { UPSTREAM_API_ORIGIN: "https://api.egdata.app" },
    { UPSTREAM_API_ORIGIN: "http://origin-api.egdata.app" },
    { UPSTREAM_API_ORIGIN: "https://user:password@origin-api.egdata.app" },
    { UPSTREAM_API_ORIGIN: "https://origin-api.egdata.app/prefix" },
  ])("fails closed for invalid configuration %j", async (overrides) => {
    const upstream = vi.fn();
    vi.stubGlobal("fetch", upstream);
    const res = await handleEdgeApiProxy(
      new Request("https://api.egdata.app/health"),
      environment(overrides),
      ctx,
    );
    expect(res.status).toBe(503);
    expect(res.headers.get("cache-control")).toContain("no-store");
    expect(upstream).not.toHaveBeenCalled();
  });

  it("returns an uncacheable gateway error when the origin cannot be reached", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockRejectedValue(new Error("connection failed")),
    );
    const res = await handleEdgeApiProxy(
      new Request("https://api.egdata.app/health"),
      environment(),
      ctx,
    );
    expect(res.status).toBe(502);
    expect(res.headers.get("cache-control")).toContain("no-store");
  });

  it("strips caller-supplied X-Egdata-Verified-Bot when cfProps.botManagement.verifiedBot is missing or false", async () => {
    const seenHeaders: Headers[] = [];
    const upstream = vi.fn(async (_url: string, init: RequestInit) => {
      seenHeaders.push(new Headers(init.headers));
      return new Response("ok", { status: 200 });
    });
    vi.stubGlobal("fetch", upstream);
    const env = environment();

    // 1. Missing request.cf on legacy proxy
    await handleEdgeApiProxy(
      new Request("https://api.egdata.app/health", {
        headers: { "X-Egdata-Verified-Bot": "1" },
      }),
      env,
      ctx,
    );

    // 2. verifiedBot: false on legacy proxy
    const falseLegacyReq = new Request("https://api.egdata.app/health", {
      headers: { "X-Egdata-Verified-Bot": "1" },
    }) as Request & { cf?: CfProperties };
    falseLegacyReq.cf = { botManagement: { verifiedBot: false } };
    await handleEdgeApiProxy(falseLegacyReq, env, ctx);

    // 3. verifiedBot: false on v1 proxy
    const falseV1Req = new Request("https://api.egdata.app/v1/health", {
      headers: { "X-Egdata-Verified-Bot": "1" },
    }) as Request & { cf?: CfProperties };
    falseV1Req.cf = { botManagement: { verifiedBot: false } };
    await handleV1ApiProxy(falseV1Req, env, ctx, "/v1/health");

    // 4. Direct forwardToUpstream with undefined botManagement
    await forwardToUpstream(
      new Request("https://api.egdata.app/health", {
        headers: { "X-Egdata-Verified-Bot": "1" },
      }),
      env,
      "/health",
      "",
      { country: "US" },
    );

    expect(seenHeaders).toHaveLength(4);
    for (const headers of seenHeaders) {
      expect(headers.has("x-egdata-verified-bot")).toBe(false);
    }
  });

  it("forwards x-egdata-verified-bot: 1 when cfProps.botManagement.verifiedBot === true even without ANTI_ABUSE_EDGE_SECRET", async () => {
    const seenHeaders: Headers[] = [];
    const upstream = vi.fn(async (_url: string, init: RequestInit) => {
      seenHeaders.push(new Headers(init.headers));
      return new Response("ok", { status: 200 });
    });
    vi.stubGlobal("fetch", upstream);
    const env = environment({ ANTI_ABUSE_EDGE_SECRET: undefined });

    const verifiedLegacyReq = new Request("https://api.egdata.app/health", {
      headers: { "X-Egdata-Verified-Bot": "spoofed-value" },
    }) as Request & { cf?: CfProperties };
    verifiedLegacyReq.cf = { botManagement: { verifiedBot: true } };
    const legacyRes = await handleEdgeApiProxy(verifiedLegacyReq, env, ctx);
    expect(legacyRes.status).toBe(200);

    const verifiedV1Req = new Request("https://api.egdata.app/v1/health", {
      headers: { "X-Egdata-Verified-Bot": "0" },
    }) as Request & { cf?: CfProperties };
    verifiedV1Req.cf = { botManagement: { verifiedBot: true } };
    const v1Res = await handleV1ApiProxy(verifiedV1Req, env, ctx, "/v1/health");
    expect(v1Res.status).toBe(200);

    expect(seenHeaders).toHaveLength(2);
    for (const headers of seenHeaders) {
      expect(headers.get("x-egdata-verified-bot")).toBe("1");
      expect(headers.has("x-egdata-edge-secret")).toBe(false);
    }
  });
});

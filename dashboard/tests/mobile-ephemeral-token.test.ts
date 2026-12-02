import { readdirSync, readFileSync } from "node:fs";
import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";
import { bytesToBase64Url } from "../worker/crypto";
import type { DashboardEnv } from "../worker/types";
import {
  clearMobileAuthCaches,
  FIREBASE_APP_CHECK_JWKS_URL,
  handleV1ApiProxy,
  signMobileEphemeralToken,
  verifyMobileEphemeralToken,
} from "../worker/v1";
import { sqliteD1 } from "./fixtures/sqlite";

const TEST_SECRET = "dev-mobile-ephemeral-key-secret-at-least-32-bytes";
const PROJECT_NUMBER = "837769829906";
const ANDROID_APP_ID = "1:837769829906:android:daa6c20fca1cba997f42cb";
const IOS_APP_ID = "1:837769829906:ios:a8844b494dbd44017f42cb";

const ctx = {
  waitUntil: vi.fn(),
  passThroughOnException: vi.fn(),
} as unknown as ExecutionContext;

interface TestRsaKey {
  kid: string;
  privateKey: CryptoKey;
  publicJwk: JsonWebKey & { kid: string; alg: string; use: string };
}

let keyA: TestRsaKey;
let keyB: TestRsaKey;

async function generateTestKey(kid: string): Promise<TestRsaKey> {
  const pair = (await crypto.subtle.generateKey(
    {
      name: "RSASSA-PKCS1-v1_5",
      modulusLength: 2048,
      publicExponent: new Uint8Array([1, 0, 1]),
      hash: "SHA-256",
    },
    true,
    ["sign", "verify"],
  )) as CryptoKeyPair;
  const publicJwk = (await crypto.subtle.exportKey(
    "jwk",
    pair.publicKey,
  )) as JsonWebKey;
  return {
    kid,
    privateKey: pair.privateKey,
    publicJwk: { ...publicJwk, kid, alg: "RS256", use: "sig" },
  };
}

async function signAppCheckJwt(
  key: TestRsaKey,
  claims: Record<string, unknown>,
  headerOverrides: Record<string, unknown> = {},
): Promise<string> {
  const enc = new TextEncoder();
  const headerObj: Record<string, unknown> = {
    alg: "RS256",
    typ: "JWT",
    kid: key.kid,
    ...headerOverrides,
  };
  for (const [k, v] of Object.entries(headerObj)) {
    if (v === undefined) delete headerObj[k];
  }
  const headerB64 = bytesToBase64Url(enc.encode(JSON.stringify(headerObj)));
  const payloadB64 = bytesToBase64Url(enc.encode(JSON.stringify(claims)));
  const sig = await crypto.subtle.sign(
    "RSASSA-PKCS1-v1_5",
    key.privateKey,
    enc.encode(`${headerB64}.${payloadB64}`),
  );
  return `${headerB64}.${payloadB64}.${bytesToBase64Url(new Uint8Array(sig))}`;
}

function seedMobileIdentity(
  sqlite: ReturnType<typeof sqliteD1>["sqlite"],
  options: {
    active?: number;
    revokedAt?: string | null;
    expiresAt?: string | null;
  } = {},
): void {
  const active = options.active ?? 1;
  const revokedSql =
    options.revokedAt === undefined || options.revokedAt === null
      ? "NULL"
      : `'${options.revokedAt}'`;
  const expiresSql =
    options.expiresAt === undefined || options.expiresAt === null
      ? "NULL"
      : `'${options.expiresAt}'`;
  sqlite.exec(`
    INSERT OR IGNORE INTO users (epic_account_id, display_name, project_limit, last_project_created_at, created_at, updated_at)
    VALUES ('egdata_mobile_owner', 'egdata.app Mobile', 100, 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
    INSERT OR IGNORE INTO projects (id, owner_epic_id, name, slug, description, website_url, tier, created_at, updated_at)
    VALUES ('prj_egdata_mobile', 'egdata_mobile_owner', 'egdata.app Mobile', 'egdata-mobile', 'Mobile', 'https://egdata.app', 'enterprise', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
    INSERT OR REPLACE INTO api_keys (id, project_id, owner_epic_id, name, key_prefix, key_hash, tier, active, revoked_at, expires_at, scopes_json, allowed_ips_json, allowed_origins_json, allowed_paths_json, allowed_methods_json, created_at, updated_at)
    VALUES ('key_egdata_mobile_app', 'prj_egdata_mobile', 'egdata_mobile_owner', 'Mobile', 'egm_mobile_', 'system_ephemeral_mobile_key_hash', 'enterprise', ${active}, ${revokedSql}, ${expiresSql}, '["catalog:read","offers:read","items:read","search:read","stats:read","builds:read"]', '[]', '[]', '[]', '["GET","HEAD","POST"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
  `);
}

function createTestEnv(
  overrides: Partial<DashboardEnv> = {},
  options: { seedMobileKey?: boolean } = {},
): {
  env: DashboardEnv;
  sqlite: ReturnType<typeof sqliteD1>["sqlite"];
} {
  const fresh = sqliteD1();
  fresh.sqlite.exec("PRAGMA foreign_keys = ON;");
  for (const file of readdirSync("migrations")
    .filter((f) => f.endsWith(".sql"))
    .sort()) {
    fresh.sqlite.exec(readFileSync(`migrations/${file}`, "utf8"));
  }
  if (options.seedMobileKey !== false) {
    seedMobileIdentity(fresh.sqlite);
  }
  const env = {
    DB: fresh.db,
    ANALYTICS: { writeDataPoint: vi.fn() },
    API_KEY_RATE_LIMITER: {
      idFromName: vi.fn((name: string) => name),
      get: vi.fn(() => ({ admit: vi.fn() })),
    },
    UPSTREAM_API_ORIGIN: "https://origin-api.egdata.app",
    API_PROXY_HOST: "api.egdata.app",
    ORIGIN_AUTH_TOKEN: "test-origin-auth-token-12345",
    RATE_LIMIT_ENVIRONMENT: "test",
    REQUIRE_API_KEY: "false",
    MOBILE_EPHEMERAL_KEY_SECRET: TEST_SECRET,
    FIREBASE_PROJECT_NUMBER: PROJECT_NUMBER,
    MOBILE_ALLOWED_APP_IDS: `${ANDROID_APP_ID},${IOS_APP_ID}`,
    MOBILE_OWNER_EPIC_ID: "egdata_mobile_owner",
    MOBILE_PROJECT_ID: "prj_egdata_mobile",
    MOBILE_KEY_ID: "key_egdata_mobile_app",
    ...overrides,
  } as unknown as DashboardEnv;
  return { env, sqlite: fresh.sqlite };
}

function validClaims(sub = ANDROID_APP_ID): Record<string, unknown> {
  const nowSec = Math.floor(Date.now() / 1000);
  return {
    iss: `https://firebaseappcheck.googleapis.com/${PROJECT_NUMBER}`,
    aud: [`projects/${PROJECT_NUMBER}`, "projects/egdata-53c53"],
    sub,
    iat: nowSec - 10,
    exp: nowSec + 3600,
  };
}

describe("Mobile App Check exchange & egm_ ephemeral tokens", () => {
  beforeAll(async () => {
    keyA = await generateTestKey("kid-a");
    keyB = await generateTestKey("kid-b");
  });

  beforeEach(() => {
    clearMobileAuthCaches();
  });

  afterEach(() => {
    clearMobileAuthCaches();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("exchanges a valid Firebase App Check JWT for an egm_ token and authorizes /v1/free-games across IP changes", async () => {
    const { env } = createTestEnv();
    const fetchMock = vi.fn(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url =
          typeof input === "string"
            ? input
            : input instanceof URL
              ? input.toString()
              : input.url;
        if (url === FIREBASE_APP_CHECK_JWKS_URL) {
          return new Response(JSON.stringify({ keys: [keyA.publicJwk] }), {
            status: 200,
            headers: {
              "Content-Type": "application/json",
              "Cache-Control": "public, max-age=3600",
            },
          });
        }
        const headers = new Headers(
          input instanceof Request ? input.headers : init?.headers,
        );
        expect(headers.get("x-egdata-key-id")).toBe("key_egdata_mobile_app");
        expect(headers.get("x-egdata-key-project")).toBe("prj_egdata_mobile");
        expect(headers.get("x-egdata-key-tier")).toBe("enterprise");
        expect(headers.get("x-egdata-authenticated")).toBe("1");
        return new Response(JSON.stringify({ data: [], meta: {} }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      },
    );
    vi.stubGlobal("fetch", fetchMock);

    const jwt = await signAppCheckJwt(keyA, validClaims(ANDROID_APP_ID));
    const exchangeReq = new Request(
      "https://api.egdata.app/v1/auth/mobile-token",
      {
        method: "POST",
        headers: {
          "X-Firebase-AppCheck": jwt,
          "cf-connecting-ip": "198.51.100.10",
        },
      },
    );

    const exchangeRes = await handleV1ApiProxy(
      exchangeReq,
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(exchangeRes.status).toBe(200);
    expect(exchangeRes.headers.get("cache-control")).toBe("private, no-store");
    const body = (await exchangeRes.json()) as {
      data: { token: string; expiresAt: string };
      meta: { ttlSeconds: number };
    };
    expect(body.data.token.startsWith("egm_")).toBe(true);
    expect(body.meta.ttlSeconds).toBe(3600);

    // Use minted egm_ token from a different IP (Wi-Fi -> cellular) with no Origin header
    const apiReq = new Request("https://api.egdata.app/v1/free-games", {
      method: "GET",
      headers: {
        Authorization: `Bearer ${body.data.token}`,
        "cf-connecting-ip": "203.0.113.99",
      },
    });
    const apiRes = await handleV1ApiProxy(apiReq, env, ctx, "/v1/free-games");
    expect(apiRes.status).toBe(200);
  });

  it("refetches JWKS on rotated kid and bounds repeated unknown-kid refreshes", async () => {
    const { env } = createTestEnv();
    let jwksCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url =
          typeof input === "string"
            ? input
            : input instanceof URL
              ? input.toString()
              : input.url;
        if (url === FIREBASE_APP_CHECK_JWKS_URL) {
          jwksCalls++;
          const keys =
            jwksCalls === 1
              ? [keyA.publicJwk]
              : [keyA.publicJwk, keyB.publicJwk];
          return new Response(JSON.stringify({ keys }), { status: 200 });
        }
        return new Response("not found", { status: 404 });
      }),
    );

    // Prime cache with keyA
    const jwtA = await signAppCheckJwt(keyA, validClaims(ANDROID_APP_ID));
    const res1 = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": jwtA },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(res1.status).toBe(200);
    expect(jwksCalls).toBe(1);

    // Present token signed by rotated keyB -> refetches JWKS once and succeeds
    const jwtB = await signAppCheckJwt(keyB, validClaims(IOS_APP_ID));
    const res2 = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": jwtB },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(res2.status).toBe(200);
    expect(jwksCalls).toBe(2);

    // Repeated unknown kid values during cooldown must NOT trigger extra JWKS fetches
    for (const bogusKid of ["bogus-1", "bogus-2"]) {
      const bogusJwt = await signAppCheckJwt(
        keyA,
        validClaims(ANDROID_APP_ID),
        { kid: bogusKid },
      );
      const bogusRes = await handleV1ApiProxy(
        new Request("https://api.egdata.app/v1/auth/mobile-token", {
          method: "POST",
          headers: { "X-Firebase-AppCheck": bogusJwt },
        }),
        env,
        ctx,
        "/v1/auth/mobile-token",
      );
      expect(bogusRes.status).toBe(401);
    }
    expect(jwksCalls).toBe(2);
  });

  it("rejects non-POST, missing header, wrong typ, crit header, wrong iss/aud, expired JWT, and disallowed appId", async () => {
    const { env } = createTestEnv();
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(JSON.stringify({ keys: [keyA.publicJwk] }), {
            status: 200,
          }),
      ),
    );

    // GET -> 405
    const getRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "GET",
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(getRes.status).toBe(405);

    // Missing header -> 401 MISSING_APP_CHECK_TOKEN
    const missingRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(missingRes.status).toBe(401);
    expect(((await missingRes.json()) as { code: string }).code).toBe(
      "MISSING_APP_CHECK_TOKEN",
    );

    // Missing / wrong typ -> 401 INVALID_APP_CHECK_TOKEN
    const badTypJwt = await signAppCheckJwt(keyA, validClaims(), {
      typ: "at+jwt",
    });
    const badTypRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": badTypJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(badTypRes.status).toBe(401);
    expect(((await badTypRes.json()) as { code: string }).code).toBe(
      "INVALID_APP_CHECK_TOKEN",
    );

    // Unsupported JWS critical extension -> 401 INVALID_APP_CHECK_TOKEN
    const critJwt = await signAppCheckJwt(keyA, validClaims(), {
      crit: ["exp"],
    });
    const critRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": critJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(critRes.status).toBe(401);
    expect(((await critRes.json()) as { code: string }).code).toBe(
      "INVALID_APP_CHECK_TOKEN",
    );

    // Wrong issuer -> 401 INVALID_APP_CHECK_TOKEN
    const badIssJwt = await signAppCheckJwt(keyA, {
      ...validClaims(),
      iss: "https://firebaseappcheck.googleapis.com/999999999999",
    });
    const badIssRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": badIssJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(badIssRes.status).toBe(401);
    expect(((await badIssRes.json()) as { code: string }).code).toBe(
      "INVALID_APP_CHECK_TOKEN",
    );

    // Wrong audience -> 401 INVALID_APP_CHECK_TOKEN
    const badAudJwt = await signAppCheckJwt(keyA, {
      ...validClaims(),
      aud: ["projects/999999999999"],
    });
    const badAudRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": badAudJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(badAudRes.status).toBe(401);
    expect(((await badAudRes.json()) as { code: string }).code).toBe(
      "INVALID_APP_CHECK_TOKEN",
    );

    // Disallowed sub -> 403 FORBIDDEN_APP_ID
    const badAppJwt = await signAppCheckJwt(
      keyA,
      validClaims("1:837769829906:android:deadbeef"),
    );
    const forbiddenRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": badAppJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(forbiddenRes.status).toBe(403);
    expect(((await forbiddenRes.json()) as { code: string }).code).toBe(
      "FORBIDDEN_APP_ID",
    );

    // Expired JWT (even 5s ago) -> 401 INVALID_APP_CHECK_TOKEN
    const expiredJwt = await signAppCheckJwt(keyA, {
      ...validClaims(),
      exp: Math.floor(Date.now() / 1000) - 5,
    });
    const expiredRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": expiredJwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(expiredRes.status).toBe(401);
    expect(((await expiredRes.json()) as { code: string }).code).toBe(
      "INVALID_APP_CHECK_TOKEN",
    );
  });

  it("fails closed when mobile key row is missing or allowlist is empty", async () => {
    const { env } = createTestEnv({}, { seedMobileKey: false });
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(JSON.stringify({ keys: [keyA.publicJwk] }), {
            status: 200,
          }),
      ),
    );

    const jwt = await signAppCheckJwt(keyA, validClaims(ANDROID_APP_ID));
    const exchangeRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": jwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(exchangeRes.status).toBe(401);
    expect(((await exchangeRes.json()) as { code: string }).code).toBe(
      "INVALID_API_KEY",
    );

    const token = await signMobileEphemeralToken(
      { exp: Date.now() + 60_000, appId: ANDROID_APP_ID },
      TEST_SECRET,
    );
    const apiRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/free-games", {
        headers: { Authorization: `Bearer ${token}` },
      }),
      env,
      ctx,
      "/v1/free-games",
    );
    expect(apiRes.status).toBe(401);
    expect(((await apiRes.json()) as { code: string }).code).toBe(
      "INVALID_API_KEY",
    );

    // Empty MOBILE_ALLOWED_APP_IDS must deny already-minted egm_ tokens
    const emptyAllowlistEnv = {
      ...env,
      MOBILE_ALLOWED_APP_IDS: "",
    } as DashboardEnv;
    const check = await verifyMobileEphemeralToken(token, emptyAllowlistEnv);
    expect(check.ok).toBe(false);
    if (!check.ok) {
      expect(check.status).toBe(403);
      expect(check.code).toBe("FORBIDDEN_APP_ID");
    }
  });

  it("rejects expired or tampered egm_ tokens, enforces per-IP rate limits, and propagates revocation within warm-cache bounds", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-02T12:00:00Z"));

    const rateLimiter = { limit: vi.fn(async () => ({ success: false })) };
    const { env: rlEnv } = createTestEnv({
      RATE_LIMITER_PRO: rateLimiter as unknown as RateLimit,
    });

    const expiredToken = await signMobileEphemeralToken(
      { exp: Date.now() - 5000, appId: ANDROID_APP_ID },
      TEST_SECRET,
    );
    const expiredCheck = await verifyMobileEphemeralToken(expiredToken, rlEnv);
    expect(expiredCheck.ok).toBe(false);
    if (!expiredCheck.ok) {
      expect(expiredCheck.code).toBe("EXPIRED_MOBILE_TOKEN");
    }

    const validToken = await signMobileEphemeralToken(
      { exp: Date.now() + 120_000, appId: ANDROID_APP_ID },
      TEST_SECRET,
    );
    const tamperedCheck = await verifyMobileEphemeralToken(
      `${validToken}x`,
      rlEnv,
    );
    expect(tamperedCheck.ok).toBe(false);
    if (!tamperedCheck.ok) {
      expect(tamperedCheck.code).toBe("INVALID_MOBILE_TOKEN");
    }

    // Per-IP rate limit -> 429
    const rlRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/free-games", {
        headers: {
          Authorization: `Bearer ${validToken}`,
          "cf-connecting-ip": "198.51.100.5",
        },
      }),
      rlEnv,
      ctx,
      "/v1/free-games",
    );
    expect(rlRes.status).toBe(429);
    expect(rateLimiter.limit).toHaveBeenCalledWith({
      key: "mobile:198.51.100.5",
    });

    // Warm-cache revocation without manual cache clear:
    clearMobileAuthCaches();
    const { env, sqlite } = createTestEnv();
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url =
          typeof input === "string"
            ? input
            : input instanceof URL
              ? input.toString()
              : input.url;
        if (url === FIREBASE_APP_CHECK_JWKS_URL) {
          return new Response(JSON.stringify({ keys: [keyA.publicJwk] }), {
            status: 200,
          });
        }
        return new Response(JSON.stringify({ data: [], meta: {} }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }),
    );

    // Prime warm isolate cache with a successful data call
    const okDataRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/free-games", {
        headers: { Authorization: `Bearer ${validToken}` },
      }),
      env,
      ctx,
      "/v1/free-games",
    );
    expect(okDataRes.status).toBe(200);

    // Revoke key in D1 WITHOUT clearing module cache
    sqlite.exec(
      "UPDATE api_keys SET active = 0, revoked_at = '2026-12-02T12:00:01Z' WHERE id = 'key_egdata_mobile_app'",
    );

    // Token exchange bypasses cache and rejects immediately
    const jwt = await signAppCheckJwt(keyA, validClaims(ANDROID_APP_ID));
    const exchangeAfterRevoke = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": jwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(exchangeAfterRevoke.status).toBe(401);
    expect(((await exchangeAfterRevoke.json()) as { code: string }).code).toBe(
      "INVALID_API_KEY",
    );

    // Advance past the 30s isolate cache TTL (no manual cache clear) -> data path rejects
    vi.advanceTimersByTime(31_000);
    const dataAfterTtl = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/free-games", {
        headers: { Authorization: `Bearer ${validToken}` },
      }),
      env,
      ctx,
      "/v1/free-games",
    );
    expect(dataAfterTtl.status).toBe(401);
    expect(((await dataAfterTtl.json()) as { code: string }).code).toBe(
      "INVALID_API_KEY",
    );
  });

  it("rejects an expired mobile API key during /v1/auth/mobile-token exchange", async () => {
    const { env, sqlite } = createTestEnv();
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async () =>
          new Response(JSON.stringify({ keys: [keyA.publicJwk] }), {
            status: 200,
          }),
      ),
    );

    sqlite.exec(
      "UPDATE api_keys SET expires_at = '2025-01-01T00:00:00Z' WHERE id = 'key_egdata_mobile_app'",
    );

    const jwt = await signAppCheckJwt(keyA, validClaims(ANDROID_APP_ID));
    const exchangeRes = await handleV1ApiProxy(
      new Request("https://api.egdata.app/v1/auth/mobile-token", {
        method: "POST",
        headers: { "X-Firebase-AppCheck": jwt },
      }),
      env,
      ctx,
      "/v1/auth/mobile-token",
    );
    expect(exchangeRes.status).toBe(401);
    expect(((await exchangeRes.json()) as { code: string }).code).toBe(
      "INVALID_API_KEY",
    );
  });
});

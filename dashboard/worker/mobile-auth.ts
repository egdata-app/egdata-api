import {
  base64UrlToBytes,
  bytesToBase64Url,
  timingSafeStringEqual,
} from "./crypto.js";
import type { CachedKeyMetadata, DashboardEnv } from "./types.js";

export const FIREBASE_APP_CHECK_JWKS_URL =
  "https://firebaseappcheck.googleapis.com/v1/jwks";
export const MOBILE_TOKEN_TTL_SECONDS = 3600;
const JWKS_MIN_CACHE_MS = 5 * 60 * 1000;
const JWKS_MAX_CACHE_MS = 6 * 60 * 60 * 1000;
const JWKS_DEFAULT_CACHE_MS = 60 * 60 * 1000;
const JWKS_FORCED_REFRESH_COOLDOWN_MS = 60 * 1000;
const MAX_FUTURE_IAT_SECONDS = 5 * 60;

export interface MobileEphemeralPayload {
  exp: number;
  appId: string;
}

export type MobileEphemeralTokenResult =
  | { ok: true; payload: MobileEphemeralPayload }
  | { ok: false; status: number; code: string; detail: string };

export type AppCheckVerificationResult =
  | { ok: true; appId: string; exp: number }
  | { ok: false; status: number; code: string; detail: string };

export interface MobileAppKeyState {
  revoked: boolean;
  active: boolean;
  expiresAt: string | null;
  ownerEpicId: string | null;
}

interface FirebaseJwk extends JsonWebKey {
  kid?: string;
  alg?: string;
  use?: string;
  kty?: string;
}

let cachedJwks: {
  keys: Map<string, FirebaseJwk>;
  expiresAt: number;
  seq: number;
} | null = null;
let inFlightJwksFetch: {
  seq: number;
  promise: Promise<Map<string, FirebaseJwk>>;
} | null = null;
let jwksFetchSeq = 0;
let lastForcedJwksRefreshAt = 0;

let cachedMobileOwnerEpicId: string | null = null;
let cachedMobileKeyState: {
  state: MobileAppKeyState;
  expiresAt: number;
} | null = null;

export function clearMobileAuthCaches(): void {
  cachedJwks = null;
  inFlightJwksFetch = null;
  jwksFetchSeq = 0;
  lastForcedJwksRefreshAt = 0;
  cachedMobileOwnerEpicId = null;
  cachedMobileKeyState = null;
}

export function parseAllowedMobileAppIds(env: DashboardEnv): Set<string> {
  const raw = env.MOBILE_ALLOWED_APP_IDS?.trim();
  if (!raw) return new Set();
  return new Set(
    raw
      .split(",")
      .map((entry) => entry.trim())
      .filter((entry) => entry.length > 0),
  );
}

function parseCacheMaxAgeMs(cacheControl: string | null): number {
  if (!cacheControl) return JWKS_DEFAULT_CACHE_MS;
  const match = /max-age=(\d+)/i.exec(cacheControl);
  if (!match?.[1]) return JWKS_DEFAULT_CACHE_MS;
  const seconds = Number(match[1]);
  if (!Number.isFinite(seconds) || seconds <= 0) return JWKS_DEFAULT_CACHE_MS;
  const ms = seconds * 1000;
  return Math.max(JWKS_MIN_CACHE_MS, Math.min(JWKS_MAX_CACHE_MS, ms));
}

async function fetchFirebaseJwks(
  forceRefresh: boolean,
): Promise<Map<string, FirebaseJwk>> {
  const now = Date.now();
  if (!forceRefresh && cachedJwks && cachedJwks.expiresAt > now) {
    return cachedJwks.keys;
  }

  if (inFlightJwksFetch) {
    return inFlightJwksFetch.promise;
  }

  if (forceRefresh) {
    if (
      cachedJwks &&
      now - lastForcedJwksRefreshAt < JWKS_FORCED_REFRESH_COOLDOWN_MS
    ) {
      return cachedJwks.keys;
    }
    lastForcedJwksRefreshAt = now;
  }

  const seq = ++jwksFetchSeq;
  const promise = (async () => {
    const response = await fetch(FIREBASE_APP_CHECK_JWKS_URL, {
      headers: { Accept: "application/json" },
    });
    if (!response.ok) {
      throw new Error(`JWKS fetch failed with status ${response.status}`);
    }

    const body = (await response.json()) as { keys?: FirebaseJwk[] };
    if (!Array.isArray(body?.keys)) {
      throw new Error("JWKS payload did not contain keys array");
    }

    const map = new Map<string, FirebaseJwk>();
    for (const jwk of body.keys) {
      if (jwk && typeof jwk.kid === "string" && jwk.kid.length > 0) {
        map.set(jwk.kid, jwk);
      }
    }

    // Never allow an older in-flight fetch to overwrite a newer key set.
    if (!cachedJwks || seq >= cachedJwks.seq) {
      cachedJwks = {
        keys: map,
        expiresAt:
          Date.now() + parseCacheMaxAgeMs(response.headers.get("cache-control")),
        seq,
      };
    }
    return cachedJwks.keys;
  })();

  inFlightJwksFetch = { seq, promise };
  try {
    return await promise;
  } finally {
    if (inFlightJwksFetch?.seq === seq) {
      inFlightJwksFetch = null;
    }
  }
}

function decodeBase64UrlJson<T>(segment: string): T | null {
  try {
    const text = new TextDecoder().decode(base64UrlToBytes(segment));
    return JSON.parse(text) as T;
  } catch {
    return null;
  }
}

export async function verifyFirebaseAppCheckJwt(
  token: string,
  env: DashboardEnv,
): Promise<AppCheckVerificationResult> {
  const projectNumber = env.FIREBASE_PROJECT_NUMBER?.trim();
  const allowedAppIds = parseAllowedMobileAppIds(env);
  if (!projectNumber || allowedAppIds.size === 0) {
    return {
      ok: false,
      status: 503,
      code: "MOBILE_AUTH_NOT_CONFIGURED",
      detail:
        "Firebase App Check verification is not configured on the API gateway.",
    };
  }

  const parts = token.trim().split(".");
  if (parts.length !== 3 || parts.some((p) => p.length === 0)) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token format is invalid.",
    };
  }

  const [headerB64, payloadB64, sigB64] = parts;
  const header = decodeBase64UrlJson<{
    alg?: unknown;
    kid?: unknown;
    typ?: unknown;
    crit?: unknown;
  }>(headerB64);
  if (
    !header ||
    header.alg !== "RS256" ||
    header.typ !== "JWT" ||
    typeof header.kid !== "string" ||
    header.kid.length === 0 ||
    header.crit !== undefined
  ) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token header is invalid.",
    };
  }

  const payload = decodeBase64UrlJson<{
    iss?: unknown;
    aud?: unknown;
    sub?: unknown;
    exp?: unknown;
    iat?: unknown;
  }>(payloadB64);
  if (!payload) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token payload is malformed.",
    };
  }

  let jwk: FirebaseJwk | undefined;
  try {
    let jwks = await fetchFirebaseJwks(false);
    jwk = jwks.get(header.kid);
    if (!jwk) {
      jwks = await fetchFirebaseJwks(true);
      jwk = jwks.get(header.kid);
    }
  } catch {
    return {
      ok: false,
      status: 503,
      code: "APP_CHECK_JWKS_UNAVAILABLE",
      detail:
        "Could not retrieve Firebase App Check public keys. Please retry shortly.",
    };
  }

  if (!jwk || jwk.kty !== "RSA") {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check signing key was not recognized.",
    };
  }

  try {
    const publicKey = await crypto.subtle.importKey(
      "jwk",
      jwk,
      { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
      false,
      ["verify"],
    );
    const sigBytes = base64UrlToBytes(sigB64);
    const signingInput = new TextEncoder().encode(`${headerB64}.${payloadB64}`);
    const valid = await crypto.subtle.verify(
      "RSASSA-PKCS1-v1_5",
      publicKey,
      sigBytes,
      signingInput,
    );
    if (!valid) {
      return {
        ok: false,
        status: 401,
        code: "INVALID_APP_CHECK_TOKEN",
        detail: "The Firebase App Check token signature is invalid.",
      };
    }
  } catch {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token signature could not be verified.",
    };
  }

  const expectedIssuer = `https://firebaseappcheck.googleapis.com/${projectNumber}`;
  if (payload.iss !== expectedIssuer) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token issuer does not match.",
    };
  }

  const expectedAudience = `projects/${projectNumber}`;
  const audValid =
    payload.aud === expectedAudience ||
    (Array.isArray(payload.aud) && payload.aud.includes(expectedAudience));
  if (!audValid) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token audience does not match.",
    };
  }

  const nowSeconds = Math.floor(Date.now() / 1000);
  if (typeof payload.exp !== "number" || payload.exp <= nowSeconds) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token has expired.",
    };
  }

  if (
    typeof payload.iat === "number" &&
    payload.iat > nowSeconds + MAX_FUTURE_IAT_SECONDS
  ) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token issue time is invalid.",
    };
  }

  if (typeof payload.sub !== "string" || payload.sub.trim().length === 0) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_APP_CHECK_TOKEN",
      detail: "The Firebase App Check token subject is missing.",
    };
  }

  if (!allowedAppIds.has(payload.sub)) {
    return {
      ok: false,
      status: 403,
      code: "FORBIDDEN_APP_ID",
      detail: "This application is not authorized to exchange mobile tokens.",
    };
  }

  return {
    ok: true,
    appId: payload.sub,
    exp: payload.exp * 1000,
  };
}

export async function signMobileEphemeralToken(
  payload: MobileEphemeralPayload,
  secret: string,
): Promise<string> {
  const encoder = new TextEncoder();
  const payloadB64 = bytesToBase64Url(encoder.encode(JSON.stringify(payload)));
  const key = await crypto.subtle.importKey(
    "raw",
    encoder.encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const signature = await crypto.subtle.sign(
    "HMAC",
    key,
    encoder.encode(payloadB64),
  );
  const sigB64 = bytesToBase64Url(new Uint8Array(signature));
  return `egm_${payloadB64}.${sigB64}`;
}

export async function verifyMobileEphemeralToken(
  rawKey: string,
  env: DashboardEnv,
): Promise<MobileEphemeralTokenResult> {
  if (!rawKey.startsWith("egm_")) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "The mobile ephemeral token format is invalid.",
    };
  }

  const secret = env.MOBILE_EPHEMERAL_KEY_SECRET;
  if (!secret || secret.length < 32) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "Mobile ephemeral token verification is not configured.",
    };
  }

  const signedToken = rawKey.slice(4);
  const dotIndex = signedToken.indexOf(".");
  if (dotIndex <= 0 || dotIndex === signedToken.length - 1) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "The mobile ephemeral token format is invalid.",
    };
  }

  const payloadB64 = signedToken.slice(0, dotIndex);
  const sigB64 = signedToken.slice(dotIndex + 1);
  if (sigB64.includes(".")) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "The mobile ephemeral token format is invalid.",
    };
  }

  const encoder = new TextEncoder();
  try {
    const key = await crypto.subtle.importKey(
      "raw",
      encoder.encode(secret),
      { name: "HMAC", hash: "SHA-256" },
      false,
      ["sign"],
    );
    const expectedSigBytes = await crypto.subtle.sign(
      "HMAC",
      key,
      encoder.encode(payloadB64),
    );
    const expectedSigB64 = bytesToBase64Url(new Uint8Array(expectedSigBytes));
    const valid = await timingSafeStringEqual(sigB64, expectedSigB64);
    if (!valid) {
      return {
        ok: false,
        status: 401,
        code: "INVALID_MOBILE_TOKEN",
        detail: "The mobile ephemeral token signature is invalid.",
      };
    }
  } catch {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "The mobile ephemeral token signature is invalid.",
    };
  }

  const payload = decodeBase64UrlJson<{ exp?: unknown; appId?: unknown }>(
    payloadB64,
  );
  if (
    !payload ||
    typeof payload.exp !== "number" ||
    typeof payload.appId !== "string" ||
    payload.appId.trim().length === 0
  ) {
    return {
      ok: false,
      status: 401,
      code: "INVALID_MOBILE_TOKEN",
      detail: "The mobile ephemeral token payload is invalid.",
    };
  }

  const expMs = payload.exp < 1e12 ? payload.exp * 1000 : payload.exp;
  if (expMs <= Date.now()) {
    return {
      ok: false,
      status: 401,
      code: "EXPIRED_MOBILE_TOKEN",
      detail: "The mobile ephemeral token has expired.",
    };
  }

  // Empty allowlist is deny-all so removing the last app ID immediately blocks
  // existing tokens rather than disabling app ID checks.
  const allowedAppIds = parseAllowedMobileAppIds(env);
  if (allowedAppIds.size === 0 || !allowedAppIds.has(payload.appId)) {
    return {
      ok: false,
      status: 403,
      code: "FORBIDDEN_APP_ID",
      detail: "This application is not authorized to use mobile tokens.",
    };
  }

  return {
    ok: true,
    payload: {
      exp: expMs,
      appId: payload.appId,
    },
  };
}

export async function resolveMobileAppKeyState(
  env: DashboardEnv,
  mobileKeyId: string,
  options?: { bypassCache?: boolean },
): Promise<MobileAppKeyState> {
  const now = Date.now();
  const bypassCache = options?.bypassCache === true;
  if (!bypassCache && cachedMobileKeyState && cachedMobileKeyState.expiresAt > now) {
    return cachedMobileKeyState.state;
  }

  if (!bypassCache && env.API_KEYS_KV) {
    try {
      const fromKv = await env.API_KEYS_KV.get<
        CachedKeyMetadata & { cacheExpiresAt?: number }
      >("apikey:system_ephemeral_mobile_key_hash", {
        type: "json",
        cacheTtl: 60,
      });
      if (
        fromKv &&
        typeof fromKv.cacheExpiresAt === "number" &&
        fromKv.cacheExpiresAt > now
      ) {
        const state: MobileAppKeyState = {
          active: fromKv.active,
          expiresAt: fromKv.expiresAt ?? null,
          revoked: false,
          ownerEpicId: fromKv.ownerEpicId ?? null,
        };
        cachedMobileKeyState = {
          state,
          expiresAt: Math.min(now + 30_000, fromKv.cacheExpiresAt),
        };
        return state;
      }
    } catch {
      // KV lookup failure, fall through to D1
    }
  }

  if (!env.DB) {
    throw new Error("D1 unavailable");
  }

  const row = await env.DB.prepare(
    `SELECT k.active, k.revoked_at, k.expires_at, k.owner_epic_id, p.deleted_at
     FROM api_keys k
     LEFT JOIN projects p ON p.id = k.project_id
     WHERE k.id = ?
     LIMIT 1`,
  )
    .bind(mobileKeyId)
    .first<{
      active: number | boolean;
      revoked_at: string | number | null;
      expires_at: string | null;
      owner_epic_id: string | null;
      deleted_at: string | number | null;
    }>();

  if (row) {
    const isRevoked = row.revoked_at !== null || row.deleted_at !== null;
    const state: MobileAppKeyState = {
      revoked: isRevoked,
      active: isRevoked ? false : Boolean(row.active),
      expiresAt: row.expires_at ?? null,
      ownerEpicId: row.owner_epic_id ?? null,
    };
    cachedMobileKeyState = {
      state,
      expiresAt: now + 30_000,
    };
    return state;
  }

  // Fail closed when the configured mobile key row is missing in D1 so tokens
  // cannot be minted or accepted without an operator-controllable key record.
  const missingState: MobileAppKeyState = {
    revoked: true,
    active: false,
    expiresAt: null,
    ownerEpicId: null,
  };
  cachedMobileKeyState = {
    state: missingState,
    expiresAt: now + 30_000,
  };
  return missingState;
}

export async function resolveMobileOwnerEpicId(
  env: DashboardEnv,
): Promise<string> {
  if (env.MOBILE_OWNER_EPIC_ID) {
    return env.MOBILE_OWNER_EPIC_ID;
  }
  if (cachedMobileOwnerEpicId) {
    return cachedMobileOwnerEpicId;
  }
  try {
    const row = await env.DB.prepare(
      "SELECT owner_epic_id FROM projects WHERE id = ? LIMIT 1",
    )
      .bind(env.MOBILE_PROJECT_ID || "prj_egdata_mobile")
      .first<{ owner_epic_id: string }>();
    if (row?.owner_epic_id) {
      cachedMobileOwnerEpicId = row.owner_epic_id;
      return cachedMobileOwnerEpicId;
    }
  } catch {
    // D1 unavailable
  }
  return "egdata_mobile_owner";
}

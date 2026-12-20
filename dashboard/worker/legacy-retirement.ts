import { isKnownV1Path } from "./v1-routes.js";

export const LEGACY_RETIREMENT_PORTAL_URL = "https://devs.egdata.app";

export const LEGACY_RETIREMENT_HEADERS = {
  Deprecation: "true",
  Link: `<${LEGACY_RETIREMENT_PORTAL_URL}>; rel="successor-version"`,
} as const;

const PUBLIC_SITEMAP_PATHS = new Set([
  "/sitemap.xml",
  "/blog/sitemap.xml",
  "/items-sitemap.xml",
  "/items/sitemap.xml",
  "/profiles/sitemap.xml",
  "/promotions-sitemap.xml",
  "/sandboxes/sitemap.xml",
]);

const PUBLIC_STATIC_GET_PATHS = new Set(["/health", "/robots.txt"]);

const PUBLIC_OG_EXACT_PATHS = new Set(["/free-games/og", "/game-awards/og"]);

const ACTIVE_AUTH_ROUTES: Array<{ method: string; path: string }> = [
  { method: "POST", path: "/auth/challenge" },
  { method: "POST", path: "/auth/avatar" },
  { method: "GET", path: "/auth/discord/link" },
  { method: "GET", path: "/auth/discord/callback" },
  { method: "GET", path: "/auth/logout" },
  { method: "POST", path: "/auth/v2/save-state" },
  { method: "POST", path: "/auth/v2/validate-state" },
  { method: "POST", path: "/auth/v2/persist" },
  { method: "PATCH", path: "/auth/refresh-admin" },
];

const ACTIVE_PUSH_EXACT_ROUTES: Array<{ method: string; path: string }> = [
  { method: "GET", path: "/push/vapid-public-key" },
  { method: "GET", path: "/push/subscribe" },
  { method: "POST", path: "/push/subscribe" },
  { method: "GET", path: "/push/subscriptions" },
  { method: "POST", path: "/push/topics/subscribe" },
  { method: "POST", path: "/push/topics/unsubscribe" },
  { method: "POST", path: "/push/send" },
];

/**
 * Canonicalizes a legacy pathname and rejects encoded separators, dot segments,
 * null bytes, and duplicate slashes so retired routes cannot be reached via
 * path-normalization tricks.
 */
export function canonicalLegacyPath(rawPathname: string): string | null {
  let decoded: string;
  try {
    decoded = decodeURIComponent(rawPathname);
  } catch {
    return null;
  }
  if (
    !decoded.startsWith("/") ||
    decoded.includes("\\") ||
    decoded.includes("\0") ||
    decoded.includes("//") ||
    decoded.includes("?")
  ) {
    return null;
  }
  const segments = decoded.split("/");
  if (segments.some((segment) => segment === "." || segment === "..")) {
    return null;
  }
  return decoded;
}

export function isPublicLegacySitemapPath(rawPathname: string): boolean {
  const pathname = canonicalLegacyPath(rawPathname);
  return pathname !== null && PUBLIC_SITEMAP_PATHS.has(pathname);
}

export function isPublicLegacyOgPath(rawPathname: string): boolean {
  const pathname = canonicalLegacyPath(rawPathname);
  if (!pathname) return false;
  if (PUBLIC_OG_EXACT_PATHS.has(pathname)) return true;
  if (/^\/offers\/[^/]+\/og(?:\.webp)?$/.test(pathname)) return true;
  if (/^\/sandboxes\/[^/]+\/og(?:\.webp)?$/.test(pathname)) return true;
  if (/^\/collections\/[^/]+\/[^/]+\/og$/.test(pathname)) return true;
  return false;
}

/**
 * Explicit allowlist of non-`/v1` endpoints that remain active on `api.egdata.app`.
 * Everything else outside `/v1/*` is retired and returns `410 Gone` at the edge.
 */
export function isActiveLegacyRoute(
  rawPathname: string,
  method: string,
): boolean {
  const upperMethod = method.toUpperCase();
  if (upperMethod === "OPTIONS") return true;

  const pathname = canonicalLegacyPath(rawPathname);
  if (!pathname) return false;

  const normalizedMethod = upperMethod === "HEAD" ? "GET" : upperMethod;

  // 1. Public health, robots, sitemaps, and OpenGraph images (GET/HEAD only)
  if (normalizedMethod === "GET") {
    if (
      PUBLIC_STATIC_GET_PATHS.has(pathname) ||
      PUBLIC_SITEMAP_PATHS.has(pathname) ||
      isPublicLegacyOgPath(pathname)
    ) {
      return true;
    }
  }

  // 2. Active first-party auth & anti-abuse routes
  if (
    ACTIVE_AUTH_ROUTES.some(
      (route) => route.method === normalizedMethod && route.path === pathname,
    )
  ) {
    return true;
  }

  // 3. Active authenticated offer reviews (writes + permissions; GET /reviews is on /v1)
  if (
    normalizedMethod === "GET" &&
    /^\/offers\/[^/]+\/reviews\/permissions$/.test(pathname)
  ) {
    return true;
  }
  if (
    (normalizedMethod === "POST" ||
      normalizedMethod === "PATCH" ||
      normalizedMethod === "DELETE") &&
    /^\/offers\/[^/]+\/reviews$/.test(pathname)
  ) {
    return true;
  }

  // 4. Active donation key redemption (POST only)
  if (normalizedMethod === "POST" && /^\/donate\/key\/[^/]+$/.test(pathname)) {
    return true;
  }

  // 5. Active profile refresh workflow
  if (
    normalizedMethod === "PUT" &&
    /^\/profiles\/[^/]+\/refresh$/.test(pathname)
  ) {
    return true;
  }
  if (
    normalizedMethod === "GET" &&
    /^\/profiles\/[^/]+\/refresh-status$/.test(pathname)
  ) {
    return true;
  }

  // 6. Active push notification endpoints
  if (
    ACTIVE_PUSH_EXACT_ROUTES.some(
      (route) => route.method === normalizedMethod && route.path === pathname,
    )
  ) {
    return true;
  }
  if (
    normalizedMethod === "DELETE" &&
    /^\/push\/unsubscribe\/[^/]+$/.test(pathname)
  ) {
    return true;
  }

  // 7. Active offer regeneration endpoints (Discord bot + bulk-regen)
  if (
    normalizedMethod === "PUT" &&
    (/^\/offers\/regen\/[^/]+$/.test(pathname) ||
      /^\/offers\/regen-by-id\/[^/]+$/.test(pathname))
  ) {
    return true;
  }
  if (normalizedMethod === "POST" && pathname === "/offers/bulk-regen") {
    return true;
  }

  return false;
}

/**
 * Returns the `/v1` successor path for a retired legacy path when a direct
 * replacement exists, or `null` when the endpoint was retired with no replacement.
 */
export function resolveRetiredLegacySuccessor(
  rawPathname: string,
): string | null {
  const pathname = canonicalLegacyPath(rawPathname);
  if (!pathname) return null;
  if (pathname === "/profiles/me") {
    return null;
  }
  if (pathname === "/search" || pathname === "/search/v2/search") {
    return "/v1/search";
  }
  if (pathname === "/doc" || pathname === "/open-api.json") {
    return "/v1/open-api.json";
  }
  const candidate = pathname === "/" ? "/v1" : `/v1${pathname}`;
  if (isKnownV1Path(candidate)) {
    return candidate;
  }
  return null;
}

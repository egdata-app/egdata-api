import consola from "consola";

export type SearchBackend = "opensearch" | "scry" | "shadow";

const DEFAULT_SCRY_URL = "http://scry:9205";
const DEFAULT_SHADOW_SAMPLE_RATE = 0.1;
const DEFAULT_SHADOW_TIMEOUT_MS = 200;
const DEFAULT_PRIMARY_TIMEOUT_MS = 1500;

export interface ScryConfig {
  url: string;
  shadowSampleRate: number;
  shadowTimeoutMs: number;
  primaryTimeoutMs: number;
}

export class ScryClientError extends Error {
  readonly status?: number;
  readonly body?: string;

  constructor(
    message: string,
    status?: number,
    body?: string,
    options?: ErrorOptions,
  ) {
    super(message, options);
    this.name = "ScryClientError";
    this.status = status;
    this.body = body;
  }
}

export function getSearchBackend(
  env: Record<string, string | undefined> = process.env,
): SearchBackend {
  const raw = env.SEARCH_BACKEND?.trim().toLowerCase();
  if (!raw || raw === "opensearch") return "opensearch";
  if (raw === "scry") return "scry";
  if (raw === "shadow") return "shadow";
  throw new Error(`Invalid SEARCH_BACKEND: ${raw}`);
}

export function getScryConfig(
  env: Record<string, string | undefined> = process.env,
): ScryConfig {
  const rawUrl = env.SCRY_URL?.trim();
  const url = (rawUrl && rawUrl.length > 0 ? rawUrl : DEFAULT_SCRY_URL).replace(
    /\/+$/,
    "",
  );
  const rawRate = env.SCRY_SHADOW_SAMPLE_RATE?.trim();
  let shadowSampleRate = DEFAULT_SHADOW_SAMPLE_RATE;
  if (rawRate) {
    const parsed = Number(rawRate);
    if (Number.isFinite(parsed)) {
      shadowSampleRate = Math.min(1, Math.max(0, parsed));
    }
  }
  const parsePositiveInt = (raw: string | undefined, fallback: number) => {
    if (!raw?.trim()) return fallback;
    const parsed = Number(raw);
    return Number.isFinite(parsed) && parsed > 0
      ? Math.floor(parsed)
      : fallback;
  };
  return {
    url,
    shadowSampleRate,
    shadowTimeoutMs: parsePositiveInt(
      env.SCRY_SHADOW_TIMEOUT_MS,
      DEFAULT_SHADOW_TIMEOUT_MS,
    ),
    primaryTimeoutMs: parsePositiveInt(
      env.SCRY_PRIMARY_TIMEOUT_MS,
      DEFAULT_PRIMARY_TIMEOUT_MS,
    ),
  };
}

export class ScryClient {
  readonly baseUrl: string;
  readonly timeoutMs: number;
  readonly #fetch: (
    input: string | URL | Request,
    init?: RequestInit,
  ) => Promise<Response>;

  constructor(
    options: {
      url?: string;
      timeoutMs?: number;
      fetchImpl?: (
        input: string | URL | Request,
        init?: RequestInit,
      ) => Promise<Response>;
    } = {},
  ) {
    const cfg = getScryConfig();
    this.baseUrl = (options.url ?? cfg.url).replace(/\/+$/, "");
    this.timeoutMs = options.timeoutMs ?? cfg.primaryTimeoutMs;
    this.#fetch = options.fetchImpl ?? fetch;
  }

  async post<T = Record<string, any>>(
    path: string,
    body: Record<string, unknown>,
    timeoutMs = this.timeoutMs,
  ): Promise<T> {
    const url = `${this.baseUrl}${path.startsWith("/") ? path : `/${path}`}`;
    const response = await this.#fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const text = await response.text();
    if (!response.ok) {
      throw new ScryClientError(
        `Scry POST ${path} failed with HTTP ${response.status}`,
        response.status,
        text.slice(0, 500),
      );
    }
    return (text ? JSON.parse(text) : null) as T;
  }

  async get<T = Record<string, any>>(
    path: string,
    params: Record<string, string | number | undefined>,
    timeoutMs = this.timeoutMs,
  ): Promise<T> {
    const url = new URL(
      `${this.baseUrl}${path.startsWith("/") ? path : `/${path}`}`,
    );
    for (const [key, value] of Object.entries(params)) {
      if (value !== undefined) {
        url.searchParams.set(key, String(value));
      }
    }
    const response = await this.#fetch(url.toString(), {
      method: "GET",
      signal: AbortSignal.timeout(timeoutMs),
    });
    const text = await response.text();
    if (!response.ok) {
      throw new ScryClientError(
        `Scry GET ${path} failed with HTTP ${response.status}`,
        response.status,
        text.slice(0, 500),
      );
    }
    return (text ? JSON.parse(text) : null) as T;
  }

  searchOffers(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/offers", body, timeoutMs);
  }

  searchFacets(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/facets", body, timeoutMs);
  }

  autocomplete(
    query: string,
    limit = 10,
    locale = "en-US",
    region = "US",
    timeoutMs?: number,
  ) {
    return this.get(
      "/v1/autocomplete",
      { query, limit, locale, region },
      timeoutMs,
    );
  }

  multisearchOffers(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/multisearch/offers", body, timeoutMs);
  }

  multisearchItems(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/multisearch/items", body, timeoutMs);
  }

  multisearchSellers(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/multisearch/sellers", body, timeoutMs);
  }

  searchFreeGames(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/free-games", body, timeoutMs);
  }

  searchHardware(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/hardware", body, timeoutMs);
  }

  searchSemantic(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/semantic", body, timeoutMs);
  }

  searchChangelog(body: Record<string, unknown>, timeoutMs?: number) {
    return this.post("/v1/search/changelog", body, timeoutMs);
  }
}

let cachedClient: ScryClient | undefined;
let cachedKey: string | undefined;

export function getScryClient(): ScryClient {
  const cfg = getScryConfig();
  const key = `${cfg.url}|${cfg.primaryTimeoutMs}`;
  if (!cachedClient || cachedKey !== key) {
    cachedClient = new ScryClient({
      url: cfg.url,
      timeoutMs: cfg.primaryTimeoutMs,
    });
    cachedKey = key;
  }
  return cachedClient;
}

export function mapScryFacetsToOpenSearch(
  facets: Record<string, any> | null | undefined,
): Record<string, unknown> {
  if (!facets || typeof facets !== "object") return {};
  const out: Record<string, unknown> = {};
  for (const field of [
    "offerType",
    "technologies",
    "tags",
    "developer",
    "publisher",
    "seller",
  ]) {
    const raw = facets[field];
    if (Array.isArray(raw)) {
      out[field] = {
        buckets: raw
          .filter((item) => item && typeof item.key === "string")
          .map((item) => ({
            key: item.key,
            doc_count: Number(item.docCount ?? item.doc_count ?? 0),
          })),
      };
    }
  }
  if (facets.priceStats && typeof facets.priceStats === "object") {
    out.priceStats = facets.priceStats;
  }
  return out;
}

export function scryChangelogCursorToTuple(
  cursor: Record<string, any> | null | undefined,
): Array<string | number | null> | null {
  if (!cursor || typeof cursor !== "object" || cursor.timestamp === undefined) {
    return null;
  }
  return [
    Number(cursor.timestamp),
    String(cursor.contextId ?? ""),
    String(cursor.contextType ?? ""),
    String(cursor.id ?? ""),
  ];
}

function parseTimestampMs(raw: string | number | null | undefined): number | null {
  if (typeof raw === "number" && Number.isFinite(raw)) return raw;
  if (typeof raw === "string") {
    const asNum = Number(raw);
    if (Number.isFinite(asNum) && /^\d+$/.test(raw)) return asNum;
    const parsed = Date.parse(raw);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

export function tupleToScryChangelogCursor(
  tuple: Array<string | number | null> | null | undefined,
): Record<string, unknown> | undefined {
  if (!tuple || tuple.length === 0) return undefined;
  const ts = parseTimestampMs(tuple[0]);
  if (ts === null) return undefined;
  if (tuple.length >= 4) {
    return {
      timestamp: ts,
      contextId: String(tuple[1] ?? ""),
      contextType: String(tuple[2] ?? ""),
      id: String(tuple[3] ?? ""),
    };
  }
  if (tuple.length === 3) {
    return {
      timestamp: ts,
      contextId: String(tuple[1] ?? ""),
      contextType: String(tuple[2] ?? ""),
      id: "",
    };
  }
  return {
    timestamp: ts,
    contextId: "",
    contextType: "",
    id: String(tuple[1] ?? ""),
  };
}

export interface ShadowSummary {
  total: number | null;
  tookMs: number;
  topIds: string[];
}

export interface ShadowComparisonMetrics {
  os_total: number | null;
  scry_total: number | null;
  top_10_jaccard: number;
  exact_top_n_order: boolean;
  os_took_ms: number;
  scry_took_ms: number;
}

export function extractTopIdsFromHits(hits: unknown[], max = 10): string[] {
  const ids: string[] = [];
  for (const hit of hits) {
    if (ids.length >= max) break;
    if (!hit || typeof hit !== "object") continue;
    const rec = hit as Record<string, any>;
    const id =
      rec.id ??
      rec._id ??
      rec._source?.id ??
      rec.offer?.id;
    if (typeof id === "string" && id.length > 0) {
      ids.push(id);
    }
  }
  return ids;
}

export function computeShadowMetrics(
  os: ShadowSummary,
  scryResp: Record<string, any>,
): ShadowComparisonMetrics {
  const osIds = os.topIds.slice(0, 10);
  const scryIds = extractTopIdsFromHits(
    Array.isArray(scryResp.hits) ? scryResp.hits : [],
    10,
  );
  const osSet = new Set(osIds);
  const scrySet = new Set(scryIds);
  const union = new Set([...osSet, ...scrySet]);
  let intersection = 0;
  for (const id of osSet) {
    if (scrySet.has(id)) intersection++;
  }
  const jaccard = union.size === 0 ? 1 : intersection / union.size;
  const exactOrder =
    osIds.length === scryIds.length &&
    osIds.every((id, idx) => id === scryIds[idx]);

  return {
    os_total: os.total,
    scry_total:
      typeof scryResp.total === "number"
        ? scryResp.total
        : typeof scryResp.count === "number"
          ? scryResp.count
          : null,
    top_10_jaccard: jaccard,
    exact_top_n_order: exactOrder,
    os_took_ms: os.tookMs,
    scry_took_ms: Number(scryResp.tookMs ?? 0),
  };
}

export function maybeShadowCompare(
  route: string,
  osSummary: ShadowSummary,
  scryCall: (timeoutMs: number) => Promise<Record<string, any>>,
  options: { sampleRate?: number; timeoutMs?: number; random?: () => number } = {},
): Promise<ShadowComparisonMetrics | null> | null {
  const cfg = getScryConfig();
  const rate = options.sampleRate ?? cfg.shadowSampleRate;
  const timeoutMs = options.timeoutMs ?? cfg.shadowTimeoutMs;
  const rand = options.random ?? Math.random;
  if (!Number.isFinite(rate) || rate <= 0) return null;
  if (rate < 1 && rand() >= rate) return null;

  return scryCall(timeoutMs)
    .then((scryResp) => {
      const metrics = computeShadowMetrics(osSummary, scryResp);
      consola.info("[scry-shadow]", { route, ...metrics });
      return metrics;
    })
    .catch((err) => {
      consola.warn(`[scry-shadow] ${route} failed or timed out:`, err);
      return null;
    });
}

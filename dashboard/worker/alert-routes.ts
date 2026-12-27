import { Hono } from "hono";
import { z } from "zod";
import {
  getAlertPreferences,
  enqueueAlertNotifications,
  saveAlertPreferences,
  sendTestWebhook,
  validateWebhookUrl,
} from "./alert-notifications.js";
import type { ResolvedChangeRecord } from "./change-validation.js";
import {
  sha256Hex,
  signHmacToken,
  timingSafeStringEqual,
  verifyHmacToken,
} from "./crypto.js";
import {
  addWatchlistEndpoint,
  getAlertSummary,
  importMergedRecord,
  listAlerts,
  listProjectUsedOperations,
  listWatchlist,
  markAllRead,
  markRead,
  mergeLabel,
  operationIdSchema,
  projectOwned,
  recordDeployment,
  removeWatchlistEndpoint,
} from "./endpoint-alerts.js";
import { requireDashboardUser } from "./epic-auth.js";
import type { DashboardEnv, EpicSessionUser } from "./types.js";

type Context = { Bindings: DashboardEnv; Variables: { user: EpicSessionUser } };

export const alertRoutes = new Hono<Context>();

alertRoutes.use("/*", requireDashboardUser);

alertRoutes.use("/:projectId/*", async (c, next) => {
  if (
    !(await projectOwned(
      c.env.DB,
      c.req.param("projectId")!,
      c.get("user").epicAccountId,
    ))
  ) {
    return c.json(
      { error: { code: "NOT_FOUND", message: "Project not found." } },
      404,
    );
  }
  c.header("Cache-Control", "no-store");
  if (
    c.req.method !== "GET" &&
    c.req.header("origin") !== new URL(c.req.url).origin
  ) {
    return c.json(
      {
        error: {
          code: "ORIGIN_DENIED",
          message: "Same-origin request required.",
        },
      },
      403,
    );
  }
  await next();
});

const filterSchema = z.object({
  unread: z.enum(["true", "false"]).optional(),
  endpoint: z
    .string()
    .regex(/^[A-Za-z][\w.-]*$/)
    .optional(),
  type: z
    .enum(["added", "changed", "fixed", "deprecated", "removed", "security"])
    .optional(),
  compatibility: z.enum(["breaking", "compatible"]).optional(),
  keyId: z.string().min(1).max(100).optional(),
  before: z.coerce.number().int().positive().optional(),
});

async function isTrackingDegraded(db: D1Database): Promise<boolean> {
  const failures = await db
    .prepare(
      `SELECT COUNT(*) AS count FROM tracking_health WHERE id LIKE 'outbox:%' OR id = 'deadLetter'`,
    )
    .first<{ count: number }>();
  return (failures?.count ?? 0) > 0;
}

alertRoutes.get("/:projectId/summary", async (c) => {
  const projectId = c.req.param("projectId");
  const userId = c.get("user").epicAccountId;
  const [summary, trackingDegraded] = await Promise.all([
    getAlertSummary(c.env.DB, projectId, userId),
    isTrackingDegraded(c.env.DB),
  ]);
  return c.json({
    unread: summary.unread,
    unreadBreaking: summary.unreadBreaking,
    trackingDegraded,
  });
});

alertRoutes.get("/:projectId/operations", async (c) => {
  const data = await listProjectUsedOperations(
    c.env.DB,
    c.req.param("projectId"),
  );
  return c.json(data);
});

const preferencesSchema = z
  .object({
    emailBreakingEnabled: z.boolean().optional(),
    emailDigestEnabled: z.boolean().optional(),
    webhookUrl: z.string().max(2048).nullable().optional(),
    webhookSecret: z.string().max(256).nullable().optional(),
    webhookBreakingOnly: z.boolean().optional(),
  })
  .strict();

alertRoutes.get("/:projectId/preferences", async (c) => {
  const preferences = await getAlertPreferences(
    c.env.DB,
    c.req.param("projectId"),
  );
  return c.json({ preferences });
});

alertRoutes.put("/:projectId/preferences", async (c) => {
  const body = await c.req.json().catch(() => null);
  const parsed = preferencesSchema.safeParse(body);
  if (!parsed.success) {
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: "Invalid preferences." } },
      400,
    );
  }
  if (
    parsed.data.webhookUrl !== undefined &&
    parsed.data.webhookUrl !== null &&
    parsed.data.webhookUrl.trim() !== ""
  ) {
    const check = validateWebhookUrl(parsed.data.webhookUrl);
    if (!check.ok) {
      return c.json(
        { error: { code: "INVALID_WEBHOOK_URL", message: check.error } },
        400,
      );
    }
  }
  try {
    const preferences = await saveAlertPreferences(
      c.env.DB,
      c.req.param("projectId"),
      parsed.data,
    );
    return c.json({ preferences });
  } catch (error) {
    return c.json(
      {
        error: {
          code: "INVALID_WEBHOOK_URL",
          message:
            error instanceof Error ? error.message : "Invalid preferences.",
        },
      },
      400,
    );
  }
});

alertRoutes.post("/:projectId/preferences/test-webhook", async (c) => {
  const result = await sendTestWebhook(c.env, c.req.param("projectId"));
  if (result.ok) {
    return c.json({ ok: true, status: result.status });
  }
  return c.json(
    {
      ok: false,
      ...(result.status !== undefined ? { status: result.status } : {}),
      error: result.error,
    },
    result.configError ? 400 : 502,
  );
});

alertRoutes.get("/:projectId/watchlist", async (c) => {
  const watched = await listWatchlist(c.env.DB, c.req.param("projectId"));
  return c.json({ watched });
});

alertRoutes.put("/:projectId/watchlist/:operationId", async (c) => {
  const parsed = operationIdSchema.safeParse(c.req.param("operationId"));
  if (!parsed.success) {
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: "Invalid operationId." } },
      400,
    );
  }
  const watched = await addWatchlistEndpoint(
    c.env.DB,
    c.req.param("projectId"),
    parsed.data,
  );
  return c.json({ ok: true, watched });
});

alertRoutes.delete("/:projectId/watchlist/:operationId", async (c) => {
  const parsed = operationIdSchema.safeParse(c.req.param("operationId"));
  if (!parsed.success) {
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: "Invalid operationId." } },
      400,
    );
  }
  const watched = await removeWatchlistEndpoint(
    c.env.DB,
    c.req.param("projectId"),
    parsed.data,
  );
  return c.json({ ok: true, watched });
});

alertRoutes.get("/:projectId/inbox", async (c) => {
  const filters = filterSchema.safeParse(c.req.query());
  if (!filters.success) {
    return c.json({ error: { message: "Invalid filters" } }, 400);
  }
  const projectId = c.req.param("projectId");
  const userId = c.get("user").epicAccountId;
  const data = await listAlerts(c.env.DB, projectId, userId, {
    ...filters.data,
    unread: filters.data.unread === "true",
  });
  if (!c.env.DASHBOARD_SESSION_SECRET) {
    return c.json({ error: { message: "Session signing unavailable" } }, 503);
  }
  const cutoffToken = await signHmacToken(
    {
      projectId,
      userId,
      cutoff: data.cutoff,
      expiresAt: Date.now() + 15 * 60_000,
    },
    c.env.DASHBOARD_SESSION_SECRET,
  );
  const trackingDegraded = await isTrackingDegraded(c.env.DB);
  return c.json({
    ...data,
    cutoffToken,
    trackingStartedAt: c.env.USAGE_TRACKING_STARTED_AT || null,
    trackingEnabled: c.env.USAGE_TRACKING_ENABLED === "true",
    trackingDegraded,
    label: mergeLabel,
  });
});

alertRoutes.post("/:projectId/read-all", async (c) => {
  const body = await c.req.json().catch(() => null);
  if (
    !c.env.DASHBOARD_SESSION_SECRET ||
    typeof body?.cutoffToken !== "string"
  ) {
    return c.json({ error: { message: "Valid cutoff token required" } }, 400);
  }
  const token = await verifyHmacToken<{
    projectId: string;
    userId: string;
    cutoff: number;
    expiresAt: number;
  }>(body.cutoffToken, c.env.DASHBOARD_SESSION_SECRET);
  if (
    !token ||
    token.projectId !== c.req.param("projectId") ||
    token.userId !== c.get("user").epicAccountId ||
    !Number.isSafeInteger(token.cutoff) ||
    token.cutoff < 0 ||
    token.expiresAt < Date.now()
  ) {
    return c.json({ error: { message: "Invalid or expired cutoff" } }, 400);
  }
  await markAllRead(c.env.DB, token.projectId, token.userId, token.cutoff);
  return c.json({ ok: true });
});

alertRoutes.post("/:projectId/:recordId/read", async (c) => {
  await markRead(
    c.env.DB,
    c.req.param("projectId"),
    c.get("user").epicAccountId,
    c.req.param("recordId"),
  );
  return c.json({ ok: true });
});

alertRoutes.get("/:projectId/keys/:keyId", async (c) => {
  const key = await c.env.DB.prepare(
    `SELECT id, name, key_prefix AS keyPrefix, revoked_at AS revokedAt, active
       FROM api_keys
      WHERE id = ? AND project_id = ?`,
  )
    .bind(c.req.param("keyId"), c.req.param("projectId"))
    .first<{
      id: string;
      name: string;
      keyPrefix: string;
      revokedAt: string | null;
      active: number;
    }>();
  if (!key) {
    return c.json({ error: { message: "Key not found in this project" } }, 404);
  }
  return c.json({ key });
});

const endpointSchema = z
  .object({
    apiVersion: z.enum(["legacy", "v1"]),
    operationId: z.string().regex(/^[A-Za-z][\w.-]*$/),
    method: z.enum([
      "GET",
      "HEAD",
      "POST",
      "PUT",
      "PATCH",
      "DELETE",
      "OPTIONS",
    ]),
    path: z.string().regex(/^\/[^*?:]*$/),
    status: z.enum(["active", "removed"]),
    sources: z.array(z.string()).optional(),
  })
  .strict();

const publicationSchema = z
  .object({
    mergeCommit: z.string().regex(/^[a-f0-9]{40}$/),
    mergedAt: z.number().int().nonnegative(),
    endpoints: z.array(endpointSchema).max(2000),
    records: z
      .array(
        z
          .object({
            record: z.unknown(),
            contentHash: z.string().regex(/^[a-f0-9]{64}$/),
            mergeCommit: z.string().regex(/^[a-f0-9]{40}$/),
            mergedAt: z.number().int(),
          })
          .strict(),
      )
      .max(25),
  })
  .strict();

async function readBoundedJson(
  request: Request,
  maxBytes: number,
): Promise<{ ok: true; json: unknown } | { ok: false; response: Response }> {
  const reader = request.body?.getReader();
  if (!reader) {
    return { ok: false, response: new Response("Body required", { status: 400 }) };
  }
  let size = 0;
  let text = "";
  const decoder = new TextDecoder();
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > maxBytes) {
      await reader.cancel();
      return { ok: false, response: new Response("Too large", { status: 413 }) };
    }
    text += decoder.decode(value, { stream: true });
  }
  text += decoder.decode();
  try {
    return { ok: true, json: JSON.parse(text || "null") };
  } catch {
    return {
      ok: false,
      response: new Response("Invalid JSON", { status: 400 }),
    };
  }
}

export async function handleChangeIngestion(
  request: Request,
  env: DashboardEnv,
  ctx?: ExecutionContext,
) {
  if (request.method !== "POST") {
    return new Response("Method Not Allowed", { status: 405 });
  }
  const token =
    request.headers.get("authorization")?.replace(/^Bearer /, "") ?? "";
  if (
    !env.CHANGELOG_INGEST_TOKEN ||
    !(await timingSafeStringEqual(token, env.CHANGELOG_INGEST_TOKEN))
  ) {
    return new Response("Unauthorized", { status: 401 });
  }

  const body = await readBoundedJson(request, 2_000_000);
  if (!body.ok) return body.response;
  const { json } = body;

  if (
    json &&
    typeof json === "object" &&
    Object.keys(json).length === 1 &&
    "action" in json &&
    json.action === "receipts"
  ) {
    const receipts = await env.DB.prepare(
      `SELECT id, content_hash AS contentHash FROM change_records WHERE import_complete = 1`,
    ).all<{ id: string; contentHash: string }>();
    return Response.json(
      { receipts: receipts.results },
      { headers: { "Cache-Control": "no-store" } },
    );
  }

  const parsed = publicationSchema.safeParse(json);
  if (!parsed.success) {
    return new Response("Invalid publication", { status: 400 });
  }

  try {
    const { validateChangeRecord } = await import("./change-validation.js");
    const endpoints = new Map(
      parsed.data.endpoints.map((e) => [`${e.apiVersion}:${e.operationId}`, e]),
    );
    if (parsed.data.mergedAt > Date.now() + 60_000) {
      throw new Error("Invalid registry merge timestamp");
    }
    if (endpoints.size !== parsed.data.endpoints.length) {
      throw new Error("Duplicate endpoint IDs");
    }

    const registered = await env.DB.prepare(
      `SELECT endpoint_key, method, path FROM endpoint_registry`,
    ).all<{ endpoint_key: string; method: string; path: string }>();
    for (const stored of registered.results) {
      const proposed = endpoints.get(stored.endpoint_key);
      if (
        proposed &&
        (proposed.method !== stored.method || proposed.path !== stored.path)
      ) {
        throw new Error("Endpoint identity conflict");
      }
    }

    const importedIds: string[] = [];
    for (const item of parsed.data.records) {
      const record = validateChangeRecord(item.record);
      if (
        record.corrects &&
        !parsed.data.records.some(
          (r) => (r.record as { id?: string })?.id === record.corrects,
        ) &&
        !(await env.DB.prepare(`SELECT id FROM change_records WHERE id = ?`)
          .bind(record.corrects)
          .first())
      ) {
        throw new Error("Unknown correction reference");
      }
      for (const e of record.endpoints) {
        const entry = endpoints.get(`${e.apiVersion}:${e.operationId}`);
        if (!entry || entry.method !== e.method || entry.path !== e.path) {
          throw new Error("Unknown endpoint identity");
        }
        for (const ref of [e.replaces, e.replacement]) {
          if (
            ref &&
            (!endpoints.has(ref) || ref === `${e.apiVersion}:${e.operationId}`)
          ) {
            throw new Error("Unknown replacement identity");
          }
        }
      }
      await importMergedRecord(env.DB, { ...item, record });
      importedIds.push(record.id);
    }

    // Status reflects merged history only; deployed executability comes from the live contract.
    await env.DB.batch(
      [...endpoints].map(([key, e]) =>
        env.DB.prepare(
          `INSERT INTO endpoint_registry
             (endpoint_key, api_version, operation_id, method, path, status, last_merged_at)
           VALUES (?, ?, ?, ?, ?, ?, ?)
           ON CONFLICT(endpoint_key) DO UPDATE SET
             status = excluded.status,
             last_merged_at = excluded.last_merged_at
           WHERE excluded.last_merged_at >= last_merged_at`,
        ).bind(
          key,
          e.apiVersion,
          e.operationId,
          e.method,
          e.path,
          e.status,
          parsed.data.mergedAt,
        ),
      ),
    );

    if (importedIds.length) {
      const notify = (async () => {
        for (const id of importedIds) {
          await enqueueAlertNotifications(env, id);
        }
      })().catch((err) => {
        console.error(
          JSON.stringify({
            event: "alert_notification_enqueue_failed",
            message: err instanceof Error ? err.message : "unknown",
          }),
        );
      });
      if (ctx) {
        ctx.waitUntil(notify);
      } else {
        await notify;
      }
    }

    return Response.json(
      { ok: true, imported: parsed.data.records.length },
      { headers: { "Cache-Control": "no-store" } },
    );
  } catch (error) {
    console.error(
      JSON.stringify({
        event: "change_import_failed",
        message: error instanceof Error ? error.message : "invalid",
      }),
    );
    return new Response("Publication rejected", { status: 409 });
  }
}

const deploymentSchema = z
  .object({
    commitSha: z.string().regex(/^[a-f0-9]{40}$/),
    deployedAt: z.number().int().nonnegative(),
    environment: z
      .enum(["production", "staging", "preview"])
      .default("production"),
    source: z.string().max(100).optional(),
    includedCommits: z
      .array(z.string().regex(/^[a-f0-9]{40}$/))
      .max(500)
      .optional(),
    markPriorMerged: z.boolean().optional(),
  })
  .strict();

export async function handleDeploymentIngestion(
  request: Request,
  env: DashboardEnv,
) {
  if (request.method !== "POST") {
    return new Response("Method Not Allowed", { status: 405 });
  }
  const token =
    request.headers.get("authorization")?.replace(/^Bearer /, "") ?? "";
  if (
    !env.CHANGELOG_INGEST_TOKEN ||
    !(await timingSafeStringEqual(token, env.CHANGELOG_INGEST_TOKEN))
  ) {
    return new Response("Unauthorized", { status: 401 });
  }
  const body = await readBoundedJson(request, 256_000);
  if (!body.ok) return body.response;
  const parsed = deploymentSchema.safeParse(body.json);
  if (!parsed.success) {
    return new Response("Invalid deployment payload", { status: 400 });
  }
  try {
    const result = await recordDeployment(env.DB, parsed.data);
    return Response.json(
      { ok: true, ...result },
      { headers: { "Cache-Control": "no-store" } },
    );
  } catch (error) {
    console.error(
      JSON.stringify({
        event: "deployment_record_failed",
        message: error instanceof Error ? error.message : "invalid",
      }),
    );
    return new Response("Deployment rejected", { status: 400 });
  }
}

const HISTORY_CACHE_CONTROL =
  "public, max-age=60, stale-while-revalidate=300";
const FEED_CACHE_CONTROL = "public, max-age=300, stale-while-revalidate=600";

function ifNoneMatchHit(request: Request | undefined, etag: string): boolean {
  const header = request?.headers.get("if-none-match");
  if (!header) return false;
  return header
    .split(",")
    .map((part) => part.trim())
    .some((part) => part === "*" || part === etag || part === `W/${etag}`);
}

async function cachedResponse(
  request: Request | undefined,
  body: string,
  contentType: string,
  cacheControl: string,
): Promise<Response> {
  const etag = `"${(await sha256Hex(body)).slice(0, 32)}"`;
  const headers = {
    "Content-Type": contentType,
    "Cache-Control": cacheControl,
    ETag: etag,
    "X-Content-Type-Options": "nosniff",
  };
  if (ifNoneMatchHit(request, etag)) {
    return new Response(null, { status: 304, headers });
  }
  return new Response(body, { status: 200, headers });
}

type StoredRecordRow = {
  record_json: string;
  merge_commit: string;
  merged_at: number;
  deployed_at: number | null;
  deployed_commit: string | null;
};

function mapStoredRecord(r: StoredRecordRow) {
  return {
    record: JSON.parse(r.record_json) as ResolvedChangeRecord,
    mergeCommit: r.merge_commit,
    mergedAt: r.merged_at,
    deployedAt: r.deployed_at ?? null,
    deployedCommit: r.deployed_commit ?? null,
  };
}

function readCookieValue(header: string | null, name: string): string | null {
  if (!header) return null;
  for (const part of header.split(";")) {
    const idx = part.indexOf("=");
    if (idx === -1) continue;
    const key = part.slice(0, idx).trim();
    if (key === name) {
      return decodeURIComponent(part.slice(idx + 1).trim());
    }
  }
  return null;
}

async function sessionUserForPublicHistory(
  env: DashboardEnv,
  request: Request | undefined,
): Promise<string | null> {
  if (!request || !env.DASHBOARD_SESSION_SECRET) return null;
  const rawToken = readCookieValue(
    request.headers.get("cookie"),
    "egdata_dash_session",
  );
  if (!rawToken) return null;
  const parsed = await verifyHmacToken<{
    user?: { epicAccountId?: string };
    exp?: number;
  }>(rawToken, env.DASHBOARD_SESSION_SECRET);
  if (
    !parsed?.user?.epicAccountId ||
    typeof parsed.exp !== "number" ||
    Date.now() >= parsed.exp
  ) {
    return null;
  }
  const tokenHash = await sha256Hex(rawToken);
  const revoked = await env.DB.prepare(
    "SELECT 1 FROM dashboard_session_revocations WHERE token_hash = ? AND expires_at > ? LIMIT 1",
  )
    .bind(tokenHash, Date.now())
    .first();
  if (revoked) return null;
  const closed = await env.DB.prepare(
    "SELECT 1 FROM account_closures WHERE owner_id = ? LIMIT 1",
  )
    .bind(parsed.user.epicAccountId)
    .first();
  if (closed) return null;
  return parsed.user.epicAccountId;
}

async function loadRegistryEndpoints(db: D1Database) {
  const endpoints = await db
    .prepare(
      `SELECT api_version AS apiVersion,
              operation_id AS operationId,
              method,
              path,
              status
         FROM endpoint_registry
        ORDER BY api_version, operation_id`,
    )
    .all();
  return endpoints.results;
}

const historyQuerySchema = z.object({
  summary: z.enum(["true", "false"]).optional(),
  operationId: z
    .string()
    .regex(/^[A-Za-z][\w.-]*$/)
    .max(150)
    .optional(),
  page: z.coerce.number().int().min(1).max(10_000).optional(),
  limit: z.coerce.number().int().min(1).max(100).optional(),
  breaking: z.enum(["true", "false"]).optional(),
  type: z
    .enum(["added", "changed", "fixed", "deprecated", "removed", "security"])
    .optional(),
  apiVersion: z.enum(["v1", "legacy"]).optional(),
  q: z.string().max(200).optional(),
  projectId: z.string().min(1).max(100).optional(),
});

export async function publicHistory(env: DashboardEnv, request?: Request) {
  const url = request ? new URL(request.url) : null;
  const rawParams = url ? Object.fromEntries(url.searchParams.entries()) : {};
  const hasParams = Object.keys(rawParams).length > 0;

  if (!hasParams) {
    const [records, endpoints] = await Promise.all([
      env.DB.prepare(
        `SELECT record_json, merge_commit, merged_at, deployed_at, deployed_commit
           FROM change_records
          WHERE import_complete = 1
          ORDER BY merged_at DESC, id`,
      ).all<StoredRecordRow>(),
      loadRegistryEndpoints(env.DB),
    ]);
    const body = JSON.stringify({
      endpoints,
      records: records.results.map(mapStoredRecord),
      label: mergeLabel,
    });
    return cachedResponse(
      request,
      body,
      "application/json; charset=utf-8",
      HISTORY_CACHE_CONTROL,
    );
  }

  const parsed = historyQuerySchema.safeParse(rawParams);
  if (!parsed.success) {
    return Response.json(
      { error: { code: "VALIDATION_ERROR", message: "Invalid query params." } },
      { status: 400, headers: { "Cache-Control": "no-store" } },
    );
  }
  const params = parsed.data;

  // Mode 1: Summary
  if (params.summary === "true") {
    const [records, endpoints] = await Promise.all([
      env.DB.prepare(
        `SELECT record_json, merged_at
           FROM change_records
          WHERE import_complete = 1
          ORDER BY merged_at DESC, id`,
      ).all<{ record_json: string; merged_at: number }>(),
      loadRegistryEndpoints(env.DB),
    ]);
    const counts = {
      breaking: 0,
      compatible: 0,
      added: 0,
      changed: 0,
      fixed: 0,
      deprecated: 0,
      removed: 0,
      security: 0,
    };
    const operationCounts: Record<string, number> = {};
    let latestMergedAt: number | null = null;
    for (const row of records.results) {
      if (latestMergedAt === null || row.merged_at > latestMergedAt) {
        latestMergedAt = row.merged_at;
      }
      const rec = JSON.parse(row.record_json) as ResolvedChangeRecord;
      if (rec.endpoints.some((e) => e.compatibility === "breaking")) {
        counts.breaking++;
      } else {
        counts.compatible++;
      }
      const seenOps = new Set<string>();
      for (const ep of rec.endpoints) {
        if (ep.type in counts) {
          counts[ep.type]++;
        }
        const opKey = `${ep.apiVersion}:${ep.operationId}`;
        if (!seenOps.has(opKey)) {
          seenOps.add(opKey);
          operationCounts[opKey] = (operationCounts[opKey] ?? 0) + 1;
        }
      }
    }
    const body = JSON.stringify({
      endpoints,
      counts,
      operationCounts,
      totalRecords: records.results.length,
      latestMergedAt,
      label: mergeLabel,
    });
    return cachedResponse(
      request,
      body,
      "application/json; charset=utf-8",
      HISTORY_CACHE_CONTROL,
    );
  }

  // Mode 2: Scoped to a single operationId
  if (
    params.operationId &&
    params.page === undefined &&
    params.limit === undefined &&
    params.breaking === undefined &&
    params.type === undefined &&
    params.apiVersion === undefined &&
    params.q === undefined &&
    params.projectId === undefined
  ) {
    const [records, endpoints] = await Promise.all([
      env.DB.prepare(
        `SELECT c.record_json, c.merge_commit, c.merged_at, c.deployed_at, c.deployed_commit
           FROM change_records c
          WHERE c.import_complete = 1
            AND EXISTS (
              SELECT 1 FROM change_operations o
               WHERE o.record_id = c.id AND o.operation_id = ?
            )
          ORDER BY c.merged_at DESC, c.id`,
      )
        .bind(params.operationId)
        .all<StoredRecordRow>(),
      loadRegistryEndpoints(env.DB),
    ]);
    const mapped = records.results.map(mapStoredRecord);
    const body = JSON.stringify({
      endpoints,
      records: mapped,
      total: mapped.length,
      label: mergeLabel,
    });
    return cachedResponse(
      request,
      body,
      "application/json; charset=utf-8",
      HISTORY_CACHE_CONTROL,
    );
  }

  // Mode 3: Paginated & filtered
  let privateProjectScope = false;
  if (params.projectId) {
    const userId = await sessionUserForPublicHistory(env, request);
    if (!userId) {
      return Response.json(
        {
          error: {
            code: "UNAUTHORIZED",
            message: "Sign in to filter changelog by project.",
          },
        },
        { status: 401, headers: { "Cache-Control": "no-store" } },
      );
    }
    if (!(await projectOwned(env.DB, params.projectId, userId))) {
      return Response.json(
        { error: { code: "NOT_FOUND", message: "Project not found." } },
        { status: 404, headers: { "Cache-Control": "no-store" } },
      );
    }
    privateProjectScope = true;
  }

  const page = params.page ?? 1;
  const limit = params.limit ?? 20;
  const qLower = params.q?.trim().toLowerCase() ?? "";

  const rows = await env.DB.prepare(
    `SELECT c.id, c.record_json, c.merge_commit, c.merged_at, c.deployed_at, c.deployed_commit
       FROM change_records c
      WHERE c.import_complete = 1
        AND (
          ? = ''
          OR EXISTS (
            SELECT 1 FROM change_operations o
             WHERE o.record_id = c.id AND o.operation_id = ?
          )
        )
        AND (
          ? = ''
          OR EXISTS (
            SELECT 1 FROM project_alerts pa
             WHERE pa.record_id = c.id AND pa.project_id = ?
          )
        )
      ORDER BY c.merged_at DESC, c.id`,
  )
    .bind(
      params.operationId ?? "",
      params.operationId ?? "",
      params.projectId ?? "",
      params.projectId ?? "",
    )
    .all<StoredRecordRow & { id: string }>();

  const filtered = rows.results
    .map(mapStoredRecord)
    .filter((item) => {
      const eps = item.record.endpoints;
      if (params.apiVersion && !eps.some((e) => e.apiVersion === params.apiVersion)) {
        return false;
      }
      if (params.type && !eps.some((e) => e.type === params.type)) {
        return false;
      }
      if (params.breaking === "true") {
        if (!eps.some((e) => e.compatibility === "breaking")) return false;
      } else if (params.breaking === "false") {
        if (eps.some((e) => e.compatibility === "breaking")) return false;
      }
      if (qLower) {
        const hay = [
          item.record.id,
          item.record.title,
          ...eps.flatMap((e) => [e.operationId, e.path]),
        ]
          .join(" ")
          .toLowerCase();
        if (!hay.includes(qLower)) return false;
      }
      return true;
    });

  const total = filtered.length;
  const totalPages = Math.max(1, Math.ceil(total / limit));
  const start = (page - 1) * limit;
  const body = JSON.stringify({
    records: filtered.slice(start, start + limit),
    total,
    page,
    limit,
    totalPages,
    label: mergeLabel,
  });

  if (privateProjectScope) {
    return new Response(body, {
      status: 200,
      headers: {
        "Content-Type": "application/json; charset=utf-8",
        "Cache-Control": "private, no-store",
        "X-Content-Type-Options": "nosniff",
      },
    });
  }
  return cachedResponse(
    request,
    body,
    "application/json; charset=utf-8",
    HISTORY_CACHE_CONTROL,
  );
}

function escapeXml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&apos;");
}

function summarizeRecord(record: ResolvedChangeRecord) {
  const breaking = record.endpoints.some((e) => e.compatibility === "breaking");
  const ops = record.endpoints
    .map((e) => `${e.method} ${e.path} (${e.operationId})`)
    .join(", ");
  const contentText = [
    `${record.title} — ${record.recordedDate}${breaking ? " [BREAKING]" : ""}`,
    ...record.endpoints.map(
      (e) =>
        `${e.method} ${e.path} (${e.operationId}) [${e.type}, ${e.compatibility}]\nBefore: ${e.before}\nAfter: ${e.after}\nAction: ${e.clientAction}`,
    ),
  ].join("\n\n");
  const tags = Array.from(
    new Set([
      ...(breaking ? ["breaking"] : ["compatible"]),
      ...record.endpoints.map((e) => e.type),
      ...record.endpoints.map((e) => e.apiVersion),
    ]),
  );
  return {
    breaking,
    summary: ops || record.title,
    contentText,
    tags,
  };
}

export async function publicChangelogJsonFeed(
  env: DashboardEnv,
  request?: Request,
) {
  const origin = (
    env.DASHBOARD_ORIGIN ||
    (request ? new URL(request.url).origin : "https://devs.egdata.app")
  ).replace(/\/+$/, "");
  const rows = await env.DB.prepare(
    `SELECT record_json, merge_commit, merged_at, deployed_at, deployed_commit
       FROM change_records
      WHERE import_complete = 1
      ORDER BY merged_at DESC, id
      LIMIT 50`,
  ).all<StoredRecordRow>();
  const feed = {
    version: "https://jsonfeed.org/version/1.1",
    title: "egdata API Changelog",
    home_page_url: `${origin}/changelog`,
    feed_url: `${origin}/_dashboard/reference/changelog.json`,
    description:
      "Merged API changes, deprecations, and breaking-change notices for the egdata API.",
    items: rows.results.map((r) => {
      const record = JSON.parse(r.record_json) as ResolvedChangeRecord;
      const meta = summarizeRecord(record);
      return {
        id: record.id,
        url: `${origin}/changelog?record=${encodeURIComponent(record.id)}`,
        title: record.title,
        summary: meta.summary,
        content_text: meta.contentText,
        date_published: new Date(r.merged_at).toISOString(),
        tags: meta.tags,
      };
    }),
  };
  return cachedResponse(
    request,
    JSON.stringify(feed),
    "application/feed+json; charset=utf-8",
    FEED_CACHE_CONTROL,
  );
}

export async function publicChangelogAtomFeed(
  env: DashboardEnv,
  request?: Request,
) {
  const origin = (
    env.DASHBOARD_ORIGIN ||
    (request ? new URL(request.url).origin : "https://devs.egdata.app")
  ).replace(/\/+$/, "");
  const rows = await env.DB.prepare(
    `SELECT record_json, merge_commit, merged_at, deployed_at, deployed_commit
       FROM change_records
      WHERE import_complete = 1
      ORDER BY merged_at DESC, id
      LIMIT 50`,
  ).all<StoredRecordRow>();
  const updated =
    rows.results.length > 0
      ? new Date(rows.results[0].merged_at).toISOString()
      : new Date(0).toISOString();
  const entries = rows.results
    .map((r) => {
      const record = JSON.parse(r.record_json) as ResolvedChangeRecord;
      const meta = summarizeRecord(record);
      const published = new Date(r.merged_at).toISOString();
      const entryUrl = `${origin}/changelog?record=${encodeURIComponent(record.id)}`;
      const categories = meta.tags
        .map((t) => `<category term="${escapeXml(t)}"/>`)
        .join("");
      return [
        "  <entry>",
        `    <id>${escapeXml(entryUrl)}</id>`,
        `    <title>${escapeXml(record.title)}</title>`,
        `    <link href="${escapeXml(entryUrl)}" rel="alternate"/>`,
        `    <published>${escapeXml(published)}</published>`,
        `    <updated>${escapeXml(published)}</updated>`,
        `    <summary>${escapeXml(meta.summary)}</summary>`,
        `    <content type="text">${escapeXml(meta.contentText)}</content>`,
        categories ? `    ${categories}` : "",
        "  </entry>",
      ]
        .filter(Boolean)
        .join("\n");
    })
    .join("\n");
  const xml = [
    '<?xml version="1.0" encoding="utf-8"?>',
    '<feed xmlns="http://www.w3.org/2005/Atom">',
    `  <id>${escapeXml(`${origin}/changelog`)}</id>`,
    "  <title>egdata API Changelog</title>",
    "  <subtitle>Merged API changes, deprecations, and breaking-change notices for the egdata API.</subtitle>",
    `  <link href="${escapeXml(`${origin}/changelog`)}" rel="alternate"/>`,
    `  <link href="${escapeXml(`${origin}/_dashboard/reference/changelog.xml`)}" rel="self" type="application/atom+xml"/>`,
    `  <updated>${escapeXml(updated)}</updated>`,
    entries,
    "</feed>",
    "",
  ].join("\n");
  return cachedResponse(
    request,
    xml,
    "application/atom+xml; charset=utf-8",
    FEED_CACHE_CONTROL,
  );
}

import { Hono } from "hono";
import { z } from "zod";
import {
  deliverPendingWebhooks,
  enqueueWeeklyDigests,
} from "./alert-notifications.js";
import {
  alertRoutes,
  handleChangeIngestion,
  handleDeploymentIngestion,
  publicChangelogAtomFeed,
  publicChangelogJsonFeed,
  publicHistory,
} from "./alert-routes.js";
import { recordApiTelemetry } from "./analytics.js";
import { analyticsRoutes } from "./analytics-routes.js";
import { handleStripeWebhook, reconcileBillingState } from "./billing.js";
import { billingRoutes, projectBillingRoutes } from "./billing-routes.js";
import {
  CONSOLE_HEADER,
  consoleProxy,
  consoleSessionRoutes,
  revokeConsoleLogin,
} from "./console-sessions.js";
import {
  generateApiKeySecret,
  sha256Hex,
  timingSafeStringEqual,
} from "./crypto.js";
import {
  createProject,
  insertApiKey,
  insertLimitRequest,
  listUserApiKeys,
  listUserLimitRequests,
  listUserProjects,
  revokeAndDeleteApiKey,
  updateApiKeyPermissions,
  updateProject,
  upsertEpicUserAndDefaultProject,
} from "./db.js";
import { devRoutes, isLocalDevToolsAvailable } from "./dev-routes.js";
import {
  developerAccount,
  publicLegalDocument,
  publicLegalHistory,
} from "./developer-account.js";
import { deliverDeveloperMail } from "./developer-mail.js";
import { ingestMailEvent } from "./developer-mail-events.js";
import { developerStatus } from "./developer-status.js";
import { sendLimitIncreaseRequestEmail } from "./email.js";
import {
  ingestUsage,
  type UsageEvent,
  usageEventSchema,
} from "./endpoint-alerts.js";
import {
  clearDashboardSessionCookie,
  handleEpicOAuthCallback,
  readDashboardSession,
  requireDashboardUser,
  revokeDashboardSession,
  startEpicOAuthRedirect,
} from "./epic-auth.js";
import { resolveFeatureFlags } from "./flags.js";
import { removeKeyFromKv, syncKeyToKv } from "./key-cache.js";
import { isDashboardAdmin, limitReviewRoutes } from "./limit-reviews.js";
import { isValidIpOrCidr } from "./permissions.js";
import { purgePrivacyRecords } from "./privacy-retention.js";
import { ProjectCreationError } from "./project-policy.js";
import { readAccountMonthlyQuota } from "./project-quota.js";
import { purgeDeletedProjects } from "./project-retention.js";
import { handleEdgeApiProxy } from "./proxy.js";
import {
  applyDashboardSeoHtml,
  ROBOTS_TXT,
  resolveDashboardSeo,
} from "./seo.js";
import {
  isSupportDiscordConfigured,
  resolveSupportDiscordUrl,
} from "./support.js";
import {
  type AllowedHttpMethod,
  API_SCOPES,
  type ApiScope,
  type CachedKeyMetadata,
  type DashboardEnv,
  type EpicSessionUser,
  HTTP_METHODS,
} from "./types.js";
import { resolveWebOwnerEpicId } from "./v1.js";

type AppContext = {
  Bindings: DashboardEnv;
  Variables: {
    user: EpicSessionUser;
  };
};

const dashboardApi = new Hono<AppContext>();

dashboardApi.use("/*", async (c, next) => {
  const reqUrl = new URL(c.req.url);
  const isLocalHost = ["localhost", "127.0.0.1"].includes(reqUrl.hostname);
  if (
    c.env.DASHBOARD_ORIGIN &&
    !isLocalHost &&
    reqUrl.origin !== c.env.DASHBOARD_ORIGIN
  ) {
    return c.json(
      {
        error: {
          code: "FORBIDDEN",
          message: "Dashboard API requires the configured portal origin.",
        },
      },
      403,
      { "Cache-Control": "no-store" },
    );
  }
  if (
    !["GET", "HEAD", "OPTIONS"].includes(c.req.method) &&
    c.req.header("origin") !== reqUrl.origin
  ) {
    return c.json(
      {
        error: { code: "FORBIDDEN", message: "Same-origin request required." },
      },
      403,
      { "Cache-Control": "no-store" },
    );
  }
  if (
    c.env.RATE_LIMITER_DASHBOARD_API &&
    typeof c.env.RATE_LIMITER_DASHBOARD_API.limit === "function"
  ) {
    const clientIp = c.req.header("cf-connecting-ip") || "unknown";
    const { success } = await c.env.RATE_LIMITER_DASHBOARD_API.limit({
      key: `dash:${clientIp}`,
    });
    if (!success) {
      return c.json(
        {
          error: {
            code: "RATE_LIMITED",
            message: "Too many dashboard requests. Please retry shortly.",
          },
        },
        429,
        { "Cache-Control": "no-store", "Retry-After": "60" },
      );
    }
  }
  await next();
  c.header("Cache-Control", "no-store");
});

// ---------------------------------------------------------
// Epic Games Authentication Routes
// ---------------------------------------------------------
dashboardApi.get("/auth/epic/login", (c) => startEpicOAuthRedirect(c));

dashboardApi.get("/auth/epic/callback", (c) => handleEpicOAuthCallback(c));

dashboardApi.post("/auth/logout", async (c) => {
  await Promise.all([revokeConsoleLogin(c), revokeDashboardSession(c)]);
  clearDashboardSessionCookie(c);
  return c.json({ ok: true });
});

dashboardApi.get("/auth/session", async (c) => {
  const user = await readDashboardSession(c);
  const devAuthAvailable = isLocalDevToolsAvailable(c.env, c.req.url);
  const hasEpicCredentials = Boolean(
    c.env.EPIC_CLIENT_ID && c.env.EPIC_CLIENT_SECRET,
  );
  const supportDiscordConfigured = isSupportDiscordConfigured(c.env);

  if (!user) {
    const features = await resolveFeatureFlags(c.env, {
      environment: c.env.RATE_LIMIT_ENVIRONMENT,
    });
    return c.json({
      authenticated: false,
      isAdmin: false,
      user: null,
      projects: [],
      oauthConfigured: hasEpicCredentials,
      devAuthAvailable,
      supportDiscordConfigured,
      features,
    });
  }

  const account = await developerStatus(c.env, user.epicAccountId);
  const projects = await upsertEpicUserAndDefaultProject(
    c.env.DB,
    user,
    account.eligible,
  );
  const isAdmin = await isDashboardAdmin(c.env, user);
  const features = await resolveFeatureFlags(c.env, {
    userId: user.epicAccountId,
    environment: c.env.RATE_LIMIT_ENVIRONMENT,
    isAdmin,
  });
  return c.json({
    authenticated: true,
    isAdmin,
    user,
    projects: account.eligible ? projects : [],
    account,
    oauthConfigured: hasEpicCredentials,
    devAuthAvailable,
    supportDiscordConfigured,
    features,
  });
});

// Intentionally uses readDashboardSession (not requireDashboardUser) so users
// who are signed in with Epic Games but stuck during onboarding can still get help.
dashboardApi.get("/support/discord", async (c) => {
  c.header("Cache-Control", "no-store");
  c.header("X-Robots-Tag", "noindex, nofollow");

  const user = await readDashboardSession(c);
  if (!user) {
    return c.json(
      {
        error: {
          code: "UNAUTHORIZED",
          message:
            "Sign in with your Epic Games account to access Discord support.",
        },
      },
      401,
    );
  }

  const inviteUrl = resolveSupportDiscordUrl(c.env);
  if (!inviteUrl) {
    return c.json(
      {
        error: {
          code: "SUPPORT_UNAVAILABLE",
          message: "Discord support is currently unavailable.",
        },
      },
      503,
    );
  }

  c.header("Referrer-Policy", "no-referrer");
  return c.redirect(inviteUrl, 302);
});

// ---------------------------------------------------------
// Protected Dashboard Routes (Require Epic Games Session)
// ---------------------------------------------------------
dashboardApi.use("/projects/*", requireDashboardUser);

dashboardApi.use("/projects", requireDashboardUser);

dashboardApi.use("/keys/*", requireDashboardUser);

dashboardApi.use("/keys", requireDashboardUser);

dashboardApi.use("/analytics/*", requireDashboardUser);

dashboardApi.use("/analytics", requireDashboardUser);

dashboardApi.use("/limit-requests/*", requireDashboardUser);

dashboardApi.use("/limit-requests", requireDashboardUser);

dashboardApi.use("/quota/*", requireDashboardUser);

dashboardApi.use("/quota", requireDashboardUser);
dashboardApi.route("/admin", limitReviewRoutes);

const optionalHttpUrlSchema = z
  .string()
  .trim()
  .max(200)
  .optional()
  .default("")
  .refine(
    (value) => {
      if (!value) return true;
      try {
        const parsed = new URL(value);
        return parsed.protocol === "http:" || parsed.protocol === "https:";
      } catch {
        return false;
      }
    },
    { message: "Website URL must be a valid http:// or https:// URL." },
  );

const createProjectSchema = z.object({
  name: z.string().trim().min(2).max(64),
  description: z.string().trim().max(240).optional().default(""),
  websiteUrl: optionalHttpUrlSchema,
});

dashboardApi.get("/projects", async (c) => {
  const user = c.get("user");
  const projects = await listUserProjects(c.env.DB, user.epicAccountId);
  return c.json({ projects });
});

dashboardApi.post("/projects", async (c) => {
  const user = c.get("user");
  const body = await c.req.json().catch(() => null);
  const parsed = createProjectSchema.safeParse(body);
  if (!parsed.success) {
    return c.json(
      {
        error: { code: "VALIDATION_ERROR", message: "Invalid project fields." },
      },
      400,
    );
  }

  const slug =
    parsed.data.name
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "") || "project";

  try {
    const project = await createProject(c.env.DB, {
      ownerEpicId: user.epicAccountId,
      name: parsed.data.name,
      slug,
      description: parsed.data.description,
      websiteUrl: parsed.data.websiteUrl,
    });
    return c.json({ project }, 201);
  } catch (error) {
    if (!(error instanceof ProjectCreationError)) throw error;
    return c.json({ error: { code: error.code, message: error.message } }, 400);
  }
});

dashboardApi.patch("/projects/:projectId", async (c) => {
  const user = c.get("user");
  const projectId = c.req.param("projectId");
  const body = await c.req.json().catch(() => null);
  const parsed = createProjectSchema.safeParse(body);
  if (!parsed.success) {
    return c.json(
      {
        error: { code: "VALIDATION_ERROR", message: "Invalid project fields." },
      },
      400,
    );
  }

  const updated = await updateProject(
    c.env.DB,
    user.epicAccountId,
    projectId,
    parsed.data,
  );
  if (!updated) {
    return c.json(
      { error: { code: "NOT_FOUND", message: "Project not found." } },
      404,
    );
  }

  return c.json({ project: updated });
});

// ---------------------------------------------------------
// API Keys CRUD & Fine-Grained Permissions
// ---------------------------------------------------------
const permissionsFields = {
  scopes: z
    .array(z.enum(API_SCOPES))
    .min(1, "Select at least one permission scope")
    .default([...API_SCOPES]),
  allowedIps: z
    .array(z.string().trim().min(1).max(64))
    .max(50)
    .default([])
    .refine((ips) => ips.every((ip) => isValidIpOrCidr(ip)), {
      message:
        "Each IP rule must be a valid IPv4/IPv6 address or CIDR range (e.g. 203.0.113.0/24).",
    }),
  allowedOrigins: z
    .array(z.string().trim().min(1).max(200))
    .max(50)
    .default([]),
  allowedPaths: z.array(z.string().trim().min(1).max(160)).max(50).default([]),
  allowedMethods: z
    .array(z.enum(HTTP_METHODS))
    .min(1, "Select at least one allowed HTTP method")
    .default(["GET", "HEAD"]),
  expiresAt: z.string().datetime().nullable().optional().default(null),
};

const createKeySchema = z.object({
  projectId: z.string().min(1),
  name: z.string().trim().min(2).max(64),
  ...permissionsFields,
});

const updateKeySchema = z.object({
  name: z.string().trim().min(2).max(64).optional(),
  active: z.boolean().optional(),
  scopes: permissionsFields.scopes.optional(),
  allowedIps: permissionsFields.allowedIps.optional(),
  allowedOrigins: permissionsFields.allowedOrigins.optional(),
  allowedPaths: permissionsFields.allowedPaths.optional(),
  allowedMethods: permissionsFields.allowedMethods.optional(),
  expiresAt: z.string().datetime().nullable().optional(),
});

dashboardApi.get("/keys", async (c) => {
  const user = c.get("user");
  const projectId = c.req.query("projectId") || undefined;
  const keys = await listUserApiKeys(c.env.DB, user.epicAccountId, projectId);
  return c.json({ keys });
});

dashboardApi.post("/keys", async (c) => {
  const user = c.get("user");
  const body = await c.req.json().catch(() => null);
  const parsed = createKeySchema.safeParse(body);
  if (!parsed.success) {
    const firstIssue =
      parsed.error.issues[0]?.message || "Invalid API key configuration.";
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: firstIssue } },
      400,
    );
  }

  const projects = await listUserProjects(c.env.DB, user.epicAccountId);
  const project = projects.find((p) => p.id === parsed.data.projectId);
  if (!project) {
    return c.json(
      { error: { code: "PROJECT_NOT_FOUND", message: "Project not found." } },
      404,
    );
  }

  const existingKeys = await listUserApiKeys(
    c.env.DB,
    user.epicAccountId,
    project.id,
  );
  if (existingKeys.length >= 25) {
    return c.json(
      {
        error: {
          code: "KEY_LIMIT_REACHED",
          message: "Maximum of 25 active keys per project.",
        },
      },
      400,
    );
  }

  const { rawKey, keyPrefix } = generateApiKeySecret();
  const keyHash = await sha256Hex(rawKey);
  const id = `key_${crypto.randomUUID().replace(/-/g, "").slice(0, 20)}`;

  const created = await insertApiKey(c.env.DB, {
    id,
    projectId: project.id,
    ownerEpicId: user.epicAccountId,
    name: parsed.data.name,
    keyPrefix,
    keyHash,
    scopes: parsed.data.scopes as ApiScope[],
    allowedIps: parsed.data.allowedIps,
    allowedOrigins: parsed.data.allowedOrigins,
    allowedPaths: parsed.data.allowedPaths,
    allowedMethods: parsed.data.allowedMethods as AllowedHttpMethod[],
    expiresAt: parsed.data.expiresAt ?? null,
  });

  const cachedMeta: CachedKeyMetadata = {
    keyId: created.id,
    projectId: created.projectId,
    ownerEpicId: created.ownerEpicId,
    name: created.name,
    tier: created.tier,
    active: true,
    scopes: created.scopes,
    allowedIps: created.allowedIps,
    allowedOrigins: created.allowedOrigins,
    allowedPaths: created.allowedPaths,
    allowedMethods: created.allowedMethods,
    customRpm: created.customRpm,
    expiresAt: created.expiresAt,
  };

  await syncKeyToKv(c.env, keyHash, cachedMeta);

  return c.json(
    {
      key: created,
      secret: rawKey,
    },
    201,
  );
});

dashboardApi.patch("/keys/:keyId", async (c) => {
  const user = c.get("user");
  const keyId = c.req.param("keyId");
  const body = await c.req.json().catch(() => null);
  const parsed = updateKeySchema.safeParse(body);
  if (!parsed.success) {
    const firstIssue =
      parsed.error.issues[0]?.message || "Invalid permission settings.";
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: firstIssue } },
      400,
    );
  }

  const result = await updateApiKeyPermissions(
    c.env.DB,
    user.epicAccountId,
    keyId,
    {
      name: parsed.data.name,
      active: parsed.data.active,
      scopes: parsed.data.scopes as ApiScope[] | undefined,
      allowedIps: parsed.data.allowedIps,
      allowedOrigins: parsed.data.allowedOrigins,
      allowedPaths: parsed.data.allowedPaths,
      allowedMethods: parsed.data.allowedMethods as
        | AllowedHttpMethod[]
        | undefined,
      expiresAt: parsed.data.expiresAt,
    },
  );

  if (!result) {
    return c.json(
      { error: { code: "NOT_FOUND", message: "API key not found." } },
      404,
    );
  }

  if (result.updated.active) {
    await syncKeyToKv(c.env, result.keyHash, result.cached);
  } else {
    await removeKeyFromKv(c.env, result.keyHash);
  }

  return c.json({ key: result.updated });
});

dashboardApi.delete("/keys/:keyId", async (c) => {
  const user = c.get("user");
  const keyId = c.req.param("keyId");
  const revoked = await revokeAndDeleteApiKey(
    c.env.DB,
    user.epicAccountId,
    keyId,
  );
  if (!revoked) {
    return c.json(
      { error: { code: "NOT_FOUND", message: "API key not found." } },
      404,
    );
  }

  await removeKeyFromKv(c.env, revoked.keyHash);
  return c.json({ ok: true, id: keyId });
});

// ---------------------------------------------------------
// Analytics Queries + Demo Traffic Seeder (for local testing)
// ---------------------------------------------------------
dashboardApi.route("/analytics", analyticsRoutes);

dashboardApi.post("/analytics/simulate", async (c) => {
  const user = c.get("user");
  const isLocalDev =
    ["localhost", "127.0.0.1"].includes(new URL(c.req.url).hostname) &&
    c.env.ENABLE_DEV_AUTH === "true";
  if (!isLocalDev && !(await isDashboardAdmin(c.env, user))) {
    return c.json(
      {
        error: {
          code: "FORBIDDEN",
          message:
            "Traffic simulation is restricted to local development or administrators.",
        },
      },
      403,
    );
  }
  const keys = await listUserApiKeys(c.env.DB, user.epicAccountId);
  const sampleKey = keys[0];
  if (!sampleKey) {
    return c.json(
      {
        error: {
          code: "NO_KEYS",
          message: "Create an API key first to simulate traffic.",
        },
      },
      400,
    );
  }

  const routes = [
    {
      route: "/v1/offers/{id}",
      method: "GET",
      operationId: "getOffer",
      policy: "",
    },
    {
      route: "/v1/search/v2",
      method: "POST",
      operationId: "searchV2",
      policy: "search",
    },
    {
      route: "/v1/free-games",
      method: "GET",
      operationId: "getFreeGames",
      policy: "",
    },
    {
      route: "/v1/offers/top-sellers",
      method: "GET",
      operationId: "getTopSellers",
      policy: "",
    },
    {
      route: "/v1/items/{id}",
      method: "GET",
      operationId: "getItem",
      policy: "",
    },
    {
      route: "/v1/catalog/hydrate",
      method: "POST",
      operationId: "hydrateCatalog",
      policy: "bulk",
    },
    { route: "/offers/{id}", method: "GET", operationId: "", policy: "" },
  ];
  const statuses = [
    { status: 200, cache: "HIT", outcome: "ok", errorCode: "", policy: "" },
    { status: 200, cache: "HIT", outcome: "ok", errorCode: "", policy: "" },
    { status: 200, cache: "HIT", outcome: "ok", errorCode: "", policy: "" },
    { status: 200, cache: "MISS", outcome: "ok", errorCode: "", policy: "" },
    {
      status: 304,
      cache: "REVALIDATED",
      outcome: "ok",
      errorCode: "",
      policy: "",
    },
    {
      status: 429,
      cache: "EDGE_BLOCK",
      outcome: "rate_limited",
      errorCode: "RATE_LIMITED",
      policy: "rpm",
    },
    {
      status: 403,
      cache: "EDGE_BLOCK",
      outcome: "origin_denied",
      errorCode: "ORIGIN_DENIED",
      policy: "key_policy",
    },
    {
      status: 500,
      cache: "MISS",
      outcome: "ok",
      errorCode: "HTTP_500",
      policy: "",
    },
  ];
  const origins = [
    "https://egdata.app",
    "https://tracker.example.dev",
    "(direct)",
  ];
  const ips = ["203.0.113.42", "198.51.100.17", "192.0.2.88"];
  const uas = [
    "egdata-sdk-js/2.1.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_6) Chrome/131.0",
    "PriceBot/1.4 (+https://tracker.example.dev)",
  ];
  const countries = ["US", "ES", "DE", "GB", "JP"];
  const nowMs = Date.now();

  for (let i = 0; i < 48; i++) {
    const pick = statuses[i % statuses.length];
    const target = routes[i % routes.length];
    const latency =
      pick.cache === "HIT"
        ? 3 + (i % 7)
        : pick.cache === "EDGE_BLOCK"
          ? 2 + (i % 4)
          : 48 + ((i * 37) % 420);
    const ts = new Date(
      nowMs - (i % 12) * 3600_000 - (i % 5) * 60_000,
    ).toISOString();
    recordApiTelemetry(
      c.env,
      {
        ownerEpicId: user.epicAccountId,
        keyId: sampleKey.id,
        projectId: sampleKey.projectId,
        routeTemplate: target.route,
        method: target.method,
        statusCode: pick.status,
        cacheStatus: pick.cache,
        limitOutcome: pick.outcome,
        origin: origins[i % origins.length],
        clientIp: ips[i % ips.length],
        userAgent: uas[i % uas.length],
        country: countries[i % countries.length],
        latencyMs: latency,
        operationId: target.operationId,
        policyFamily: pick.policy || target.policy,
        errorCode: pick.errorCode,
        upstreamLatencyMs:
          pick.cache === "HIT" || pick.cache === "EDGE_BLOCK"
            ? 0
            : Math.max(10, latency - 4),
        responseBytes:
          pick.cache === "EDGE_BLOCK"
            ? 180
            : target.policy === "bulk"
              ? 48_500 + (i % 10) * 1024
              : 2_400 + (i % 15) * 320,
      },
      ts,
    );
  }

  return c.json({ ok: true, generated: 48 });
});

// ---------------------------------------------------------
// Rate Limit Increase Request + Cloudflare Email Sending
// ---------------------------------------------------------
const limitRequestSchema = z.object({
  projectId: z.string().min(1),
  contactEmail: z.string().email("Enter a valid contact email address."),
  requestedTier: z.enum(["pro", "scale", "enterprise", "custom"]),
  requestedRpm: z.number().int().min(60).max(500_000),
  expectedMonthlyRequests: z.number().int().min(10_000).max(10_000_000_000),
  websiteUrl: optionalHttpUrlSchema,
  useCase: z
    .string()
    .trim()
    .min(
      20,
      "Describe your integration and expected traffic patterns (at least 20 characters).",
    )
    .max(3000),
});

dashboardApi.get("/limit-requests", async (c) => {
  const user = c.get("user");
  const requests = await listUserLimitRequests(c.env.DB, user.epicAccountId);
  return c.json({ requests });
});

dashboardApi.get("/quota", async (c) => {
  const user = c.get("user");
  try {
    const monthly = await readAccountMonthlyQuota(c.env, user.epicAccountId);
    return c.json({ monthly });
  } catch {
    return c.json(
      {
        error: {
          code: "QUOTA_UNAVAILABLE",
          message:
            "Account monthly quota usage is temporarily unavailable. Please retry shortly.",
        },
      },
      503,
    );
  }
});

dashboardApi.post("/limit-requests", async (c) => {
  const user = c.get("user");
  const body = await c.req.json().catch(() => null);
  const parsed = limitRequestSchema.safeParse(body);
  if (!parsed.success) {
    const firstIssue =
      parsed.error.issues[0]?.message || "Invalid request payload.";
    return c.json(
      { error: { code: "VALIDATION_ERROR", message: firstIssue } },
      400,
    );
  }

  const projects = await listUserProjects(c.env.DB, user.epicAccountId);
  const project = projects.find((p) => p.id === parsed.data.projectId);
  if (!project) {
    return c.json(
      { error: { code: "PROJECT_NOT_FOUND", message: "Project not found." } },
      404,
    );
  }

  const saved = await insertLimitRequest(c.env.DB, {
    ownerEpicId: user.epicAccountId,
    ...parsed.data,
    emailDeliveryStatus: "queued",
  });
  if (!saved) {
    return c.json(
      {
        error: {
          code: "REQUEST_LIMIT",
          message:
            "You already have a pending request for this project, or have submitted three requests in the last 24 hours.",
        },
      },
      429,
    );
  }
  const emailResult = await sendLimitIncreaseRequestEmail(c.env, {
    requestId: saved.id,
    user,
    project,
    ...parsed.data,
  });
  await c.env.DB.prepare(
    "UPDATE limit_requests SET email_delivery_status=? WHERE id=?",
  )
    .bind(emailResult.status, saved.id)
    .run();
  saved.emailDeliveryStatus = emailResult.status;

  return c.json({ request: saved, emailDelivery: emailResult }, 201);
});

// ---------------------------------------------------------
// Top-Level Worker Entrypoint: Dual-Mode Edge Gateway + Dashboard SPA
// ---------------------------------------------------------
const rootApp = new Hono<AppContext>();

dashboardApi.route("/alerts", alertRoutes);
dashboardApi.route("/account", developerAccount);
dashboardApi.route("/console-sessions", consoleSessionRoutes);
dashboardApi.route("/billing", billingRoutes);
dashboardApi.route("/projects", projectBillingRoutes);
dashboardApi.route("/dev", devRoutes);

rootApp.route("/_dashboard/api", dashboardApi);

export { ApiKeyRateLimiter } from "./rate-limiter.js";

export async function handleInternalTelemetry(
  request: Request,
  env: DashboardEnv,
  _ctx: ExecutionContext,
): Promise<Response> {
  if (request.method !== "POST") {
    return new Response("Method Not Allowed", { status: 405 });
  }

  const authHeader =
    request.headers.get("authorization")?.replace(/^Bearer\s+/i, "") ?? "";
  const workerHeader = request.headers.get("x-egdata-worker-token") ?? "";
  const token = authHeader || workerHeader;

  if (
    !env.ORIGIN_AUTH_TOKEN ||
    !token ||
    !(await timingSafeStringEqual(token, env.ORIGIN_AUTH_TOKEN))
  ) {
    return new Response(JSON.stringify({ ok: false, error: "Unauthorized" }), {
      status: 401,
      headers: { "Content-Type": "application/json" },
    });
  }

  const reader = request.body?.getReader();
  if (!reader) return new Response("Body required", { status: 400 });

  let size = 0;
  let text = "";
  const decoder = new TextDecoder();
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > 512_000) {
      await reader.cancel();
      return new Response("Payload Too Large", { status: 413 });
    }
    text += decoder.decode(value, { stream: true });
  }
  text += decoder.decode();

  let body: { events?: unknown };
  try {
    body = JSON.parse(text || "null");
  } catch {
    return new Response("Invalid JSON", { status: 400 });
  }

  if (!body || !Array.isArray(body.events)) {
    return new Response("Invalid body: events array required", { status: 400 });
  }

  if (body.events.length > 2000) {
    return new Response("Too many events (max 2000)", { status: 400 });
  }

  const fallbackOwner = await resolveWebOwnerEpicId(env);
  const nowMs = Date.now();
  const usageEventsMap = new Map<string, UsageEvent>();

  for (const event of body.events) {
    if (!event || typeof event !== "object") continue;
    const e = event as Record<string, any>;
    const ownerEpicId = e.ownerEpicId || fallbackOwner;
    const keyId = e.keyId || env.WEB_SSR_KEY_ID || "key_egdata_web_ssr";
    const projectId = e.projectId || env.WEB_PROJECT_ID || "prj_egdata_web";
    const ts = typeof e.timestamp === "number" ? e.timestamp : nowMs;
    const timestampIso = new Date(ts).toISOString();

    const rawLimitOutcome = e.limitOutcome ? String(e.limitOutcome) : "ok";
    const limitOutcome =
      rawLimitOutcome === "allowed" ? "ok" : rawLimitOutcome;

    recordApiTelemetry(
      env,
      {
        ownerEpicId,
        keyId,
        projectId,
        routeTemplate: String(e.routeTemplate || ""),
        method: String(e.method || "GET"),
        statusCode: typeof e.statusCode === "number" ? e.statusCode : 200,
        cacheStatus: String(e.cacheStatus || "SSR_DIRECT"),
        limitOutcome,
        origin: "(direct)",
        clientIp: "",
        userAgent: "ssr",
        country: typeof e.country === "string" ? e.country : "XX",
        latencyMs: typeof e.latencyMs === "number" ? e.latencyMs : 0,
        operationId: e.operationId ? String(e.operationId) : undefined,
        policyFamily: String(e.policyFamily || "ssr"),
        errorCode: String(e.errorCode || ""),
        upstreamLatencyMs:
          typeof e.upstreamMs === "number"
            ? e.upstreamMs
            : typeof e.latencyMs === "number"
              ? e.latencyMs
              : 0,
        responseBytes:
          typeof e.responseBytes === "number" ? e.responseBytes : 0,
      },
      timestampIso,
    );

    if (e.operationId && keyId && projectId) {
      const usageDate = timestampIso.slice(0, 10);
      const mapKey = `${keyId}:${e.operationId}:${usageDate}`;
      const existing = usageEventsMap.get(mapKey);
      if (!existing || ts < existing.firstUsedAt) {
        usageEventsMap.set(mapKey, {
          projectId,
          keyId,
          operationId: String(e.operationId),
          usageDate,
          firstUsedAt: ts,
        });
      }
    }
  }

  const usageEvents = Array.from(usageEventsMap.values());
  if (usageEvents.length > 0 && env.DB) {
    try {
      await ingestUsage(env.DB, usageEvents, nowMs);
    } catch (err) {
      console.error("Failed to ingest SSR usage events into D1", err);
    }
  }

  return Response.json({ ok: true, ingested: body.events.length });
}

export default {
  async queue(batch: MessageBatch<unknown>, env: DashboardEnv) {
    if (batch.queue === "egdata-developer-email-events") {
      for (const message of batch.messages) {
        await ingestMailEvent(env, message.body);
        message.ack();
      }
      return;
    }
    if (batch.queue.endsWith("-dead")) {
      console.error(
        JSON.stringify({
          event: "usage_delivery_dead_letter",
          messages: batch.messages.length,
        }),
      );
      await env.DB.prepare(
        `INSERT INTO tracking_health (id, value, updated_at)
         VALUES ('deadLetter', ?, ?)
         ON CONFLICT(id) DO UPDATE SET
           value = excluded.value,
           updated_at = excluded.updated_at`,
      )
        .bind("Usage deliveries require operator replay", Date.now())
        .run();
      const validEvents = batch.messages
        .map((m) => usageEventSchema.safeParse(m.body))
        .filter((result) => result.success)
        .map((result) => result.data);
      if (validEvents.length !== batch.messages.length) {
        console.error(
          JSON.stringify({
            event: "invalid_usage_dead_letter",
            count: batch.messages.length - validEvents.length,
          }),
        );
      }
      if (validEvents.length) {
        await env.DB.batch(
          validEvents.map((event) =>
            env.DB.prepare(
              `INSERT OR IGNORE INTO usage_dead_letters(key_id,operation_id,usage_date,event_json,received_at) VALUES(?,?,?,?,?)`,
            ).bind(
              event.keyId,
              event.operationId,
              event.usageDate,
              JSON.stringify(event),
              Date.now(),
            ),
          ),
        );
      }
      // Persist original events for operator replay before acknowledging the DLQ.
      batch.ackAll();
      return;
    }
    await ingestUsage(
      env.DB,
      batch.messages.map((m) => usageEventSchema.parse(m.body)),
    );
    batch.ackAll();
  },
  async scheduled(_event: ScheduledController, env: DashboardEnv) {
    await deliverDeveloperMail(env);
    await deliverPendingWebhooks(env).catch((err) => {
      console.error("Webhook delivery failed", err);
    });
    await reconcileBillingState(env).catch((err) => {
      console.error("Billing reconciliation failed", err);
    });
    if (_event.cron !== "17 3 * * *") return;
    await enqueueWeeklyDigests(env).catch((err) => {
      console.error("Weekly digest enqueue failed", err);
    });
    await purgeDeletedProjects(env.DB);
    await purgePrivacyRecords(env.DB);
    const oldest = new Date(Date.now() - 34 * 86_400_000)
      .toISOString()
      .slice(0, 10);
    await env.DB.batch([
      env.DB.prepare("DELETE FROM account_closures WHERE purge_after<?").bind(
        Date.now(),
      ),
      env.DB.prepare(
        "DELETE FROM legal_acceptances WHERE retain_until IS NOT NULL AND retain_until<?",
      ).bind(Date.now()),
      env.DB.prepare("DELETE FROM developer_mail WHERE created_at<?").bind(
        Date.now() - 30 * 86_400_000,
      ),
      env.DB.prepare("DELETE FROM console_sessions WHERE expires_at <= ?").bind(
        Date.now(),
      ),
      env.DB.prepare(
        "DELETE FROM dashboard_session_revocations WHERE expires_at <= ?",
      ).bind(Date.now()),
      env.DB.prepare(`DELETE FROM usage_daily WHERE usage_date<?`).bind(oldest),
      env.DB.prepare(`DELETE FROM usage_dead_letters WHERE usage_date<?`).bind(
        oldest,
      ),
    ]);
  },
  async fetch(
    request: Request,
    env: DashboardEnv,
    ctx: ExecutionContext,
  ): Promise<Response> {
    const url = new URL(request.url);

    if (request.headers.has(CONSOLE_HEADER)) {
      return consoleProxy.fetch(request, env, ctx);
    }

    if (url.pathname === "/_internal/telemetry") {
      return handleInternalTelemetry(request, env, ctx);
    }

    // The API hostname owns every path, including /proxy and /_dashboard/api.
    if (
      env.API_PROXY_HOST &&
      url.hostname.toLowerCase() === env.API_PROXY_HOST.toLowerCase()
    ) {
      return handleEdgeApiProxy(request, env, ctx);
    }

    if (
      url.pathname === "/robots.txt" &&
      ["GET", "HEAD"].includes(request.method)
    ) {
      return new Response(request.method === "HEAD" ? null : ROBOTS_TXT, {
        status: 200,
        headers: {
          "Content-Type": "text/plain; charset=utf-8",
          "Cache-Control": "public, max-age=3600",
          "X-Content-Type-Options": "nosniff",
        },
      });
    }

    if (url.pathname === "/_internal/change-records") {
      if (
        env.RATE_LIMITER_DASHBOARD_API &&
        typeof env.RATE_LIMITER_DASHBOARD_API.limit === "function"
      ) {
        const clientIp = request.headers.get("cf-connecting-ip") || "unknown";
        const { success } = await env.RATE_LIMITER_DASHBOARD_API.limit({
          key: `ingest:${clientIp}`,
        });
        if (!success) {
          return new Response("Too Many Requests", {
            status: 429,
            headers: { "Cache-Control": "no-store", "Retry-After": "60" },
          });
        }
      }
      return handleChangeIngestion(request, env, ctx);
    }
    if (url.pathname === "/_internal/deployments") {
      if (
        env.RATE_LIMITER_DASHBOARD_API &&
        typeof env.RATE_LIMITER_DASHBOARD_API.limit === "function"
      ) {
        const clientIp = request.headers.get("cf-connecting-ip") || "unknown";
        const { success } = await env.RATE_LIMITER_DASHBOARD_API.limit({
          key: `deploy:${clientIp}`,
        });
        if (!success) {
          return new Response("Too Many Requests", {
            status: 429,
            headers: { "Cache-Control": "no-store", "Retry-After": "60" },
          });
        }
      }
      return handleDeploymentIngestion(request, env);
    }
    if (
      url.pathname === "/legal/history" &&
      ["GET", "HEAD"].includes(request.method)
    ) {
      const response = await publicLegalHistory(env.DB);
      return request.method === "HEAD"
        ? new Response(null, response)
        : response;
    }
    const legalPath = /^\/(terms|privacy)(?:\/([A-Za-z0-9._-]+))?$/.exec(
      url.pathname,
    );
    if (legalPath && ["GET", "HEAD"].includes(request.method)) {
      const response = await publicLegalDocument(
        env.DB,
        legalPath[1] as "terms" | "privacy",
        legalPath[2],
      );
      return request.method === "HEAD"
        ? new Response(null, response)
        : response;
    }
    if (
      url.pathname === "/_dashboard/reference/history" &&
      request.method === "GET"
    ) {
      return publicHistory(env, request);
    }
    if (
      url.pathname === "/_dashboard/reference/changelog.json" &&
      request.method === "GET"
    ) {
      return publicChangelogJsonFeed(env, request);
    }
    if (
      url.pathname === "/_dashboard/reference/changelog.xml" &&
      request.method === "GET"
    ) {
      return publicChangelogAtomFeed(env, request);
    }

    // Verified Stripe webhooks bypass dashboard session and CSRF middleware and
    // authenticate strictly via raw-body HMAC signature verification.
    if (url.pathname === "/_webhooks/stripe" && request.method === "POST") {
      const rawBody = await request.text();
      const result = await handleStripeWebhook(
        env,
        rawBody,
        request.headers.get("stripe-signature"),
      );
      return Response.json(result.body, {
        status: result.status,
        headers: { "Cache-Control": "no-store" },
      });
    }

    // Dashboard internal API & Epic OAuth callbacks
    if (
      url.pathname === "/_dashboard/api" ||
      url.pathname.startsWith("/_dashboard/api/")
    ) {
      return rootApp.fetch(request, env, ctx);
    }

    // 2. Local/Explicit `/proxy/*` testing path -> Edge API Key Gateway
    if (url.pathname === "/proxy" || url.pathname.startsWith("/proxy/")) {
      return handleEdgeApiProxy(request, env, ctx, { stripPrefix: "/proxy" });
    }

    // 4. Otherwise serve the Developer Dashboard SPA static assets
    if (env.ASSETS && typeof env.ASSETS.fetch === "function") {
      const response = await env.ASSETS.fetch(request);
      const headers = new Headers(response.headers);
      // Scalar, the console, and all portal routes may connect only to this origin.
      // Vite development injects an inline React preamble and HMR socket.
      // The build-time flag is false in every deployed production bundle.
      if (!import.meta.env.DEV) {
        headers.set(
          "Content-Security-Policy",
          "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https://cdn.egdata.app https://*.epicgames.com; font-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-src 'none'; frame-ancestors 'none'",
        );
      }
      headers.set("X-Content-Type-Options", "nosniff");
      headers.set("X-Frame-Options", "DENY");
      headers.set(
        "Referrer-Policy",
        url.pathname === "/docs" || url.pathname.startsWith("/docs/")
          ? "no-referrer"
          : "strict-origin-when-cross-origin",
      );

      const contentType = headers.get("content-type")?.toLowerCase() ?? "";
      if (contentType.includes("text/html")) {
        const canonicalOrigin = (env.DASHBOARD_ORIGIN || url.origin).replace(
          /\/+$/,
          "",
        );
        const seo = resolveDashboardSeo(url.pathname, canonicalOrigin);
        if (seo.robots === "noindex, nofollow") {
          headers.set("X-Robots-Tag", "noindex, nofollow");
        }
        const isNullBodyStatus =
          response.status === 101 ||
          response.status === 204 ||
          response.status === 205 ||
          response.status === 304;
        if (request.method === "HEAD" || isNullBodyStatus) {
          if (request.method === "HEAD") {
            headers.delete("Content-Length");
          }
          return new Response(null, {
            status: response.status,
            statusText: response.statusText,
            headers,
          });
        }
        const html = applyDashboardSeoHtml(
          await response.text(),
          url.pathname,
          canonicalOrigin,
        );
        headers.delete("Content-Length");
        return new Response(html, {
          status: response.status,
          statusText: response.statusText,
          headers,
        });
      }

      return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers,
      });
    }

    return new Response("Not Found", { status: 404 });
  },
};

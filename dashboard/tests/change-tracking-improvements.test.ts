import { readdirSync, readFileSync } from "node:fs";
import type { Context, Next } from "hono";
import { afterEach, describe, expect, it, vi } from "vitest";
import { sqliteD1 } from "./fixtures/sqlite";

vi.mock("../worker/epic-auth", () => ({
  requireDashboardUser: async (c: Context, next: Next) => {
    const id = c.req.header("x-test-user");
    if (!id) return c.json({ error: { message: "Unauthorized" } }, 401);
    c.set("user", { epicAccountId: id });
    await next();
  },
}));

import {
  deliverPendingWebhooks,
  enqueueAlertNotifications,
  enqueueWeeklyDigests,
  validateWebhookUrl,
} from "../worker/alert-notifications";
import {
  alertRoutes,
  handleDeploymentIngestion,
  publicChangelogAtomFeed,
  publicChangelogJsonFeed,
  publicHistory,
} from "../worker/alert-routes";
import {
  type ChangeRecord,
  canonicalJson,
  resolveChangeRecord,
  validateChangeRecord,
} from "../worker/change-validation";
import { bytesToHex, sha256Hex, signHmacToken } from "../worker/crypto";
import { deliverDeveloperMail } from "../worker/developer-mail";
import {
  DAY_MS,
  addWatchlistEndpoint,
  importMergedRecord,
  ingestUsage,
  listAlerts,
  recordDeployment,
} from "../worker/endpoint-alerts";
import { accountDataExport } from "../worker/privacy-export";
import { purgePrivacyRecords } from "../worker/privacy-retention";
import { purgeDeletedProjects } from "../worker/project-retention";
import type { DashboardEnv } from "../worker/types";

const BASE_TIME = Date.parse("2026-11-02T12:00:00Z"); // Monday UTC
const SESSION_SECRET = "test-session-secret-0123456789abcdef";

function setup() {
  const { db, sqlite } = sqliteD1();
  sqlite.exec("PRAGMA foreign_keys=ON");
  for (const file of readdirSync("migrations")
    .filter((f) => f.endsWith(".sql"))
    .sort()) {
    sqlite.exec(readFileSync(`migrations/${file}`, "utf8"));
  }
  sqlite.exec(`
    INSERT INTO users(epic_account_id, display_name) VALUES
      ('user_a', 'Alice'),
      ('user_b', 'Bob');
    INSERT INTO projects(id, owner_epic_id, name, slug) VALUES
      ('project_a', 'user_a', 'Project Alpha', 'alpha'),
      ('project_b', 'user_b', 'Project Beta', 'beta');
    INSERT INTO developer_profiles(owner_id, contact_email, verified_at) VALUES
      ('user_a', 'alice-verified@example.com', ${BASE_TIME - DAY_MS}),
      ('user_b', 'bob-unverified@example.com', NULL);
  `);
  const env = {
    DB: db,
    DASHBOARD_SESSION_SECRET: SESSION_SECRET,
    CHANGELOG_INGEST_TOKEN: "ingest-secret",
    DASHBOARD_ORIGIN: "https://devs.egdata.app",
    USAGE_TRACKING_ENABLED: "true",
    EMAIL_FROM_ADDRESS: "noreply@egdata.app",
  } as DashboardEnv;
  return { db, sqlite, env };
}

async function hmacHex(body: string, timestamp: string, secret: string) {
  const enc = new TextEncoder();
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign(
    "HMAC",
    key,
    enc.encode(`${timestamp}.${body}`),
  );
  return `sha256=${bytesToHex(new Uint8Array(sig))}`;
}

async function publish(
  db: D1Database,
  record: ChangeRecord,
  options: { commit?: string; mergedAt?: number } = {},
) {
  const commit = options.commit ?? "a".repeat(40);
  const mergedAt = options.mergedAt ?? BASE_TIME;
  await importMergedRecord(db, {
    record,
    contentHash: await sha256Hex(canonicalJson(record)),
    mergeCommit: commit,
    mergedAt,
  });
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("defaults shorthand validation and raw content hash", () => {
  it("expands defaults for storage while preserving raw contentHash", async () => {
    const { db, sqlite } = setup();
    vi.spyOn(Date, "now").mockReturnValue(BASE_TIME + 60_000);
    const shorthand: ChangeRecord = {
      id: "shorthand-change",
      recordedDate: "2026-11-02",
      title: "Rename response field across endpoints",
      verification: ["tests/offers.test.ts"],
      defaults: {
        type: "changed",
        compatibility: "breaking",
        before: "Old field name `price` was returned.",
        after: "New field name `unitPrice` is returned.",
        clientAction: "Read `unitPrice` instead of `price`.",
      },
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getOffer",
          method: "GET",
          path: "/v1/offers/{id}",
        },
        {
          apiVersion: "v1",
          operationId: "listOffers",
          method: "GET",
          path: "/v1/offers",
          compatibility: "compatible",
          clientAction: "No action needed for listOffers.",
        },
      ],
    };

    const validated = validateChangeRecord(shorthand);
    const resolved = resolveChangeRecord(validated);
    expect("defaults" in resolved).toBe(false);
    expect(resolved.endpoints[0].compatibility).toBe("breaking");
    expect(resolved.endpoints[1].compatibility).toBe("compatible");

    const rawHash = await sha256Hex(canonicalJson(shorthand));
    await importMergedRecord(db, {
      record: shorthand,
      contentHash: rawHash,
      mergeCommit: "1".repeat(40),
      mergedAt: BASE_TIME,
    });

    const row = sqlite
      .prepare("SELECT content_hash, record_json FROM change_records WHERE id = ?")
      .get("shorthand-change") as { content_hash: string; record_json: string };
    expect(row.content_hash).toBe(rawHash);
    const stored = JSON.parse(row.record_json);
    expect(stored.defaults).toBeUndefined();
    expect(stored.endpoints[0].type).toBe("changed");
    expect(stored.endpoints[0].compatibility).toBe("breaking");
    expect(stored.endpoints[1].compatibility).toBe("compatible");
  });

  it("rejects incomplete resolved records and breaking records with None action", () => {
    expect(() =>
      validateChangeRecord({
        id: "missing-fields",
        recordedDate: "2026-11-02",
        title: "Incomplete record example",
        verification: ["tests/x.test.ts"],
        defaults: { type: "fixed" },
        endpoints: [
          {
            apiVersion: "v1",
            operationId: "getOffer",
            method: "GET",
            path: "/v1/offers/{id}",
          },
        ],
      }),
    ).toThrow(/compatibility/);

    expect(() =>
      validateChangeRecord({
        id: "breaking-none",
        recordedDate: "2026-11-02",
        title: "Breaking change without action",
        verification: ["tests/x.test.ts"],
        defaults: {
          type: "changed",
          compatibility: "breaking",
          before: "Returned string value.",
          after: "Returns integer value.",
          clientAction: "None",
        },
        endpoints: [
          {
            apiVersion: "v1",
            operationId: "getOffer",
            method: "GET",
            path: "/v1/offers/{id}",
          },
        ],
      }),
    ).toThrow(/Migration instructions required/);

    expect(() =>
      validateChangeRecord({
        id: "removed-no-replacement",
        recordedDate: "2026-11-02",
        title: "Removed endpoint without replacement",
        verification: ["tests/x.test.ts"],
        defaults: {
          type: "removed",
          compatibility: "breaking",
          before: "Endpoint existed and returned data.",
          after: "Endpoint returns 410 Gone.",
          clientAction: "Stop calling the endpoint.",
        },
        endpoints: [
          {
            apiVersion: "v1",
            operationId: "oldOp",
            method: "GET",
            path: "/v1/old",
          },
        ],
      }),
    ).toThrow(/Removal replacement required/);
  });
});

describe("watchlist, summary, operations, keyId filter, and deployments", () => {
  it("tracks usage, watchlist, and both matches; filters inbox by keyId and returns summary", async () => {
    const { db, env } = setup();
    vi.spyOn(Date, "now").mockReturnValue(BASE_TIME + 60_000);

    const req = (path: string, method = "GET", body?: unknown) =>
      new Request(`https://devs.egdata.app${path}`, {
        method,
        headers: {
          "x-test-user": "user_a",
          origin: "https://devs.egdata.app",
          "content-type": "application/json",
        },
        ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      });

    await ingestUsage(
      db,
      [
        {
          keyId: "key_1",
          projectId: "project_a",
          operationId: "getOffer",
          usageDate: "2026-11-02",
          firstUsedAt: BASE_TIME - 1000,
        },
      ],
      BASE_TIME,
    );

    const breakingRec: ChangeRecord = {
      id: "breaking-offer",
      recordedDate: "2026-11-02",
      title: "Change offer schema",
      verification: ["tests/offer.test.ts"],
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getOffer",
          method: "GET",
          path: "/v1/offers/{id}",
          type: "changed",
          compatibility: "breaking",
          before: "Old schema field.",
          after: "New schema field.",
          clientAction: "Update offer parser.",
        },
      ],
    };
    const watchOnlyRec: ChangeRecord = {
      id: "item-added",
      recordedDate: "2026-11-02",
      title: "Add item filter option",
      verification: ["tests/item.test.ts"],
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getItem",
          method: "GET",
          path: "/v1/items/{id}",
          type: "added",
          compatibility: "compatible",
          before: "Filter option was unavailable.",
          after: "Filter option is supported.",
          clientAction: "Optionally pass filter parameter.",
        },
      ],
    };
    await publish(db, breakingRec, { commit: "2".repeat(40) });
    await publish(db, watchOnlyRec, { commit: "3".repeat(40) });

    // Watch getItem (watch-only) and getOffer (usage + watch = both)
    expect(
      (await alertRoutes.fetch(req("/project_a/watchlist/getItem", "PUT"), env))
        .status,
    ).toBe(200);
    await addWatchlistEndpoint(db, "project_a", "getOffer", BASE_TIME);

    const opsRes = (await (
      await alertRoutes.fetch(req("/project_a/operations"), env)
    ).json()) as { operations: string[]; watched: string[] };
    expect(opsRes.operations).toEqual(["getItem", "getOffer"]);
    expect(opsRes.watched).toEqual(["getItem", "getOffer"]);

    const summary = (await (
      await alertRoutes.fetch(req("/project_a/summary"), env)
    ).json()) as {
      unread: number;
      unreadBreaking: number;
      trackingDegraded: boolean;
    };
    expect(summary).toEqual({
      unread: 2,
      unreadBreaking: 1,
      trackingDegraded: false,
    });

    const inbox = await listAlerts(db, "project_a", "user_a");
    const byId = new Map(inbox.alerts.map((a) => [a.record.id, a]));
    expect(byId.get("breaking-offer")?.matchedVia).toBe("both");
    expect(byId.get("item-added")?.matchedVia).toBe("watchlist");

    const filteredByKey = (await (
      await alertRoutes.fetch(req("/project_a/inbox?keyId=key_1"), env)
    ).json()) as { alerts: Array<{ record: { id: string } }> };
    expect(filteredByKey.alerts.map((a) => a.record.id)).toEqual([
      "breaking-offer",
    ]);

    const delWatch = await alertRoutes.fetch(
      req("/project_a/watchlist/getItem", "DELETE"),
      env,
    );
    expect(delWatch.status).toBe(200);
    expect(await delWatch.json()).toEqual({ ok: true, watched: ["getOffer"] });
  });

  it("records deployments and marks matching change_records", async () => {
    const { db, env } = setup();
    vi.spyOn(Date, "now").mockReturnValue(BASE_TIME + 5 * 60_000);

    const mkRec = (id: string): ChangeRecord => ({
      id,
      recordedDate: "2026-11-02",
      title: `Change record ${id}`,
      verification: ["tests/a.test.ts"],
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getOffer",
          method: "GET",
          path: "/v1/offers/{id}",
          type: "fixed",
          compatibility: "compatible",
          before: "Old buggy behavior.",
          after: "New fixed behavior.",
          clientAction: "None",
        },
      ],
    });
    const c1 = "1".repeat(40);
    const c2 = "2".repeat(40);
    const c3 = "3".repeat(40);
    await publish(db, mkRec("rec-one"), { commit: c1, mergedAt: BASE_TIME - 5000 });
    await publish(db, mkRec("rec-two"), { commit: c2, mergedAt: BASE_TIME - 3000 });
    await publish(db, mkRec("rec-three"), { commit: c3, mergedAt: BASE_TIME });

    // Unauthorized deployment request
    expect(
      (
        await handleDeploymentIngestion(
          new Request("https://devs.egdata.app/_internal/deployments", {
            method: "POST",
            headers: { authorization: "Bearer wrong" },
            body: JSON.stringify({ commitSha: c1, deployedAt: BASE_TIME }),
          }),
          env,
        )
      ).status,
    ).toBe(401);

    // Staging deploy must NOT mark production deployed_at
    await recordDeployment(db, {
      commitSha: c1,
      deployedAt: BASE_TIME + 1000,
      environment: "staging",
    });
    const stagingCheck = await db
      .prepare("SELECT deployed_at FROM change_records WHERE id = 'rec-one'")
      .first<{ deployed_at: number | null }>();
    expect(stagingCheck?.deployed_at).toBeNull();

    // Production deploy via HTTP marks c1 & included c2
    const prodRes = await handleDeploymentIngestion(
      new Request("https://devs.egdata.app/_internal/deployments", {
        method: "POST",
        headers: {
          authorization: "Bearer ingest-secret",
          "content-type": "application/json",
        },
        body: JSON.stringify({
          commitSha: "4".repeat(40),
          deployedAt: BASE_TIME + 2000,
          environment: "production",
          source: "github-actions",
          includedCommits: [c1, c2],
        }),
      }),
      env,
    );
    expect(prodRes.status).toBe(200);
    expect(await prodRes.json()).toMatchObject({ ok: true, updatedRecords: 2 });

    // markPriorMerged marks remaining c3
    const priorRes = await recordDeployment(db, {
      commitSha: "5".repeat(40),
      deployedAt: BASE_TIME + 3000,
      environment: "production",
      markPriorMerged: true,
    });
    expect(priorRes.updatedRecords).toBe(1);
    const r3 = await db
      .prepare("SELECT deployed_commit FROM change_records WHERE id = 'rec-three'")
      .first<{ deployed_commit: string }>();
    expect(r3?.deployed_commit).toBe("5".repeat(40));
  });
});

describe("SSRF validation, preferences, emails, webhooks, and weekly digests", () => {
  it("blocks private/local/credentialed webhook URLs and allows valid HTTPS URLs", () => {
    const blocked = [
      "http://example.com/hook",
      "https://user:pass@example.com/hook",
      "https://localhost/hook",
      "https://sub.localhost/hook",
      "https://127.0.0.1/hook",
      "https://10.0.0.5/hook",
      "https://172.16.0.1/hook",
      "https://172.31.255.254/hook",
      "https://192.168.1.10/hook",
      "https://169.254.169.254/latest/meta-data",
      "https://0.0.0.0/hook",
      "https://[::1]/hook",
      "https://[fc00::1]/hook",
      "https://[fd12:3456::1]/hook",
      "https://[fe80::1]/hook",
      "https://[::ffff:127.0.0.1]/hook",
      "https://service.local/hook",
      "https://metadata.internal/hook",
    ];
    for (const url of blocked) {
      expect(validateWebhookUrl(url).ok, `expected blocked: ${url}`).toBe(false);
    }
    expect(validateWebhookUrl("https://hooks.example.com/egdata")).toEqual({
      ok: true,
      url: "https://hooks.example.com/egdata",
    });
  });

  it("redacts webhook_secret in preferences API and sends signed test webhook", async () => {
    const { env } = setup();
    const fetchSpy = vi.fn(async () => new Response("ok", { status: 200 }));
    vi.stubGlobal("fetch", fetchSpy);

    const req = (path: string, method = "GET", body?: unknown) =>
      new Request(`https://devs.egdata.app${path}`, {
        method,
        headers: {
          "x-test-user": "user_a",
          origin: "https://devs.egdata.app",
          "content-type": "application/json",
        },
        ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      });

    // Rejects SSRF URL
    expect(
      (
        await alertRoutes.fetch(
          req("/project_a/preferences", "PUT", {
            webhookUrl: "https://127.0.0.1/hook",
          }),
          env,
        )
      ).status,
    ).toBe(400);

    const putRes = await alertRoutes.fetch(
      req("/project_a/preferences", "PUT", {
        emailBreakingEnabled: true,
        emailDigestEnabled: true,
        webhookUrl: "https://hooks.example.com/egdata",
        webhookSecret: "super-secret-value",
        webhookBreakingOnly: false,
      }),
      env,
    );
    expect(putRes.status).toBe(200);
    const putText = await putRes.text();
    expect(putText).not.toContain("super-secret-value");
    expect(JSON.parse(putText).preferences).toMatchObject({
      emailBreakingEnabled: true,
      emailDigestEnabled: true,
      webhookUrl: "https://hooks.example.com/egdata",
      webhookSecretConfigured: true,
      webhookBreakingOnly: false,
    });

    const testRes = await alertRoutes.fetch(
      req("/project_a/preferences/test-webhook", "POST"),
      env,
    );
    expect(testRes.status).toBe(200);
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const [, init] = fetchSpy.mock.calls[0] as unknown as [string, RequestInit];
    const headers = init.headers as Record<string, string>;
    const body = String(init.body);
    expect(headers["X-EGData-Signature"]).toBe(
      await hmacHex(body, headers["X-EGData-Timestamp"], "super-secret-value"),
    );
    expect(JSON.parse(body).type).toBe("egdata.alert.test");
    expect(init.redirect).toBe("error");
  });

  it("enqueues instant breaking email only for verified developer_profiles, delivers html_body, signs webhook, and queues Monday digest", async () => {
    const { db, sqlite, env } = setup();
    vi.spyOn(Date, "now").mockReturnValue(BASE_TIME + 60_000);
    const send = vi.fn(async (_msg: { to: string; html: string }) => ({
      messageId: `msg_${Math.random().toString(36).slice(2)}`,
    }));
    env.EMAIL = { send } as unknown as SendEmail;
    const fetchSpy = vi.fn(async () => new Response("ok", { status: 200 }));
    vi.stubGlobal("fetch", fetchSpy);

    sqlite
      .prepare(
        `INSERT INTO project_alert_preferences
           (project_id, email_breaking_enabled, email_digest_enabled, webhook_url, webhook_secret, webhook_breaking_only, updated_at)
         VALUES ('project_a', 1, 1, 'https://hooks.example.com/alerts', 'whsec_test', 1, ?)`,
      )
      .run(BASE_TIME);

    await addWatchlistEndpoint(db, "project_a", "getOffer", BASE_TIME);
    await addWatchlistEndpoint(db, "project_b", "getOffer", BASE_TIME);

    const breakingRecord: ChangeRecord = {
      id: "breaking-alert-1",
      recordedDate: "2026-11-02",
      title: "Remove legacy field",
      verification: ["tests/offers.test.ts"],
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getOffer",
          method: "GET",
          path: "/v1/offers/{id}",
          type: "changed",
          compatibility: "breaking",
          before: "Legacy field was included.",
          after: "Legacy field is removed.",
          clientAction: "Use the new field.",
        },
        {
          apiVersion: "v1",
          operationId: "unrelatedOp",
          method: "GET",
          path: "/v1/unrelated",
          type: "changed",
          compatibility: "breaking",
          before: "Unrelated before text.",
          after: "Unrelated after text.",
          clientAction: "Update unrelated client.",
        },
      ],
    };
    await publish(db, breakingRecord, { mergedAt: BASE_TIME });

    // First enqueue
    const q1 = await enqueueAlertNotifications(
      env,
      "breaking-alert-1",
      undefined,
      BASE_TIME,
    );
    expect(q1).toEqual({ emailQueued: 1, webhookQueued: 1 });
    // Second enqueue is idempotent
    const q2 = await enqueueAlertNotifications(
      env,
      "breaking-alert-1",
      undefined,
      BASE_TIME,
    );
    expect(q2).toEqual({ emailQueued: 0, webhookQueued: 0 });

    const mailRows = sqlite
      .prepare("SELECT recipient, body, html_body, created_at FROM developer_mail")
      .all() as Array<{
      recipient: string;
      body: string;
      html_body: string;
      created_at: number;
    }>;
    expect(mailRows).toHaveLength(1);
    expect(mailRows[0].recipient).toBe("alice-verified@example.com");
    expect(mailRows[0].created_at).toBe(BASE_TIME);
    expect(mailRows[0].body).toContain("getOffer");
    expect(mailRows[0].body).not.toContain("unrelatedOp");
    expect(mailRows[0].html_body).toContain("Open Alerts Inbox");

    await deliverDeveloperMail(env);
    expect(send).toHaveBeenCalledTimes(1);
    expect(send.mock.calls[0][0].html).toBe(mailRows[0].html_body);

    const whResult = await deliverPendingWebhooks(env, BASE_TIME + 1000);
    expect(whResult).toEqual({ sent: 1, failed: 0 });
    expect(fetchSpy).toHaveBeenCalledTimes(1);

    // Concurrent cron runs claim each webhook delivery once via an atomic lease.
    sqlite
      .prepare(
        `UPDATE alert_notification_deliveries
            SET status = 'queued', attempts = 0, next_attempt_at = ?, sent_at = NULL
          WHERE channel = 'webhook'`,
      )
      .run(BASE_TIME);
    fetchSpy.mockClear();
    const [r1, r2] = await Promise.all([
      deliverPendingWebhooks(env, BASE_TIME + 2000),
      deliverPendingWebhooks(env, BASE_TIME + 2000),
    ]);
    expect(r1.sent + r2.sent).toBe(1);
    expect(fetchSpy).toHaveBeenCalledTimes(1);

    // Stale 'delivering' lease past leaseUntil is reclaimed cleanly.
    sqlite
      .prepare(
        `UPDATE alert_notification_deliveries
            SET status = 'delivering', attempts = 1, next_attempt_at = ?, sent_at = NULL
          WHERE channel = 'webhook'`,
      )
      .run(BASE_TIME + 1000);
    fetchSpy.mockClear();
    const reclaimed = await deliverPendingWebhooks(env, BASE_TIME + 2000);
    expect(reclaimed).toEqual({ sent: 1, failed: 0 });
    expect(fetchSpy).toHaveBeenCalledTimes(1);

    // Digest skips on Tuesday UTC
    const tuesday = BASE_TIME + DAY_MS;
    expect(await enqueueWeeklyDigests(env, tuesday)).toEqual({
      digestsQueued: 0,
      skipped: true,
    });
    // Digest runs on Monday UTC
    expect(await enqueueWeeklyDigests(env, BASE_TIME)).toEqual({
      digestsQueued: 1,
    });
    // Re-running on same Monday does not duplicate
    expect(await enqueueWeeklyDigests(env, BASE_TIME)).toEqual({
      digestsQueued: 0,
    });
  });
});

describe("publicHistory pagination, ETag, and feeds", () => {
  it("supports summary, operationId, pagination, projectId auth, JSON Feed 1.1, and escaped Atom XML", async () => {
    const { db, sqlite, env } = setup();
    vi.spyOn(Date, "now").mockReturnValue(BASE_TIME + 60_000);

    const rec: ChangeRecord = {
      id: "xml-escape-test",
      recordedDate: "2026-11-02",
      title: 'Fix <tag> & "quotes" in offers',
      verification: ["tests/offers.test.ts"],
      endpoints: [
        {
          apiVersion: "v1",
          operationId: "getOffer",
          method: "GET",
          path: "/v1/offers/{id}",
          type: "fixed",
          compatibility: "compatible",
          before: "Returned raw unescaped value.",
          after: "Returns clean normalized value.",
          clientAction: "None",
        },
      ],
    };
    await publish(db, rec, { commit: "a".repeat(40), mergedAt: BASE_TIME });
    await addWatchlistEndpoint(db, "project_a", "getOffer", BASE_TIME);
    sqlite
      .prepare(
        "INSERT INTO endpoint_registry VALUES ('v1:getOffer','v1','getOffer','GET','/v1/offers/{id}','active',?)",
      )
      .run(BASE_TIME);

    // Full history + ETag 304
    const full = await publicHistory(
      env,
      new Request("https://devs.egdata.app/_dashboard/reference/history"),
    );
    expect(full.status).toBe(200);
    const etag = full.headers.get("etag")!;
    expect(etag).toBeTruthy();
    expect(full.headers.get("cache-control")).toContain("max-age=60");
    const notMod = await publicHistory(
      env,
      new Request("https://devs.egdata.app/_dashboard/reference/history", {
        headers: { "If-None-Match": etag },
      }),
    );
    expect(notMod.status).toBe(304);

    // Summary
    const summaryRes = (await (
      await publicHistory(
        env,
        new Request(
          "https://devs.egdata.app/_dashboard/reference/history?summary=true",
        ),
      )
    ).json()) as {
      totalRecords: number;
      counts: { fixed: number; compatible: number };
      operationCounts: Record<string, number>;
    };
    expect(summaryRes.totalRecords).toBe(1);
    expect(summaryRes.counts.fixed).toBe(1);
    expect(summaryRes.counts.compatible).toBe(1);
    expect(summaryRes.operationCounts["v1:getOffer"]).toBe(1);

    // Scoped by operationId
    const opRes = (await (
      await publicHistory(
        env,
        new Request(
          "https://devs.egdata.app/_dashboard/reference/history?operationId=getOffer",
        ),
      )
    ).json()) as { total: number };
    expect(opRes.total).toBe(1);

    // Paginated & filtered
    const pageRes = (await (
      await publicHistory(
        env,
        new Request(
          "https://devs.egdata.app/_dashboard/reference/history?page=1&limit=10&q=quotes&breaking=false",
        ),
      )
    ).json()) as { total: number; page: number; totalPages: number };
    expect(pageRes).toMatchObject({ total: 1, page: 1, totalPages: 1 });

    // projectId requires auth and ownership
    expect(
      (
        await publicHistory(
          env,
          new Request(
            "https://devs.egdata.app/_dashboard/reference/history?projectId=project_a",
          ),
        )
      ).status,
    ).toBe(401);
    const cookieA = `egdata_dash_session=${await signHmacToken(
      {
        user: { epicAccountId: "user_a", displayName: "Alice", avatarUrl: "" },
        iat: BASE_TIME,
        exp: BASE_TIME + DAY_MS,
      },
      SESSION_SECRET,
    )}`;
    const ownProjRes = await publicHistory(
      env,
      new Request(
        "https://devs.egdata.app/_dashboard/reference/history?projectId=project_a",
        { headers: { cookie: cookieA } },
      ),
    );
    expect(ownProjRes.status).toBe(200);
    expect(ownProjRes.headers.get("cache-control")).toBe("private, no-store");

    // JSON Feed 1.1
    const jsonFeedRes = await publicChangelogJsonFeed(
      env,
      new Request("https://devs.egdata.app/_dashboard/reference/changelog.json"),
    );
    expect(jsonFeedRes.headers.get("content-type")).toContain(
      "application/feed+json",
    );
    const jsonFeed = (await jsonFeedRes.json()) as {
      version: string;
      items: Array<{ id: string; tags: string[] }>;
    };
    expect(jsonFeed.version).toBe("https://jsonfeed.org/version/1.1");
    expect(jsonFeed.items[0].id).toBe("xml-escape-test");

    // Atom XML Feed
    const atomRes = await publicChangelogAtomFeed(
      env,
      new Request("https://devs.egdata.app/_dashboard/reference/changelog.xml"),
    );
    expect(atomRes.headers.get("content-type")).toContain(
      "application/atom+xml",
    );
    const atomXml = await atomRes.text();
    expect(atomXml).toContain('xmlns="http://www.w3.org/2005/Atom"');
    expect(atomXml).toContain("&lt;tag&gt; &amp; &quot;quotes&quot;");
    expect(atomXml).not.toContain("<tag>");
  });
});

describe("D1 lifecycle hooks for new tables", () => {
  it("exports redacted alert preferences & watched endpoints, purges old deliveries and deleted projects", async () => {
    const { db, sqlite } = setup();
    sqlite
      .prepare(
        `INSERT INTO project_alert_preferences VALUES ('project_a', 1, 1, 'https://hooks.example.com/a', 'top-secret', 0, ?)`,
      )
      .run(BASE_TIME);
    sqlite
      .prepare(
        `INSERT INTO project_watched_endpoints VALUES ('project_a', 'getOffer', ?)`,
      )
      .run(BASE_TIME);
    sqlite
      .prepare(
        `INSERT INTO alert_notification_deliveries (project_id, record_id, channel, status, created_at) VALUES ('project_a', 'old-rec', 'webhook', 'sent', ?)`,
      )
      .run(BASE_TIME - 100 * DAY_MS);

    const exported = await accountDataExport(db, "user_a").text();
    expect(exported).toContain('"section":"alert_preferences"');
    expect(exported).toContain('"webhook_secret_configured":1');
    expect(exported).not.toContain("top-secret");
    expect(exported).toContain('"section":"watched_endpoints"');

    await purgePrivacyRecords(db, BASE_TIME);
    expect(
      sqlite
        .prepare("SELECT COUNT(*) AS c FROM alert_notification_deliveries")
        .get(),
    ).toEqual({ c: 0 });

    sqlite
      .prepare(
        "UPDATE projects SET deleted_at = ?, purge_after = ? WHERE id = 'project_a'",
      )
      .run(
        new Date(BASE_TIME - 100 * DAY_MS).toISOString(),
        new Date(BASE_TIME - DAY_MS).toISOString(),
      );
    await purgeDeletedProjects(db, new Date(BASE_TIME).toISOString());
    expect(
      sqlite
        .prepare(
          "SELECT COUNT(*) AS c FROM project_alert_preferences WHERE project_id = 'project_a'",
        )
        .get(),
    ).toEqual({ c: 0 });
    expect(
      sqlite
        .prepare(
          "SELECT COUNT(*) AS c FROM project_watched_endpoints WHERE project_id = 'project_a'",
        )
        .get(),
    ).toEqual({ c: 0 });
  });
});

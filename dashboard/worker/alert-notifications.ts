import type { ResolvedChangeRecord } from "./change-validation.js";
import { bytesToHex } from "./crypto.js";
import { DAY_MS } from "./endpoint-alerts.js";
import type { DashboardEnv } from "./types.js";

const encoder = new TextEncoder();

export interface AlertPreferences {
  emailBreakingEnabled: boolean;
  emailDigestEnabled: boolean;
  webhookUrl: string | null;
  webhookSecretConfigured: boolean;
  webhookBreakingOnly: boolean;
  updatedAt: number | null;
}

export interface SaveAlertPreferencesInput {
  emailBreakingEnabled?: boolean;
  emailDigestEnabled?: boolean;
  webhookUrl?: string | null;
  webhookSecret?: string | null;
  webhookBreakingOnly?: boolean;
}

function isDisallowedIpv4(host: string): boolean {
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (!m) return false;
  const parts = [Number(m[1]), Number(m[2]), Number(m[3]), Number(m[4])];
  if (parts.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) return true;
  const [a, b] = parts;
  if (a === 0 || a === 10 || a === 127) return true;
  if (a === 169 && b === 254) return true;
  if (a === 172 && b >= 16 && b <= 31) return true;
  if (a === 192 && b === 168) return true;
  if (a >= 224) return true; // multicast / reserved
  return false;
}

function isDisallowedIpv6(rawHost: string): boolean {
  const host = rawHost.toLowerCase();
  // IPv4-mapped IPv6 (dotted quad form, e.g. ::ffff:127.0.0.1)
  const mappedDotted = /^::ffff:(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})$/.exec(
    host,
  );
  if (mappedDotted) {
    return isDisallowedIpv4(mappedDotted[1]);
  }
  // IPv4-mapped IPv6 (hex form, e.g. ::ffff:7f00:1 as normalized by WHATWG URL)
  const mappedHex = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(host);
  if (mappedHex) {
    const hi = Number.parseInt(mappedHex[1], 16);
    const lo = Number.parseInt(mappedHex[2], 16);
    const ipv4 = `${(hi >> 8) & 0xff}.${hi & 0xff}.${(lo >> 8) & 0xff}.${lo & 0xff}`;
    return isDisallowedIpv4(ipv4);
  }
  // Expand compressed form enough to inspect the first hextet & all-zero/loopback.
  if (
    host === "::" ||
    host === "::1" ||
    host === "0:0:0:0:0:0:0:0" ||
    host === "0:0:0:0:0:0:0:1"
  ) {
    return true;
  }
  const firstSegment = host.split(":")[0];
  if (firstSegment) {
    const first = Number.parseInt(firstSegment, 16);
    if (Number.isFinite(first)) {
      if ((first & 0xfe00) === 0xfc00) return true; // fc00::/7 (ULA)
      if ((first & 0xffc0) === 0xfe80) return true; // fe80::/10 (link-local)
      if ((first & 0xff00) === 0xff00) return true; // multicast
    }
  }
  return false;
}

/** Pure SSRF-hardened validator for outgoing webhook URLs. */
export function validateWebhookUrl(
  raw: string,
): { ok: true; url: string } | { ok: false; error: string } {
  if (typeof raw !== "string") {
    return { ok: false, error: "Webhook URL must be a string." };
  }
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 2048) {
    return {
      ok: false,
      error: "Webhook URL must be between 1 and 2048 characters.",
    };
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return { ok: false, error: "Webhook URL must be a valid URL." };
  }
  if (parsed.protocol !== "https:") {
    return { ok: false, error: "Webhook URL must use https://." };
  }
  if (parsed.username || parsed.password) {
    return { ok: false, error: "Webhook URL must not contain credentials." };
  }
  const rawHost = parsed.hostname.toLowerCase();
  const host =
    rawHost.startsWith("[") && rawHost.endsWith("]")
      ? rawHost.slice(1, -1)
      : rawHost;
  if (!host) {
    return { ok: false, error: "Webhook URL must include a hostname." };
  }
  if (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host.endsWith(".local") ||
    host.endsWith(".internal")
  ) {
    return {
      ok: false,
      error: "Webhook URL cannot target local or internal hosts.",
    };
  }
  if (host.includes(":")) {
    if (isDisallowedIpv6(host)) {
      return {
        ok: false,
        error: "Webhook URL cannot target private or loopback IPv6 addresses.",
      };
    }
  } else if (isDisallowedIpv4(host)) {
    return {
      ok: false,
      error: "Webhook URL cannot target private or loopback IPv4 addresses.",
    };
  }
  return { ok: true, url: parsed.toString() };
}

function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function mapPreferencesRow(
  row: {
    email_breaking_enabled: number;
    email_digest_enabled: number;
    webhook_url: string | null;
    webhook_secret: string | null;
    webhook_breaking_only: number;
    updated_at: number;
  } | null,
): AlertPreferences {
  if (!row) {
    return {
      emailBreakingEnabled: true,
      emailDigestEnabled: false,
      webhookUrl: null,
      webhookSecretConfigured: false,
      webhookBreakingOnly: true,
      updatedAt: null,
    };
  }
  return {
    emailBreakingEnabled: row.email_breaking_enabled === 1,
    emailDigestEnabled: row.email_digest_enabled === 1,
    webhookUrl: row.webhook_url,
    webhookSecretConfigured: Boolean(row.webhook_secret),
    webhookBreakingOnly: row.webhook_breaking_only === 1,
    updatedAt: row.updated_at,
  };
}

export async function getAlertPreferences(
  db: D1Database,
  projectId: string,
): Promise<AlertPreferences> {
  const row = await db
    .prepare(
      `SELECT email_breaking_enabled, email_digest_enabled, webhook_url,
              webhook_secret, webhook_breaking_only, updated_at
         FROM project_alert_preferences
        WHERE project_id = ?`,
    )
    .bind(projectId)
    .first<{
      email_breaking_enabled: number;
      email_digest_enabled: number;
      webhook_url: string | null;
      webhook_secret: string | null;
      webhook_breaking_only: number;
      updated_at: number;
    }>();
  return mapPreferencesRow(row);
}

export async function saveAlertPreferences(
  db: D1Database,
  projectId: string,
  input: SaveAlertPreferencesInput,
  now = Date.now(),
): Promise<AlertPreferences> {
  const existing = await db
    .prepare(
      `SELECT email_breaking_enabled, email_digest_enabled, webhook_url,
              webhook_secret, webhook_breaking_only
         FROM project_alert_preferences
        WHERE project_id = ?`,
    )
    .bind(projectId)
    .first<{
      email_breaking_enabled: number;
      email_digest_enabled: number;
      webhook_url: string | null;
      webhook_secret: string | null;
      webhook_breaking_only: number;
    }>();

  let webhookUrl = existing?.webhook_url ?? null;
  if (input.webhookUrl !== undefined) {
    if (input.webhookUrl === null || input.webhookUrl.trim() === "") {
      webhookUrl = null;
    } else {
      const validated = validateWebhookUrl(input.webhookUrl);
      if (!validated.ok) {
        throw new Error(validated.error);
      }
      webhookUrl = validated.url;
    }
  }

  let webhookSecret = existing?.webhook_secret ?? null;
  if (input.webhookSecret !== undefined) {
    webhookSecret =
      input.webhookSecret === null || input.webhookSecret === ""
        ? null
        : input.webhookSecret;
  }

  const emailBreakingEnabled =
    input.emailBreakingEnabled !== undefined
      ? input.emailBreakingEnabled
        ? 1
        : 0
      : (existing?.email_breaking_enabled ?? 1);
  const emailDigestEnabled =
    input.emailDigestEnabled !== undefined
      ? input.emailDigestEnabled
        ? 1
        : 0
      : (existing?.email_digest_enabled ?? 0);
  const webhookBreakingOnly =
    input.webhookBreakingOnly !== undefined
      ? input.webhookBreakingOnly
        ? 1
        : 0
      : (existing?.webhook_breaking_only ?? 1);

  await db
    .prepare(
      `INSERT INTO project_alert_preferences
         (project_id, email_breaking_enabled, email_digest_enabled, webhook_url,
          webhook_secret, webhook_breaking_only, updated_at)
       VALUES (?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(project_id) DO UPDATE SET
         email_breaking_enabled = excluded.email_breaking_enabled,
         email_digest_enabled = excluded.email_digest_enabled,
         webhook_url = excluded.webhook_url,
         webhook_secret = excluded.webhook_secret,
         webhook_breaking_only = excluded.webhook_breaking_only,
         updated_at = excluded.updated_at`,
    )
    .bind(
      projectId,
      emailBreakingEnabled,
      emailDigestEnabled,
      webhookUrl,
      webhookSecret,
      webhookBreakingOnly,
      now,
    )
    .run();

  return mapPreferencesRow({
    email_breaking_enabled: emailBreakingEnabled,
    email_digest_enabled: emailDigestEnabled,
    webhook_url: webhookUrl,
    webhook_secret: webhookSecret,
    webhook_breaking_only: webhookBreakingOnly,
    updated_at: now,
  });
}

async function signWebhookBody(
  body: string,
  timestamp: number,
  secret: string,
): Promise<string> {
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
    encoder.encode(`${timestamp}.${body}`),
  );
  return `sha256=${bytesToHex(new Uint8Array(signature))}`;
}

async function projectMatchedOperationsForRecord(
  db: D1Database,
  projectId: string,
  recordId: string,
): Promise<Set<string>> {
  const rows = await db
    .prepare(
      `SELECT DISTINCT operation_id
         FROM (
           SELECT operation_id
             FROM alert_matches
            WHERE project_id = ? AND record_id = ?
           UNION
           SELECT w.operation_id
             FROM project_watched_endpoints w
             JOIN change_operations o
               ON o.record_id = ? AND o.api_version = 'v1' AND o.operation_id = w.operation_id
            WHERE w.project_id = ?
         )`,
    )
    .bind(projectId, recordId, recordId, projectId)
    .all<{ operation_id: string }>();
  return new Set(rows.results.map((r) => r.operation_id));
}

function renderInstantBreakingEmail(params: {
  origin: string;
  projectName: string;
  record: ResolvedChangeRecord;
  endpoints: ResolvedChangeRecord["endpoints"];
}) {
  const { origin, projectName, record, endpoints } = params;
  const alertsUrl = `${origin.replace(/\/+$/, "")}/alerts`;
  const textLines = [
    `Breaking API change affecting ${projectName}`,
    "",
    `${record.title} (${record.id})`,
    `Recorded: ${record.recordedDate}`,
    "",
    "Affected endpoints:",
    ...endpoints.map((ep) =>
      [
        `- ${ep.method} ${ep.path} (${ep.operationId}) [${ep.type}, ${ep.compatibility}]`,
        `  Before: ${ep.before}`,
        `  After: ${ep.after}`,
        `  Action: ${ep.clientAction}`,
      ].join("\n"),
    ),
    "",
    `View details and manage notifications: ${alertsUrl}`,
  ];
  const htmlItems = endpoints
    .map(
      (ep) =>
        `<li style="margin-bottom:12px"><strong>${escapeHtml(ep.method)} ${escapeHtml(ep.path)}</strong> <code>${escapeHtml(ep.operationId)}</code> (${escapeHtml(ep.type)}, ${escapeHtml(ep.compatibility)})<br/><strong>Before:</strong> ${escapeHtml(ep.before)}<br/><strong>After:</strong> ${escapeHtml(ep.after)}<br/><strong>Action:</strong> ${escapeHtml(ep.clientAction)}</li>`,
    )
    .join("");
  const html = `<div style="font-family:system-ui,sans-serif;line-height:1.5"><h2>Breaking API change affecting ${escapeHtml(projectName)}</h2><p><strong>${escapeHtml(record.title)}</strong> (<code>${escapeHtml(record.id)}</code>)</p><p>Recorded: ${escapeHtml(record.recordedDate)}</p><ul>${htmlItems}</ul><p><a href="${escapeHtml(alertsUrl)}">Open Alerts Inbox</a></p></div>`;
  return {
    subject: `[egdata] Breaking change: ${record.title}`,
    text: textLines.join("\n"),
    html,
  };
}

export async function enqueueAlertNotifications(
  env: DashboardEnv,
  recordId: string,
  projectIds?: string[],
  now = Date.now(),
): Promise<{ emailQueued: number; webhookQueued: number }> {
  const row = await env.DB.prepare(
    `SELECT id, record_json FROM change_records WHERE id = ? AND import_complete = 1`,
  )
    .bind(recordId)
    .first<{ id: string; record_json: string }>();
  if (!row) return { emailQueued: 0, webhookQueued: 0 };

  const record = JSON.parse(row.record_json) as ResolvedChangeRecord;
  const recordIsBreaking = record.endpoints.some(
    (e) => e.compatibility === "breaking",
  );
  const origin = env.DASHBOARD_ORIGIN || "https://devs.egdata.app";
  const projectFilter = JSON.stringify(projectIds ?? []);

  const targets = await env.DB.prepare(
    `SELECT p.id AS project_id,
            p.name AS project_name,
            COALESCE(pref.email_breaking_enabled, 1) AS email_breaking_enabled,
            pref.webhook_url,
            COALESCE(pref.webhook_breaking_only, 1) AS webhook_breaking_only,
            dp.contact_email,
            dp.verified_at
       FROM project_alerts a
       JOIN projects p
         ON p.id = a.project_id AND p.deleted_at IS NULL
       LEFT JOIN project_alert_preferences pref
         ON pref.project_id = p.id
       LEFT JOIN developer_profiles dp
         ON dp.owner_id = p.owner_epic_id
      WHERE a.record_id = ?
        AND (
          ? = '[]'
          OR EXISTS (
            SELECT 1 FROM json_each(?) pid WHERE pid.value = p.id
          )
        )`,
  )
    .bind(recordId, projectFilter, projectFilter)
    .all<{
      project_id: string;
      project_name: string;
      email_breaking_enabled: number;
      webhook_url: string | null;
      webhook_breaking_only: number;
      contact_email: string | null;
      verified_at: number | null;
    }>();

  let emailQueued = 0;
  let webhookQueued = 0;

  for (const target of targets.results) {
    const matchedOps = await projectMatchedOperationsForRecord(
      env.DB,
      target.project_id,
      recordId,
    );
    const projectEndpoints = record.endpoints.filter(
      (e) => e.apiVersion === "v1" && matchedOps.has(e.operationId),
    );
    const projectHasBreaking =
      recordIsBreaking &&
      projectEndpoints.some((e) => e.compatibility === "breaking");

    // Instant breaking email: ONLY verified developer_profiles.contact_email (never users.email).
    if (
      projectHasBreaking &&
      target.email_breaking_enabled === 1 &&
      target.contact_email &&
      target.verified_at !== null
    ) {
      const email = renderInstantBreakingEmail({
        origin,
        projectName: target.project_name,
        record,
        endpoints: projectEndpoints,
      });
      const mailId = `alert_instant:${target.project_id}:${recordId}`;
      const results = await env.DB.batch([
        env.DB.prepare(
          `INSERT OR IGNORE INTO alert_notification_deliveries
             (project_id, record_id, channel, status, attempts, next_attempt_at, created_at)
           VALUES (?, ?, 'email_instant', 'queued', 0, ?, ?)`,
        ).bind(target.project_id, recordId, now, now),
        env.DB.prepare(
          `INSERT OR IGNORE INTO developer_mail
             (id, recipient, subject, body, html_body, created_at)
           VALUES (?, ?, ?, ?, ?, ?)`,
        ).bind(
          mailId,
          target.contact_email,
          email.subject,
          email.text,
          email.html,
          now,
        ),
      ]);
      if ((results[0]?.meta?.changes ?? 0) > 0) emailQueued++;
    }

    if (
      target.webhook_url &&
      (target.webhook_breaking_only === 0 || projectHasBreaking)
    ) {
      const res = await env.DB.prepare(
        `INSERT OR IGNORE INTO alert_notification_deliveries
           (project_id, record_id, channel, status, attempts, next_attempt_at, created_at)
         VALUES (?, ?, 'webhook', 'queued', 0, ?, ?)`,
      )
        .bind(target.project_id, recordId, now, now)
        .run();
      if ((res.meta?.changes ?? 0) > 0) webhookQueued++;
    }
  }

  return { emailQueued, webhookQueued };
}

export async function deliverPendingWebhooks(
  env: DashboardEnv,
  now = Date.now(),
): Promise<{ sent: number; failed: number }> {
  const origin = (env.DASHBOARD_ORIGIN || "https://devs.egdata.app").replace(
    /\/+$/,
    "",
  );
  const leaseUntil = now + 5 * 60_000;
  const { results } = await env.DB.prepare(
    `SELECT d.project_id,
            d.record_id,
            d.attempts,
            p.webhook_url,
            p.webhook_secret,
            c.record_json,
            c.merge_commit,
            c.merged_at,
            c.deployed_at,
            c.deployed_commit
       FROM alert_notification_deliveries d
       JOIN project_alert_preferences p ON p.project_id = d.project_id
       JOIN change_records c ON c.id = d.record_id
      WHERE d.channel = 'webhook'
        AND d.attempts < 5
        AND (
          (d.status IN ('queued', 'failed') AND d.next_attempt_at <= ?)
          OR (d.status = 'delivering' AND d.next_attempt_at <= ?)
        )
        AND p.webhook_url IS NOT NULL
      ORDER BY d.next_attempt_at ASC, d.created_at ASC
      LIMIT 10`,
  )
    .bind(now, now)
    .all<{
      project_id: string;
      record_id: string;
      attempts: number;
      webhook_url: string;
      webhook_secret: string | null;
      record_json: string;
      merge_commit: string;
      merged_at: number;
      deployed_at: number | null;
      deployed_commit: string | null;
    }>();

  let sent = 0;
  let failed = 0;

  for (const row of results) {
    // Atomically claim the row with a 5-minute lease so concurrent cron runs never double-deliver.
    const claim = await env.DB.prepare(
      `UPDATE alert_notification_deliveries
          SET status = 'delivering', next_attempt_at = ?
        WHERE project_id = ? AND record_id = ? AND channel = 'webhook'
          AND attempts < 5
          AND (
            (status IN ('queued', 'failed') AND next_attempt_at <= ?)
            OR (status = 'delivering' AND next_attempt_at <= ?)
          )`,
    )
      .bind(leaseUntil, row.project_id, row.record_id, now, now)
      .run();
    if ((claim.meta?.changes ?? 0) !== 1) {
      continue;
    }

    const validated = validateWebhookUrl(row.webhook_url);
    if (!validated.ok) {
      await env.DB.prepare(
        `UPDATE alert_notification_deliveries
            SET status = 'failed', attempts = 5, last_error = ?
          WHERE project_id = ? AND record_id = ? AND channel = 'webhook'
            AND status = 'delivering' AND next_attempt_at = ?`,
      )
        .bind(
          validated.error.slice(0, 200),
          row.project_id,
          row.record_id,
          leaseUntil,
        )
        .run();
      failed++;
      continue;
    }

    const record = JSON.parse(row.record_json) as ResolvedChangeRecord;
    const matchedOps = await projectMatchedOperationsForRecord(
      env.DB,
      row.project_id,
      row.record_id,
    );
    const endpoints = record.endpoints.filter(
      (e) => e.apiVersion === "v1" && matchedOps.has(e.operationId),
    );
    const body = JSON.stringify({
      type: "egdata.alert.created",
      timestamp: now,
      projectId: row.project_id,
      recordId: row.record_id,
      title: record.title,
      recordedDate: record.recordedDate,
      mergeCommit: row.merge_commit,
      mergedAt: row.merged_at,
      deployedAt: row.deployed_at,
      deployedCommit: row.deployed_commit,
      breaking: endpoints.some((e) => e.compatibility === "breaking"),
      endpoints,
      url: `${origin}/alerts`,
    });

    const headers: Record<string, string> = {
      "Content-Type": "application/json",
      "X-EGData-Timestamp": String(now),
    };
    if (row.webhook_secret) {
      headers["X-EGData-Signature"] = await signWebhookBody(
        body,
        now,
        row.webhook_secret,
      );
    }

    try {
      const response = await fetch(validated.url, {
        method: "POST",
        headers,
        body,
        redirect: "error",
        signal: AbortSignal.timeout(5000),
      });
      if (response.ok) {
        await env.DB.prepare(
          `UPDATE alert_notification_deliveries
              SET status = 'sent', attempts = attempts + 1, last_error = NULL, sent_at = ?
            WHERE project_id = ? AND record_id = ? AND channel = 'webhook'
              AND status = 'delivering' AND next_attempt_at = ?`,
        )
          .bind(now, row.project_id, row.record_id, leaseUntil)
          .run();
        sent++;
      } else {
        const backoff = Math.min(3_600_000, 60_000 * 2 ** row.attempts);
        await env.DB.prepare(
          `UPDATE alert_notification_deliveries
              SET status = 'failed', attempts = attempts + 1,
                  last_error = ?, next_attempt_at = ?
            WHERE project_id = ? AND record_id = ? AND channel = 'webhook'
              AND status = 'delivering' AND next_attempt_at = ?`,
        )
          .bind(
            `HTTP ${response.status}`,
            now + backoff,
            row.project_id,
            row.record_id,
            leaseUntil,
          )
          .run();
        failed++;
      }
    } catch (err) {
      const backoff = Math.min(3_600_000, 60_000 * 2 ** row.attempts);
      const message =
        err instanceof Error ? err.message.slice(0, 200) : "Request failed";
      await env.DB.prepare(
        `UPDATE alert_notification_deliveries
            SET status = 'failed', attempts = attempts + 1,
                last_error = ?, next_attempt_at = ?
          WHERE project_id = ? AND record_id = ? AND channel = 'webhook'
            AND status = 'delivering' AND next_attempt_at = ?`,
      )
        .bind(message, now + backoff, row.project_id, row.record_id, leaseUntil)
        .run();
      failed++;
    }
  }

  return { sent, failed };
}

export async function sendTestWebhook(
  env: DashboardEnv,
  projectId: string,
  now = Date.now(),
): Promise<{
  ok: boolean;
  status?: number;
  error?: string;
  configError?: boolean;
}> {
  const row = await env.DB.prepare(
    `SELECT webhook_url, webhook_secret
       FROM project_alert_preferences
      WHERE project_id = ?`,
  )
    .bind(projectId)
    .first<{ webhook_url: string | null; webhook_secret: string | null }>();
  if (!row?.webhook_url) {
    return {
      ok: false,
      error: "No webhook URL configured.",
      configError: true,
    };
  }
  const validated = validateWebhookUrl(row.webhook_url);
  if (!validated.ok) {
    return { ok: false, error: validated.error, configError: true };
  }
  const body = JSON.stringify({
    type: "egdata.alert.test",
    timestamp: now,
    projectId,
    message: "Test notification from egdata Developer Portal.",
  });
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
    "X-EGData-Timestamp": String(now),
  };
  if (row.webhook_secret) {
    headers["X-EGData-Signature"] = await signWebhookBody(
      body,
      now,
      row.webhook_secret,
    );
  }
  try {
    const response = await fetch(validated.url, {
      method: "POST",
      headers,
      body,
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (response.ok) {
      return { ok: true, status: response.status };
    }
    return {
      ok: false,
      status: response.status,
      error: `Webhook endpoint returned HTTP ${response.status}.`,
    };
  } catch (err) {
    return {
      ok: false,
      error:
        err instanceof Error
          ? err.message.slice(0, 200)
          : "Webhook delivery failed.",
    };
  }
}

export async function enqueueWeeklyDigests(
  env: DashboardEnv,
  now = Date.now(),
): Promise<{ digestsQueued: number; skipped?: boolean }> {
  // Run only on Mondays UTC.
  if (new Date(now).getUTCDay() !== 1) {
    return { digestsQueued: 0, skipped: true };
  }
  const origin = (env.DASHBOARD_ORIGIN || "https://devs.egdata.app").replace(
    /\/+$/,
    "",
  );
  const alertsUrl = `${origin}/alerts`;
  const since = now - 7 * DAY_MS;
  const weekKey = new Date(now).toISOString().slice(0, 10);

  const projects = await env.DB.prepare(
    `SELECT p.id AS project_id,
            p.name AS project_name,
            dp.contact_email
       FROM project_alert_preferences pref
       JOIN projects p
         ON p.id = pref.project_id AND p.deleted_at IS NULL
       JOIN developer_profiles dp
         ON dp.owner_id = p.owner_epic_id
      WHERE pref.email_digest_enabled = 1
        AND dp.contact_email IS NOT NULL
        AND dp.verified_at IS NOT NULL`,
  ).all<{ project_id: string; project_name: string; contact_email: string }>();

  let digestsQueued = 0;

  for (const project of projects.results) {
    const records = await env.DB.prepare(
      `SELECT c.id, c.record_json, c.merged_at
         FROM project_alerts a
         JOIN change_records c ON c.id = a.record_id
        WHERE a.project_id = ?
          AND c.import_complete = 1
          AND c.merged_at >= ?
          AND NOT EXISTS (
            SELECT 1
              FROM alert_notification_deliveries d
             WHERE d.project_id = a.project_id
               AND d.record_id = a.record_id
               AND d.channel = 'email_digest'
          )
        ORDER BY c.merged_at DESC`,
    )
      .bind(project.project_id, since)
      .all<{ id: string; record_json: string; merged_at: number }>();

    if (!records.results.length) continue;

    const items: Array<{
      record: ResolvedChangeRecord;
      endpoints: ResolvedChangeRecord["endpoints"];
      breaking: boolean;
    }> = [];
    for (const r of records.results) {
      const record = JSON.parse(r.record_json) as ResolvedChangeRecord;
      const matchedOps = await projectMatchedOperationsForRecord(
        env.DB,
        project.project_id,
        r.id,
      );
      const endpoints = record.endpoints.filter(
        (e) => e.apiVersion === "v1" && matchedOps.has(e.operationId),
      );
      items.push({
        record,
        endpoints,
        breaking: endpoints.some((e) => e.compatibility === "breaking"),
      });
    }

    const breakingCount = items.filter((i) => i.breaking).length;
    const subject = `[egdata] Weekly API changelog digest for ${project.project_name} (${items.length} change${items.length === 1 ? "" : "s"})`;
    const textLines = [
      `Weekly API changelog digest for ${project.project_name}`,
      `${items.length} change${items.length === 1 ? "" : "s"} in the last 7 days (${breakingCount} breaking).`,
      "",
      ...items.map((item) => {
        const tag = item.breaking ? "[BREAKING]" : "[compatible]";
        const ops = item.endpoints.map((e) => e.operationId).join(", ");
        return `- ${tag} ${item.record.title} (${item.record.recordedDate})${ops ? ` — ${ops}` : ""}`;
      }),
      "",
      `View all alerts: ${alertsUrl}`,
    ];
    const htmlItems = items
      .map((item) => {
        const badge = item.breaking
          ? `<strong style="color:#b91c1c">[BREAKING]</strong>`
          : `<span style="color:#065f46">[compatible]</span>`;
        const ops = item.endpoints
          .map((e) => `<code>${escapeHtml(e.operationId)}</code>`)
          .join(", ");
        return `<li style="margin-bottom:8px">${badge} <strong>${escapeHtml(item.record.title)}</strong> (${escapeHtml(item.record.recordedDate)})${ops ? ` — ${ops}` : ""}</li>`;
      })
      .join("");
    const html = `<div style="font-family:system-ui,sans-serif;line-height:1.5"><h2>Weekly API changelog digest for ${escapeHtml(project.project_name)}</h2><p>${items.length} change${items.length === 1 ? "" : "s"} in the last 7 days (${breakingCount} breaking).</p><ul>${htmlItems}</ul><p><a href="${escapeHtml(alertsUrl)}">Open Alerts Inbox</a></p></div>`;

    const mailId = `digest:${project.project_id}:${weekKey}`;
    const stmts: D1PreparedStatement[] = [
      ...records.results.map((r) =>
        env.DB.prepare(
          `INSERT OR IGNORE INTO alert_notification_deliveries
             (project_id, record_id, channel, status, attempts, next_attempt_at, created_at)
           VALUES (?, ?, 'email_digest', 'queued', 0, ?, ?)`,
        ).bind(project.project_id, r.id, now, now),
      ),
      env.DB.prepare(
        `INSERT OR IGNORE INTO developer_mail
           (id, recipient, subject, body, html_body, created_at)
         VALUES (?, ?, ?, ?, ?, ?)`,
      ).bind(
        mailId,
        project.contact_email,
        subject,
        textLines.join("\n"),
        html,
        now,
      ),
    ];
    const batchResults = await env.DB.batch(stmts);
    if ((batchResults.at(-1)?.meta?.changes ?? 0) > 0) digestsQueued++;
  }

  return { digestsQueued };
}

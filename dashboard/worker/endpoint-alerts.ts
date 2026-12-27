import { z } from "zod";
import {
  type ChangeRecord,
  type ResolvedChangeRecord,
  canonicalJson,
  resolveChangeRecord,
  validateChangeRecord,
} from "./change-validation.js";
import { sha256Hex } from "./crypto.js";

export const DAY_MS = 86_400_000;

export const mergeLabel = "Merged; deployment not verified.";

export type AlertMatchSource = "usage" | "watchlist" | "both";

export type UsageEvent = {
  keyId: string;
  projectId: string;
  operationId: string;
  usageDate: string;
  firstUsedAt: number;
};

export const usageEventSchema = z
  .object({
    keyId: z.string().min(1).max(100),
    projectId: z.string().min(1).max(100),
    operationId: z
      .string()
      .regex(/^[A-Za-z][\w.-]*$/)
      .max(150),
    usageDate: z.iso.date(),
    firstUsedAt: z.number().int().nonnegative(),
  })
  .strict();

export const operationIdSchema = z
  .string()
  .regex(/^[A-Za-z][\w.-]*$/)
  .max(150);

export function mergeWindow(mergedAt: number) {
  const day = new Date(mergedAt).toISOString().slice(0, 10);
  return {
    mergeDate: day,
    windowStart: new Date(Date.parse(day) - 29 * DAY_MS)
      .toISOString()
      .slice(0, 10),
  };
}

export function qualifiesUsage(event: UsageEvent, mergedAt: number) {
  const window = mergeWindow(mergedAt);
  return (
    event.usageDate >= window.windowStart &&
    event.usageDate <= window.mergeDate &&
    event.firstUsedAt <= mergedAt &&
    new Date(event.firstUsedAt).toISOString().slice(0, 10) === event.usageDate
  );
}

// Re-run after imports, delayed usage deliveries, and watchlist additions.
// Unique constraints make every ordering safe.
// No join against active api_keys: revocation after qualifying usage must not erase relevance.
function reconciliationStatements(
  db: D1Database,
  options: {
    recordId?: string;
    events?: UsageEvent[];
    projectId?: string;
    operationId?: string;
  } = {},
) {
  const recordId = options.recordId ?? "";
  const events = JSON.stringify(options.events ?? []);
  const projectId = options.projectId ?? "";
  const operationId = options.operationId ?? "";
  const watchlistOnly =
    Boolean(projectId || operationId) && !options.events && !recordId;
  const statements: D1PreparedStatement[] = [];

  if (!watchlistOnly) {
    statements.push(
      db
        .prepare(
          `INSERT INTO alert_matches
             (project_id, record_id, operation_id, key_id, first_used_at)
           SELECT u.project_id, c.id, u.operation_id, u.key_id, MIN(u.first_used_at)
             FROM usage_daily u
             JOIN change_operations o
               ON o.api_version = 'v1' AND o.operation_id = u.operation_id
             JOIN change_records c ON c.id = o.record_id
            WHERE u.usage_date BETWEEN c.window_start AND c.merge_date
              AND u.first_used_at <= c.merged_at
              AND (c.import_complete = 1 OR c.id = ?)
              AND (? = '' OR c.id = ?)
              AND (
                ? = '[]'
                OR EXISTS (
                  SELECT 1
                    FROM json_each(?) event
                   WHERE json_extract(event.value, '$.keyId') = u.key_id
                     AND json_extract(event.value, '$.operationId') = u.operation_id
                     AND json_extract(event.value, '$.usageDate') = u.usage_date
                )
              )
            GROUP BY u.project_id, c.id, u.operation_id, u.key_id
           ON CONFLICT(project_id, record_id, operation_id, key_id)
           DO UPDATE SET first_used_at = MIN(first_used_at, excluded.first_used_at)`,
        )
        .bind(recordId, recordId, recordId, events, events),
      db
        .prepare(
          `INSERT OR IGNORE INTO project_alerts (project_id, record_id)
           SELECT DISTINCT project_id, record_id
             FROM alert_matches m
            WHERE (? = '' OR record_id = ?)
              AND (
                ? = '[]'
                OR EXISTS (
                  SELECT 1
                    FROM json_each(?) event
                   WHERE json_extract(event.value, '$.keyId') = m.key_id
                     AND json_extract(event.value, '$.operationId') = m.operation_id
                )
              )`,
        )
        .bind(recordId, recordId, events, events),
    );
  }

  if (!options.events) {
    statements.push(
      db
        .prepare(
          `INSERT OR IGNORE INTO project_alerts (project_id, record_id)
           SELECT DISTINCT w.project_id, o.record_id
             FROM project_watched_endpoints w
             JOIN change_operations o
               ON o.api_version = 'v1' AND o.operation_id = w.operation_id
             JOIN change_records c ON c.id = o.record_id
            WHERE (c.import_complete = 1 OR c.id = ?)
              AND (? = '' OR c.id = ?)
              AND (? = '' OR w.project_id = ?)
              AND (? = '' OR w.operation_id = ?)`,
        )
        .bind(
          recordId,
          recordId,
          recordId,
          projectId,
          projectId,
          operationId,
          operationId,
        ),
    );
  }

  return statements;
}

export async function reconcileAlerts(
  db: D1Database,
  options: {
    recordId?: string;
    events?: UsageEvent[];
    projectId?: string;
    operationId?: string;
  } = {},
) {
  const stmts = reconciliationStatements(db, options);
  if (stmts.length) await db.batch(stmts);
}

export async function ingestUsage(
  db: D1Database,
  events: UsageEvent[],
  now = Date.now(),
) {
  const valid = events.map((e) => usageEventSchema.parse(e));
  const oldest = new Date(now - 34 * DAY_MS).toISOString().slice(0, 10);
  for (const e of valid) {
    if (
      new Date(e.firstUsedAt).toISOString().slice(0, 10) !== e.usageDate ||
      e.firstUsedAt > now + 60_000
    ) {
      throw new Error("Invalid usage timestamp");
    }
  }
  const statements = valid
    .filter((e) => e.usageDate >= oldest)
    .map((e) =>
      db
        .prepare(
          `INSERT INTO usage_daily
             (project_id, key_id, operation_id, usage_date, first_used_at)
           VALUES (?, ?, ?, ?, ?)
           ON CONFLICT(key_id, operation_id, usage_date)
           DO UPDATE SET first_used_at = MIN(first_used_at, excluded.first_used_at)
             WHERE project_id = excluded.project_id`,
        )
        .bind(e.projectId, e.keyId, e.operationId, e.usageDate, e.firstUsedAt),
    );
  if (statements.length) await db.batch(statements);
  if (valid.length) await reconcileAlerts(db, { events: valid });
  await db
    .prepare(
      `INSERT INTO tracking_health (id, value, updated_at)
       VALUES ('lastDelivery', ?, ?)
       ON CONFLICT(id) DO UPDATE SET
         value = excluded.value,
         updated_at = excluded.updated_at`,
    )
    .bind(String(now), now)
    .run();
}

export type PublishedRecord = {
  record: ChangeRecord;
  contentHash: string;
  mergeCommit: string;
  mergedAt: number;
};

export async function importMergedRecord(
  db: D1Database,
  input: PublishedRecord,
) {
  const rawRecord = validateChangeRecord(input.record);
  if (
    !/^[a-f0-9]{40}$/.test(input.mergeCommit) ||
    !Number.isSafeInteger(input.mergedAt) ||
    input.mergedAt < 0 ||
    input.mergedAt > Date.now() + 60_000
  ) {
    throw new Error("Invalid merge metadata");
  }
  // CRITICAL: Hash the raw validated record BEFORE expanding `defaults`, matching
  // scripts/changelog/core.ts and scripts/publish-changes.ts.
  const computed = await sha256Hex(canonicalJson(rawRecord));
  if (computed !== input.contentHash) throw new Error("Content hash mismatch");
  const resolved = resolveChangeRecord(rawRecord);
  const window = mergeWindow(input.mergedAt);
  // Insert-ignore + read rejects conflicting concurrent imports without overwriting history.
  // Store the resolved record so SQLite json_extract($.type / $.compatibility) always works.
  await db
    .prepare(
      `INSERT OR IGNORE INTO change_records
         (id, content_hash, record_json, merge_commit, merged_at, window_start, merge_date)
       VALUES (?, ?, ?, ?, ?, ?, ?)`,
    )
    .bind(
      resolved.id,
      computed,
      canonicalJson(resolved),
      input.mergeCommit,
      input.mergedAt,
      window.windowStart,
      window.mergeDate,
    )
    .run();
  const stored = await db
    .prepare(
      `SELECT content_hash, merge_commit, merged_at FROM change_records WHERE id = ?`,
    )
    .bind(resolved.id)
    .first<{ content_hash: string; merge_commit: string; merged_at: number }>();
  if (
    !stored ||
    stored.content_hash !== computed ||
    stored.merge_commit !== input.mergeCommit ||
    stored.merged_at !== input.mergedAt
  ) {
    throw new Error("Immutable record ID conflict");
  }
  await db.batch(
    resolved.endpoints.map((e) =>
      db
        .prepare(
          `INSERT OR IGNORE INTO change_operations (record_id, api_version, operation_id) VALUES (?, ?, ?)`,
        )
        .bind(resolved.id, e.apiVersion, e.operationId),
    ),
  );
  // The receipt and alert sequences become visible together. A failed import
  // cannot leak alerts into a read-all cutoff or be skipped on publication retry.
  await db.batch([
    ...reconciliationStatements(db, { recordId: resolved.id }),
    db
      .prepare(`UPDATE change_records SET import_complete = 1 WHERE id = ?`)
      .bind(resolved.id),
  ]);
}

export async function projectOwned(
  db: D1Database,
  projectId: string,
  userId: string,
) {
  return !!(await db
    .prepare(
      `SELECT id FROM projects WHERE id = ? AND owner_epic_id = ? AND deleted_at IS NULL`,
    )
    .bind(projectId, userId)
    .first());
}

export async function getAlertSummary(
  db: D1Database,
  projectId: string,
  userId: string,
): Promise<{ unread: number; unreadBreaking: number }> {
  const row = await db
    .prepare(
      `SELECT COUNT(*) AS unread,
              COALESCE(SUM(CASE WHEN EXISTS (
                SELECT 1
                  FROM json_each(c.record_json, '$.endpoints') e
                 WHERE json_extract(e.value, '$.compatibility') = 'breaking'
              ) THEN 1 ELSE 0 END), 0) AS unreadBreaking
         FROM project_alerts a
         JOIN change_records c ON c.id = a.record_id
         LEFT JOIN alert_reads r
           ON r.project_id = a.project_id
          AND r.record_id = a.record_id
          AND r.user_id = ?
        WHERE a.project_id = ?
          AND r.read_at IS NULL`,
    )
    .bind(userId, projectId)
    .first<{ unread: number; unreadBreaking: number }>();
  return {
    unread: row?.unread ?? 0,
    unreadBreaking: row?.unreadBreaking ?? 0,
  };
}

export async function listProjectUsedOperations(
  db: D1Database,
  projectId: string,
): Promise<{ operations: string[]; watched: string[] }> {
  const [opsRes, watchedRes] = await Promise.all([
    db
      .prepare(
        `SELECT DISTINCT operation_id
           FROM (
             SELECT operation_id FROM usage_daily WHERE project_id = ?
             UNION
             SELECT operation_id FROM alert_matches WHERE project_id = ?
             UNION
             SELECT operation_id FROM project_watched_endpoints WHERE project_id = ?
           )
          ORDER BY operation_id`,
      )
      .bind(projectId, projectId, projectId)
      .all<{ operation_id: string }>(),
    db
      .prepare(
        `SELECT operation_id
           FROM project_watched_endpoints
          WHERE project_id = ?
          ORDER BY operation_id`,
      )
      .bind(projectId)
      .all<{ operation_id: string }>(),
  ]);
  return {
    operations: opsRes.results.map((r) => r.operation_id),
    watched: watchedRes.results.map((r) => r.operation_id),
  };
}

export async function listWatchlist(
  db: D1Database,
  projectId: string,
): Promise<string[]> {
  const res = await db
    .prepare(
      `SELECT operation_id
         FROM project_watched_endpoints
        WHERE project_id = ?
        ORDER BY operation_id`,
    )
    .bind(projectId)
    .all<{ operation_id: string }>();
  return res.results.map((r) => r.operation_id);
}

export async function addWatchlistEndpoint(
  db: D1Database,
  projectId: string,
  operationId: string,
  now = Date.now(),
): Promise<string[]> {
  const validOp = operationIdSchema.parse(operationId);
  await db
    .prepare(
      `INSERT OR IGNORE INTO project_watched_endpoints
         (project_id, operation_id, created_at)
       VALUES (?, ?, ?)`,
    )
    .bind(projectId, validOp, now)
    .run();
  await reconcileAlerts(db, { projectId, operationId: validOp });
  return listWatchlist(db, projectId);
}

export async function removeWatchlistEndpoint(
  db: D1Database,
  projectId: string,
  operationId: string,
): Promise<string[]> {
  const validOp = operationIdSchema.parse(operationId);
  await db
    .prepare(
      `DELETE FROM project_watched_endpoints
        WHERE project_id = ? AND operation_id = ?`,
    )
    .bind(projectId, validOp)
    .run();
  return listWatchlist(db, projectId);
}

export type DeploymentInput = {
  commitSha: string;
  deployedAt: number;
  environment?: string;
  source?: string;
  includedCommits?: string[];
  markPriorMerged?: boolean;
};

export type DeploymentRecord = {
  id: string;
  commitSha: string;
  deployedAt: number;
  environment: string;
  source: string | null;
  createdAt: number;
};

export async function recordDeployment(
  db: D1Database,
  input: DeploymentInput,
  now = Date.now(),
): Promise<{ deployment: DeploymentRecord; updatedRecords: number }> {
  if (
    !/^[a-f0-9]{40}$/.test(input.commitSha) ||
    !Number.isSafeInteger(input.deployedAt) ||
    input.deployedAt < 0 ||
    input.deployedAt > now + 60_000
  ) {
    throw new Error("Invalid deployment metadata");
  }
  const environment = input.environment ?? "production";
  const included = (input.includedCommits ?? []).filter((c) =>
    /^[a-f0-9]{40}$/.test(c),
  );
  if (included.length !== (input.includedCommits ?? []).length) {
    throw new Error("Invalid included commit SHA");
  }
  const id = `dep_${crypto.randomUUID().replace(/-/g, "").slice(0, 20)}`;
  await db
    .prepare(
      `INSERT OR IGNORE INTO deployments
         (id, commit_sha, deployed_at, environment, source, created_at)
       VALUES (?, ?, ?, ?, ?, ?)`,
    )
    .bind(
      id,
      input.commitSha,
      input.deployedAt,
      environment,
      input.source ?? null,
      now,
    )
    .run();
  const stored = await db
    .prepare(
      `SELECT id, commit_sha AS commitSha, deployed_at AS deployedAt,
              environment, source, created_at AS createdAt
         FROM deployments
        WHERE commit_sha = ?`,
    )
    .bind(input.commitSha)
    .first<DeploymentRecord>();
  if (!stored) {
    throw new Error("Failed to persist deployment");
  }

  let updatedRecords = 0;
  if (environment === "production") {
    const commits = Array.from(new Set([input.commitSha, ...included]));
    const commitJson = JSON.stringify(commits);
    const updateRes = await db
      .prepare(
        `UPDATE change_records
            SET deployed_at = ?, deployed_commit = ?
          WHERE deployed_at IS NULL
            AND import_complete = 1
            AND (
              merge_commit = ?
              OR EXISTS (
                SELECT 1 FROM json_each(?) c WHERE c.value = merge_commit
              )
              OR (? = 1 AND merged_at <= ?)
            )`,
      )
      .bind(
        stored.deployedAt,
        stored.commitSha,
        stored.commitSha,
        commitJson,
        input.markPriorMerged ? 1 : 0,
        stored.deployedAt,
      )
      .run();
    updatedRecords = updateRes.meta.changes ?? 0;
  }

  return { deployment: stored, updatedRecords };
}

export async function listAlerts(
  db: D1Database,
  projectId: string,
  userId: string,
  filters: {
    unread?: boolean;
    endpoint?: string;
    type?: string;
    compatibility?: string;
    keyId?: string;
    before?: number;
  } = {},
) {
  // Capture the server cutoff before reading pages/counts; later inserts stay unread.
  const snapshot = await db
    .prepare(
      `SELECT COALESCE(MAX(sequence), 0) AS cutoff FROM project_alerts WHERE project_id = ?`,
    )
    .bind(projectId)
    .first<{ cutoff: number }>();
  const cutoff = snapshot?.cutoff ?? 0;
  const endpoint = filters.endpoint ?? "";
  const type = filters.type ?? "";
  const compatibility = filters.compatibility ?? "";
  const keyId = filters.keyId ?? "";
  const rows = await db
    .prepare(
      `SELECT a.sequence,
              c.record_json,
              c.id,
              c.merge_commit,
              c.merged_at,
              c.deployed_at,
              c.deployed_commit,
              r.read_at,
              CASE
                WHEN EXISTS (
                  SELECT 1 FROM alert_matches m
                   WHERE m.project_id = a.project_id AND m.record_id = a.record_id
                ) AND EXISTS (
                  SELECT 1 FROM project_watched_endpoints w
                    JOIN change_operations o
                      ON o.record_id = a.record_id
                     AND o.api_version = 'v1'
                     AND o.operation_id = w.operation_id
                   WHERE w.project_id = a.project_id
                ) THEN 'both'
                WHEN EXISTS (
                  SELECT 1 FROM project_watched_endpoints w
                    JOIN change_operations o
                      ON o.record_id = a.record_id
                     AND o.api_version = 'v1'
                     AND o.operation_id = w.operation_id
                   WHERE w.project_id = a.project_id
                ) AND NOT EXISTS (
                  SELECT 1 FROM alert_matches m
                   WHERE m.project_id = a.project_id AND m.record_id = a.record_id
                ) THEN 'watchlist'
                ELSE 'usage'
              END AS matched_via
         FROM project_alerts a
         JOIN change_records c ON c.id = a.record_id
         LEFT JOIN alert_reads r
           ON r.project_id = a.project_id
          AND r.record_id = a.record_id
          AND r.user_id = ?
        WHERE a.project_id = ?
          AND a.sequence < ?
          AND (? = 0 OR r.read_at IS NULL)
          AND (
            ? = ''
            OR EXISTS (
              SELECT 1
                FROM alert_matches am
               WHERE am.project_id = a.project_id
                 AND am.record_id = a.record_id
                 AND am.key_id = ?
            )
          )
          AND (
            ? = ''
            OR EXISTS (
              SELECT 1
                FROM alert_matches m
               WHERE m.project_id = a.project_id
                 AND m.record_id = a.record_id
                 AND m.operation_id = ?
            )
            OR EXISTS (
              SELECT 1
                FROM project_watched_endpoints w
                JOIN change_operations o
                  ON o.record_id = a.record_id
                 AND o.api_version = 'v1'
                 AND o.operation_id = w.operation_id
               WHERE w.project_id = a.project_id
                 AND w.operation_id = ?
            )
          )
          AND EXISTS (
            SELECT 1
              FROM json_each(c.record_json, '$.endpoints') e
             WHERE json_extract(e.value, '$.apiVersion') = 'v1'
               AND (
                 EXISTS (
                   SELECT 1
                     FROM alert_matches m
                    WHERE m.record_id = a.record_id
                      AND m.project_id = a.project_id
                      AND m.operation_id = json_extract(e.value, '$.operationId')
                 )
                 OR EXISTS (
                   SELECT 1
                     FROM project_watched_endpoints w
                    WHERE w.project_id = a.project_id
                      AND w.operation_id = json_extract(e.value, '$.operationId')
                 )
               )
               AND (? = '' OR json_extract(e.value, '$.operationId') = ?)
               AND (? = '' OR json_extract(e.value, '$.type') = ?)
               AND (? = '' OR json_extract(e.value, '$.compatibility') = ?)
          )
        ORDER BY a.sequence DESC
        LIMIT 50`,
    )
    .bind(
      userId,
      projectId,
      Math.min(filters.before ?? Number.MAX_SAFE_INTEGER, cutoff + 1),
      filters.unread ? 1 : 0,
      keyId,
      keyId,
      endpoint,
      endpoint,
      endpoint,
      endpoint,
      endpoint,
      type,
      type,
      compatibility,
      compatibility,
    )
    .all<{
      sequence: number;
      record_json: string;
      id: string;
      merge_commit: string;
      merged_at: number;
      deployed_at: number | null;
      deployed_commit: string | null;
      read_at: number | null;
      matched_via: AlertMatchSource;
    }>();
  const count = await db
    .prepare(
      `SELECT COUNT(*) AS unread
         FROM project_alerts a
         LEFT JOIN alert_reads r
           ON r.project_id = a.project_id
          AND r.record_id = a.record_id
          AND r.user_id = ?
        WHERE a.project_id = ?
          AND a.sequence <= ?
          AND r.read_at IS NULL`,
    )
    .bind(userId, projectId, cutoff)
    .first<{ unread: number }>();
  const alerts = await Promise.all(
    rows.results.map(async (row) => {
      const matches = await db
        .prepare(
          `SELECT operation_id, key_id, first_used_at
             FROM alert_matches
            WHERE project_id = ? AND record_id = ?
            ORDER BY operation_id, key_id`,
        )
        .bind(projectId, row.id)
        .all<{ operation_id: string; key_id: string; first_used_at: number }>();
      return {
        sequence: row.sequence,
        record: JSON.parse(row.record_json) as ResolvedChangeRecord,
        mergeCommit: row.merge_commit,
        mergedAt: row.merged_at,
        deployedAt: row.deployed_at ?? null,
        deployedCommit: row.deployed_commit ?? null,
        read: row.read_at !== null,
        matches: matches.results,
        matchedVia: row.matched_via,
        label: mergeLabel,
      };
    }),
  );
  return {
    alerts,
    unread: count?.unread ?? 0,
    cutoff,
    nextBefore:
      rows.results.length === 50 ? rows.results.at(-1)!.sequence : null,
  };
}

export async function markRead(
  db: D1Database,
  projectId: string,
  userId: string,
  recordId: string,
) {
  await db
    .prepare(
      `INSERT OR IGNORE INTO alert_reads (user_id, project_id, record_id, read_at)
       SELECT ?, project_id, record_id, ?
         FROM project_alerts
        WHERE project_id = ? AND record_id = ?`,
    )
    .bind(userId, Date.now(), projectId, recordId)
    .run();
}

export async function markAllRead(
  db: D1Database,
  projectId: string,
  userId: string,
  cutoff: number,
) {
  await db
    .prepare(
      `INSERT OR IGNORE INTO alert_reads (user_id, project_id, record_id, read_at)
       SELECT ?, project_id, record_id, ?
         FROM project_alerts
        WHERE project_id = ? AND sequence <= ?`,
    )
    .bind(userId, Date.now(), projectId, cutoff)
    .run();
}

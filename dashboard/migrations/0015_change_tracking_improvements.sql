-- Change tracking improvements: deployments, alert preferences, watchlists, notifications, HTML mail.
CREATE TABLE deployments (
  id TEXT PRIMARY KEY,
  commit_sha TEXT NOT NULL UNIQUE,
  deployed_at INTEGER NOT NULL,
  environment TEXT NOT NULL DEFAULT 'production',
  source TEXT,
  created_at INTEGER NOT NULL
);
CREATE INDEX idx_deployments_env_time ON deployments(environment, deployed_at DESC);

ALTER TABLE change_records ADD COLUMN deployed_at INTEGER;
ALTER TABLE change_records ADD COLUMN deployed_commit TEXT;

CREATE TABLE project_alert_preferences (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  email_breaking_enabled INTEGER NOT NULL DEFAULT 1,
  email_digest_enabled INTEGER NOT NULL DEFAULT 0,
  webhook_url TEXT,
  webhook_secret TEXT,
  webhook_breaking_only INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL
);

CREATE TABLE project_watched_endpoints (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  operation_id TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, operation_id)
);
CREATE INDEX idx_watched_op ON project_watched_endpoints(operation_id);

CREATE TABLE alert_notification_deliveries (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  record_id TEXT NOT NULL,
  channel TEXT NOT NULL,
  status TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  next_attempt_at INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  sent_at INTEGER,
  PRIMARY KEY (project_id, record_id, channel)
);
CREATE INDEX idx_alert_deliveries_pending ON alert_notification_deliveries(channel, status, next_attempt_at);

ALTER TABLE developer_mail ADD COLUMN html_body TEXT;

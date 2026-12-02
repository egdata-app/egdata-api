-- Mobile first-party identity for egdata.app (Android & iOS App Check ephemeral tokens)
-- Mirrors 0013_web_project_identity.sql so mobile traffic has independent telemetry,
-- enterprise entitlement, and a kill switch via key_egdata_mobile_app (effective
-- immediately on token exchange and within up to 30s on warm isolate data requests).
-- For fresh local dev databases without prior users, dev-routes.ts seeds this identity.

INSERT OR IGNORE INTO users (
  epic_account_id, display_name, project_limit, last_project_created_at, created_at, updated_at
)
SELECT
  'egdata_mobile_owner', 'egdata.app Mobile', 100, 0, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
WHERE EXISTS (SELECT 1 FROM users);

INSERT OR IGNORE INTO user_roles (user_id, role)
SELECT 'egdata_mobile_owner', 'admin'
WHERE EXISTS (SELECT 1 FROM users WHERE epic_account_id = 'egdata_mobile_owner');

INSERT OR IGNORE INTO projects (
  id, owner_epic_id, name, slug, description, website_url, tier, created_at, updated_at
)
SELECT
  'prj_egdata_mobile',
  'egdata_mobile_owner',
  'egdata.app Mobile',
  'egdata-mobile',
  'Official egdata.app mobile apps (Android & iOS)',
  'https://egdata.app',
  'enterprise',
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
WHERE EXISTS (SELECT 1 FROM users WHERE epic_account_id = 'egdata_mobile_owner');

INSERT OR IGNORE INTO entitlement_grants (
  id, project_id, owner_epic_id, source, plan_id, plan_version_id, tier,
  rpm_limit, period_allowance, expensive_limits_json, effective_from, effective_until,
  revision, subscription_id, granted_by, reason, created_at, updated_at
)
SELECT
  'egr_egdata_mobile_enterprise',
  'prj_egdata_mobile',
  'egdata_mobile_owner',
  'manual',
  'enterprise',
  'manual-custom',
  'enterprise',
  6000,
  NULL,
  '{}',
  0,
  NULL,
  1,
  NULL,
  'system',
  'Official egdata.app mobile apps',
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
WHERE EXISTS (SELECT 1 FROM projects WHERE id = 'prj_egdata_mobile');

INSERT OR IGNORE INTO api_keys (
  id, project_id, owner_epic_id, name, key_prefix, key_hash, tier, active,
  scopes_json, allowed_ips_json, allowed_origins_json, allowed_paths_json, allowed_methods_json,
  created_at, updated_at
)
SELECT
  'key_egdata_mobile_app',
  'prj_egdata_mobile',
  'egdata_mobile_owner',
  'egdata.app Mobile (Ephemeral)',
  'egm_mobile_',
  'system_ephemeral_mobile_key_hash',
  'enterprise',
  1,
  '["catalog:read","offers:read","items:read","search:read","stats:read","builds:read"]',
  '[]',
  '[]',
  '[]',
  '["GET","HEAD","POST"]',
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now'),
  strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
WHERE EXISTS (SELECT 1 FROM projects WHERE id = 'prj_egdata_mobile');

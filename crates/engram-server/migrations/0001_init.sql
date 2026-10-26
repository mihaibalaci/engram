-- engram-server schema v1 (design §7.6).
--
-- Times are BIGINT epoch microseconds, like the laptop schema. Run inside one transaction
-- by db::migrate; nothing here may need to run outside one (no CONCURRENTLY, no COMMIT).

CREATE TABLE users (
  id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  provider TEXT NOT NULL,              -- 'github' | 'oidc:<id>'
  issuer   TEXT NOT NULL,              -- OIDC iss, or 'https://github.com'
  subject  TEXT NOT NULL,              -- OIDC sub, or GitHub numeric id
  login TEXT, email TEXT, email_verified BOOLEAN NOT NULL DEFAULT false, display_name TEXT,
  role   TEXT NOT NULL DEFAULT 'member' CHECK (role IN ('admin','member','viewer')),
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','active','disabled')),
  created_at BIGINT NOT NULL, last_login_at BIGINT,
  UNIQUE (provider, issuer, subject));
CREATE TABLE bootstrap_used (spec TEXT PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users, at BIGINT NOT NULL);
CREATE TABLE teams (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at BIGINT NOT NULL);
CREATE TABLE team_members (team_id BIGINT REFERENCES teams ON DELETE CASCADE, user_id BIGINT REFERENCES users,
  PRIMARY KEY (team_id, user_id));
CREATE INDEX team_members_user_ix ON team_members(user_id);

CREATE TABLE sessions (id_hash BYTEA PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users,
  created_at BIGINT NOT NULL, last_seen_at BIGINT NOT NULL, expires_at BIGINT NOT NULL, ip TEXT, user_agent TEXT);
CREATE TABLE login_flows (state_hash BYTEA PRIMARY KEY, provider TEXT NOT NULL, nonce TEXT,
  pkce_verifier TEXT NOT NULL, return_to TEXT NOT NULL, created_at BIGINT NOT NULL, expires_at BIGINT NOT NULL);
CREATE TABLE device_codes (device_code_hash BYTEA PRIMARY KEY, user_code TEXT NOT NULL UNIQUE,
  device_name TEXT NOT NULL, client_version TEXT NOT NULL, created_ip TEXT,
  status TEXT NOT NULL CHECK (status IN ('pending','approved','denied','consumed')),
  approved_by BIGINT REFERENCES users, interval_secs INT NOT NULL, last_poll_at BIGINT,
  created_at BIGINT NOT NULL, expires_at BIGINT NOT NULL);
CREATE TABLE devices (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users,
  name TEXT NOT NULL, token_hash BYTEA NOT NULL UNIQUE, created_at BIGINT NOT NULL,
  last_used_at BIGINT, last_ip TEXT, client_version TEXT, revoked_at BIGINT, revoked_by BIGINT REFERENCES users);

CREATE TABLE repos (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, repo_key TEXT NOT NULL UNIQUE,
  display_name TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'enabled' CHECK (status IN ('enabled','disabled')),
  first_push_at BIGINT NOT NULL, last_push_at BIGINT NOT NULL);
CREATE TABLE repo_clones (device_id BIGINT REFERENCES devices, client_repo_id TEXT NOT NULL,
  repo_id BIGINT NOT NULL REFERENCES repos, display_name TEXT NOT NULL, PRIMARY KEY (device_id, client_repo_id));

CREATE TABLE events (
  kind TEXT NOT NULL CHECK (kind IN ('intent','burst','snapshot','restore','view_summary')),
  id   TEXT NOT NULL,                                  -- client ULID
  user_id BIGINT NOT NULL REFERENCES users, device_id BIGINT NOT NULL REFERENCES devices,
  repo_id BIGINT NOT NULL REFERENCES repos, repo_display TEXT NOT NULL,
  intent_id TEXT,                                      -- for detail joins, always with user_id
  timeline_kind TEXT CHECK (timeline_kind IN ('intent','restore','checkpoint','burst')),
  occurred_at BIGINT NOT NULL, received_at BIGINT NOT NULL,
  version BIGINT NOT NULL DEFAULT 0,                   -- intent updated_at; 0 otherwise
  body JSONB NOT NULL,                                 -- the validated, re-redacted wire `data`
  PRIMARY KEY (kind, id));
CREATE INDEX events_tl_ix      ON events (occurred_at DESC, kind DESC, id DESC) WHERE timeline_kind IS NOT NULL;
CREATE INDEX events_tl_user_ix ON events (user_id, occurred_at DESC, kind DESC, id DESC) WHERE timeline_kind IS NOT NULL;
CREATE INDEX events_tl_repo_ix ON events (repo_id, occurred_at DESC, kind DESC, id DESC) WHERE timeline_kind IS NOT NULL;
CREATE INDEX events_intent_ix  ON events (user_id, intent_id) WHERE intent_id IS NOT NULL;
CREATE INDEX events_views_ix   ON events (repo_id, user_id, occurred_at DESC) WHERE kind = 'view_summary';
CREATE TABLE sync_gaps (device_id BIGINT REFERENCES devices, repo_id BIGINT REFERENCES repos,
  count BIGINT NOT NULL, since BIGINT NOT NULL, reported_at BIGINT NOT NULL);

CREATE TABLE audit_log (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, at BIGINT NOT NULL,
  actor_user_id BIGINT REFERENCES users, action TEXT NOT NULL, target_type TEXT, target_id TEXT,
  ip TEXT, user_agent TEXT, detail JSONB NOT NULL DEFAULT '{}');
CREATE INDEX audit_at_ix ON audit_log (at DESC, id DESC);
CREATE INDEX audit_actor_ix ON audit_log (actor_user_id, at DESC, id DESC);
CREATE TABLE audit_rejection_seen (device_id BIGINT, hour BIGINT, PRIMARY KEY (device_id, hour));
CREATE FUNCTION audit_log_immutable() RETURNS trigger LANGUAGE plpgsql AS
  $$ BEGIN RAISE EXCEPTION 'audit_log is append-only'; END $$;
CREATE TRIGGER audit_log_no_update_delete BEFORE UPDATE OR DELETE ON audit_log
  FOR EACH ROW EXECUTE FUNCTION audit_log_immutable();
CREATE TRIGGER audit_log_no_truncate BEFORE TRUNCATE ON audit_log
  FOR EACH STATEMENT EXECUTE FUNCTION audit_log_immutable();
REVOKE UPDATE, DELETE, TRUNCATE ON audit_log FROM PUBLIC;

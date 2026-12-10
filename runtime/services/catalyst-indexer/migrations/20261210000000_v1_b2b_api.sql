-- V1 B2B API tables: out-of-line program ELF artifacts, epoch feature cache,
-- tenant API keys, continuous drift monitors, and durable webhook alert queue.

CREATE TABLE program_artifacts (
    sha256 TEXT PRIMARY KEY NOT NULL,
    program_id TEXT NOT NULL,
    programdata_address TEXT NOT NULL,
    deployment_slot INTEGER NOT NULL,
    elf BLOB NOT NULL
);

CREATE TABLE epoch_features (
    cluster TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    observed_slot INTEGER NOT NULL,
    active_json TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    PRIMARY KEY(cluster, epoch)
);

CREATE TABLE api_keys (
    key_hash TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    tier TEXT NOT NULL,
    rpm_limit INTEGER NOT NULL CHECK(rpm_limit > 0),
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
);
CREATE INDEX api_keys_tenant ON api_keys(tenant_id);

CREATE TABLE monitors (
    id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    cluster TEXT NOT NULL,
    address TEXT NOT NULL,
    protocols_json TEXT NOT NULL,
    webhook_url TEXT NOT NULL,
    webhook_secret TEXT NOT NULL,
    poll_interval_s INTEGER NOT NULL CHECK(poll_interval_s > 0),
    last_snapshot_id TEXT,
    last_slot INTEGER,
    active INTEGER NOT NULL DEFAULT 1 CHECK(active IN (0, 1))
);
CREATE INDEX monitors_tenant_active ON monitors(tenant_id, active);

CREATE TABLE monitor_alerts (
    id TEXT PRIMARY KEY NOT NULL,
    monitor_id TEXT NOT NULL REFERENCES monitors(id),
    kind TEXT NOT NULL,
    before_snapshot_id TEXT,
    after_snapshot_id TEXT,
    payload_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    delivered_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0)
);
CREATE INDEX monitor_alerts_monitor_created ON monitor_alerts(monitor_id, created_at DESC);
CREATE INDEX monitor_alerts_pending ON monitor_alerts(delivered_at, attempts);

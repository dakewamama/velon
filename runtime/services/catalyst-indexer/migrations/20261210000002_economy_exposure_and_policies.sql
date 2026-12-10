CREATE TABLE IF NOT EXISTS token_market_cache (
    mint TEXT PRIMARY KEY,
    symbol TEXT,
    name TEXT,
    decimals INTEGER,
    price_usd REAL,
    fdv_usd REAL,
    market_cap_usd REAL,
    total_reserve_usd REAL,
    volume_24h_usd REAL,
    price_change_24h_pct REAL,
    coingecko_coin_id TEXT,
    launchpad_graduated INTEGER,
    gt_score REAL,
    source TEXT,
    fetched_at INTEGER NOT NULL
);

ALTER TABLE monitors ADD COLUMN max_total_usd_exposure REAL;
ALTER TABLE monitors ADD COLUMN max_single_grant_usd REAL;
ALTER TABLE monitors ADD COLUMN alert_on_24h_spike_pct REAL;
ALTER TABLE monitors ADD COLUMN active_breaches_json TEXT NOT NULL DEFAULT '{}';

CREATE TABLE IF NOT EXISTS x402_receipts (
    tx_sig TEXT PRIMARY KEY,
    payer TEXT NOT NULL,
    recipient TEXT NOT NULL,
    mint TEXT NOT NULL,
    amount_atomic TEXT NOT NULL,
    route TEXT NOT NULL,
    network TEXT NOT NULL,
    settled_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_x402_receipts_payer ON x402_receipts (payer, settled_at DESC);

CREATE INDEX IF NOT EXISTS idx_ledger_cycle
    ON ledger_entries(cycle_id);

CREATE INDEX IF NOT EXISTS idx_users_username
    ON users(LOWER(username));

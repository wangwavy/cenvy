CREATE INDEX IF NOT EXISTS idx_ledger_member
    ON ledger_entries(member_user_id, plan_id);

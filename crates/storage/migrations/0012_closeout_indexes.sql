-- Covering index for OWING_MEMBERS and per-plan member balance aggregation without TEMP B-TREE.
CREATE INDEX IF NOT EXISTS idx_ledger_plan_member_amt
    ON ledger_entries(plan_id, member_user_id, kind, amount_cents);

-- Supports retention pruning in purge_expired without full-scanning reminder_logs.
CREATE INDEX IF NOT EXISTS idx_reminder_logs_sent
    ON reminder_logs(sent_at);

-- Supports chat-scoped outbox updates during move_plan, migrate_chat, and forget_user.
CREATE INDEX IF NOT EXISTS idx_outbox_chat_status
    ON outbox_messages(chat_id, status);

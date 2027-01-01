CREATE TABLE IF NOT EXISTS activity_logs (
    id TEXT PRIMARY KEY,
    plan_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    actor_user_id TEXT,
    target_user_id TEXT,
    amount_cents INTEGER,
    detail TEXT,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_activity_logs_plan_time
    ON activity_logs(plan_id, created_at DESC);

-- Hot-path indexes for group_presence lookups/pruning, member claim erasure, and latest cycle due_date.
CREATE INDEX IF NOT EXISTS idx_group_presence_user
    ON group_presence(user_id);

CREATE INDEX IF NOT EXISTS idx_group_presence_checked
    ON group_presence(checked_at);

CREATE INDEX IF NOT EXISTS idx_claims_member
    ON payment_claims(member_user_id);

CREATE INDEX IF NOT EXISTS idx_billing_cycles_plan_due
    ON billing_cycles(plan_id, due_date DESC);

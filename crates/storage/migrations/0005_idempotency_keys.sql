CREATE TABLE IF NOT EXISTS idempotency_keys (
    key TEXT PRIMARY KEY,
    expires_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_idempotency_keys_expires
    ON idempotency_keys(expires_at);

UPDATE outbox_messages
SET payload_json = ''
WHERE status IN ('sent', 'failed')
  AND payload_json != ''
  AND COALESCE(last_error, '') != 'stopped while sending';

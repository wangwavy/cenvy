CREATE TABLE IF NOT EXISTS group_presence (
    chat_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    in_group INTEGER CHECK(in_group IN (0,1)),
    checked_at TEXT NOT NULL,
    PRIMARY KEY (chat_id, user_id)
);

#!/usr/bin/env python3
"""Export a local cenvy.db SQLite file into the JSON snapshot accepted by POST /admin/import."""

import json
import os
import sqlite3
import sys
from pathlib import Path

TABLES = [
    "users",
    "plans",
    "plan_members",
    "billing_cycles",
    "ledger_entries",
    "payment_claims",
    "reminder_logs",
    "outbox_messages",
    "setup_sessions",
    "activity_logs",
    "group_presence",
    "idempotency_keys",
]


def write_private_text(path: Path, text: str) -> None:
    if os.name == "posix":
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            os.fchmod(fd, 0o600)
        except OSError:
            pass
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
    else:
        path.write_text(text, encoding="utf-8")


def main() -> int:
    if len(sys.argv) < 2 or len(sys.argv) > 3:
        print("usage: export_db.py <path/to/cenvy.db> [out.json]", file=sys.stderr)
        return 2

    db_path = Path(sys.argv[1])
    if not db_path.is_file():
        print(f"error: database not found: {db_path}", file=sys.stderr)
        return 1

    uri = f"{db_path.resolve().as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, isolation_level=None)
    try:
        conn.execute("BEGIN DEFERRED")
        existing = {
            row[0]
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")
        }
        snapshot = {"tables": {}}
        for table in TABLES:
            if table not in existing:
                continue
            cur = conn.execute(f'SELECT * FROM "{table}"')
            cols = [desc[0] for desc in cur.description]
            rows = [list(row) for row in cur.fetchall()]
            snapshot["tables"][table] = {"columns": cols, "rows": rows}
        conn.execute("ROLLBACK")
    finally:
        conn.close()

    payload = json.dumps(snapshot, ensure_ascii=False)
    if len(sys.argv) == 3:
        write_private_text(Path(sys.argv[2]), payload)
    else:
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8")
        sys.stdout.write(payload)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

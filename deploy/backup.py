"""Publish an integrity-checked backup, keeping seven daily snapshots on this host."""
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
import os
import sqlite3

os.umask(0o077)
root = Path("backups")
root.mkdir(exist_ok=True, mode=0o700)
today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
partial = root / ".snapshot.tmp"
partial.unlink(missing_ok=True)
with closing(sqlite3.connect("file:drel-video.sqlite3?mode=ro", uri=True)) as src:
    with closing(sqlite3.connect(partial)) as dest:
        src.backup(dest, pages=128)
        if dest.execute("PRAGMA integrity_check").fetchone()[0] != "ok":
            raise RuntimeError("SQLite integrity check failed")
partial.replace(root / f"drel-{today}.sqlite3")
for old in sorted(root.glob("drel-????-??-??.sqlite3"))[:-7]:
    old.unlink()

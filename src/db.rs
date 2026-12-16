//! Local copy of the Telegram Serverless schema. Identifiers in SQL below
//! come exclusively from this module, never from a snapshot.
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, TransactionBehavior, params_from_iter, types::Value as SqlValue};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::Duration,
};

struct Table {
    name: &'static str,
    columns: &'static [(&'static str, &'static str)],
}

const ID: &str = "INTEGER PRIMARY KEY";
const AUTO: &str = "INTEGER PRIMARY KEY AUTOINCREMENT";
const INT: &str = "INTEGER NOT NULL";
const ZERO: &str = "INTEGER NOT NULL DEFAULT 0";
const TEXT: &str = "TEXT NOT NULL";
const EMPTY: &str = "TEXT NOT NULL DEFAULT ''";
const KEY: &str = "TEXT PRIMARY KEY NOT NULL";

const TABLES: &[Table] = &[
    Table {
        name: "users",
        columns: &[
            ("id", ID),
            ("ai", "INTEGER NOT NULL DEFAULT 1"),
            ("downloads", ZERO),
            ("name", EMPTY),
            ("uname", EMPTY),
            ("banned", ZERO),
            ("created", ZERO),
            ("last", ZERO),
        ],
    },
    Table {
        name: "events",
        columns: &[
            ("id", AUTO),
            ("user_id", INT),
            ("platform", TEXT),
            ("kind", TEXT),
            ("at", INT),
        ],
    },
    Table {
        name: "emoji_cache",
        columns: &[("slot", KEY), ("emoji_id", TEXT), ("updated_at", INT)],
    },
    Table {
        name: "settings",
        columns: &[("key", KEY), ("value", TEXT)],
    },
    Table {
        name: "links",
        columns: &[("id", AUTO), ("url", TEXT)],
    },
    Table {
        name: "state",
        columns: &[("user_id", ID), ("kind", TEXT), ("at", INT)],
    },
    Table {
        name: "feedback",
        columns: &[
            ("id", AUTO),
            ("user_id", INT),
            ("kind", TEXT),
            ("at", INT),
            ("num", ZERO),
            ("status", "TEXT NOT NULL DEFAULT 'new'"),
            ("body", EMPTY),
            ("name", EMPTY),
            ("uname", EMPTY),
        ],
    },
    Table {
        name: "fbmsgs",
        columns: &[
            ("id", AUTO),
            ("chat_id", INT),
            ("msg_id", INT),
            ("fid", INT),
        ],
    },
    Table {
        name: "media_cache",
        columns: &[("url", KEY), ("file_id", TEXT), ("at", INT)],
    },
    Table {
        name: "rate",
        columns: &[("key", KEY), ("hits", "TEXT NOT NULL DEFAULT '[]'")],
    },
];

// Locks describe jobs in a different process and must never be imported.
const RUNNING: Table = Table {
    name: "running",
    columns: &[
        ("user_id", ID),
        ("token", TEXT),
        ("chat_id", ZERO),
        ("msg_id", ZERO),
        ("busy_msg", ZERO),
        ("label", EMPTY),
        ("at", ZERO),
    ],
};

pub fn open(path: &Path) -> Result<Connection> {
    if path != Path::new(":memory:") {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        // SQLite derives WAL/SHM permissions from the database file.
        #[cfg(unix)]
        {
            use std::{fs::OpenOptions, io::ErrorKind, os::unix::fs::OpenOptionsExt};
            if let Err(e) = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                && e.kind() != ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
    }
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    ensure!(
        mode == "wal" || (mode == "memory" && path == Path::new(":memory:")),
        "SQLite не включил WAL"
    );
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
    let tx = conn.transaction()?;
    for table in TABLES.iter().chain([&RUNNING]) {
        let definitions = table
            .columns
            .iter()
            .map(|(name, ty)| format!("{name} {ty}"))
            .collect::<Vec<_>>()
            .join(", ");
        tx.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {} ({definitions});",
            table.name
        ))?;
    }
    tx.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_feedback_num ON feedback(num);
        CREATE INDEX IF NOT EXISTS idx_feedback_user_at ON feedback(user_id, at);
        CREATE INDEX IF NOT EXISTS idx_fbmsgs_chat_msg ON fbmsgs(chat_id, msg_id);
        CREATE INDEX IF NOT EXISTS idx_events_user_at ON events(user_id, at);
        CREATE INDEX IF NOT EXISTS idx_events_at ON events(at);
        CREATE INDEX IF NOT EXISTS idx_users_last ON users(last);
        CREATE INDEX IF NOT EXISTS idx_links_url ON links(url);
        CREATE INDEX IF NOT EXISTS idx_running_at ON running(at);
    ",
    )?;
    tx.commit()?;
    Ok(conn)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    counts: BTreeMap<String, u64>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Record {
    Page {
        table: String,
        rows: Vec<Map<String, Value>>,
    },
    End {
        complete: bool,
    },
}

// Limit memory to a single page. Do not include parse errors in diagnostics:
// serde can otherwise quote users' data in its error messages.
fn next_line(input: &mut impl BufRead, buf: &mut Vec<u8>) -> Result<bool> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    buf.clear();
    let n = input.take(LIMIT + 1).read_until(b'\n', buf)?;
    ensure!(n as u64 <= LIMIT, "Слишком большая страница выгрузки");
    Ok(n != 0)
}

fn insert_page(conn: &Connection, table: &Table, rows: Vec<Map<String, Value>>) -> Result<()> {
    let names = table
        .columns
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let params = vec!["?"; table.columns.len()].join(", ");
    let mut statement = conn.prepare_cached(&format!(
        "INSERT INTO {} ({names}) VALUES ({params})",
        table.name
    ))?;
    for mut row in rows {
        ensure!(
            row.len() == table.columns.len(),
            "Неверный набор столбцов в {}",
            table.name
        );
        let mut values = Vec::with_capacity(row.len());
        for &(name, ty) in table.columns {
            let value = match row.remove(name) {
                Some(Value::String(s)) if ty.starts_with("TEXT") => SqlValue::Text(s),
                Some(Value::Number(n)) if ty.starts_with("INTEGER") && n.is_i64() => {
                    SqlValue::Integer(n.as_i64().unwrap())
                }
                _ => bail!("Нет столбца {}.{name} или неверный тип", table.name),
            };
            values.push(value);
        }
        statement.execute(params_from_iter(values))?;
    }
    Ok(())
}

/// Restore an export from scripts/export.mjs into an empty database. A
/// truncated file, changed schema, duplicate key or count mismatch rolls the
/// entire operation back. Never replace or merge with an existing dataset.
pub fn import(conn: &mut Connection, path: &Path) -> Result<()> {
    let mut input = BufReader::new(File::open(path).context("Не удалось открыть выгрузку")?);
    let mut buf = Vec::new();
    ensure!(next_line(&mut input, &mut buf)?, "Выгрузка пуста");
    let header = serde_json::from_slice::<Header>(&buf)
        .ok()
        .context("Неверный заголовок выгрузки")?;
    ensure!(header.version == 1, "Неизвестная версия выгрузки");
    let mut remaining = header.counts;
    ensure!(
        remaining.len() == TABLES.len() && TABLES.iter().all(|t| remaining.contains_key(t.name)),
        "Неверный список таблиц в выгрузке"
    );
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for table in TABLES.iter().chain([&RUNNING]) {
        let sql = format!("SELECT EXISTS (SELECT 1 FROM {})", table.name);
        let populated: bool = tx.query_row(&sql, [], |row| row.get(0))?;
        ensure!(
            !populated,
            "Импорт возможен только в пустую базу. Данные не изменены."
        );
    }
    let mut line = 1u64;
    loop {
        line += 1;
        ensure!(next_line(&mut input, &mut buf)?, "Выгрузка оборвана");
        let record = serde_json::from_slice::<Record>(&buf)
            .ok()
            .with_context(|| format!("Неверная запись в строке {line}"))?;
        match record {
            Record::Page { table, rows } => {
                let spec = TABLES
                    .iter()
                    .find(|t| t.name == table)
                    .context("Неизвестная таблица")?;
                let count = remaining
                    .get_mut(spec.name)
                    .context("Нет счётчика таблицы")?;
                ensure!(
                    !rows.is_empty() && rows.len() as u64 <= *count,
                    "Неверный размер страницы {}",
                    spec.name
                );
                *count -= rows.len() as u64;
                insert_page(&tx, spec, rows)
                    .with_context(|| format!("Ошибка импорта в строке {line}"))?;
            }
            Record::End { complete } => {
                ensure!(
                    complete && !next_line(&mut input, &mut buf)?,
                    "Неверное окончание выгрузки"
                );
                break;
            }
        }
    }
    ensure!(
        remaining.values().all(|&n| n == 0),
        "Количество строк отличается от выгрузки"
    );
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use tempfile::{NamedTempFile, tempdir};

    fn snapshot(records: &[Value]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        let mut counts: BTreeMap<_, usize> = TABLES.iter().map(|t| (t.name, 0)).collect();
        for row in records {
            if let Some(name) = row["table"].as_str()
                && let Some(n) = counts.get_mut(name)
            {
                *n += row["rows"].as_array().unwrap().len();
            }
        }
        writeln!(file, "{}", json!({"version":1,"counts":counts})).unwrap();
        for row in records {
            writeln!(file, "{row}").unwrap();
        }
        file
    }

    fn count(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn file_permissions_wal_and_persistent_defaults() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("data/test.sqlite3");
        let conn = open(&path)?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        assert_eq!(mode, "wal");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        conn.execute("INSERT INTO users (id) VALUES (9)", [])?;
        drop(conn);
        let conn = open(&path)?;
        let defaults: (i64, i64, String) =
            conn.query_row("SELECT ai, downloads, name FROM users", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        assert_eq!(defaults, (1, 0, String::new()));
        Ok(())
    }

    #[test]
    fn restores_all_tables_and_refuses_overwrite() -> Result<()> {
        let mut conn = open(Path::new(":memory:"))?;
        let mut records = Vec::new();
        for table in TABLES {
            let row = table
                .columns
                .iter()
                .map(|&(name, ty)| {
                    let v = if ty.starts_with("INTEGER") {
                        json!(7)
                    } else {
                        json!("строка\n'single quote' 🌧")
                    };
                    (name.to_owned(), v)
                })
                .collect::<Map<_, _>>();
            records.push(json!({"table":table.name,"rows":[row]}));
        }
        records.push(json!({"complete":true}));
        let file = snapshot(&records);
        import(&mut conn, file.path())?;
        for table in TABLES {
            assert_eq!(count(&conn, table.name), 1);
        }
        assert_eq!(count(&conn, "running"), 0);
        let url: String = conn.query_row("SELECT url FROM links", [], |r| r.get(0))?;
        assert_eq!(url, "строка\n'single quote' 🌧");
        conn.execute("INSERT INTO links (url) VALUES ('next')", [])?;
        assert_eq!(conn.last_insert_rowid(), 8);
        assert!(import(&mut conn, file.path()).is_err());
        assert_eq!(count(&conn, "links"), 2);
        Ok(())
    }

    #[test]
    fn rejects_corruption_and_rolls_back_earlier_pages() -> Result<()> {
        let mut conn = open(Path::new(":memory:"))?;
        let first = json!({"table":"links","rows":[{"id":10,"url":"one"}]});
        let end = json!({"complete":true});
        for tail in [
            vec![],
            vec![json!({"complete":false})],
            vec![end.clone(), end.clone()],
            vec![json!({"table":"running","rows":[{}]}), end.clone()],
            vec![
                json!({"table":"links","rows":[{"id":10,"url":"duplicate"}]}),
                end.clone(),
            ],
            vec![
                json!({"table":"links","rows":[{"id":11,"url":"two","other":1}]}),
                end.clone(),
            ],
            vec![
                json!({"table":"links","rows":[{"id":11,"other":"two"}]}),
                end.clone(),
            ],
            vec![
                json!({"table":"links","rows":[{"id":"11","url":"two"}]}),
                end.clone(),
            ],
            vec![
                json!({"table":"links","rows":[{"id":null,"url":"two"}]}),
                end.clone(),
            ],
            vec![
                json!({"table":"settings; DROP TABLE users","rows":[{}]}),
                end.clone(),
            ],
        ] {
            let mut rows = vec![first.clone()];
            rows.extend(tail);
            let file = snapshot(&rows);
            assert!(import(&mut conn, file.path()).is_err());
            assert_eq!(count(&conn, "links"), 0);
        }
        Ok(())
    }
}

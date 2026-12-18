//! Read a bounded set of matching gift wraps from the standard SQLite indexes.

use crate::error::{Error, Result};
use crate::repo::sqlite::{SqlitePool, DB_FILE};
use crate::repo::sqlite_migration::DB_VERSION;
use crate::repo::{CATCHUP_EVENT_LIMIT, CATCHUP_GROUP_SIZE};
use crate::utils::unix_time;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params_from_iter, Connection, OpenFlags, ToSql};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

const BUSY_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const PROGRESS_INTERVAL: i32 = 1_000;
const MAX_PROGRESS_CALLBACKS: usize = 2_048;

pub(crate) fn open_readers(db_dir: &Path, max_readers: u32) -> Result<SqlitePool> {
    let manager = SqliteConnectionManager::file(db_dir.join(DB_FILE))
        .with_flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_init({
            let db_dir = db_dir.to_path_buf();
            move |conn| {
                // Let SQLite open these files. Closing our own -shm descriptor
                // could release POSIX locks held by the other reader connections.
                for suffix in ["-wal", "-shm"] {
                    let path = db_dir.join(format!("{DB_FILE}{suffix}"));
                    if !fs::metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
                        return Err(rusqlite::Error::InvalidPath(path));
                    }
                }
                conn.busy_timeout(BUSY_TIMEOUT)?;
                conn.execute_batch(
                    "PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -2048;",
                )?;
                validate_schema(conn)
            }
        });
    SqlitePool::builder()
        .max_size(max_readers)
        .connection_timeout(Duration::from_secs(2))
        .build(manager)
        .map_err(|error| Error::CustomError(format!("open live SQLite WAL readers: {error}")))
}

fn validate_schema(conn: &Connection) -> rusqlite::Result<()> {
    let journal: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    let version: usize = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if journal != "wal" || version != DB_VERSION {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
            Some(format!(
                "catch-up requires journal_mode=wal and schema v{DB_VERSION}, found {journal} and v{version}"
            )),
        ));
    }
    let mut index = conn.prepare("PRAGMA index_info(tag_covering_index)")?;
    let columns = index
        .query_map([], |row| row.get::<_, String>(2))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if columns != ["name", "kind", "value", "created_at", "event_id"] {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISMATCH),
            Some("catch-up requires the standard tag_covering_index".into()),
        ));
    }
    conn.prepare_cached(&group_query(1))?;
    Ok(())
}

pub(crate) fn read_group(
    conn: &mut Connection,
    addresses: &[String],
    since: u64,
    limit: usize,
    byte_limit: usize,
    deadline: Instant,
    events: &Sender<Option<String>>,
) -> Result<()> {
    if !(1..=CATCHUP_GROUP_SIZE).contains(&addresses.len())
        || !(1..=CATCHUP_EVENT_LIMIT + 1).contains(&limit)
    {
        return Err(Error::CustomError("invalid catch-up group bounds".into()));
    }
    // SQLite event timestamps are signed integers, so this window is empty.
    let Ok(since) = i64::try_from(since) else {
        return Ok(());
    };
    let cancellation = events.clone();
    let mut callbacks = 0;
    conn.progress_handler(
        PROGRESS_INTERVAL,
        Some(move || {
            callbacks += 1;
            callbacks > MAX_PROGRESS_CALLBACKS
                || cancellation.is_closed()
                || Instant::now() >= deadline
        }),
    );
    let result = stream_batch(conn, addresses, since, limit, byte_limit, deadline, events);
    conn.progress_handler(0, None::<fn() -> bool>);
    result
}

fn stream_batch(
    conn: &Connection,
    addresses: &[String],
    since: i64,
    limit: usize,
    mut bytes_left: usize,
    deadline: Instant,
    events: &Sender<Option<String>>,
) -> Result<()> {
    let started = Instant::now();
    let query = group_query(addresses.len());
    let now = i64::try_from(unix_time()).unwrap_or(i64::MAX);
    let bounds = [&since as &dyn ToSql, &now, &limit, &MAX_EVENT_BYTES];
    let params = bounds
        .into_iter()
        .chain(addresses.iter().map(|address| address as &dyn ToSql));
    let mut statement = conn.prepare_cached(&query)?;
    let mut rows = statement.query(params_from_iter(params))?;
    let mut first = true;
    while let Some(row) = rows.next()? {
        if Instant::now() >= deadline {
            return Err(Error::CustomError("catch-up query deadline elapsed".into()));
        }
        if first {
            first = false;
            tracing::debug!(
                target: "nostr_rs_relay::catchup",
                stage = "sqlite_first_row",
                query_us = started.elapsed().as_micros() as u64,
                "first catch-up row ready"
            );
        }
        let event = row
            .get::<_, Option<String>>(0)?
            .filter(|raw| raw.len() <= bytes_left);
        if let Some(raw) = &event {
            bytes_left -= raw.len();
        }
        let oversized = event.is_none();
        match events.try_send(event) {
            Ok(()) if !oversized => {}
            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                return Err(Error::CustomError("catch-up row buffer exhausted".into()));
            }
        }
    }
    if first {
        tracing::debug!(
            target: "nostr_rs_relay::catchup",
            stage = "sqlite_empty_group",
            query_us = started.elapsed().as_micros() as u64,
            "catch-up address group had no rows"
        );
    }
    Ok(())
}

fn group_query(address_count: usize) -> String {
    let values = (0..address_count)
        .map(|index| format!("({index}, ?{})", index + 5))
        .collect::<Vec<_>>()
        .join(",");
    // Sort and deduplicate metadata before reading serialized payloads. The
    // covering index constrains each probe to a requested address and range.
    format!(
        "WITH wanted(ordinal, recipient) AS (VALUES {values}),
              ordered AS MATERIALIZED (
                  SELECT DISTINCT wanted.ordinal, e.id, e.created_at, e.event_hash
                  FROM wanted
                  CROSS JOIN tag t INDEXED BY tag_covering_index ON t.value = wanted.recipient
                  CROSS JOIN event e ON e.id = t.event_id
                  WHERE t.name = 'p' AND t.kind = 1059 AND t.created_at >= ?1
                    AND e.kind = 1059 AND e.created_at >= ?1 AND e.hidden != TRUE
                    AND (e.expires_at IS NULL OR e.expires_at > ?2)
                  ORDER BY wanted.ordinal, e.created_at, e.event_hash
                  LIMIT ?3
              )
         SELECT CASE WHEN length(CAST(e.content AS BLOB)) <= ?4 THEN e.content END
         FROM ordered CROSS JOIN event e ON e.id = ordered.id
         ORDER BY ordered.ordinal, ordered.created_at, ordered.event_hash"
    )
}

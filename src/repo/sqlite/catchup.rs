//! Read a bounded set of matching gift wraps from the standard SQLite indexes.

use crate::error::{Error, Result};
use crate::repo::{CATCHUP_EVENT_LIMIT, CATCHUP_GROUP_SIZE};
use crate::utils::unix_time;
use rusqlite::{params_from_iter, Connection, ToSql};
use std::time::Instant;
use tokio::sync::mpsc::Sender;

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const PROGRESS_INTERVAL: i32 = 1_000;
const MAX_PROGRESS_CALLBACKS: usize = 2_048;

pub(super) fn read_group(
    conn: &mut Connection,
    addresses: &[String],
    since: u64,
    limit: usize,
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
    let result = stream_batch(conn, addresses, since, limit, events);
    conn.progress_handler(0, None::<fn() -> bool>);
    result
}

fn stream_batch(
    conn: &Connection,
    addresses: &[String],
    since: i64,
    limit: usize,
    events: &Sender<Option<String>>,
) -> Result<()> {
    let started = Instant::now();
    let values = addresses
        .iter()
        .enumerate()
        .map(|(index, _)| format!("({index}, ?{})", index + 5))
        .collect::<Vec<_>>()
        .join(",");
    // Sort and deduplicate metadata before reading serialized payloads. The
    // covering index constrains each probe to a requested address and range.
    let query = format!(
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
    );
    let now = i64::try_from(unix_time()).unwrap_or(i64::MAX);
    let bounds = [&since as &dyn ToSql, &now, &limit, &MAX_EVENT_BYTES];
    let params = bounds
        .into_iter()
        .chain(addresses.iter().map(|address| address as &dyn ToSql));
    let mut statement = conn.prepare_cached(&query)?;
    let mut rows = statement.query(params_from_iter(params))?;
    let mut first = true;
    while let Some(row) = rows.next()? {
        if first {
            first = false;
            tracing::debug!(
                target: "nostr_rs_relay::catchup",
                stage = "sqlite_first_row",
                query_us = started.elapsed().as_micros() as u64,
                "first catch-up row ready"
            );
        }
        let event: Option<String> = row.get(0)?;
        let oversized = event.is_none();
        if events.blocking_send(event).is_err() || oversized {
            return Ok(());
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

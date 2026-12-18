//! Local SQLite catch-up over bounded NDJSON responses.

use crate::config::Settings;
use crate::repo::{NostrRepo, CATCHUP_EVENT_LIMIT, CATCHUP_GROUP_SIZE};
use ciborium::value::Value;
use hyper::body::HttpBody;
use hyper::{header, Body, Method, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::future::poll_fn;
use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Semaphore};
use tokio::time::timeout;
use tracing::Instrument;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_ADDRESSES: usize = 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
static READS: Semaphore = Semaphore::const_new(4);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatchupRequest {
    p32: Value,
    since: u64,
}

impl CatchupRequest {
    fn addresses(self) -> Option<Vec<String>> {
        let bytes = self.p32.into_bytes().ok()?;
        let mut chunks = bytes.chunks_exact(32);
        if bytes.is_empty() || !chunks.remainder().is_empty() || chunks.len() > MAX_ADDRESSES {
            return None;
        }
        let mut seen = HashSet::with_capacity(chunks.len());
        let mut addresses = Vec::with_capacity(chunks.len());
        for address in chunks.by_ref() {
            if !seen.insert(address) {
                return None;
            }
            addresses.push(hex::encode(address));
        }
        Some(addresses)
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Event { event: serde_json::Value },
    End { truncated: bool },
}

pub(crate) async fn handle(
    request: Request<Body>,
    repo: Arc<dyn NostrRepo>,
    settings: &Settings,
    remote_addr: SocketAddr,
) -> Response<Body> {
    let started = Instant::now();
    if !settings.catchup.enabled
        || settings.database.engine != "sqlite"
        || settings.database.max_conn < 2
        || !remote_addr.ip().is_loopback()
        || !format!(
            "{}:{}",
            settings.network.address.trim(),
            settings.network.port
        )
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
    {
        return failure(StatusCode::NOT_FOUND);
    }
    if request.method() != Method::POST {
        let mut response = failure(StatusCode::METHOD_NOT_ALLOWED);
        response
            .headers_mut()
            .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
        return response;
    }
    // This local HTTP endpoint has no NIP-42 or payment credential flow.
    if settings.authorization.nip42_dms
        || settings.limits.auth_required == Some(true)
        || settings.limits.payment_required == Some(true)
        || settings.pay_to_relay.enabled
    {
        return failure(StatusCode::FORBIDDEN);
    }
    if request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        != Some("application/cbor")
        || request.headers().contains_key(header::CONTENT_ENCODING)
    {
        return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let Ok(permit) = READS.try_acquire() else {
        tracing::debug!(
            stage = "admission",
            admitted = false,
            "catch-up reader capacity"
        );
        return failure(StatusCode::TOO_MANY_REQUESTS);
    };
    let admitted = Instant::now();
    let fixture_trace = request
        .headers()
        .get("x-keychat-test-trace")
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.len() == 36)
        .and_then(|value| uuid::Uuid::parse_str(value).ok());
    let request = match timeout(REQUEST_TIMEOUT, read_request(request.into_body())).await {
        Ok(Ok(request)) => request,
        Ok(Err(status)) => return failure(status),
        Err(_) => return failure(StatusCode::REQUEST_TIMEOUT),
    };
    let since = request.since;
    let Some(addresses) = request.addresses() else {
        return failure(StatusCode::BAD_REQUEST);
    };
    let span = tracing::debug_span!(
        "local_catchup",
        request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
        fixture_trace = tracing::field::Empty
    );
    if let Some(trace) = fixture_trace {
        span.record("fixture_trace", tracing::field::display(trace));
    }
    span.in_scope(|| {
        tracing::debug!(
            stage = "request_parsed",
            addresses = addresses.len(),
            admission_us = admitted.duration_since(started).as_micros() as u64,
            parse_us = admitted.elapsed().as_micros() as u64,
            "catch-up request admitted and parsed"
        );
    });
    let (mut sender, body) = Body::channel();
    tokio::spawn(
        async move {
            let _permit = permit;
            if !matches!(
                timeout(
                    STREAM_TIMEOUT,
                    stream_events(repo, &addresses, since, started, &mut sender)
                )
                .await,
                Ok(Ok(()))
            ) {
                // An interrupted stream has no successful end record.
                sender.abort();
            }
        }
        .instrument(span),
    );
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("static catch-up response headers")
}

async fn read_request(mut body: Body) -> Result<CatchupRequest, StatusCode> {
    if body.size_hint().lower() > MAX_REQUEST_BYTES as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let mut data = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        if chunk.len() > MAX_REQUEST_BYTES - data.len() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        data.extend_from_slice(&chunk);
    }
    let mut input = Cursor::new(data.as_slice());
    let request = ciborium::from_reader(&mut input).map_err(|_| StatusCode::BAD_REQUEST)?;
    if input.position() != data.len() as u64 {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(request)
}

async fn stream_events(
    repo: Arc<dyn NostrRepo>,
    addresses: &[String],
    since: u64,
    started: Instant,
    sender: &mut hyper::body::Sender,
) -> Result<(), ()> {
    let deadline = Instant::now() + STREAM_TIMEOUT;
    let mut remaining = CATCHUP_EVENT_LIMIT;
    // The complete response, including its terminal record, fits the client cap.
    let end_bytes = encode(Record::End { truncated: false })?.len();
    let mut bytes_left = MAX_RESPONSE_BYTES - end_bytes;
    for (index, group) in addresses.chunks(CATCHUP_GROUP_SIZE).enumerate() {
        poll_fn(|context| sender.poll_ready(context))
            .await
            .map_err(|_| ())?;
        let (events, mut rows) = mpsc::channel(2);
        let repo = repo.clone();
        let group = group.to_vec();
        // Read one extra row so an exact fit can still finish untruncated.
        let span = tracing::debug_span!("address_group", index);
        let read = tokio::spawn(
            async move {
                repo.query_catchup_group(group, since, remaining + 1, deadline, events)
                    .await
            }
            .instrument(span),
        );
        while let Some(row) = rows.recv().await {
            if let Some(raw) = row.filter(|_| remaining > 0) {
                let event = serde_json::from_str(&raw).map_err(|_| ())?;
                let line = encode(Record::Event { event })?;
                if line.len() <= bytes_left {
                    bytes_left -= line.len();
                    remaining -= 1;
                    sender.send_data(line.into()).await.map_err(|_| ())?;
                    if remaining == CATCHUP_EVENT_LIMIT - 1 {
                        tracing::debug!(
                            stage = "first_event_handoff",
                            elapsed_us = started.elapsed().as_micros() as u64,
                            "first catch-up event handed to HTTP body"
                        );
                    }
                    continue;
                }
            }
            drop(rows);
            return send_end(sender, true).await;
        }
        read.await.map_err(|_| ())?.map_err(|_| ())?;
    }
    send_end(sender, false).await
}

async fn send_end(sender: &mut hyper::body::Sender, truncated: bool) -> Result<(), ()> {
    sender
        .send_data(encode(Record::End { truncated })?.into())
        .await
        .map_err(|_| ())
}

fn encode(record: Record) -> Result<Vec<u8>, ()> {
    let mut line = serde_json::to_vec(&record).map_err(|_| ())?;
    line.push(b'\n');
    Ok(line)
}

fn failure(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .expect("static catch-up error headers")
}

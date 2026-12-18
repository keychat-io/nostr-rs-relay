use anyhow::Result;
use futures::SinkExt;
use futures::StreamExt;
use std::thread;
use std::time::Duration;
use tokio_tungstenite::connect_async;
use tracing::info;
mod common;

#[tokio::test]
async fn start_and_stop() -> Result<()> {
    // this will be the common pattern for acquiring a new relay:
    // start a fresh relay, on a port to-be-provided back to us:
    let relay = common::start_relay()?;
    // wait for the relay's webserver to start up and deliver a page:
    common::wait_for_healthy_relay(&relay).await?;
    let port = relay.port;
    // just make sure we can startup and shut down.
    // if we send a shutdown message before the server is listening,
    // we will get a SendError.  Keep sending until someone is
    // listening.
    loop {
        let shutdown_res = relay.shutdown_tx.send(());
        match shutdown_res {
            Ok(()) => {
                break;
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    // wait for relay to shutdown
    let thread_join = relay.handle.join();
    assert!(thread_join.is_ok());
    // assert that port is now available.
    assert!(common::port_is_available(port));
    Ok(())
}

#[tokio::test]
async fn relay_home_page() -> Result<()> {
    // get a relay and wait for startup...
    let relay = common::start_relay()?;
    common::wait_for_healthy_relay(&relay).await?;
    // tell relay to shutdown
    let _res = relay.shutdown_tx.send(());
    Ok(())
}

//#[tokio::test]
// Still inwork
#[allow(dead_code)]
async fn publish_test() -> Result<()> {
    // get a relay and wait for startup
    let relay = common::start_relay()?;
    common::wait_for_healthy_relay(&relay).await?;
    // open a non-secure websocket connection.
    let (mut ws, _res) = connect_async(format!("ws://localhost:{}", relay.port)).await?;
    // send a simple pre-made message
    let simple_event = r#"["EVENT", {"content": "hello world","created_at": 1691239763,
      "id":"f3ce6798d70e358213ebbeba4886bbdfacf1ecfd4f65ee5323ef5f404de32b86",
      "kind": 1,
      "pubkey": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
      "sig": "30ca29e8581eeee75bf838171dec818af5e6de2b74f5337de940f5cc91186534c0b20d6cf7ad1043a2c51dbd60b979447720a471d346322103c83f6cb66e4e98",
      "tags": []}]"#;
    ws.send(simple_event.into()).await?;
    // get response from server, confirm it is an array with first element "OK"
    let event_confirm = ws.next().await;
    ws.close(None).await?;
    info!("event confirmed: {:?}", event_confirm);
    // open a new connection, and wait for some time to get the event.
    let (mut sub_ws, _res) = connect_async(format!("ws://localhost:{}", relay.port)).await?;
    let event_sub = r#"["REQ", "simple", {}]"#;
    sub_ws.send(event_sub.into()).await?;
    // read from subscription
    let _ws_next = sub_ws.next().await;
    let _res = relay.shutdown_tx.send(());
    Ok(())
}

fn catchup_request(
    port: u16,
    p32: ciborium::Value,
    since: u64,
) -> Result<hyper::Request<hyper::Body>> {
    let payload = ciborium::Value::Map(vec![
        (ciborium::Value::Text("p32".into()), p32),
        (
            ciborium::Value::Text("since".into()),
            ciborium::Value::Integer(since.into()),
        ),
    ]);
    let mut bytes = Vec::new();
    ciborium::into_writer(&payload, &mut bytes)?;
    Ok(
        hyper::Request::post(format!("http://127.0.0.1:{port}/v1/catchup"))
            .header("Content-Type", "application/cbor")
            .body(hyper::Body::from(bytes))?,
    )
}

async fn catchup_records(
    client: &hyper::Client<hyper::client::HttpConnector>,
    request: hyper::Request<hyper::Body>,
) -> Result<Vec<serde_json::Value>> {
    let response = client.request(request).await?;
    assert_eq!(response.status(), hyper::StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/x-ndjson");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = hyper::body::to_bytes(response.into_body()).await?;
    Ok(std::str::from_utf8(&body)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn signed_gift_wrap(recipient: &[u8; 32], created_at: u64) -> nostr_rs_relay::event::Event {
    signed_gift_wrap_with_content(recipient, created_at, "local fixture".into())
}

fn signed_gift_wrap_with_content(
    recipient: &[u8; 32],
    created_at: u64,
    content: String,
) -> nostr_rs_relay::event::Event {
    use bitcoin_hashes::{sha256, Hash};
    use nostr_rs_relay::event::Event;
    use secp256k1::{KeyPair, Secp256k1, XOnlyPublicKey};

    let secp = Secp256k1::new();
    let keys = KeyPair::new(&secp, &mut secp256k1::rand::thread_rng());
    let mut event = Event {
        id: String::new(),
        pubkey: XOnlyPublicKey::from_keypair(&keys).to_string(),
        delegated_by: None,
        created_at,
        kind: 1059,
        tags: vec![vec!["p".into(), hex::encode(recipient)]],
        content,
        sig: String::new(),
        tagidx: None,
        cashu: None,
    };
    let digest = sha256::Hash::hash(event.to_canonical().unwrap().as_bytes());
    let message = secp256k1::Message::from_slice(digest.as_ref()).unwrap();
    event.id = digest.to_string();
    event.sig = secp.sign_schnorr(&message, &keys).to_string();
    event
}

async fn publish_local(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    event: &nostr_rs_relay::event::Event,
) -> Result<()> {
    ws.send(serde_json::json!(["EVENT", event]).to_string().into())
        .await?;
    let reply = ws.next().await.expect("EVENT reply")?;
    let result: serde_json::Value = serde_json::from_str(reply.to_text()?)?;
    assert_eq!(result[0], "OK");
    assert_eq!(result[2], true);
    Ok(())
}

async fn start_local_catchup(
    mut settings: nostr_rs_relay::config::Settings,
) -> Result<(common::Relay, tempfile::TempDir)> {
    let directory = tempfile::tempdir()?;
    settings.database.data_directory = directory.path().to_str().unwrap().into();
    let relay = common::start_relay_with(settings)?;
    tokio::time::timeout(
        Duration::from_secs(5),
        common::wait_for_healthy_relay(&relay),
    )
    .await??;
    Ok((relay, directory))
}

struct CatchupProcess {
    child: std::process::Child,
    port: u16,
}

impl Drop for CatchupProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn catchup_command(directory: &tempfile::TempDir, config: &str) -> Result<std::process::Command> {
    let config_path = directory.path().join("catchup.toml");
    std::fs::write(&config_path, config)?;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nostr-rs-relay"));
    command
        .arg("--config")
        .arg(config_path)
        .arg("--db")
        .arg(directory.path())
        .arg("--catchup-only");
    Ok(command)
}

async fn start_catchup_process(directory: &tempfile::TempDir) -> Result<CatchupProcess> {
    use hyper::StatusCode;

    let socket = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = socket.local_addr()?;
    drop(socket);
    let mut service = CatchupProcess {
        child: catchup_command(directory, "")?
            .arg(address.to_string())
            .spawn()?,
        port: address.port(),
    };
    let client = hyper::Client::new();
    let uri: hyper::Uri = format!("http://{address}/v1/catchup").parse()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = service.child.try_wait()? {
                anyhow::bail!("catch-up process exited before binding: {status}");
            }
            if let Ok(response) = client.get(uri.clone()).await {
                assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(service)
}

#[tokio::test]
async fn catchup_streams_request_order_and_inclusive_timestamp_from_v18() -> Result<()> {
    use ciborium::Value;
    use nostr_rs_relay::{config::Settings, utils::unix_time};
    use serde_json::json;

    let (relay, directory) = start_local_catchup(Settings::default()).await?;
    let sidecar = start_catchup_process(&directory).await?;
    let client = hyper::Client::new();
    let port = sidecar.port;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{}", relay.port)).await?;
    let a = [1; 32];
    let b = [65; 32];
    let now = unix_time();
    let cutoff = now - 4;
    let later_a = signed_gift_wrap(&a, now - 2);
    let tie_one = signed_gift_wrap(&a, now - 3);
    let tie_two = signed_gift_wrap(&a, now - 3);
    let earliest_b = signed_gift_wrap(&b, cutoff);
    let too_old = signed_gift_wrap(&a, cutoff - 1);
    let hidden = signed_gift_wrap(&a, cutoff);
    let expired = signed_gift_wrap(&b, cutoff);
    for event in [
        &later_a,
        &tie_two,
        &tie_one,
        &earliest_b,
        &too_old,
        &hidden,
        &expired,
    ] {
        publish_local(&mut ws, event).await?;
    }
    {
        let db = rusqlite::Connection::open(directory.path().join("nostr.db"))?;
        db.execute(
            "UPDATE event SET hidden = TRUE WHERE event_hash = ?",
            [hex::decode(&hidden.id)?],
        )?;
        db.execute(
            "UPDATE event SET expires_at = ? WHERE event_hash = ?",
            rusqlite::params![now - 1, hex::decode(&expired.id)?],
        )?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        assert_eq!(version, 18);
    }

    let p32: Vec<_> = (1..=65).flat_map(|index| [index; 32]).collect();
    let records =
        catchup_records(&client, catchup_request(port, Value::Bytes(p32), cutoff)?).await?;
    let mut ties = [&tie_one.id, &tie_two.id];
    ties.sort();
    assert_eq!(
        records[..4]
            .iter()
            .map(|record| record["event"]["id"].as_str().expect("event ID"))
            .collect::<Vec<_>>(),
        [ties[0], ties[1], &later_a.id, &earliest_b.id]
    );
    assert_eq!(records[4], json!({"type":"end","truncated":false}));

    // An actual SQLite read reaches the last address in the 1024-address request.
    let mut all = (0..1023u16)
        .flat_map(|index| {
            let mut address = [0; 32];
            address[..2].copy_from_slice(&index.to_le_bytes());
            address
        })
        .collect::<Vec<_>>();
    all.extend_from_slice(&b);
    let tail = catchup_records(&client, catchup_request(port, Value::Bytes(all), cutoff)?).await?;
    assert_eq!(tail[0]["event"]["id"], earliest_b.id);
    assert_eq!(tail[1], json!({"type":"end","truncated":false}));
    let future = catchup_records(
        &client,
        catchup_request(port, Value::Bytes(b.to_vec()), u64::MAX)?,
    )
    .await?;
    assert_eq!(future, [json!({"type":"end","truncated":false})]);

    ws.close(None).await?;
    relay.shutdown_tx.send(())?;
    relay.handle.join().expect("relay thread");
    Ok(())
}

#[tokio::test]
async fn catchup_reports_truncation_only_after_an_extra_match() -> Result<()> {
    use ciborium::Value;
    use nostr_rs_relay::{config::Settings, utils::unix_time};
    use serde_json::json;

    let (relay, directory) = start_local_catchup(Settings::default()).await?;
    let sidecar = start_catchup_process(&directory).await?;
    let client = hyper::Client::new();
    let port = sidecar.port;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{}", relay.port)).await?;
    let recipient = [1; 32];
    let extra = [65; 32];
    let now = unix_time();
    let p32: Vec<_> = (1..=65).flat_map(|index| [index; 32]).collect();

    for i in 1..=128 {
        publish_local(&mut ws, &signed_gift_wrap(&recipient, now - i)).await?;
    }
    let exact = catchup_records(
        &client,
        catchup_request(port, Value::Bytes(p32.clone()), now - 128)?,
    )
    .await?;
    assert_eq!(exact.len(), 129);
    assert_eq!(exact[128], json!({"type":"end","truncated":false}));

    // The extra match lies in the next address block, even though the first
    // group alone returned exactly the maximum accepted number of events.
    publish_local(&mut ws, &signed_gift_wrap(&extra, now - 129)).await?;
    let limited = catchup_records(
        &client,
        catchup_request(port, Value::Bytes(p32), now - 129)?,
    )
    .await?;
    assert_eq!(limited.len(), 129);
    assert_eq!(limited[128], json!({"type":"end","truncated":true}));
    assert_eq!(limited[..128], exact[..128]);

    ws.close(None).await?;
    relay.shutdown_tx.send(())?;
    relay.handle.join().expect("relay thread");
    Ok(())
}

#[tokio::test]
async fn catchup_reserves_end_record_within_response_byte_limit() -> Result<()> {
    use ciborium::Value;
    use nostr_rs_relay::{config::Settings, utils::unix_time};
    use serde_json::json;

    const LIMIT: usize = 4 * 1024 * 1024;
    const EVENT_COUNT: usize = 5;
    let mut settings = Settings::default();
    settings.limits.max_event_bytes = Some(1024 * 1024);
    settings.limits.max_ws_message_bytes = Some(1024 * 1024);
    settings.limits.max_ws_frame_bytes = Some(1024 * 1024);
    let (relay, directory) = start_local_catchup(settings).await?;
    let sidecar = start_catchup_process(&directory).await?;
    let port = sidecar.port;
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{}", relay.port)).await?;
    let address = [1; 32];
    let now = unix_time();
    let empty = signed_gift_wrap_with_content(&address, now, String::new());
    let line_bytes = serde_json::to_vec(&json!({"type":"event","event":empty}))?.len() + 1;
    let total_content = LIMIT - EVENT_COUNT * line_bytes;
    for index in 0..EVENT_COUNT {
        let bytes = total_content / EVENT_COUNT + usize::from(index < total_content % EVENT_COUNT);
        let event = signed_gift_wrap_with_content(&address, now, "a".repeat(bytes));
        publish_local(&mut ws, &event).await?;
    }

    let response = hyper::Client::new()
        .request(catchup_request(port, Value::Bytes(address.to_vec()), now)?)
        .await?;
    assert_eq!(response.status(), hyper::StatusCode::OK);
    let body = hyper::body::to_bytes(response.into_body()).await?;
    assert!(body.len() <= LIMIT);
    let lines = std::str::from_utf8(&body)?.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), EVENT_COUNT);
    let end: serde_json::Value = serde_json::from_str(lines[EVENT_COUNT - 1])?;
    assert_eq!(end, json!({"type":"end","truncated":true}));

    ws.close(None).await?;
    relay.shutdown_tx.send(())?;
    relay.handle.join().expect("relay thread");
    Ok(())
}

#[tokio::test]
async fn catchup_rejects_invalid_addresses_and_protected_reads() -> Result<()> {
    use ciborium::Value;
    use nostr_rs_relay::config::Settings;

    let (relay, directory) = start_local_catchup(Settings::default()).await?;
    let sidecar = start_catchup_process(&directory).await?;
    let invalid = [
        Value::Array(vec![Value::Integer(0.into()); 32]),
        Value::Bytes(vec![0; 31]),
        Value::Bytes(vec![0; 64]),
        Value::Bytes(vec![0; 1025 * 32]),
    ];
    let client = hyper::Client::new();
    for p32 in invalid {
        let result = client
            .request(catchup_request(sidecar.port, p32, 0)?)
            .await?;
        assert_eq!(result.status(), hyper::StatusCode::BAD_REQUEST);
    }
    let writer_request = catchup_request(relay.port, Value::Bytes(vec![0; 32]), 1)?;
    assert_eq!(
        client.request(writer_request).await?.status(),
        hyper::StatusCode::NOT_FOUND
    );

    for config in [
        "[authorization]\nnip42_dms = true",
        "[limits]\nauth_required = true",
        "[limits]\npayment_required = true",
        r#"[pay_to_relay]
enabled = true
api_secret = "fixture"
node_url = "http://127.0.0.1"
terms_message = "fixture"
direct_message = false
"#,
    ] {
        let output = catchup_command(&directory, config)?
            .arg("127.0.0.1:0")
            .output()?;
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            stderr.contains("unrestricted relay read policy"),
            "{config}: {stderr}"
        );
    }
    let empty_directory = tempfile::tempdir()?;
    let missing = catchup_command(&empty_directory, "")?
        .arg("127.0.0.1:0")
        .output()?;
    assert!(!missing.status.success());
    assert!(!empty_directory.path().join("nostr.db").exists());
    relay.shutdown_tx.send(())?;
    relay.handle.join().expect("relay thread");
    Ok(())
}

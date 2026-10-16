//! Controlled relay tests: synthetic tickets, loopback gas and disposable DBs.
use super::*;
use crate::config::Stamp;
use crate::db::{db_writer, SubmittedEvent};
use crate::info::RelayInfo;
use crate::nauthz::nauthz_grpc::{
    authorization_server::{Authorization, AuthorizationServer},
    EventReply, EventRequest,
};
use crate::repo::sqlite::SqliteRepo;
use crate::repo::NostrRepo;
use bitcoin_hashes::{sha256, Hash};
use prost::Message as ProstMessage;
use secp256k1::{KeyPair, Secp256k1, XOnlyPublicKey};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc, oneshot};

fn stamp_settings() -> Settings {
    let mut settings = Settings::default();
    settings.stamp = Some(Stamp {
        enabled: true,
        mint: "https://stamp.keychat.io/".parse().unwrap(),
        unit: "stamp".into(),
        cost_per_event: 1,
        kinds: vec![4, 1059],
        stamps_per_sat: 1,
    });
    settings.grpc.event_admission_timeout_ms = 100;
    settings
}

fn signed_event(kind: u64) -> Event {
    let secp = Secp256k1::new();
    let keys = KeyPair::new(&secp, &mut secp256k1::rand::thread_rng());
    let mut event = Event::simple_event();
    event.pubkey = XOnlyPublicKey::from_keypair(&keys).to_string();
    event.kind = kind;
    event.created_at = crate::utils::unix_time();
    event.content = "controlled stamp test".into();
    event.tags = vec![vec!["p".into(), "11".repeat(32)]];
    let hash = sha256::Hash::hash(event.to_canonical().unwrap().as_bytes());
    event.id = format!("{hash:x}");
    event.sig = secp
        .sign_schnorr(
            &secp256k1::Message::from_slice(hash.as_ref()).unwrap(),
            &keys,
        )
        .to_string();
    event.build_index();
    event.validate().unwrap();
    event
}

#[test]
fn nip11_keeps_sat_first_and_adds_stamp_exchange() {
    let mut settings = stamp_settings();
    let sat = &mut settings.pay_to_relay_by_cashu;
    sat.enabled = true;
    sat.cost_per_event = 1;
    sat.kinds = Some(vec![4, 1059]);
    sat.mints = vec!["https://mint.keychat.io/".parse().unwrap()];
    let json = serde_json::to_value(RelayInfo::from(settings.clone())).unwrap();
    assert_eq!(
        json["fees"]["publication"],
        json!([
            {"amount":1,"unit":"sat","method":{"Cashu":{"mints":["https://mint.keychat.io/"]}},"kinds":[4,1059]},
            {"amount":1,"unit":"stamp","method":{"Cashu":{"mints":["https://stamp.keychat.io/"]}},"kinds":[4,1059]}
        ])
    );
    assert_eq!(
        json["stamp"],
        json!({"mint":"https://stamp.keychat.io/","unit":"stamp","stamps_per_sat":1})
    );
    assert_eq!(json["limitation"]["payment_required"], true);

    // Fee-relevant legacy Keychat decoder shapes, copied from protocol-core
    // stamp.rs before the stamp change; unit is a String, unknown fields ignored.
    #[derive(Deserialize)]
    struct LegacyInfo {
        fees: LegacyFees,
    }
    #[derive(Deserialize)]
    struct LegacyFees {
        publication: Vec<LegacyRule>,
    }
    #[derive(Deserialize)]
    struct LegacyRule {
        amount: u64,
        unit: String,
        kinds: Option<Vec<u16>>,
        method: Option<LegacyMethod>,
    }
    #[derive(Deserialize)]
    struct LegacyMethod {
        #[serde(rename = "Cashu")]
        cashu: Option<LegacyMints>,
    }
    #[derive(Deserialize)]
    struct LegacyMints {
        mints: Vec<String>,
    }
    let old: LegacyInfo = serde_json::from_value(json).unwrap();
    assert_eq!(old.fees.publication.len(), 2);
    let sat = &old.fees.publication[0];
    assert_eq!((sat.amount, sat.unit.as_str()), (1, "sat"));
    assert_eq!(sat.kinds.as_deref(), Some([4, 1059].as_slice()));
    assert_eq!(
        sat.method.as_ref().unwrap().cashu.as_ref().unwrap().mints,
        ["https://mint.keychat.io/"]
    );
    settings.stamp.as_mut().unwrap().enabled = false;
    let disabled = serde_json::to_value(RelayInfo::from(settings)).unwrap();
    assert!(disabled.get("stamp").is_none());
    assert_eq!(disabled["fees"]["publication"].as_array().unwrap().len(), 1);
    let default = serde_json::to_value(RelayInfo::from(Settings::default())).unwrap();
    assert!(default.get("stamp").is_none());
    assert!(default.get("fees").is_none());
    let stamp_only = serde_json::to_value(RelayInfo::from(stamp_settings())).unwrap();
    assert_eq!(
        stamp_only["fees"]["publication"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn event_third_element_is_opaque_and_never_broadcast() {
    let event = signed_event(4);
    for ticket in [
        None,
        Some("cashuA+/=="),
        Some("cashuA-_"),
        Some("cashuBopaque"),
    ] {
        let wire = match ticket {
            Some(token) => json!(["EVENT", event, token]),
            None => json!(["EVENT", event]),
        }
        .to_string();
        let cmd = match convert_to_msg(&wire, None).unwrap() {
            NostrMessage::EventMsg(cmd) => cmd,
            _ => panic!("expected EVENT"),
        };
        let event = match crate::error::Result::<crate::event::EventWrapper>::from(cmd).unwrap() {
            crate::event::EventWrapper::WrappedEvent(event) => event,
            _ => panic!("expected signed event"),
        };
        assert_eq!(event.cashu.as_deref(), ticket);
        event.validate().unwrap();
        let output = serde_json::to_string(&event).unwrap();
        assert!(!output.contains("cashu"));
        let mut settings = stamp_settings();
        settings.authorization.nip42_dms = true;
        let conn = conn::ClientConn::new("127.0.0.1".into());
        assert!(!allowed_to_send(&output, &conn, &settings));
    }

    // Wire tag 8 (0x42), length 3, "old" is the existing optional cashu field.
    let decoded = crate::nauthz::nauthz_grpc::Event::decode(&b"\x42\x03old"[..]).unwrap();
    assert_eq!(decoded.cashu.as_deref(), Some("old"));
    assert_eq!(decoded.encode_to_vec(), b"\x42\x03old");
}

#[derive(Clone)]
enum Gas {
    Decision(i32),
    Error,
    Slow,
    Capture(mpsc::UnboundedSender<EventRequest>),
}

#[tonic::async_trait]
impl Authorization for Gas {
    async fn event_admit(
        &self,
        request: tonic::Request<EventRequest>,
    ) -> std::result::Result<tonic::Response<EventReply>, tonic::Status> {
        let request = request.into_inner();
        let event = request.event.as_ref().unwrap();
        assert_eq!(event.id.len(), 32);
        match self {
            Gas::Error => Err(tonic::Status::unavailable("controlled failure")),
            Gas::Slow => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Err(tonic::Status::deadline_exceeded("controlled timeout"))
            }
            Gas::Decision(decision) => Ok(tonic::Response::new(EventReply {
                decision: *decision,
                message: None,
            })),
            Gas::Capture(sender) => {
                sender.send(request).unwrap();
                Ok(tonic::Response::new(EventReply {
                    decision: 1,
                    message: None,
                }))
            }
        }
    }
}

async fn gas_server(gas: Gas) -> (String, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let incoming = futures::stream::unfold(listener, |listener| async {
        Some((listener.accept().await.map(|(socket, _)| socket), listener))
    });
    let (stop, stopped) = oneshot::channel();
    let handle = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(AuthorizationServer::new(gas))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{address}"), stop, handle)
}

struct Writer {
    events: Option<mpsc::Sender<SubmittedEvent>>,
    notices: mpsc::Sender<Notice>,
    replies: mpsc::Receiver<Notice>,
    broadcasts: broadcast::Receiver<Event>,
    handle: tokio::task::JoinHandle<crate::error::Result<()>>,
    repo: Arc<dyn NostrRepo>,
    path: std::path::PathBuf,
}

impl Writer {
    async fn new(mut settings: Settings) -> Self {
        // Named disposable files avoid the pre-existing shared in-memory DB
        // URI coupling independent tests and parallel server instances.
        let path = std::env::temp_dir().join(format!("relay-stamp-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        settings.database.data_directory = path.to_string_lossy().into_owned();
        settings.database.min_conn = 1;
        settings.database.max_conn = 2;
        let repo = Arc::new(SqliteRepo::new(&settings, create_metrics().1));
        repo.migrate_up().await.unwrap();
        Self::with_repo(settings, repo, path)
    }

    fn with_repo(settings: Settings, repo: Arc<dyn NostrRepo>, path: std::path::PathBuf) -> Self {
        let (events, incoming) = mpsc::channel(8);
        let (notices, replies) = mpsc::channel(8);
        let (bcast, broadcasts) = broadcast::channel(8);
        let (metadata, _) = broadcast::channel(8);
        let (payments, _) = broadcast::channel(8);
        let (_, shutdown) = broadcast::channel(1);
        let handle = tokio::spawn(db_writer(
            repo.clone(),
            settings,
            incoming,
            bcast,
            metadata,
            payments,
            shutdown,
        ));
        Self {
            events: Some(events),
            notices,
            replies,
            broadcasts,
            handle,
            repo,
            path,
        }
    }

    async fn submit(&mut self, event: Event) -> serde_json::Value {
        self.events
            .as_ref()
            .unwrap()
            .send(SubmittedEvent {
                event,
                notice_tx: self.notices.clone(),
                source_ip: "127.0.0.1".into(),
                origin: None,
                user_agent: None,
                auth_pubkey: None,
            })
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(5), self.replies.recv())
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&make_notice_message(&reply).into_text().unwrap()).unwrap()
    }

    async fn stop(mut self) -> std::path::PathBuf {
        self.events.take();
        tokio::time::timeout(Duration::from_secs(5), self.handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(self.repo);
        self.path
    }

    async fn finish(self) {
        let path = self.stop().await;
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[tokio::test]
async fn paid_failure_paths_and_free_authorization_boundaries() {
    for gas in [
        None,
        Some(Gas::Error),
        Some(Gas::Slow),
        Some(Gas::Decision(0)),
        Some(Gas::Decision(2)),
        Some(Gas::Decision(99)),
    ] {
        let server = if let Some(gas) = gas {
            Some(gas_server(gas).await)
        } else {
            None
        };
        let mut settings = stamp_settings();
        settings.grpc.event_admission_server = server.as_ref().map(|s| s.0.clone());
        let mut writer = Writer::new(settings).await;
        for kind in [4, 1059] {
            for ticket in [None, Some("synthetic-stamp".into())] {
                let mut event = signed_event(kind);
                event.cashu = ticket;
                assert_eq!(writer.submit(event.clone()).await[2], false);
                assert!(writer.broadcasts.try_recv().is_err());
                // Rejected events are absent, so a direct insert must be new.
                assert_eq!(writer.repo.write_event(&event).await.unwrap(), 1);
            }
        }
        writer.finish().await;
        if let Some((_, stop, handle)) = server {
            let _ = stop.send(());
            handle.abort();
        }
    }

    // A closed loopback listener is a controlled connection-refusal endpoint.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let mut settings = stamp_settings();
    settings.grpc.event_admission_server = Some(format!("http://{address}"));
    let mut writer = Writer::new(settings.clone()).await;
    assert_eq!(writer.submit(signed_event(4)).await[2], false);
    assert_eq!(writer.submit(signed_event(1)).await[2], true);
    writer.finish().await;

    settings.authorization.pubkey_whitelist = Some(vec!["11".repeat(32)]);
    let mut writer = Writer::new(settings).await;
    assert_eq!(writer.submit(signed_event(1)).await[2], false);
    writer.finish().await;

    // Legacy sat-only paid kinds must also fail closed without gas.
    let mut sat = Settings::default();
    sat.pay_to_relay_by_cashu.enabled = true;
    sat.pay_to_relay_by_cashu.cost_per_event = 1;
    sat.pay_to_relay_by_cashu.kinds = Some(vec![4, 1059]);
    let mut writer = Writer::new(sat).await;
    assert_eq!(writer.submit(signed_event(4)).await[2], false);
    assert_eq!(writer.submit(signed_event(1)).await[2], true);
    writer.finish().await;
}

#[tokio::test]
async fn permit_persists_and_duplicate_does_not_rebroadcast() {
    let (address, stop, server) = gas_server(Gas::Decision(1)).await;
    let mut settings = stamp_settings();
    settings.grpc.event_admission_server = Some(address);
    let mut writer = Writer::new(settings.clone()).await;
    let mut event = signed_event(1059);
    event.cashu = Some("synthetic-stamp".into());
    assert_eq!(writer.submit(event.clone()).await[2], true);
    assert_eq!(writer.broadcasts.try_recv().unwrap().id, event.id);
    assert_eq!(writer.repo.write_event(&event).await.unwrap(), 0);
    event.cashu = Some("different-synthetic-ticket".into());
    let reply = writer.submit(event.clone()).await;
    assert_eq!(reply[2], true);
    assert!(reply[3].as_str().unwrap().starts_with("duplicate:"));
    assert!(writer.broadcasts.try_recv().is_err());
    let path = writer.stop().await;
    settings.database.data_directory = path.to_string_lossy().into_owned();
    let repo = Arc::new(SqliteRepo::new(&settings, create_metrics().1));
    repo.migrate_up().await.unwrap();
    let mut restarted = Writer::with_repo(settings, repo, path);
    assert!(restarted.submit(event.clone()).await[3]
        .as_str()
        .unwrap()
        .starts_with("duplicate:"));
    assert!(restarted.broadcasts.try_recv().is_err());
    let (queries, mut results) = mpsc::channel(8);
    let (_abandon, abandoned) = oneshot::channel();
    let subscription =
        serde_json::from_value(json!(["REQ", "history", {"ids":[event.id]}])).unwrap();
    restarted
        .repo
        .query_subscription(subscription, "stamp-test".into(), queries, abandoned)
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), results.recv())
        .await
        .unwrap()
        .unwrap();
    let stored: Event = serde_json::from_str(&result.event).unwrap();
    assert_eq!(stored.id, event.id);
    assert!(stored.cashu.is_none());
    restarted.finish().await;
    let _ = stop.send(());
    server.abort();
}

#[tokio::test]
async fn free_grpc_errors_keep_existing_policy_but_explicit_denials_apply() {
    for (gas, expected) in [
        (Gas::Error, true),
        (Gas::Slow, true),
        (Gas::Decision(0), false),
        (Gas::Decision(2), false),
    ] {
        let (address, stop, server) = gas_server(gas).await;
        let mut settings = stamp_settings();
        settings.grpc.event_admission_server = Some(address);
        let mut writer = Writer::new(settings).await;
        assert_eq!(writer.submit(signed_event(1)).await[2], expected);
        writer.finish().await;
        let _ = stop.send(());
        server.abort();
    }
}

#[tokio::test]
async fn gas_permit_is_not_ok_true_when_database_write_fails() {
    let (address, stop, server) = gas_server(Gas::Decision(1)).await;
    let mut settings = stamp_settings();
    settings.grpc.event_admission_server = Some(address);
    let mut writer = Writer::new(settings).await;
    // Inject a write failure into this disposable database only.
    let connection = rusqlite::Connection::open(writer.path.join("nostr.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER fail_test_write BEFORE INSERT ON event BEGIN SELECT RAISE(FAIL, 'controlled write failure'); END;").unwrap();
    let mut event = signed_event(4);
    event.cashu = Some("synthetic-stamp".into());
    assert_eq!(writer.submit(event).await[2], false);
    assert!(writer.broadcasts.try_recv().is_err());
    drop(connection);
    writer.finish().await;
    let _ = stop.send(());
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_to_gas_preserves_legacy_and_stamp_tickets() {
    let (captured, mut requests) = mpsc::unbounded_channel();
    let (address, stop, gas) = gas_server(Gas::Capture(captured)).await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let path = std::env::temp_dir().join(format!("relay-stamp-wire-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&path).unwrap();
    let mut settings = stamp_settings();
    settings.database.data_directory = path.to_string_lossy().into_owned();
    settings.network.address = "127.0.0.1".into();
    settings.network.port = port;
    settings.grpc.event_admission_server = Some(address);
    settings.grpc.event_admission_timeout_ms = 1000;
    settings.pay_to_relay_by_cashu.enabled = true;
    settings.pay_to_relay_by_cashu.cost_per_event = 1;
    settings.pay_to_relay_by_cashu.kinds = Some(vec![4, 1059]);
    settings.pay_to_relay_by_cashu.mints = vec!["https://mint.keychat.io/".parse().unwrap()];
    let (shutdown, shutdown_rx) = std::sync::mpsc::channel();
    let relay = std::thread::spawn(move || start_server(&settings, shutdown_rx));
    let http = hyper::Client::new();
    let url = format!("http://127.0.0.1:{port}/");
    let info = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let request = hyper::Request::builder()
                .uri(&url)
                .header("Accept", "application/nostr+json")
                .body(hyper::Body::empty())
                .unwrap();
            match http.request(request).await {
                Ok(response) => break response,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    let body = hyper::body::to_bytes(info.into_body()).await.unwrap();
    let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["fees"]["publication"][0]["unit"], "sat");
    assert_eq!(info["fees"]["publication"][1]["unit"], "stamp");
    assert_eq!(info["stamp"]["stamps_per_sat"], 1);
    let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
        .await
        .unwrap();
    use futures::{SinkExt, StreamExt};
    for (kind, ticket) in [(4, "cashuAopaque+/=="), (1059, "cashuBstamp-_")] {
        let event = signed_event(kind);
        socket
            .send(tungstenite::Message::text(
                json!(["EVENT", event, ticket]).to_string(),
            ))
            .await
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(reply[0], "OK");
        assert_eq!(reply[1], event.id);
        assert_eq!(reply[2], true);
        let request = requests.recv().await.unwrap();
        let admitted = request.event.unwrap();
        assert_eq!(hex::encode(admitted.id), event.id);
        assert_eq!(admitted.cashu.as_deref(), Some(ticket));
        assert_eq!(admitted.kind, kind);
    }
    socket.close(None).await.unwrap();
    shutdown.send(()).unwrap();
    tokio::task::spawn_blocking(move || relay.join().unwrap().unwrap())
        .await
        .unwrap();
    let _ = stop.send(());
    gas.abort();
    std::fs::remove_dir_all(path).unwrap();
}

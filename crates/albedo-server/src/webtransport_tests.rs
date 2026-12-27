//! Who may use a `WebTransport` session, checked with a real QUIC client
//! (quinn) against the server's own listener.

use crate::auth::Identity;
use crate::config::WebTransportConfig;
use crate::live_authority::LiveRegistry;
use crate::webtransport::WT_CLOSE_REVOKED;
use crate::{WebTransportRuntime, WebTransportSessionRegistry};
use dom_render_compiler::auth::{Principal, PrincipalId};
use dom_render_compiler::runtime::webtransport::{WT_STREAM_SLOT_CONTROL, WT_STREAM_SLOT_PATCHES};
use quinn::rustls;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

struct Listener {
    addr: std::net::SocketAddr,
    sessions: WebTransportSessionRegistry,
    cert: rustls::pki_types::CertificateDer<'static>,
    _dir: tempfile::TempDir,
    _shutdown: tokio::sync::watch::Sender<bool>,
}

async fn listener() -> Listener {
    let dir = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_path = dir.path().join("cert.pem");
    let key_path = dir.path().join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
    // Port 0, read back after binding: probing for a free port and binding it
    // later raced the other tests in this binary (os error 10048 on Windows).
    let config = WebTransportConfig {
        enabled: true,
        cert_path: Some(cert_path.display().to_string()),
        key_path: Some(key_path.display().to_string()),
        ..WebTransportConfig::default()
    };
    let sessions = WebTransportSessionRegistry::default();
    let runtime = WebTransportRuntime::bind_with_registry(
        "127.0.0.1:0".parse().unwrap(),
        &config,
        sessions.clone(),
    )
    .unwrap();
    let addr = runtime.local_addr().unwrap();
    let (shutdown, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let _ = runtime.run(rx).await;
    });
    Listener {
        addr,
        sessions,
        cert: cert.cert.der().clone(),
        _dir: dir,
        _shutdown: shutdown,
    }
}

async fn connect(listener: &Listener) -> quinn::Connection {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(listener.cert.clone()).unwrap();
    let client_config = quinn::ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config);
    endpoint
        .connect(listener.addr, "localhost")
        .unwrap()
        .await
        .unwrap()
}

async fn read_frame(stream: &mut quinn::RecvStream) -> Option<Vec<u8>> {
    let len = stream.read_u32().await.ok()?;
    let mut buf = vec![0; len as usize];
    stream.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// Accept the four uni streams; return (control, patches), keyed by the slot
/// each announces in its `stream_open` frame.
async fn all_streams(connection: &quinn::Connection) -> Vec<quinn::RecvStream> {
    let mut streams: Vec<Option<quinn::RecvStream>> = (0..4).map(|_| None).collect();
    for _ in 0..4 {
        let mut stream = connection.accept_uni().await.unwrap();
        let open: serde_json::Value =
            serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
        let slot = open["stream_slot"].as_u64().unwrap() as usize;
        streams[slot] = Some(stream);
    }
    streams.into_iter().map(Option::unwrap).collect()
}

async fn streams(connection: &quinn::Connection) -> (quinn::RecvStream, quinn::RecvStream) {
    let mut streams = all_streams(connection).await;
    let patches = streams.remove(WT_STREAM_SLOT_PATCHES as usize);
    let control = streams.remove(WT_STREAM_SLOT_CONTROL as usize);
    (control, patches)
}

async fn session_id(control: &mut quinn::RecvStream) -> uuid::Uuid {
    let init: serde_json::Value =
        serde_json::from_slice(&read_frame(control).await.unwrap()).unwrap();
    assert_eq!(init["event"], "session_init");
    init["session_id"].as_str().unwrap().parse().unwrap()
}

/// Someone an outside provider vouches for until `expires_at`.
fn signed_in(who: &str, expires_at: i64) -> Identity {
    let mut principal = Principal::new(PrincipalId::parse(who).unwrap(), "supabase");
    principal.session_expires_at = Some(expires_at);
    Identity::of(principal)
}

fn an_hour_on() -> i64 {
    crate::auth::now_ms() + 3_600_000
}

async fn gone(listener: &Listener, id: &uuid::Uuid, live: &LiveRegistry) {
    for _ in 0..50 {
        if !listener.sessions.has(id) && live.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the closed session stayed registered");
}

/// Control traffic flows before any binding; the owner may bind again; nobody
/// else may; and the session ends when the sign-in it was bound to does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_belongs_to_one_visitor_and_ends_with_their_sign_in() {
    let listener = listener().await;
    let live = Arc::new(LiveRegistry::new());
    let expires = an_hour_on();
    let ada = signed_in("u_ada", expires);
    let connection = connect(&listener).await;
    let (mut control, _patches) = streams(&connection).await;
    let id = session_id(&mut control).await;

    let entry = listener
        .sessions
        .bind(id, &ada, &live)
        .expect("bind admits");
    listener
        .sessions
        .bind(id, &ada, &live)
        .expect("the same visitor binds again");
    for other in [signed_in("u_mallory", expires), Identity::Anonymous] {
        assert!(
            listener.sessions.bind(id, &other, &live).is_err(),
            "{other:?} took over ada's session"
        );
    }
    assert!(entry.admits(), "a refused bind closed the owner's session");
    assert_eq!(live.len(), 1);

    assert_eq!(live.close_expired(expires), 1);
    let reason = tokio::time::timeout(Duration::from_secs(5), connection.closed())
        .await
        .expect("the server closed the session");
    assert!(
        matches!(reason, quinn::ConnectionError::ApplicationClosed(ref close)
            if close.error_code == quinn::VarInt::from_u32(WT_CLOSE_REVOKED)),
        "closed for another reason: {reason:?}"
    );
    gone(&listener, &id, &live).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_anonymous_session_outlives_other_sign_ins_and_cannot_be_claimed() {
    let listener = listener().await;
    let live = Arc::new(LiveRegistry::new());
    let connection = connect(&listener).await;
    let (mut control, _patches) = streams(&connection).await;
    let id = session_id(&mut control).await;
    let entry = listener
        .sessions
        .bind(id, &Identity::Anonymous, &live)
        .unwrap();
    assert!(listener
        .sessions
        .bind(id, &signed_in("u_ada", an_hour_on()), &live)
        .is_err());
    assert_eq!(live.close_expired(i64::MAX), 0);
    assert!(entry.admits());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), connection.closed())
            .await
            .is_err()
    );
    connection.close(0u32.into(), b"test complete");
    gone(&listener, &id, &live).await;
}

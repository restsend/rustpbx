use std::time::Duration;

use rustpbx::config::{BanConfig, ProxyConfig};
use rustpbx::security::BanStore;

use crate::common::e2e_test_server::{E2eTestServer, E2eTestServerInject};
use crate::common::test_ua::{TestUa, TestUaConfig};

async fn migrated_db() -> sea_orm::DatabaseConnection {
    use sea_orm_migration::MigratorTrait;
    let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    rustpbx::models::migration::Migrator::up(&db, None)
        .await
        .unwrap();
    db
}

#[tokio::test]
async fn bad_credentials_ban_the_source_and_release_restores_service() {
    let db = migrated_db().await;
    let store = BanStore::load(
        db,
        BanConfig {
            enabled: true,
            max_failures: 3,
            window_secs: 600,
            ban_durations_secs: vec![3600],
            protected_cidrs: Vec::new(),
            ..Default::default()
        },
        None,
        None,
    )
    .await
    .unwrap();

    let server = E2eTestServer::start_with_inject(
        ProxyConfig::default(),
        E2eTestServerInject {
            realtime_presets: None,
            bans: Some(store.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let cfg = TestUaConfig {
        webrtc: false,
        username: "alice".to_string(),
        password: "wrong-password".to_string(),
        realm: server.proxy_addr.ip().to_string(),
        local_port: portpicker::pick_unused_port().unwrap_or(27170),
        proxy_addr: server.proxy_addr,
    };
    let mut ua = TestUa::new(cfg);
    ua.start().await.unwrap();

    let source: std::net::IpAddr = server.proxy_addr.ip();
    for _ in 0..6 {
        let _ = ua.register().await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    for _ in 0..100 {
        if store.is_banned(&source) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        store.is_banned(&source),
        "repeated bad credentials must ban the source"
    );

    let active = store.list_active().await.unwrap();
    assert_eq!(active.len(), 1, "one ban row expected");
    assert_eq!(active[0].reason, "auth_failures");
    assert_eq!(active[0].offense_count, 1);

    let _ = ua.register().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        store.is_banned(&source),
        "banned source stays banned across further requests"
    );

    assert!(store.release(&source.to_string(), "test").await.unwrap());
    assert!(!store.is_banned(&source), "release clears the ban");
}


#[tokio::test]
async fn unanswered_challenges_from_a_scanner_are_counted_and_banned() {
    use tokio::net::UdpSocket;
    use tokio::time::timeout;

    let db = migrated_db().await;
    let store = BanStore::load(
        db,
        BanConfig {
            enabled: true,
            max_failures: 2,
            window_secs: 600,
            ban_durations_secs: vec![3600],
            challenge_settle_secs: 1,
            ..Default::default()
        },
        None,
        None,
    )
    .await
    .unwrap();

    let server = E2eTestServer::start_with_inject(
        ProxyConfig {
            ensure_user: Some(false),
            ..Default::default()
        },
        E2eTestServerInject {
            bans: Some(store.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let local = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local.local_addr().unwrap();
    let dest = server.proxy_addr;

    async fn send_invite(sock: &UdpSocket, local: std::net::SocketAddr, dest: std::net::SocketAddr, call_id: &str) {
        let msg = format!(
            "INVITE sip:bob@127.0.0.1 SIP/2.0\r\n\
             Via: SIP/2.0/UDP 127.0.0.1:{port};branch=z9hG4bK-{call_id};rport\r\n\
             Max-Forwards: 70\r\n\
             From: <sip:alice@127.0.0.1>;tag={call_id}\r\n\
             To: <sip:bob@127.0.0.1>\r\n\
             Call-ID: {call_id}\r\n\
             CSeq: 1 INVITE\r\n\
             Contact: <sip:alice@127.0.0.1:{port}>\r\n\
             Content-Length: 0\r\n\r\n",
            port = local.port()
        );
        sock.send_to(msg.as_bytes(), dest).await.unwrap();
    }

    let mut buf = [0u8; 2048];
    for call_id in ["scanner-1", "scanner-2"] {
        send_invite(&local, local_addr, dest, call_id).await;
        let (n, _) = timeout(Duration::from_millis(800), local.recv_from(&mut buf))
            .await
            .expect("expected a challenge response")
            .unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(
            text.starts_with("SIP/2.0 407"),
            "expected 407 challenge, got: {text}"
        );
    }

    // Wait past the 1s settle window so both unanswered challenges expire.
    for _ in 0..70 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The next request enforces the ban and is silently dropped (no reply).
    send_invite(&local, local_addr, dest, "scanner-3").await;
    let source = dest.ip();
    for _ in 0..100 {
        if store.is_banned(&source) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        store.is_banned(&source),
        "unanswered challenges must ban the scanner source"
    );
    // Old transactions may retransmit their own 407 responses; assert no
    // response ever carries the banned request's Call-ID.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(50), local.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    !text.contains("Call-ID: scanner-3"),
                    "banned source must be silently dropped, got: {text}"
                );
            }
            _ => {}
        }
    }

    let active = store.list_active().await.unwrap();
    let row = active
        .iter()
        .find(|r| r.ip == source.to_string())
        .expect("ban row persisted");
    assert_eq!(row.reason, "auth_failures");
    assert_eq!(row.last_method.as_deref(), Some("CHALLENGE"));
    assert_eq!(row.last_username.as_deref(), Some("unanswered_challenge"));
}

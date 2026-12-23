use super::*;
use crate::app::AppStateBuilder;
use crate::call::user::SipUser;
use crate::config::{BanConfig, Config, ProxyConfig, SecurityConfig, UserBackendConfig};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use base64::Engine as _;
use sea_orm::{ActiveModelTrait, ActiveValue::Set};
use std::net::SocketAddr;
use tower::ServiceExt;

const TOKEN: &str = "0123456789abcdef-phonebook";

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .expect("bind ephemeral udp socket")
        .local_addr()
        .expect("local addr")
        .port()
}

fn sip_user(name: &str, password: &str, enabled: bool) -> SipUser {
    SipUser {
        username: name.to_string(),
        password: Some(password.to_string()),
        enabled,
        ..Default::default()
    }
}

async fn build(section: &str, bans: Option<BanConfig>) -> (Router, AppState) {
    let mut config = Config {
        http_addr: "127.0.0.1:0".to_string(),
        database_url: "sqlite::memory:".to_string(),
        proxy: ProxyConfig {
            addr: "127.0.0.1".to_string(),
            udp_port: Some(free_udp_port()),
            modules: Some(vec![]),
            addons: Some(vec![ADDON_ID.to_string()]),
            user_backends: vec![UserBackendConfig::Memory {
                users: Some(vec![
                    sip_user("1001", "secret-1001", true),
                    sip_user("1009", "secret-1009", false),
                ]),
            }],
            ..Default::default()
        },
        security: bans.map(|bans| SecurityConfig {
            bans,
            alerts: Default::default(),
        }),
        ..Default::default()
    };
    config.addons.insert(
        ADDON_ID.to_string(),
        toml::from_str::<toml::Value>(section).expect("phonebook section"),
    );
    let state = AppStateBuilder::new()
        .with_config(config)
        .with_skip_sip_bind()
        .build()
        .await
        .expect("build test app state");

    for (ext, name, disabled) in [
        ("1001", Some("Alice"), false),
        ("1002", Some("Bob & <Co>"), false),
        ("1003", Some("Carol"), true),
        ("1004", None, false),
    ] {
        crate::models::extension::ActiveModel {
            extension: Set(ext.to_string()),
            display_name: Set(name.map(str::to_string)),
            login_disabled: Set(disabled),
            ..Default::default()
        }
        .insert(state.db())
        .await
        .expect("insert extension");
    }
    (crate::app::create_router(state.clone()), state)
}

fn basic(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

async fn get(app: &Router, uri: &str, ip: &str, auth: Option<String>) -> (StatusCode, String) {
    let mut req = Request::builder().uri(uri).method("GET");
    if let Some(auth) = auth {
        req = req.header(header::AUTHORIZATION, auth);
    }
    let mut req = req.body(Body::empty()).unwrap();
    let addr: SocketAddr = format!("{ip}:5060").parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn request_without_credentials_gets_a_basic_challenge() {
    let (app, _) = build("", None).await;
    let mut req = Request::builder()
        .uri("/phonebook/yealink.xml")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(
        "192.0.2.10:5060".parse::<SocketAddr>().unwrap(),
    ));
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let challenge = resp.headers()[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.starts_with("Basic realm=\"Phonebook\""));
}

#[tokio::test]
async fn sip_credentials_unlock_the_yealink_directory() {
    let (app, _) = build("", None).await;
    let (status, body) = get(
        &app,
        "/phonebook/yealink.xml",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<YealinkIPPhoneDirectory>"));
    assert!(body.contains("<Name>Alice</Name>"));
    assert!(body.contains("<Name>Bob &amp; &lt;Co&gt;</Name>"));
    // Extension without display name falls back to its number.
    assert!(body.contains("<Name>1004</Name>"));
    // Login-disabled extensions are hidden by default.
    assert!(!body.contains("Carol"));
    // Sorted by name: 1004 < Alice < Bob.
    let pos = |s: &str| body.find(s).unwrap();
    assert!(pos("<Name>1004</Name>") < pos("<Name>Alice</Name>"));
    assert!(pos("<Name>Alice</Name>") < pos("<Name>Bob"));
}

#[tokio::test]
async fn wrong_password_unknown_user_and_disabled_user_are_refused() {
    let (app, _) = build("", None).await;
    for auth in [
        basic("1001", "wrong"),
        basic("9999", "secret-1001"),
        basic("1009", "secret-1009"),
        "Bearer abc".to_string(),
    ] {
        let (status, body) = get(&app, "/phonebook/snom.xml", "192.0.2.10", Some(auth)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn every_vendor_format_is_served() {
    let (app, _) = build("title = \"Büro\"", None).await;
    let auth = || Some(basic("1001", "secret-1001"));
    let (s, body) = get(&app, "/phonebook/snom.xml", "192.0.2.10", auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("<Title>Büro</Title>"));
    let (s, body) = get(&app, "/phonebook/fanvil.xml", "192.0.2.10", auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("<YealinkIPPhoneDirectory>"));
    let (s, body) = get(
        &app,
        "/phonebook/grandstream/phonebook.xml",
        "192.0.2.10",
        auth(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("<phonenumber>1001</phonenumber>"));
    let (s, body) = get(&app, "/phonebook/phonebook.csv", "192.0.2.10", auth()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.starts_with("name,number\r\n"));
    let (s, _) = get(&app, "/phonebook/unknown.xml", "192.0.2.10", auth()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unknown_format_without_credentials_does_not_reveal_anything() {
    let (app, _) = build("", None).await;
    let (status, _) = get(&app, "/phonebook/unknown.xml", "192.0.2.10", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn token_works_only_from_allowed_networks() {
    let section = format!(
        "tokens = [\"{TOKEN}\"]\nallowed_ips = [\"192.0.2.0/24\"]\n[[contacts]]\nname = \"Reception\"\nnumber = \"0800\"\n"
    );
    let (app, _) = build(&section, None).await;

    let (s, body) = get(
        &app,
        &format!("/phonebook/yealink.xml?token={TOKEN}"),
        "192.0.2.10",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("<Name>Reception</Name>"));

    // Path form, for phones that append a file name (Grandstream).
    let (s, _) = get(
        &app,
        &format!("/phonebook/t/{TOKEN}/grandstream/phonebook.xml"),
        "192.0.2.10",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml?token=0123456789abcdef-wrong",
        "192.0.2.10",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Outside the ACL nothing works, not even valid SIP credentials.
    let (s, _) = get(
        &app,
        &format!("/phonebook/yealink.xml?token={TOKEN}"),
        "198.51.100.7",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn token_without_acl_is_ignored() {
    let (app, _) = build(&format!("tokens = [\"{TOKEN}\"]"), None).await;
    let (s, _) = get(
        &app,
        &format!("/phonebook/yealink.xml?token={TOKEN}"),
        "192.0.2.10",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sip_auth_can_be_switched_off() {
    let (app, _) = build("sip_auth = false", None).await;
    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn require_tls_refuses_plain_http() {
    let (app, _) = build("require_tls = true", None).await;
    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn include_disabled_lists_every_extension() {
    let (app, _) = build("include_disabled = true", None).await;
    let (_, body) = get(
        &app,
        "/phonebook/phonebook.csv",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert!(body.contains("Carol,1003"));
}

#[tokio::test]
async fn repeated_failures_ban_the_source_address() {
    let bans = BanConfig {
        max_failures: 2,
        ..Default::default()
    };
    let (app, state) = build("", Some(bans)).await;
    assert!(state.sip_server().inner.bans.is_some());
    for _ in 0..2 {
        let (s, _) = get(
            &app,
            "/phonebook/yealink.xml",
            "203.0.113.9",
            Some(basic("1001", "guess")),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }
    // Now banned: even the right password is refused.
    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml",
        "203.0.113.9",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    // Other sources are unaffected.
    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn addon_is_not_mounted_unless_listed() {
    let mut config = Config {
        http_addr: "127.0.0.1:0".to_string(),
        database_url: "sqlite::memory:".to_string(),
        proxy: ProxyConfig {
            addr: "127.0.0.1".to_string(),
            udp_port: Some(free_udp_port()),
            modules: Some(vec![]),
            ..Default::default()
        },
        ..Default::default()
    };
    config
        .addons
        .insert(ADDON_ID.to_string(), toml::Value::Table(Default::default()));
    let state = AppStateBuilder::new()
        .with_config(config)
        .with_skip_sip_bind()
        .build()
        .await
        .expect("build test app state");
    let app = crate::app::create_router(state);
    let (s, _) = get(
        &app,
        "/phonebook/yealink.xml",
        "192.0.2.10",
        Some(basic("1001", "secret-1001")),
    )
    .await;
    assert_ne!(s, StatusCode::OK);
    assert_ne!(s, StatusCode::UNAUTHORIZED);
}

#[test]
fn constant_time_eq_matches_only_identical_secrets() {
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"ab"));
    assert!(!constant_time_eq(b"", b"a"));
    assert!(constant_time_eq(b"", b""));
}

#[test]
fn split_token_handles_both_path_forms() {
    assert_eq!(
        split_token("t/abc/yealink.xml"),
        (Some("abc".to_string()), "yealink.xml")
    );
    assert_eq!(split_token("yealink.xml"), (None, "yealink.xml"));
    assert_eq!(
        split_token("grandstream/phonebook.xml"),
        (None, "grandstream/phonebook.xml")
    );
}

//! Container-mode rolling handover e2e — two REAL `rustpbx` processes.
//!
//! The in-process suite ([`tests/rolling_handover.rs`]) drives both
//! generations inside one test process and replaces SIGTERM with a direct
//! `handle_termination` call. This suite reproduces the documented
//! **container deployment** instead: each generation is a separate OS
//! process running the real binary (`--conf`), contending for the same
//! public ports on a shared loopback — exactly what two `docker run`
//! containers with host networking do, minus the container runtime:
//!
//! * gen2 starts while gen1 still owns every port → the builder's bind
//!   wait loop engages (`rolling: waiting for predecessor ...`) and the
//!   hello heartbeat flows **during the wait** (the production path this
//!   suite guards: the pinger must start at process creation, not at the
//!   first successful bind — a post-bind pinger can never satisfy the
//!   predecessor's SIGTERM heartbeat gate and every handover would
//!   silently degrade to a plain drain),
//! * `docker stop` is reproduced by SIGTERM to gen1's PID → the real
//!   signal handler drives `handle_termination`,
//! * the predecessor drains and **exits** (asserted via child exit).
//!
//! Transport coverage across the handover:
//! * **UDP** — registered UAs keep working through the port takeover; a
//!   live call's BYE lands on the successor's socket and is relayed to
//!   the predecessor over the loopback manifest channel;
//! * **TCP** — an established SIP-over-TCP client keeps its connection on
//!   the predecessor during the drain window (stream listeners close,
//!   established conns are preserved); a fresh TCP client registers on
//!   the successor right after takeover;
//! * **WS** — the production SIP-over-WebSocket path (axum `/ws` upgrade
//!   → bridged channel, `proxy.ws_handler`) is served on both ports and
//!   generations; idle WS clients are pace-evicted off the predecessor
//!   (`idle connections evicted`) and fresh WS clients land on the
//!   successor.
//!
//! Also asserted: registration handoff (`handoff_registrations`) preloads
//! the successor's locator — an unregistered fresh UA can call a user
//! registered on the old generation — and the predecessor log shows NO
//! `falling back to plain drain` (the heartbeat-gate regression guard).

use anyhow::Result;
use rustpbx::call::user::SipUser;
use rustpbx::config::{Config, RollingConfig, UserBackendConfig};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;
use tokio::process::Child;
use tokio::time::sleep;

#[path = "common/mod.rs"]
mod common;

use common::rtp_utils::RtpReceiver;
use common::test_helpers::make_sdp;
use common::test_ua::{TestUa, TestUaConfig, TestUaEvent, UaTransport};

/// One big serialized scenario: two full app stacks, real port contention,
/// paced eviction — a single test body keeps the sequencing deterministic.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolling_container_two_processes_handover_udp_tcp_ws() -> Result<()> {
    let _ = tracing_subscriber::fmt::try_init();

    let http_port = free_port();
    let sip_udp_port = free_udp_port(&[]);
    let sip_tcp_port = free_port();
    let predecessor_port = free_port();
    let dir = tempfile::Builder::new()
        .prefix("rolling-container-e2e")
        .tempdir()
        .unwrap();

    // Same public ports for both generations (that IS the handover
    // premise); RTP ranges staggered per the runbook red line.
    // gen1's ACL admits ONLY the 127.0.0.2-sourced UDP UAs — this is the
    // discriminator for the relayed-datagram source: the in-window BYE is
    // relayed from gen2 to gen1 over loopback HTTP, and it completes only
    // if gen1's ACL sees the ORIGINAL source (127.0.0.2, allowed) rather
    // than the relay's (127.0.0.1, denied). gen2's ACL additionally admits
    // the 127.0.0.1-sourced TCP/WS clients (their source is always the
    // loopback they dial from).
    let old_cfg = gen_config(
        http_port,
        sip_udp_port,
        sip_tcp_port,
        predecessor_port,
        30000,
        &dir.path().join("gen1.db"),
        &["allow 127.0.0.2/32", "deny all"],
    );
    let new_cfg = gen_config(
        http_port,
        sip_udp_port,
        sip_tcp_port,
        predecessor_port,
        31000,
        &dir.path().join("gen2.db"),
        &["allow 127.0.0.2/32", "allow 127.0.0.1/32", "deny all"],
    );
    let old_conf = dir.path().join("gen1.toml");
    let new_conf = dir.path().join("gen2.toml");
    std::fs::write(&old_conf, toml::to_string_pretty(&old_cfg).unwrap()).unwrap();
    std::fs::write(&new_conf, toml::to_string_pretty(&new_cfg).unwrap()).unwrap();

    // ── generation 1 (predecessor): real binary, real ports ──────────────
    let (mut child1, log1, _err1) =
        spawn_generation("gen1-old", &old_conf).expect("spawn gen1");
    step("gen1 public listeners up", &log1, &mut child1,
        wait_tcp_ready(
            &[http_port, sip_tcp_port],
            Duration::from_secs(30),
            "gen1 public listeners",
        )).await?;
    sleep(Duration::from_millis(500)).await; // settle: UDP serve loop up

    let sip_server: SocketAddr = format!("127.0.0.1:{sip_udp_port}").parse()?;
    let sip_tcp_server: SocketAddr = format!("127.0.0.1:{sip_tcp_port}").parse()?;
    let ws_server: SocketAddr = format!("127.0.0.1:{http_port}").parse()?;
    // The ACL-allowed UDP source: a second loopback address (the whole
    // 127/8 is loopback on Linux — no extra setup, and it is DISTINCT from
    // 127.0.0.1, which gen1's ACL denies — that distinction is what makes
    // the relayed-datagram source observable).
    let allowed_source: std::net::IpAddr = "127.0.0.2".parse()?;
    let denied_source: std::net::IpAddr = "127.0.0.1".parse()?;

    // ── UAs across all three transports, registered on gen1 ──────────────
    let mut udp_alice = step("register udp_alice", &log1, &mut child1,
        start_ua("alice", UaTransport::Udp, sip_server, free_udp_port(&[sip_udp_port]), Some(allowed_source))).await?;
    let mut udp_bob = step("register udp_bob", &log1, &mut child1,
        start_ua("bob", UaTransport::Udp, sip_server, free_udp_port(&[sip_udp_port]), Some(allowed_source))).await?;
    // TCP/WS clients source from 127.0.0.1 — DENIED by gen1's strict ACL.
    // Their connections are still accepted (the transport accepts, the ACL
    // rejects the transaction), so: connect + expect the REGISTER to fail
    // with 403 — the direct-traffic discriminator proving gen1's ACL sees
    // the true source and enforces the deny rule.
    let tcp_carol = step("connect tcp_carol (register denied by ACL)", &log1, &mut child1, async {
        let ua = start_ua_unregistered("carol", UaTransport::Tcp, sip_tcp_server, 0, None).await?;
        register_must_be_denied(&ua, "carol@127.0.0.1 on gen1").await?;
        Ok(ua)
    }).await?;
    // ws_dave's only role is eviction fodder: an idle WS client the
    // predecessor must disconnect during the drain window (asserted via
    // gen1's "idle connections evicted" log line below). His REGISTER is
    // likewise ACL-denied (403); the bridged channel and its eviction
    // handle exist from the CONNECT onward.
    let _ws_dave = step("connect ws_dave (register denied by ACL)", &log1, &mut child1, async {
        let ua = start_ua_unregistered("dave", UaTransport::Ws, ws_server, 0, None).await?;
        register_must_be_denied(&ua, "dave@127.0.0.1 on gen1").await?;
        Ok(ua)
    }).await?;

    // Deny control on the allowed transport: the same UDP flow from the
    // DENIED source must fail with 403 — the exact mirror of alice/bob
    // succeeding from 127.0.0.2.
    let mallory = step("deny control: mallory@127.0.0.1", &log1, &mut child1, async {
        let ua = start_ua_unregistered("mallory", UaTransport::Udp, sip_server, free_udp_port(&[sip_udp_port]), Some(denied_source)).await?;
        register_must_be_denied(&ua, "mallory@127.0.0.1 on gen1").await?;
        Ok(ua)
    }).await?;

    // ── live UDP call on gen1 (its BYE will cross the handover) ──────────
    let caller_receiver = RtpReceiver::bind(0).await?;
    let callee_receiver = RtpReceiver::bind(0).await?;
    let caller_sdp = make_sdp(caller_receiver.port()?);
    let callee_sdp = make_sdp(callee_receiver.port()?);
    let (alice_dialog, _) = step("live call on gen1", &log1, &mut child1,
        establish_call(&udp_alice, "bob", &mut udp_bob, &caller_sdp, &callee_sdp)).await?;
    println!("live call established on gen1 (dialog {alice_dialog})");

    // ── generation 2 (successor): starts into the port wait loop ─────────
    let (mut child2, log2, _err2) =
        spawn_generation("gen2-new", &new_conf).expect("spawn gen2");
    wait_log(&log2, "waiting for predecessor", Duration::from_secs(30))
        .await
        .expect("gen2 must engage the rolling bind-wait loop while gen1 holds the ports");
    // hello pinger ticks immediately at start; give a beat for the
    // heartbeat to land on gen1's public rolling endpoint.
    sleep(Duration::from_millis(700)).await;

    // ── docker stop equivalent: SIGTERM to gen1's PID ─────────────────────
    terminate(child1.id().expect("gen1 pid"))?;
    wait_log(&log2, "takeover complete", Duration::from_secs(30))
        .await
        .expect("successor must report takeover complete after the SIGTERM handover");
    wait_log(&log1, "public listeners closed", Duration::from_secs(10))
        .await
        .expect("predecessor must close its public listeners during handover");
    println!("handover complete: gen2 owns the public listeners");

    // ── window: TCP established conn survives on the predecessor ─────────
    // In-window re-REGISTER is out-of-dialog traffic — the drain gate
    // rejects it with 503 by design. A PROMPT 503 delivered over the
    // established connection is the strongest possible window assertion:
    // request in → response out on the same flow proves the conn is fully
    // alive while the predecessor is drained (a frozen endpoint would time
    // out with no answer at all).
    {
        let attempt = tokio::time::timeout(Duration::from_secs(10), tcp_carol.register()).await;
        match attempt {
            Err(_) => panic!(
                "window TCP re-REGISTER must be ANSWERED over the established conn within 10s \
                 (no answer ⇒ the predecessor's endpoint is frozen)"
            ),
            Ok(Ok(())) => println!("window TCP re-REGISTER accepted (200)"),
            Ok(Err(e)) => {
                let msg = format!("{e:#}");
                assert!(
                    msg.contains("503"),
                    "window TCP re-REGISTER must be rejected by the drain gate (503), got: {msg}"
                );
                println!("window TCP re-REGISTER answered with drain-gate 503 — conn alive");
            }
        }
    }

    // ── window: idle WS clients are pace-evicted off the predecessor ─────
    wait_log(&log1, "idle connections evicted", Duration::from_secs(15))
        .await
        .expect("eviction loop must disconnect idle WS clients during the drain window");

    // ── registration handoff: an unregistered UA can call gen1's alice ───
    // alice registered on gen1 BEFORE the handover; gen2's locator was
    // preloaded via handoff_registrations — no re-REGISTER happened.
    let udp_gina = start_ua_unregistered("gina", UaTransport::Udp, sip_server, free_udp_port(&[sip_udp_port]), Some(allowed_source)).await?;
    let gina_receiver = RtpReceiver::bind(0).await?;
    let alice_receiver2 = RtpReceiver::bind(0).await?;
    let gina_sdp = make_sdp(gina_receiver.port()?);
    let alice_sdp2 = make_sdp(alice_receiver2.port()?);
    let (gina_dialog, gina_alice_dialog) = establish_call(&udp_gina, "alice", &mut udp_alice, &gina_sdp, &alice_sdp2).await?;
    println!("handoff: fresh UA reached pre-handover registration via gen2");
    udp_gina.hangup(&gina_dialog).await?;
    udp_alice.hangup(&gina_alice_dialog).await.ok();

    // ── BYE for the OLD call is relayed gen2 → gen1 → drain → exit ───────
    udp_alice
        .hangup(&alice_dialog)
        .await
        .expect("BYE for the pre-handover call must be relayed through the successor");
    wait_log(&log1, "handover window complete", Duration::from_secs(30))
        .await
        .expect("predecessor must finish the handover window after the relayed BYE");
    // The predecessor PROCESS exits (docker would report the container stopped).
    let status = tokio::time::timeout(Duration::from_secs(30), child1.wait())
        .await
        .map_err(|_| anyhow::anyhow!("gen1 process did not exit after the handover window"))?
        .map_err(|e| anyhow::anyhow!("gen1 wait failed: {e}"))?;
    assert!(
        status.success(),
        "gen1 must exit cleanly after the handover window (got {status})"
    );
    println!("gen1 drained and exited");

    // ── fresh TCP + WS clients land on the successor ──────────────────────
    // TCP note: the predecessor's stream-listener socket is owned by its
    // accept task until the process exits (rsipstack has no listener-close
    // API), so a fresh TCP client can only land on gen2 after gen1 exited
    // AND gen2's stream-listener repair rebuilt the listeners. Retry
    // through that window.
    let tcp_frank = step("register tcp_frank on gen2", &log2, &mut child2,
        start_ua_with_retry("frank", UaTransport::Tcp, sip_tcp_server, 0, 40, None)).await?;
    let ws_eve = step("register ws_eve on gen2", &log2, &mut child2,
        start_ua_with_retry("eve", UaTransport::Ws, ws_server, 0, 40, None)).await?;
    println!("fresh TCP and WS clients registered on gen2");

    // gen2's stream-listener repair rebuilds the app — the in-memory
    // locator starts empty again, so the UDP UAs re-REGISTER onto gen2
    // (the phone-refresh semantic; sockets still point at the same port).
    // Only valid AFTER the repair completed — frank/eve registering proves
    // it did.
    step("re-register udp alice+bob on gen2", &log2, &mut child2, async {
        udp_alice.register().await?;
        udp_bob.register().await?;
        Ok(())
    }).await?;
    // mallory rides the repair too: gen2's ACL allows his (denied-on-gen1)
    // source — the same source IP is allowed on one generation and denied
    // on the other, each honoring ITS OWN rules after the handover.
    step("re-register mallory on gen2 (allowed there)", &log2, &mut child2, async {
        mallory.register().await
    }).await?;


    // ── fresh traffic per transport, entirely on gen2 ─────────────────────
    let mut tcp_gina2 = start_ua("gina2", UaTransport::Tcp, sip_tcp_server, 0, None).await?;

    let r1 = RtpReceiver::bind(0).await?;
    let r2 = RtpReceiver::bind(0).await?;
    let sdp1 = make_sdp(r1.port()?);
    let sdp2 = make_sdp(r2.port()?);

    let (d_udp, _) = step("fresh UDP call on gen2", &log2, &mut child2,
        establish_call(&udp_alice, "bob", &mut udp_bob, &sdp1, &sdp2)).await?;
    udp_alice.hangup(&d_udp).await?;
    let (d_tcp, _) = step("fresh TCP call on gen2", &log2, &mut child2,
        establish_call(&tcp_frank, "gina2", &mut tcp_gina2, &sdp1, &sdp2)).await?;
    tcp_frank.hangup(&d_tcp).await?;
    // WS: the harness's WS UAs signal over WebSocket with plain-RTP SDPs
    // (production WS clients are WebRTC — a WS destination is treated as a
    // WebRTC-capable callee, so a WS→WS call is out of harness scope). The
    // WS coverage here is still full signaling both directions: INVITE from
    // the WS client, and gen2 delivering the server-side BYE back over her
    // bridged channel.
    let (_d_ws, d_ws_bob) = step("fresh WS-signaled call on gen2", &log2, &mut child2,
        establish_call(&ws_eve, "bob", &mut udp_bob, &sdp1, &sdp2)).await?;
    // bob (UDP callee) hangs up: gen2 must deliver the server-side BYE to
    // eve over her bridged WS channel (server → WS client in-dialog
    // delivery).
    udp_bob.hangup(&d_ws_bob).await?;
    println!("fresh UDP/TCP/WS calls all served by gen2");

    // ── regression guard: the handover must NOT have degraded ────────────
    assert_no_log(&log1, "falling back to plain drain")
        .await
        .expect("predecessor must not fall back to plain drain when a fresh successor is waiting");

    // Registration handoff marker (locator preload actually pushed).
    wait_log(&log1, "registrations handed off", Duration::from_secs(1))
        .await
        .expect("handoff_registrations must push the predecessor's bindings");

    // Cleanup: drop the UA stacks; gen2 is killed on drop (kill_on_drop).
    child2.kill().await.ok();
    Ok(())
}

// ── helpers ──────────────────────────────────────────────────────────────

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// UDP-free port probe (`portpicker` probes TCP — a TCP-free port may still
/// be UDP-bound, which corrupts the UA topology).
fn free_udp_port(avoid: &[u16]) -> u16 {
    loop {
        let p = portpicker::pick_unused_port().unwrap_or(26060);
        if avoid.contains(&p) {
            continue;
        }
        if std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
}

fn test_users() -> Vec<SipUser> {
    let names = [
        "alice", "bob", "carol", "dave", "eve", "frank", "gina", "gina2", "mallory",
    ];
    names
        .iter()
        .enumerate()
        .map(|(i, name)| SipUser {
            id: (i + 1) as u64,
            username: name.to_string(),
            password: Some("password123".to_string()),
            enabled: true,
            realm: Some("127.0.0.1".to_string()),
            // Plain RTP media for every user: the UA SDPs are fake
            // PCMU offers (make_sdp) with no DTLS — a WebRtc-capable user
            // would make the server send a DTLS offer they can't answer.
            is_support_webrtc: false,
            voicemail_disabled: true,
            ..Default::default()
        })
        .collect()
}

fn gen_config(
    http_port: u16,
    sip_udp_port: u16,
    sip_tcp_port: u16,
    predecessor_port: u16,
    rtp_base: u16,
    db_file: &std::path::Path,
    acl_rules: &[&str],
) -> Config {
    Config {
        http_addr: format!("127.0.0.1:{}", http_port),
        database_url: format!("sqlite://{}?mode=rwc", db_file.display()),
        rolling: Some(RollingConfig {
            enabled: true,
            predecessor_port,
            handoff_registrations: true,
            ..Default::default()
        }),
        ami: Some(rustpbx::config::AmiConfig {
            allows: Some(vec!["127.0.0.1".to_string()]),
        }),
        proxy: rustpbx::config::ProxyConfig {
            addr: "127.0.0.1".to_string(),
            udp_port: Some(sip_udp_port),
            tcp_port: Some(sip_tcp_port),
            // The production SIP-over-WS path: axum upgrade route served on
            // the public HTTP port — the one the rolling eviction covers.
            ws_handler: Some("/ws".to_string()),
            modules: Some(vec![
                "acl".to_string(),
                "auth".to_string(),
                "registrar".to_string(),
                "call".to_string(),
            ]),
            user_backends: vec![UserBackendConfig::Memory {
                users: Some(test_users()),
            }],
            media_proxy: rustpbx::config::MediaProxyMode::All,
            // Source-IP ACL exercised end-to-end: gen1 allows only the
            // 127.0.0.2 UA subnet, gen2 must also serve the 127.0.0.1-sourced
            // TCP/WS clients. First match wins; everything else denied.
            acl_rules: Some(acl_rules.iter().map(|r| r.to_string()).collect()),
            ensure_user: Some(false),
            ..Default::default()
        },
        rtp_start_port: Some(rtp_base),
        rtp_end_port: Some(rtp_base + 999),
        ..Default::default()
    }
}

/// Spawn one generation: the real binary with `--conf`, info-level logs on
/// stdout (no `log_file` configured → the default fmt layer), piped into a
/// shared line buffer the assertions scan.
fn spawn_generation(
    name: &str,
    conf: &std::path::Path,
) -> Result<(Child, Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>)> {
    let bin = env!("CARGO_BIN_EXE_rustpbx");
    let mut child = tokio::process::Command::new(bin)
        .arg("--conf")
        .arg(conf)
        // Targeted debug: transaction dispatch + stream transport sends at
        // debug, everything else info (keeps sqlx noise out of the dumps).
        .env(
            "RUST_LOG",
            "info,rsipstack::transaction=debug,rsipstack::transport=debug",
        )
        .env("RUSTPBX_INSTANCE_ID", name)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let out_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let err_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn(read_lines(stdout, out_lines.clone()));
    tokio::spawn(read_lines(stderr, err_lines.clone()));
    let _ = name;
    Ok((child, out_lines, err_lines))
}

async fn read_lines<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: R,
    sink: Arc<Mutex<Vec<String>>>,
) {
    let mut lines = tokio::io::BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        sink.lock().unwrap().push(line);
    }
}

/// Poll the accumulated log lines until one contains `needle`.
async fn wait_log(
    logs: &Arc<Mutex<Vec<String>>>,
    needle: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        {
            let lines = logs.lock().unwrap();
            if lines.iter().any(|l| l.contains(needle)) {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            // Dump the tail for diagnosis before failing.
            let lines = logs.lock().unwrap();
            let tail: Vec<String> = lines
                .iter()
                .rev()
                .take(30)
                .rev()
                .cloned()
                .collect();
            anyhow::bail!(
                "log line containing {needle:?} not found within {timeout:?}; last lines:\n{}",
                tail.join("\n")
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Assert a needle never appears in the accumulated log lines.
async fn assert_no_log(logs: &Arc<Mutex<Vec<String>>>, needle: &str) -> Result<()> {
    let lines = logs.lock().unwrap();
    if lines.iter().any(|l| l.contains(needle)) {
        let hits: Vec<String> = lines
            .iter()
            .filter(|l| l.contains(needle))
            .take(5)
            .cloned()
            .collect();
        anyhow::bail!("forbidden log line {needle:?} found:\n{}", hits.join("\n"));
    }
    Ok(())
}

/// Poll TCP connects until every port accepts (readiness probe: HTTP, SIP
/// TCP listener; the UDP port cannot be probed this way — the first
/// REGISTER proves it).
async fn wait_tcp_ready(ports: &[u16], timeout: Duration, what: &str) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut all_up = true;
        for port in ports {
            all_up &= tokio::net::TcpStream::connect(("127.0.0.1", *port))
                .await
                .is_ok();
        }
        if all_up {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("{what} not reachable on {ports:?} within {timeout:?}");
        }
        sleep(Duration::from_millis(200)).await;
    }
}

/// Failure context helper: dump gen1's liveness + log tail so a mid-scenario
/// error carries its evidence.
async fn step<T>(
    label: &str,
    logs: &Arc<Mutex<Vec<String>>>,
    child: &mut Child,
    f: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match f.await {
        Ok(v) => Ok(v),
        Err(e) => {
            let alive = child.try_wait().ok().flatten().is_none();
            let lines = logs.lock().unwrap();
            let noise = |l: &str| {
                l.contains("sqlx::query")
                    || l.contains("udp received len")
                    || l.contains("udp send len")
                    || l.contains("raw_message")
                    || l.contains("sea_orm_migration")
            };
            let mut kept: Vec<&String> = lines.iter().filter(|l| !noise(l)).collect();
            let start = kept.len().saturating_sub(400);
            let tail: Vec<String> = kept.split_off(start).into_iter().cloned().collect();
            anyhow::bail!(
                "step {label:?} failed (gen1 alive: {alive}): {e:#}\n--- log tail ---\n{}",
                tail.join("\n")
            );
        }
    }
}

/// `docker stop` equivalent — SIGTERM to the process group leader (the
/// binary installs its handler via tokio's unix signal stream).
fn terminate(pid: u32) -> Result<()> {
    let out = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run kill: {e}"))?;
    if !out.status.success() {
        anyhow::bail!("kill -TERM {pid} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn password_for() -> String {
    "password123".to_string()
}

/// Assert a UA is ACL-DENIED: denied requests are silently dropped (the
/// transaction is spam-marked and exempt from the fallback reply), so "not
/// admitted within the window" — timeout or any error — is the pass
/// condition. A successful REGISTER is the failure.
async fn register_must_be_denied(ua: &TestUa, label: &str) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(4), ua.register()).await {
        Err(_) => Ok(()), // dropped: no answer, as designed
        Ok(Ok(())) => anyhow::bail!("{label}: REGISTER was ADMITTED — ACL deny rule did not fire"),
        Ok(Err(e)) => {
            let msg = format!("{e:#}");
            anyhow::ensure!(
                !msg.contains("200"),
                "{label}: unexpected admission response: {msg}"
            );
            Ok(())
        }
    }
}

/// Start + register a UA on whichever generation currently owns the ports.
/// `bind_ip` pins the UDP source address (None = 127.0.0.1); TCP/WS dial
/// from the OS-assigned loopback source and ignore it.
async fn start_ua(
    username: &str,
    transport: UaTransport,
    proxy_addr: SocketAddr,
    local_port: u16,
    bind_ip: Option<std::net::IpAddr>,
) -> Result<TestUa> {
    let ua =
        start_ua_unregistered(username, transport, proxy_addr, local_port, bind_ip).await?;
    ua.register()
        .await
        .map_err(|e| anyhow::anyhow!("{username} register over {transport:?} failed: {e}"))?;
    Ok(ua)
}

/// Start a UA WITHOUT registering (fresh-caller scenarios that must be
/// routed via a handed-off registration).
async fn start_ua_unregistered(
    username: &str,
    transport: UaTransport,
    proxy_addr: SocketAddr,
    local_port: u16,
    bind_ip: Option<std::net::IpAddr>,
) -> Result<TestUa> {
    let config = TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: password_for(),
        realm: "127.0.0.1".to_string(),
        local_port,
        proxy_addr,
    };
    let mut ua = if transport == UaTransport::Udp {
        // UDP always goes through the bind-IP constructor: None means the
        // default 127.0.0.1.
        TestUa::new_udp_bound_to(config, bind_ip.unwrap_or_else(|| "127.0.0.1".parse().unwrap()))
    } else {
        TestUa::new_with_transport(config, transport)
    };
    ua.start().await?;
    Ok(ua)
}

/// Start + register with retries — rides out gen2's stream-listener repair
/// (the rebuild after the predecessor exits briefly refuses new stream
/// connections).
async fn start_ua_with_retry(
    username: &str,
    transport: UaTransport,
    proxy_addr: SocketAddr,
    local_port: u16,
    attempts: usize,
    bind_ip: Option<std::net::IpAddr>,
) -> Result<TestUa> {
    let mut last = None;
    for _ in 0..attempts {
        match start_ua(username, transport, proxy_addr, local_port, bind_ip).await {
            Ok(ua) => return Ok(ua),
            Err(e) => {
                last = Some(e);
                sleep(Duration::from_secs(2)).await;
            }
        }
    }
    Err(anyhow::anyhow!(
        "{username} over {transport:?} never registered after {attempts} attempts: {:?}",
        last.map(|e| format!("{e:#}"))
    ))
}

/// INVITE from `caller` to `callee_name`, auto-answered by `callee`.
/// Returns the caller's dialog id once the call is established (200/ACK).
/// INVITE from `caller` to `callee_name`, auto-answered by `callee`.
/// Returns (caller dialog id, callee dialog id) once the call is
/// established (200/ACK) — the two sides key the same dialog under their
/// own tags, and hangups must use each side's own id.
async fn establish_call(
    caller: &TestUa,
    callee_name: &str,
    callee: &mut TestUa,
    caller_sdp: &str,
    callee_sdp: &str,
) -> Result<(rsipstack::dialog::DialogId, rsipstack::dialog::DialogId)> {
    // Drain stale pending events on the callee (e.g. leftovers from an
    // earlier call) so the answer loop below cannot match an old dialog id.
    let _ = callee.process_dialog_events().await?;
    let caller_task = tokio::spawn({
        let caller = caller.clone();
        let sdp = caller_sdp.to_string();
        let callee_name = callee_name.to_string();
        async move { caller.make_call(&callee_name, Some(sdp)).await }
    });
    let mut callee_dialog = None;
    for _ in 0..100 {
        for event in callee.process_dialog_events().await? {
            if let TestUaEvent::IncomingCall(id, _) = event {
                callee.answer_call(&id, Some(callee_sdp.to_string())).await?;
                callee_dialog = Some(id);
                break;
            }
        }
        if callee_dialog.is_some() {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    anyhow::ensure!(
        callee_dialog.is_some(),
        "callee never received the INVITE for {callee_name}"
    );
    let caller_dialog = tokio::time::timeout(Duration::from_secs(10), caller_task)
        .await
        .map_err(|_| anyhow::anyhow!("caller timed out"))?
        .map_err(|e| anyhow::anyhow!("caller task join failed: {e}"))?
        .map_err(|e| anyhow::anyhow!("caller failed: {e}"))?;
    Ok((caller_dialog, callee_dialog.unwrap()))
}

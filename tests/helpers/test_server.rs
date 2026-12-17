// tests/helpers/test_server.rs
//
// `TestPbx` — a minimal in-process RustPBX server that combines:
//   * a real SipServer bound to a random UDP port
//   * an Axum HTTP server with the `/rwi` WebSocket endpoint
//
// This is used by E2E tests that need a real SIP stack to exchange SIP/SDP.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Extension,
    extract::{Query, ws::WebSocketUpgrade},
    http::HeaderMap,
    routing::get,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use rustpbx::{
    call::app::agent_registry::AgentRegistry,
    callrecord::CallRecordSender,
    config::ProxyConfig,
    proxy::{
        active_call_registry::ActiveProxyCallRegistry,
        auth::AuthModule,
        call::{CallModule, DialplanInspector},
        registrar::RegistrarModule,
        routing::{RouteQueueConfig, RouteRule},
        server::{SipServerBuilder, SipServerRef},
    },
    rwi::{
        RwiAuth, RwiAuthRef, RwiGateway, RwiGatewayRef,
        auth::{RwiConfig, RwiTokenConfig},
        handler::rwi_ws_handler,
    },
};

pub const TEST_TOKEN: &str = "e2e-test-token";

/// Optional injections for TestPbx startup.
#[derive(Default)]
pub struct TestPbxInject {
    /// Override the full proxy config (port/address will still be normalized for tests).
    pub proxy_config: Option<ProxyConfig>,
    /// Inject embedded routes into proxy config.
    pub routes: Option<Vec<RouteRule>>,
    /// Inject embedded queues into proxy config.
    pub queues: Option<HashMap<String, RouteQueueConfig>>,
    /// Inject custom AgentRegistry (e.g. skill-group resolver).
    pub agent_registry: Option<Arc<dyn AgentRegistry>>,
    /// Additional dialplan inspectors to register (e.g. SBC JSON-RPC).
    pub dialplan_inspectors: Vec<Box<dyn DialplanInspector>>,
    /// Addon registry for commercial addons (voicemail, etc.).
    /// The caller must initialize addons and run migrations before passing.
    pub addon_registry: Option<Arc<rustpbx::addons::registry::AddonRegistry>>,
    /// CDR record sender — if set, CDR records will be sent here.
    pub callrecord_sender: Option<CallRecordSender>,
}

/// A running in-process PBX with a real SIP stack and an RWI WebSocket endpoint.
pub struct TestPbx {
    /// Base WebSocket URL for connecting RWI clients, e.g. `ws://127.0.0.1:<port>/rwi/v1`.
    pub rwi_url: String,
    /// SIP port this server is listening on (UDP).
    pub sip_port: u16,
    /// `127.0.0.1` IP where the SIP server is bound.
    pub sip_addr: String,
    /// RWI gateway — can be used to inject events in tests.
    pub gateway: RwiGatewayRef,
    /// Shared call registry (same instance as in the SipServer).
    pub registry: Arc<ActiveProxyCallRegistry>,
    /// Cancellation token — cancel to shut everything down.
    pub cancel_token: CancellationToken,
    /// Shared SIP server reference for outbound originate tests.
    pub sip_server: Option<SipServerRef>,
    /// Shared conference manager (cloned from the SipServer).
    pub conference_manager: Option<Arc<rustpbx::call::runtime::ConferenceManager>>,
}

impl TestPbx {
    /// Start a TestPbx bound to the given `sip_port`.
    ///
    /// Use `portpicker::pick_unused_port().unwrap()` to choose ports.
    pub async fn start(sip_port: u16) -> Self {
        Self::start_with_inject(sip_port, TestPbxInject::default()).await
    }

    /// Start TestPbx with injectable config components (routes/queues/agent-registry).
    pub async fn start_with_inject(sip_port: u16, inject: TestPbxInject) -> Self {
        let cancel_token = CancellationToken::new();

        // ── Build SipServer ──────────────────────────────────────────────────
        let mut cfg = inject.proxy_config.unwrap_or_else(|| ProxyConfig {
            addr: "127.0.0.1".to_string(),
            udp_port: Some(sip_port),
            ..Default::default()
        });
        cfg.addr = "127.0.0.1".to_string();
        cfg.udp_port = Some(sip_port);
        if let Some(routes) = inject.routes {
            cfg.routes = Some(routes);
        }
        if let Some(queues) = inject.queues {
            cfg.queues = queues;
        }

        let proxy_config = Arc::new(cfg);

        let mut builder = SipServerBuilder::new(proxy_config.clone())
            .with_cancel_token(cancel_token.child_token());
        builder = builder
            .register_module("registrar", |inner, config| {
                Ok(Box::new(RegistrarModule::new(inner, config)))
            })
            .register_module("auth", |inner, _config| {
                Ok(Box::new(AuthModule::new(
                    inner.clone(),
                    inner.proxy_config.load_full(),
                )))
            })
            .register_module("call", |inner, config| {
                Ok(Box::new(CallModule::new(config, inner)))
            });
        if let Some(agent_registry) = inject.agent_registry {
            builder = builder.with_agent_registry(agent_registry);
        }
        if let Some(reg) = inject.addon_registry {
            builder = builder.with_addon_registry(Some(reg));
        }
        if let Some(sender) = inject.callrecord_sender {
            builder = builder.with_callrecord_sender(Some(sender));
        }
        for inspector in inject.dialplan_inspectors {
            builder = builder.with_dialplan_inspector_entry(
                rustpbx::proxy::routing::inspector_stack::OrderedDialplanInspector::new(
                    "test.anonymous",
                    rustpbx::proxy::routing::stack::RoutingPhase::PreRoute,
                    0,
                    rustpbx::proxy::routing::stack::EvalMode::PreRoute,
                    inspector,
                ),
            );
        }

        let sip_server = builder.build().await.expect("SipServer build failed");

        let sip_server_ref: SipServerRef = sip_server.get_inner();
        let registry = sip_server_ref.active_call_registry.clone();

        // Spawn the SIP serving loop
        {
            let ct = cancel_token.child_token();
            rustpbx::utils::spawn(async move {
                tokio::select! {
                    _ = ct.cancelled() => {}
                    res = sip_server.serve() => {
                        if let Err(e) = res {
                            tracing::error!("SipServer serve error: {e:?}");
                        }
                    }
                }
            });
        }

        // ── Build RWI components ─────────────────────────────────────────────
        let rwi_config = RwiConfig {
            tokens: vec![RwiTokenConfig {
                token: TEST_TOKEN.to_string(),
                // The harness exercises every RWI command family: grant all
                // scopes (enforcement is pinned by the handler unit test).
                scopes: vec!["*".to_string()],
                description: None,
                }],
            ..Default::default()
        };
        let auth: RwiAuthRef = Arc::new(tokio::sync::RwLock::new(RwiAuth::new(&rwi_config)));
        let gateway: RwiGatewayRef = Arc::new(parking_lot::RwLock::new(RwiGateway::new()));

        // ── Build Axum router with RWI endpoint ──────────────────────────────
        let auth_c = auth.clone();
        let gw_c = gateway.clone();
        let reg_c = registry.clone();
        let srv_c = Some(sip_server_ref.clone());

        let router = axum::Router::new().route(
            "/rwi/v1",
            get(
                move |client_addr: rustpbx::handler::middleware::clientaddr::ClientAddr,
                      ws: WebSocketUpgrade,
                      Query(params): Query<HashMap<String, String>>,
                      headers: HeaderMap| {
                    let a = auth_c.clone();
                    let g = gw_c.clone();
                    let r = reg_c.clone();
                    let s = srv_c.clone();
                    async move {
                        rwi_ws_handler(
                            client_addr,
                            ws,
                            Query(params),
                            Extension(a),
                            Extension(g),
                            Extension(r),
                            Extension(s),
                            headers,
                            rustpbx::audit::AuditWriter::disabled(),
                        )
                        .await
                    }
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_port = listener.local_addr().unwrap().port();

        let ct = cancel_token.child_token();
        rustpbx::utils::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled().await })
                .await
                .unwrap();
        });

        let rwi_url = format!("ws://127.0.0.1:{}/rwi/v1", http_port);

        Self {
            rwi_url,
            sip_port,
            sip_addr: "127.0.0.1".to_string(),
            gateway,
            registry,
            cancel_token,
            sip_server: Some(sip_server_ref.clone()),
            conference_manager: Some(sip_server_ref.conference_manager.clone()),
        }
    }

    /// Return the SIP address string: `127.0.0.1:<sip_port>`.
    pub fn sip_host(&self) -> String {
        format!("{}:{}", self.sip_addr, self.sip_port)
    }

    /// Shut down the server.
    pub fn stop(&self) {
        self.cancel_token.cancel();
    }
}

impl Drop for TestPbx {
    fn drop(&mut self) {
        self.cancel_token.cancel();
    }
}

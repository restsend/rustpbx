use crate::common::test_ua::{TestUa, TestUaConfig, TestUaEvent};
use anyhow::Result;
use rustpbx::callrecord::{CallRecordHook, CallRecordManagerBuilder, CallRecordSender};
use rustpbx::config::ProxyConfig;
use rustpbx::proxy::acl::AclModule;
use rustpbx::proxy::call::CallModule;
use rustpbx::proxy::registrar::RegistrarModule;
use rustpbx::proxy::server::{SipServer, SipServerBuilder};
use rustpbx::proxy::user::MemoryUserBackend;
use rustpbx_crypto::FieldCipher;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

/// Review 2026-12-16 #2 end to end over real SIP: a completed call's CDR row
/// must keep the customer number, the `metadata.user_data` bag and the whole
/// `leg_timeline` column in ciphertext — no plaintext copy beside the
/// encrypted columns — while the post-call signaling-fragment update still
/// composes into the (enveloped) metadata, and the read path restores the
/// plaintexts.
const CALLER: &str = "510001";
const CALLEE: &str = "510002";

/// Opaque envelope: the payload goes in REVERSED, so a `contains(plaintext)`
/// assertion cannot self-match the way an `e1.cdr.<plaintext>` fake would
/// (2026-12-15 self-review list, item 4).
#[derive(Default)]
struct ReversedCipher;

#[async_trait::async_trait]
impl FieldCipher for ReversedCipher {
    fn is_enabled(&self) -> bool {
        true
    }

    fn is_encoded(&self, value: &str) -> bool {
        value.starts_with("e1.cdr.")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|value| {
                let reversed: String = value.chars().rev().collect();
                format!("e1.cdr.{reversed}")
            })
            .collect())
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        Ok(values
            .iter()
            .map(|value| {
                value
                    .strip_prefix("e1.cdr.")
                    .map(|payload| payload.chars().rev().collect::<String>())
                    .unwrap_or_else(|| value.to_string())
            })
            .collect())
    }

    async fn encode_for_query(&self, plaintext: &str) -> anyhow::Result<Vec<String>> {
        Ok(vec![self.encode_many(std::slice::from_ref(&plaintext)).await?.remove(0)])
    }
}

#[derive(Default)]
struct CompletedHook {
    completed: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CallRecordHook for CompletedHook {
    async fn on_record_enrich(
        &self,
        records: &mut [rustpbx::callrecord::CallRecord],
    ) -> anyhow::Result<()> {
        // Simulate the session having carried attached business data and leg
        // timeline events (a plain on-net call produces neither): the
        // persist path must envelope both stored copies.
        for record in records {
            let metadata = record.details.metadata.get_or_insert_with(Default::default);
            metadata.insert(
                "user_data".to_string(),
                serde_json::json!({
                    "kz_ani": CALLER,
                    "kz_GVPID": "s_1",
                }),
            );
            record.leg_timeline.add_event(
                "leg-1".to_string(),
                rustpbx::callrecord::LegTimelineEventType::Added,
                None,
                Some(serde_json::json!({ "uri": format!("sip:{CALLER}@host") })),
            );
        }
        Ok(())
    }

    async fn on_record_completed(
        &self,
        records: &mut [rustpbx::callrecord::CallRecord],
    ) -> anyhow::Result<()> {
        for record in records {
            self.completed
                .lock()
                .unwrap()
                .push(record.call_id.clone());
        }
        Ok(())
    }
}

async fn start_node(
    locator_db: &str,
    port: u16,
    cdr_sender: CallRecordSender,
) -> Result<Arc<SipServer>> {
    let config = ProxyConfig {
        addr: "127.0.0.1".to_string(),
        udp_port: Some(port),
        modules: Some(vec![
            "acl".to_string(),
            "registrar".to_string(),
            "call".to_string(),
        ]),
        ensure_user: Some(false),
        ..Default::default()
    };
    let config = Arc::new(config);

    let locator = rustpbx::proxy::locator_db::DbLocator::new(locator_db.to_string()).await?;
    let cancel = CancellationToken::new();

    let server = Arc::new(
        SipServerBuilder::new(config)
            .with_user_backend(Box::new(MemoryUserBackend::new(None)))
            .with_locator(Box::new(locator))
            .with_cancel_token(cancel)
            .with_callrecord_sender(Some(cdr_sender))
            .register_module("acl", |inner, config| AclModule::create(inner, config))
            .register_module("registrar", |inner, config| {
                Ok(Box::new(RegistrarModule::new(inner, config)))
            })
            .register_module("call", |inner, config| {
                Ok(Box::new(CallModule::new(config, inner)))
            })
            .build()
            .await?,
    );

    let run = server.clone();
    rustpbx::utils::spawn(async move {
        run.serve().await.ok();
    });

    Ok(server)
}

async fn create_ua(username: &str, proxy_addr: SocketAddr, port: u16) -> Result<TestUa> {
    let config = TestUaConfig {
        webrtc: false,
        username: username.to_string(),
        password: "password".to_string(),
        realm: "127.0.0.1".to_string(),
        local_port: port,
        proxy_addr,
    };

    let mut ua = TestUa::new(config);
    ua.start().await?;
    ua.register().await?;
    Ok(ua)
}

#[tokio::test]
async fn field_cipher_cdr_shapes_end_to_end() -> Result<()> {
    let locator_db = NamedTempFile::new()?;
    let locator_url = format!("sqlite:{}", locator_db.path().to_string_lossy());
    let cdr_db_file = NamedTempFile::new()?;
    let cdr_db =
        rustpbx::models::connect_db(&format!("sqlite://{}", cdr_db_file.path().display()), None)
            .await?;
    rustpbx::models::migration::Migrator::up(&cdr_db, None).await?;

    let port = portpicker::pick_unused_port().unwrap_or(17080);
    let cipher: Arc<dyn FieldCipher> = Arc::new(ReversedCipher);

    let manager = CallRecordManagerBuilder::new()
        .with_main_db(cdr_db.clone())
        .with_batch_size(1)
        .with_cipher(cipher.clone())
        .with_hook(Box::new(CompletedHook::default()))
        .build()
        .await?;

    let sender = manager.sender.clone();
    let manager_task = tokio::spawn({
        let mut manager = manager;
        async move { manager.serve().await }
    });

    let server = start_node(&locator_url, port, sender).await?;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let proxy: SocketAddr = format!("127.0.0.1:{port}").parse()?;
    let cp_port = portpicker::pick_unused_port().unwrap_or(27080);
    let dp_port = portpicker::pick_unused_port().unwrap_or(27081);
    let caller = Arc::new(create_ua(CALLER, proxy, cp_port).await?);
    let callee = create_ua(CALLEE, proxy, dp_port).await?;

    tokio::time::sleep(Duration::from_millis(250)).await;

    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n";

    let call = tokio::spawn({
        let caller = caller.clone();
        let sdp = sdp.to_string();
        async move { caller.make_call(CALLEE, Some(sdp)).await }
    });

    let mut callee_dialog_id = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while callee_dialog_id.is_none() && std::time::Instant::now() < deadline {
        let events = callee.process_dialog_events().await?;
        for event in events {
            if let TestUaEvent::IncomingCall(id, _) = event {
                callee.answer_call(&id, Some(sdp.to_string())).await?;
                callee_dialog_id = Some(id);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let callee_dialog_id = callee_dialog_id.expect("the call must ring the callee");
    let caller_dialog_id = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("the caller task must finish")??;

    // Let some media/leg timeline events land, then hang up.
    tokio::time::sleep(Duration::from_millis(300)).await;
    caller.hangup(&caller_dialog_id).await?;

    // Wait for the saver to persist the row.
    let call_id: String = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let rows = rustpbx::models::call_record::Entity::find()
                .all(&cdr_db)
                .await
                .unwrap_or_default();
            if let Some(row) = rows.first() {
                return Ok::<String, anyhow::Error>(row.call_id.clone());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the CDR row must land")?;
    drop(callee_dialog_id);
    manager_task.abort();

    let row = rustpbx::models::call_record::Entity::find()
        .filter(rustpbx::models::call_record::Column::CallId.eq(call_id.clone()))
        .one(&cdr_db)
        .await?
        .expect("row");

    // 1. The number/URI columns are enveloped and carry no plaintext.
    for (name, value) in [
        ("from_number", row.from_number.as_ref()),
        ("to_number", row.to_number.as_ref()),
        ("caller_uri", row.caller_uri.as_ref()),
        ("callee_uri", row.callee_uri.as_ref()),
    ] {
        let value = value.expect("sensitive column populated");
        assert!(
            value.starts_with("e1.cdr."),
            "{name} must be enveloped: {value}"
        );
        assert!(
            !value.contains(CALLER) && !value.contains(CALLEE),
            "{name} leaked plaintext: {value}"
        );
    }

    // 2. metadata.user_data is one envelope string, no plaintext bag.
    let stored_user_data = row
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("user_data"))
        .and_then(|value| value.as_str())
        .expect("user_data stored as an envelope string");
    assert!(stored_user_data.starts_with("e1.cdr."), "{stored_user_data}");
    assert!(!stored_user_data.contains(CALLER), "{stored_user_data}");

    // 3. leg_timeline is one envelope string too.
    let stored_timeline = row
        .leg_timeline
        .as_ref()
        .and_then(|value| value.as_str())
        .expect("leg_timeline stored as an envelope string");
    assert!(stored_timeline.starts_with("e1.cdr."), "{stored_timeline}");
    assert!(
        !stored_timeline.contains(CALLER) && !stored_timeline.contains(CALLEE),
        "timeline leaked plaintext: {stored_timeline}"
    );
    assert!(
        !stored_timeline.contains(CALLER) && !stored_timeline.contains(CALLEE),
        "timeline leaked plaintext: {stored_timeline}"
    );

    // 4. The post-call fragment update composes into the enveloped metadata
    // without disturbing the envelopes (the retired SQL JSON path and the
    // new locked Rust path must both keep them intact).
    rustpbx::models::call_record::update_sipflow_fragment(
        &cdr_db,
        &call_id,
        "node-b",
        "https://example.invalid/node-b.jsonl",
    )
    .await?;
    let row = rustpbx::models::call_record::Entity::find()
        .filter(rustpbx::models::call_record::Column::CallId.eq(call_id.clone()))
        .one(&cdr_db)
        .await?
        .expect("row");
    let metadata = row.metadata.as_ref().unwrap();
    assert_eq!(
        metadata["sipflow_fragments"]["node-b"],
        "https://example.invalid/node-b.jsonl"
    );
    assert!(
        metadata["user_data"]
            .as_str()
            .unwrap()
            .starts_with("e1.cdr."),
        "user_data envelope must survive the fragment update"
    );

    // 4b. The rewrite columns follow the same protection when populated.
    for (name, value) in [
        ("rewrite_original_from", row.rewrite_original_from.as_ref()),
        ("rewrite_original_to", row.rewrite_original_to.as_ref()),
    ] {
        if let Some(value) = value {
            assert!(
                value.starts_with("e1.cdr.") || value.is_empty(),
                "{name} must be enveloped when populated: {value}"
            );
        }
    }

    // 5. The read path restores the plaintexts: connected_callee decodes
    // back to the raw SIP URI (a plain string, not JSON), the trace to the
    // event array.
    let decoded = cipher.decode_many(&[
        row.from_number.as_deref().unwrap(),
        row.metadata.as_ref().unwrap()["user_data"]
            .as_str()
            .unwrap(),
        row.leg_timeline.as_ref().unwrap().as_str().unwrap(),
        row.metadata.as_ref().unwrap()["connected_callee"]
            .as_str()
            .unwrap(),
        row.metadata.as_ref().unwrap()["trace"].as_str().unwrap(),
    ])
    .await?;
    assert!(decoded[0].contains(CALLER), "{decoded:?}");
    let restored_user_data: serde_json::Value = serde_json::from_str(&decoded[1])?;
    assert_eq!(restored_user_data["kz_ani"], CALLER);
    let restored_timeline: serde_json::Value = serde_json::from_str(&decoded[2])?;
    assert!(restored_timeline["events"].as_array().unwrap().len() > 0);
    assert!(
        decoded[3].starts_with("sip:") && !decoded[3].contains("e1.cdr."),
        "connected_callee restored as the raw SIP URI: {}",
        decoded[3]
    );
    let restored_trace: serde_json::Value = serde_json::from_str(&decoded[4])?;
    assert!(restored_trace.is_array());

    Ok(())
}

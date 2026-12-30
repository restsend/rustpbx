use crate::mail::MailConfig;
use crate::rwi::auth::RwiConfig;
use crate::{
    call::{CallRecordingConfig, DialDirection, QueuePlan, user::SipUser},
    proxy::routing::{MatchConditions, RouteQueueConfig, RouteRule, TrunkConfig},
    storage::StorageConfig,
};
use anyhow::{Error, Result};
use clap::Parser;
use ipnet::IpNet;
use rsipstack::dialog::invitation::InviteOption;
use rsipstack::sip::StatusCode;
use rustpbx_models::DatabasePoolConfig;
use rustrtc::IceServer;
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::{BTreeMap, HashMap}, net::IpAddr, path::PathBuf};

/// Default AMI HTTP endpoint path.
pub const DEFAULT_AMI_PATH: &str = "/ami/v1";
/// Default SIP-over-WebSocket handler path.
pub const DEFAULT_WS_PATH: &str = "/ws";
/// Default ICE servers endpoint path.
pub const DEFAULT_ICE_SERVERS_PATH: &str = "/iceservers";
/// Default IVR editor mode.
pub const DEFAULT_IVR_MODE: &str = "tree";
/// Product brand name.
pub const BRAND_NAME: &str = "RustPBX";

/// Encoding of passwords minted for shared-secret (TURN REST) entries.
/// - `Base64` (default): padded Base64 over HMAC-SHA1, as issued by coturn.
/// - `Hex`: lowercase hex over the same digest, as verified by miuturn's
///   short-term credential manager.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CredentialEncoding {
    #[default]
    Base64,
    Hex,
}

/// An ICE server with optional settings for issuing temporary browser credentials.
#[derive(Clone, Deserialize, Serialize)]
pub struct IceServerConfig {
    #[serde(flatten)]
    pub server: IceServer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrete: Option<String>,
    /// Temporary credential lifetime in seconds; defaults to one hour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<u64>,
    /// Encoding of the minted TURN REST password; defaults to Base64
    /// (coturn-compatible). Use `hex` when the TURN server is miuturn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<CredentialEncoding>,
}

impl std::fmt::Debug for IceServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServerConfig")
            .field("server", &self.server)
            .field("secrete", &self.secrete.as_ref().map(|_| "[redacted]"))
            .field("lifetime", &self.lifetime)
            .field("encoding", &self.encoding)
            .finish()
    }
}

/// Resolve browser ICE configuration from ICE server entries at the given
/// Unix time (seconds). Static entries are preserved; shared-secret TURN
/// credentials are minted per call and never cached server-side.
pub fn mint_ice_servers(entries: &[IceServerConfig], now: u64) -> Result<Vec<IceServer>> {
    let mut servers = Vec::new();
    for entry in entries {
        let Some(secret) = &entry.secrete else {
            servers.push(entry.server.clone());
            continue;
        };
        use hmac::{Hmac, KeyInit, Mac};

        let turn = &entry.server;
        let user = turn.username.as_deref().unwrap_or("rustpbx");
        let lifetime = entry.lifetime.unwrap_or(3600);
        anyhow::ensure!(!secret.is_empty(), "ice_servers.secrete must not be empty");
        anyhow::ensure!(
            turn.credential.is_none(),
            "ice_servers cannot combine secrete and credential"
        );
        anyhow::ensure!(
            turn.credential_type == rustrtc::IceCredentialType::Password,
            "ice_servers.secrete requires password credentials"
        );
        anyhow::ensure!(
            !turn.urls.is_empty()
                && turn.urls.iter().all(|url| {
                    url.strip_prefix("turn:")
                        .or_else(|| url.strip_prefix("turns:"))
                        .is_some_and(|host| !host.is_empty())
                }),
            "ice_servers with secrete must contain TURN URLs"
        );
        anyhow::ensure!(
            !user.is_empty() && !user.contains(':'),
            "ice_servers with secrete require a nonempty username suffix without a colon"
        );
        anyhow::ensure!(lifetime > 0, "ice_servers.lifetime must be positive");
        let expires = now
            .checked_add(lifetime)
            .ok_or_else(|| anyhow::anyhow!("ice_servers.lifetime overflows expiry"))?;
        let username = format!("{}:{}", expires, user);
        let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret.as_bytes())?;
        mac.update(username.as_bytes());
        let digest = mac.finalize().into_bytes();
        // TURN REST passwords use standard padded Base64, as in coturn;
        // miuturn's short-term credential manager instead verifies hex.
        let credential = match entry.encoding.unwrap_or_default() {
            CredentialEncoding::Base64 => {
                use base64::{Engine as _, engine::general_purpose::STANDARD};
                STANDARD.encode(digest)
            }
            CredentialEncoding::Hex => hex::encode(digest),
        };
        servers.push(turn.clone().with_credential(username, credential));
    }
    Ok(servers)
}

#[derive(Parser, Debug)]
#[command(version)]
pub(crate) struct Cli {
    #[clap(long, default_value = "rustpbx.toml")]
    pub conf: Option<String>,
}

pub(crate) fn default_config_recorder_path() -> String {
    #[cfg(target_os = "windows")]
    return "./config/recorders".to_string();
    #[cfg(not(target_os = "windows"))]
    return "./config/recorders".to_string();
}

fn default_config_http_addr() -> String {
    "0.0.0.0:8080".to_string()
}
/// `[audit]` — audit-trail settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditConfig {
    /// Entries older than this are swept periodically. 0 = keep forever.
    #[serde(default = "default_audit_retention_days")]
    pub retention_days: u32,
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            retention_days: default_audit_retention_days(),
        }
    }
}

fn default_audit_retention_days() -> u32 {
    90
}

fn default_ami_config() -> Option<AmiConfig> {
    Some(AmiConfig::default())
}
fn default_database_url() -> String {
    "sqlite://rustpbx.sqlite3".to_string()
}

fn default_console_session_secret() -> String {
    rsipstack::transaction::random_text(32)
}

fn default_console_base_path() -> String {
    "/console".to_string()
}

fn default_console_api_prefix() -> String {
    "/api".to_string()
}

fn default_config_rtp_start_port() -> Option<u16> {
    Some(12000)
}

fn default_config_rtp_end_port() -> Option<u16> {
    Some(42000)
}

fn default_config_webrtc_start_port() -> Option<u16> {
    Some(30000)
}

fn default_config_webrtc_end_port() -> Option<u16> {
    Some(60000)
}

fn default_useragent() -> Option<String> {
    Some(crate::version::get_useragent())
}

fn default_ua_block_scanners() -> bool {
    true
}

fn default_nat_fix() -> bool {
    true
}

fn default_callid_suffix() -> Option<String> {
    Some("miuda.ai".to_string())
}

fn default_session_id_length() -> usize {
    // Historical default: UUID v4 simple form (32 hex chars).
    crate::call::session_id::LENGTH_MAX
}

fn default_session_id_inherit_callid() -> bool {
    true
}

fn default_session_id_live_reentry_adopt() -> bool {
    true
}

fn default_user_backends() -> Vec<UserBackendConfig> {
    vec![UserBackendConfig::default()]
}

fn default_enable_latching() -> bool {
    true
}

fn default_latching_probation_max_packets() -> Option<u8> {
    Some(6)
}

fn default_rtp_timeout() -> Option<u64> {
    Some(60)
}

fn default_generated_config_dir() -> String {
    "./config".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RecordingDirection {
    Inbound,
    Outbound,
    Internal,
}

impl RecordingDirection {
    pub fn matches(&self, direction: &DialDirection) -> bool {
        matches!(
            (self, direction),
            (RecordingDirection::Inbound, DialDirection::Inbound)
                | (RecordingDirection::Outbound, DialDirection::Outbound)
                | (RecordingDirection::Internal, DialDirection::Internal)
        )
    }
}

/// A recording scope — a kind of call a policy can decide on its own.
///
/// Core names the scopes it can classify itself. An addon may define its own
/// scope (the name is the addon's) and decide it through its own hook; the
/// policy only stores the operator's answer for that name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RecordingScope {
    /// Every call, whatever its shape.
    WholeCall,
    /// A call between two local users.
    ExtensionToExtension,
    /// A call that grew into a conference / three-way conversation.
    ThreeWay,
    /// A leg this node adopted from a cluster peer for a call another node
    /// owns — the owner already records the call.
    ClusterChildLeg,
    /// A scope an addon defined.
    Other(String),
}

impl RecordingScope {
    /// The policy key naming this scope.
    pub fn key(&self) -> &str {
        match self {
            Self::WholeCall => "whole_call",
            Self::ExtensionToExtension => "extension_to_extension",
            Self::ThreeWay => "three_way",
            Self::ClusterChildLeg => "cluster_child_leg",
            Self::Other(name) => name,
        }
    }
}

/// What a policy says for a scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingScopeDecision {
    /// Record — decided by an explicit scope rule.
    Record,
    /// Do not record — decided by an explicit scope rule.
    Skip,
    /// No scope rule applied; the `directions` / `caller_*` / `callee_*`
    /// selectors decide.
    Inherit,
}

/// The shape of a call as far as recording is concerned.
///
/// Classified once, when the dialplan is built, from the settled call
/// direction; a call that grows into a conference is marked three-way at
/// that moment. The shape decides which scopes a policy consults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallShape {
    pub base: CallBaseShape,
    pub three_way: bool,
    /// This leg was adopted from a cluster peer for a call another node owns.
    pub cluster_child_leg: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CallBaseShape {
    #[default]
    Inbound,
    Outbound,
    /// Both parties are local users.
    ExtensionToExtension,
}

impl CallShape {
    /// The shape of a freshly classified call.
    pub fn classify(direction: &DialDirection) -> Self {
        let base = match direction {
            DialDirection::Inbound => CallBaseShape::Inbound,
            DialDirection::Outbound => CallBaseShape::Outbound,
            DialDirection::Internal => CallBaseShape::ExtensionToExtension,
        };
        Self {
            base,
            three_way: false,
            cluster_child_leg: false,
        }
    }

    /// The call grew into a conference / three-way conversation.
    pub fn mark_three_way(&mut self) {
        self.three_way = true;
    }

    /// Scopes a policy consults for this shape, most specific first.
    pub fn scope_chain(&self) -> Vec<RecordingScope> {
        let mut chain = Vec::with_capacity(4);
        if self.cluster_child_leg {
            chain.push(RecordingScope::ClusterChildLeg);
        }
        if self.three_way {
            chain.push(RecordingScope::ThreeWay);
        }
        if self.base == CallBaseShape::ExtensionToExtension {
            chain.push(RecordingScope::ExtensionToExtension);
        }
        chain.push(RecordingScope::WholeCall);
        chain
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecordingType {
    /// Local WAV file under `[recording].path`, archived by RecordingUploadHook.
    #[default]
    Local,
    /// WAV file uploaded via HTTP.
    Http,
    /// WAV file uploaded to S3-compatible storage.
    S3,
    /// RTP captured by SipflowRecorder into the `[sipflow]` backend.
    /// Media upload (if any) is handled by `[sipflow.upload].media`.
    Sipflow,
}

impl RecordingType {
    /// `local` / `http` / `s3` own file media; `sipflow` does not.
    pub fn is_file_media(self) -> bool {
        matches!(self, Self::Local | Self::Http | Self::S3)
    }
}

/// Signaling point at which `auto_start` installs the selected recorder.
#[derive(Debug, Clone, Deserialize, Serialize, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecordingAutoStartAt {
    /// Start as soon as the caller media connection is set up, whether that
    /// connection is exposed through a provisional or final response.
    #[default]
    Media,
    /// Wait until caller media is ready for the final 200 response.
    Answer,
}

#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, rename_all = "snake_case")]
pub struct RecordingPolicy {
    pub enabled: Option<bool>,
    #[serde(rename = "type")]
    pub recording_type: Option<RecordingType>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub directions: Vec<RecordingDirection>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub caller_allow: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub caller_deny: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub callee_allow: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub callee_deny: Vec<String>,
    pub auto_start: Option<bool>,
    pub auto_start_at: Option<RecordingAutoStartAt>,
    /// Routed applications exempt from auto recording. Only meaningful when
    /// `auto_start` is true: the listed targets install no auto recorder.
    /// Empty/omitted = auto-record everything (historical behaviour). With
    /// `["ivr"]`, IVR-routed calls record only via their smart-node
    /// `record start` actions, giving separate IVR / agent segments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_start_except: Vec<String>,
    /// Per-scope decisions, keyed by scope name: `whole_call`,
    /// `extension_to_extension`, `three_way`, `cluster_child_leg`, or a
    /// scope an addon defined. A scope present here decides every call of
    /// that shape outright (the selectors below are not consulted); a scope
    /// left out inherits from the more general one and, in the end, from the
    /// `directions` / `caller_*` / `callee_*` selectors — which is the
    /// behaviour of a policy without `scopes`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scopes: HashMap<String, bool>,
    /// Delete the recording of a call that was never answered (only early
    /// media was captured) instead of keeping and uploading it. Default false.
    pub discard_unanswered: Option<bool>,
    pub filename_pattern: Option<String>,
    /// Live file output rate in Hz; explicit values select resampled PCM WAV.
    pub samplerate: Option<u32>,
    /// Live file flush interval in milliseconds, not RTP packetization.
    pub ptime: Option<u32>,
    pub path: Option<String>,
    pub url: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    /// HTTP upload method for `type = "http"` (default `POST`).
    #[serde(default)]
    pub method: Option<String>,
    /// Multipart field carrying the binary payload (default `recording`).
    #[serde(default)]
    pub file_field: Option<String>,
    /// Multipart field carrying the payload as text (mutually exclusive with
    /// `file_field`). When set, the WAV/JSONL payload is sent as this text
    /// field instead of a binary file part.
    #[serde(default)]
    pub body_field: Option<String>,
    /// File name sent in the multipart part. Defaults to the local file name.
    #[serde(default)]
    pub file_name: Option<String>,
    /// MIME type of the binary payload (default `audio/wav`).
    #[serde(default)]
    pub content_type: Option<String>,
    /// Extra text form fields; values support `{call_id}` / `{track_id}` /
    /// `{filename}` / `{key}` placeholders.
    #[serde(default)]
    pub fields: Option<HashMap<String, String>>,
    /// Dot-path into a JSON response holding the uploaded object URL.
    #[serde(default)]
    pub response_url_path: Option<String>,
    /// Business-level success rule evaluated against the JSON response.
    #[serde(default)]
    pub response_success: Option<crate::http_util::SuccessRule>,
    /// TCP connect timeout in milliseconds (default 3000).
    #[serde(default)]
    pub connect_timeout_ms: Option<u64>,
    /// Total request timeout in milliseconds (default 10000).
    #[serde(default)]
    pub request_timeout_ms: Option<u64>,
    pub vendor: Option<crate::storage::S3Vendor>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub endpoint: Option<String>,
    pub root: Option<String>,
    /// Deprecated: ignored. Use `type = "local"|"http"|"s3"` for WAV media, or
    /// `type = "sipflow"` for SipFlow RTP capture. Kept for config compatibility.
    #[serde(default)]
    pub force_file: Option<bool>,
    /// Deprecated: use `stereo_mode` instead. Direct stereo channel swap,
    /// honoured only when no layer configures `stereo_mode`.
    #[serde(default)]
    pub stereo_swap: Option<bool>,
    /// Stereo channel assignment policy: `caller_left` (default),
    /// `callee_left` (≈ legacy `stereo_swap = true`), `external_left`
    /// (external party → left, internal → right) or `external_right`
    /// (external party → right, internal → left).
    /// The external policies fall back to caller-left / caller-right when the
    /// sides cannot be distinguished. Configuring this at any layer supersedes
    /// the legacy `stereo_swap`.
    #[serde(default)]
    pub stereo_mode: Option<crate::media::recorder::StereoChannelMode>,
    /// Local recording subdirectory layout: `daily` (default, `YYYYMMDD`) or
    /// `hourly` (`YYYYMMDD/HH`). Auto-generated recordings are written directly
    /// under `{path}/YYYYMMDD[/HH]/`.
    #[serde(default)]
    pub subdir: Option<String>,
    /// Lifetime in seconds of presigned download URLs generated on demand for
    /// S3-uploaded recordings. Defaults to 86400 (24h); the SigV4 signature
    /// used by S3/S3-compatible services (AWS, Aliyun OSS, Tencent COS…)
    /// caps validity at 7 days (604800), so larger values are clamped.
    #[serde(default)]
    pub signed_url_expiry_secs: Option<u64>,
    /// Background scan interval for `.upload_failed.*` markers (seconds).
    /// Default 60 when unset; set `0` to disable the retry worker.
    #[serde(default)]
    pub retry_interval_secs: Option<u64>,
    /// Max retry attempts per failed upload before giving up (marker kept).
    /// Default 30 (~30 min at 60s interval).
    #[serde(default)]
    pub retry_max_attempts: Option<u32>,
    /// Revive an exhausted retry budget once the marker has been quiet for
    /// this long (seconds): storage outages longer than the retry horizon
    /// recover automatically instead of stranding recordings forever. Every
    /// retry failure rewrites the marker file, refreshing its mtime, so the
    /// cadence becomes retry bursts separated by this much cool-down.
    /// Default 21600 (6 h); `0` disables revival.
    #[serde(default)]
    pub retry_revival_after_secs: Option<u64>,
    /// Upload completion SLA window in seconds (hangup/first-fail → success).
    /// Default 600 (10 minutes). Breaches increment a Prometheus counter.
    #[serde(default)]
    pub upload_sla_secs: Option<u64>,
    /// Keep the local recording file for N days **after a successful upload**
    /// before cleanup (acceptance §3.2.5 归档: 上传后本地保留 10 天). `0`
    /// (default) = delete immediately on upload success (historical
    /// behaviour). Files still pending upload (`.upload_failed` marker
    /// present) are never swept. Sweep runs on the retry worker cycle.
    #[serde(default)]
    pub keep_local_days: Option<u32>,
    /// System-managed outbound ringback stage: when true, every originate
    /// call records its pre-answer slice (`segment_type = "ringing"`) without
    /// needing the per-request `record` option, and the slice is KEPT when the
    /// call is answered (own upload target via `[recording.sources.ringing]`,
    /// own CDR segment). Unset/false preserves the historical behavior:
    /// ringback is captured only with a `record` option and deleted on answer.
    #[serde(default)]
    pub record_ringing: Option<bool>,
    /// Per-source S3 upload target overrides, keyed by canonical source tag
    /// (`full` / `ivr` / `agent` / `consult` / `ringing` / `voicemail` /
    /// `external`). Effective only when `type = "s3"`; each entry is an
    /// independent bucket (own vendor/endpoint/credentials). Media whose
    /// source has no entry uploads to the main bucket fields above.
    #[serde(default)]
    pub sources: Option<HashMap<String, RecordingS3Target>>,
    /// Video call recording (P2P per-leg MP4). Off by default; when enabled,
    /// a call whose negotiated SDP carries an H264 video m-line additionally
    /// records each leg's video as `{base}_caller.mp4` / `{base}_callee.mp4`
    /// next to the WAV artifact.
    #[serde(default)]
    pub video: Option<VideoRecordingConfig>,
}

/// `[recording.video]` — video recording options.
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq)]
pub struct VideoRecordingConfig {
    /// Master switch. Video recording additionally requires the call to have
    /// negotiated H264 video (`VideoPolicy::PassThrough` keeps video on the
    /// legs; `Strip` removes it, leaving a plain audio recording).
    #[serde(default)]
    pub enabled: bool,
    /// Video codec to record. Only `h264` is supported today (VP8 negotiated
    /// calls degrade to the audio-only WAV).
    #[serde(default)]
    pub codec: Option<String>,
}

impl VideoRecordingConfig {
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn h264_enabled(&self) -> bool {
        self.enabled
            && self
                .codec
                .as_deref()
                .map(|codec| codec.eq_ignore_ascii_case("h264"))
                .unwrap_or(true)
    }
}

/// One `[recording.sources.<tag>]` entry: an independent S3-compatible upload
/// target for a single recording source. `bucket` is required; every other
/// field is per-entry (a source target does NOT inherit the main `[recording]`
/// credentials/endpoint — specify what the target bucket needs).
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RecordingS3Target {
    pub bucket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<crate::storage::S3Vendor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Omitted/empty together selects anonymous/public access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Optional object-key prefix for this source's uploads (independent of
    /// the main `[recording].root`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

impl RecordingPolicy {
    /// Effective media destination, applying deprecated `force_file` as a
    /// migration hint (force file media when set true with `type = sipflow`).
    /// The operator's explicit answer for a scope, if any.
    pub fn scope_decision(&self, scope: &RecordingScope) -> RecordingScopeDecision {
        match self.scopes.get(scope.key()) {
            Some(true) => RecordingScopeDecision::Record,
            Some(false) => RecordingScopeDecision::Skip,
            None => RecordingScopeDecision::Inherit,
        }
    }

    /// Decision for a call of `shape`: the shape's own scope first, then the
    /// more general ones. `Inherit` means no scope rule applied and the
    /// `directions` / `caller_*` / `callee_*` selectors decide.
    pub fn decision_for_shape(&self, shape: &CallShape) -> RecordingScopeDecision {
        shape
            .scope_chain()
            .into_iter()
            .find_map(|scope| match self.scope_decision(&scope) {
                RecordingScopeDecision::Inherit => None,
                decided => Some(decided),
            })
            .unwrap_or(RecordingScopeDecision::Inherit)
    }

    /// What joining a conference means for a session's own recording.
    ///
    /// Returns `true` when the session's own recorder must stop at the join:
    ///
    /// - `three_way = false`: conferences are not recorded.
    /// - `three_way = true`: the conference is recorded as ONE file, by the
    ///   session that created the room — its recorded leg carries the
    ///   mixer's output, i.e. everyone else. That session keeps its recorder;
    ///   any other session stops its own, so one conversation never produces
    ///   a partial recording per participant.
    ///
    /// With no `three_way` rule nothing changes.
    pub fn conference_join_stops_session_recording(
        &self,
        shape: &CallShape,
        owns_room: bool,
    ) -> bool {
        match self.decision_for_shape(shape) {
            RecordingScopeDecision::Skip => true,
            RecordingScopeDecision::Record => !owns_room,
            RecordingScopeDecision::Inherit => false,
        }
    }

    pub fn effective_recording_type(&self) -> RecordingType {
        let mut ty = self.recording_type.unwrap_or_default();
        if self.force_file == Some(true) && ty == RecordingType::Sipflow {
            ty = RecordingType::Local;
        }
        ty
    }

    /// Whether auto-start covers a call routed to `app_name`
    /// (`dialplan.flow = Application { app_name }`); `None` for
    /// non-application flows (plain dial / queue / bridge). `auto_start_except`
    /// empty = everything is covered; listed targets (e.g. `"ivr"`) are
    /// exempt from the auto recorder.
    pub fn auto_start_covers_app(&self, app_name: Option<&str>) -> bool {
        if self.auto_start_except.is_empty() {
            return true;
        }
        // Non-application flows have no name to match — never exempt.
        let Some(app_name) = app_name else {
            return true;
        };
        !self
            .auto_start_except
            .iter()
            .any(|s| s.trim().eq_ignore_ascii_case(app_name.trim()))
    }

    pub fn new_recording_config(&self) -> CallRecordingConfig {
        crate::call::CallRecordingConfig {
            enabled: self.enabled.unwrap_or(false),
            auto_start: self.auto_start.unwrap_or(true),
            auto_start_at: self.auto_start_at.unwrap_or_default(),
            discard_unanswered: self.discard_unanswered.unwrap_or(false),
            recording_type: self.effective_recording_type(),
            stereo_swap: self.stereo_swap.unwrap_or(false),
            stereo_mode: self.stereo_mode,
            option: None,
        }
    }
    pub fn recorder_path(&self) -> String {
        self.path
            .as_ref()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .unwrap_or_else(default_config_recorder_path)
    }

    /// Merge `overrides` on top of `self` (`self` = lower-priority base such as
    /// global config, `overrides` = higher-priority layer such as trunk or
    /// dialplan). Every `Some` / non-empty field in `overrides` wins.
    pub fn merge_with(&self, overrides: &RecordingPolicy) -> RecordingPolicy {
        let mut merged = self.clone();
        if overrides.enabled.is_some() {
            merged.enabled = overrides.enabled;
        }
        if overrides.recording_type.is_some() {
            merged.recording_type = overrides.recording_type;
        }
        if !overrides.directions.is_empty() {
            merged.directions = overrides.directions.clone();
        }
        if !overrides.caller_allow.is_empty() {
            merged.caller_allow = overrides.caller_allow.clone();
        }
        if !overrides.caller_deny.is_empty() {
            merged.caller_deny = overrides.caller_deny.clone();
        }
        if !overrides.callee_allow.is_empty() {
            merged.callee_allow = overrides.callee_allow.clone();
        }
        if !overrides.callee_deny.is_empty() {
            merged.callee_deny = overrides.callee_deny.clone();
        }
        if overrides.auto_start.is_some() {
            merged.auto_start = overrides.auto_start;
        }
        if overrides.auto_start_at.is_some() {
            merged.auto_start_at = overrides.auto_start_at;
        }
        if !overrides.auto_start_except.is_empty() {
            merged.auto_start_except = overrides.auto_start_except.clone();
        }
        for (scope, record) in &overrides.scopes {
            merged.scopes.insert(scope.clone(), *record);
        }
        if overrides.discard_unanswered.is_some() {
            merged.discard_unanswered = overrides.discard_unanswered;
        }
        if overrides.filename_pattern.is_some() {
            merged.filename_pattern = overrides.filename_pattern.clone();
        }
        if overrides.samplerate.is_some() {
            merged.samplerate = overrides.samplerate;
        }
        if overrides.ptime.is_some() {
            merged.ptime = overrides.ptime;
        }
        if overrides
            .path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            merged.path = overrides.path.clone();
        }
        if overrides
            .subdir
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            merged.subdir = overrides.subdir.clone();
        }
        if overrides.stereo_swap.is_some() {
            merged.stereo_swap = overrides.stereo_swap;
        }
        if overrides.stereo_mode.is_some() {
            merged.stereo_mode = overrides.stereo_mode;
        }
        if overrides.url.is_some() {
            merged.url = overrides.url.clone();
        }
        if overrides.headers.is_some() {
            merged.headers = overrides.headers.clone();
        }
        if overrides.vendor.is_some() {
            merged.vendor = overrides.vendor.clone();
        }
        if overrides.bucket.is_some() {
            merged.bucket = overrides.bucket.clone();
        }
        if overrides.region.is_some() {
            merged.region = overrides.region.clone();
        }
        if overrides.access_key.is_some() {
            merged.access_key = overrides.access_key.clone();
        }
        if overrides.secret_key.is_some() {
            merged.secret_key = overrides.secret_key.clone();
        }
        if overrides.endpoint.is_some() {
            merged.endpoint = overrides.endpoint.clone();
        }
        if overrides.root.is_some() {
            merged.root = overrides.root.clone();
        }
        if overrides.force_file.is_some() {
            merged.force_file = overrides.force_file;
        }
        if overrides.video.is_some() {
            merged.video = overrides.video.clone();
        }
        merged
    }

    /// Target directory for new auto-generated recordings:
    /// `{path}/{YYYYMMDD}` (`daily`, default) or `{path}/{YYYYMMDD}/{HH}`
    /// (`hourly`). Explicit paths passed by RWI/IVR bypass this helper.
    pub fn recording_output_dir(&self, at: chrono::DateTime<chrono::Utc>) -> std::path::PathBuf {
        let subdir = crate::callrecord::RecordingSubdir::parse(self.subdir.as_deref());
        std::path::PathBuf::from(self.recorder_path()).join(subdir.relative_dir(at))
    }

    /// Build the generic HTTP upload config for `type = "http"`. Defaults
    /// preserve the historical wire format (multipart field `recording`,
    /// `audio/wav`). Returns `None` when no `url` is configured.
    pub fn http_upload_config(&self) -> Option<crate::http_util::HttpUploadConfig> {
        let url = self
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())?
            .to_string();
        Some(crate::http_util::HttpUploadConfig {
            url,
            method: self.method.clone(),
            headers: self.headers.clone(),
            file_field: self
                .file_field
                .clone()
                .or_else(|| Some("recording".to_string())),
            body_field: self.body_field.clone(),
            file_name: self.file_name.clone(),
            content_type: self
                .content_type
                .clone()
                .or_else(|| Some("audio/wav".to_string())),
            fields: self.fields.clone(),
            response_url_path: self.response_url_path.clone(),
            response_success: self.response_success.clone(),
            connect_timeout_ms: self.connect_timeout_ms,
            request_timeout_ms: self.request_timeout_ms,
        })
    }

    /// True when the `[recording]` upload path should handle WAV artifacts.
    pub fn uploads_recording(&self) -> bool {
        self.enabled.unwrap_or(false) && self.effective_recording_type().is_file_media()
    }

    /// Lifetime of on-demand presigned recording URLs, clamped to the SigV4
    /// 7-day maximum (see [`crate::storage::MAX_PRESIGN_EXPIRY_SECS`]).
    pub fn effective_signed_url_expiry_secs(&self) -> u64 {
        const DEFAULT_SIGNED_URL_EXPIRY_SECS: u64 = 86_400;
        self.signed_url_expiry_secs
            .unwrap_or(DEFAULT_SIGNED_URL_EXPIRY_SECS)
            .clamp(1, crate::storage::MAX_PRESIGN_EXPIRY_SECS)
    }

    /// Seconds between `.upload_failed.*` scan passes. `0` disables retry.
    pub fn effective_retry_interval_secs(&self) -> u64 {
        self.retry_interval_secs.unwrap_or(60)
    }

    pub fn effective_retry_max_attempts(&self) -> u32 {
        self.retry_max_attempts.unwrap_or(30).max(1)
    }

    /// Quiet-window revival of an exhausted retry budget; see
    /// `retry_revival_after_secs`.
    pub fn effective_retry_revival_after_secs(&self) -> u64 {
        self.retry_revival_after_secs.unwrap_or(21_600)
    }

    /// Hangup/fail → upload-success SLA window (default 10 minutes).
    pub fn effective_upload_sla_secs(&self) -> u64 {
        self.upload_sla_secs.unwrap_or(600).max(1)
    }

    /// Local retention (days) after a successful upload before cleanup.
    /// `0` = delete immediately on upload success (historical behaviour).
    pub fn effective_keep_local_days(&self) -> u32 {
        self.keep_local_days.unwrap_or(0)
    }

    /// Whether the system-managed outbound ringback stage should be recorded
    /// (`[recording].record_ringing`): captured for every originate call and
    /// kept even when the call is answered.
    pub fn record_ringing_enabled(&self) -> bool {
        self.record_ringing.unwrap_or(false)
    }

    pub fn ensure_defaults(&mut self) -> bool {
        if self
            .path
            .as_ref()
            .map(|p| p.trim().is_empty())
            .unwrap_or(true)
        {
            self.path = Some(default_config_recorder_path());
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    #[serde(default = "default_config_http_addr")]
    pub http_addr: String,
    #[serde(default)]
    pub http_gzip: bool,
    /// Trust `X-Forwarded-For` / `X-Real-IP` / `X-Client-IP` / `CF-Connecting-IP`
    /// (and `X-Forwarded-Proto`) headers when deriving the client address and
    /// request scheme. Only enable this when RustPBX sits behind a reverse
    /// proxy that overwrites these headers; otherwise any caller could spoof
    /// its source IP (and e.g. pass the AMI IP allowlist with
    /// `X-Forwarded-For: 127.0.0.1`). Default: false.
    #[serde(default)]
    pub trust_forward_headers: bool,
    pub https_addr: Option<String>,
    pub ssl_certificate: Option<String>,
    pub ssl_private_key: Option<String>,
    pub log_level: Option<String>,
    pub log_file: Option<String>,
    /// Optional local stats log path. When set, one JSON line is appended to
    /// this file every `stats_interval` seconds with system + PBX summary
    /// metrics (load, registrations, message volume, media loss, DB/tokio
    /// pressure) for local analysis without Prometheus. Empty/unset disables.
    pub stats_log: Option<String>,
    /// Local stats log refresh interval in seconds. Default 5.
    #[serde(default = "default_stats_interval")]
    pub stats_interval: u64,
    /// Seconds between `rustpbx_cdr_daily` rollup runs (today + yesterday
    /// re-aggregated from raw CDRs). Only the console's day-bucket trunk
    /// report reads that table. Default 300; 0 disables the rollup.
    #[serde(default = "default_cdr_rollup_interval")]
    pub cdr_rollup_interval: u64,
    /// Scheduled report maintenance (`[reporting]`). See [`ReportingConfig`].
    #[serde(default)]
    pub reporting: ReportingConfig,
    #[serde(default)]
    pub log_rotation: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_access_skip_paths: Vec<String>,
    pub proxy: ProxyConfig,

    pub external_ip: Option<String>,
    pub auto_external_ip: Option<String>,
    /// Public IP advertised in SIP Contact / dialog signaling. When unset,
    /// WAN destinations use `external_ip` (RTP). LAN destinations (see
    /// `local_networks`) always use `proxy.addr` when `contact_lan_use_bind`
    /// is true (default).
    pub sip_external_ip: Option<String>,
    /// Auto-detect `sip_external_ip` via HTTP (mutually exclusive with manual).
    pub auto_sip_external_ip: Option<String>,
    /// CIDR ranges treated as "local" for Contact host selection. Defaults to
    /// RFC1918 + loopback when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_networks: Vec<String>,
    /// When true (default), peers whose IP falls in `local_networks` receive a
    /// Contact host of `proxy.addr` instead of the public SIP/RTP IP.
    #[serde(default = "default_contact_lan_use_bind")]
    pub contact_lan_use_bind: bool,
    /// When true, SIP Contact always uses `proxy.addr` (never RTP/public IP).
    #[serde(default)]
    pub sip_contact_always_bind: bool,
    /// Named network profiles for trunk / route overrides (e.g. `wan`, `lan`,
    /// `overlay`). When `default_network_profile` is unset, the default profile
    /// is derived from the top-level global fields above.
    #[serde(default, rename = "network_profile", alias = "network_profiles")]
    pub network_profiles: Vec<NetworkProfile>,
    /// Optional default network profile id. When unset (or empty), the built-in
    /// `"default"` profile generated from top-level global config is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_network_profile: Option<String>,
    #[serde(default = "default_config_rtp_start_port")]
    pub rtp_start_port: Option<u16>,
    #[serde(default = "default_config_rtp_end_port")]
    pub rtp_end_port: Option<u16>,

    #[serde(default = "default_config_webrtc_start_port")]
    pub webrtc_port_start: Option<u16>,
    #[serde(default = "default_config_webrtc_end_port")]
    pub webrtc_port_end: Option<u16>,

    pub callrecord: Option<CallRecordConfig>,
    pub ice_servers: Option<Vec<IceServerConfig>>,
    /// Media server settings (comfort noise etc.).
    #[serde(default)]
    pub media: Option<MediaSection>,
    #[serde(default = "default_ami_config")]
    pub ami: Option<AmiConfig>,
    /// Audit-trail settings (`[audit]`). Default: rows are kept for 90 days;
    /// `retention_days = 0` keeps them forever.
    #[serde(default)]
    pub audit: Option<AuditConfig>,
    #[cfg(feature = "console")]
    pub console: Option<ConsoleConfig>,
    #[serde(default = "default_database_url")]
    pub database_url: String,
    #[serde(default)]
    pub database_pool: DatabasePoolConfig,
    #[serde(default)]
    pub recording: Option<RecordingPolicy>,
    #[serde(default)]
    pub demo_mode: bool,
    /// Explicit node identity (config-only; the former
    /// `RUSTPBX_INSTANCE_ID` environment override). When unset the identity
    /// falls back to the cluster peer self-match, then the system hostname.
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub storage: Option<StorageConfig>,
    #[serde(default)]
    pub sipflow: Option<SipFlowConfig>,
    #[serde(default)]
    pub licenses: Option<LicenseConfig>,
    /// SSO login broker (commerce builds only). Handlers are mounted only
    /// when `enabled = true` and the provider section validates.
    #[cfg(feature = "commerce")]
    #[serde(default)]
    pub sso: Option<SsoConfig>,
    /// Addon configuration sections (`[addons.<id>]`), passed through to
    /// the matching addon as raw TOML. Core never names addon-specific
    /// fields; each addon deserializes its own section in initialize().
    #[serde(default)]
    pub addons: HashMap<String, toml::Value>,
    /// Security hardening (auth-failure bans, alert webhook).
    #[serde(default)]
    pub security: Option<SecurityConfig>,
    #[serde(default)]
    pub mail: Option<MailConfig>,
    #[serde(default)]
    pub rwi: Option<RwiConfig>,
    #[serde(default)]
    pub rwi_webhook: Option<LocatorWebhookConfig>,
    #[serde(default)]
    pub cluster: Option<ClusterConfig>,
    #[serde(default)]
    pub outbound: Option<OutboundConfig>,
    /// Realtime (AI voice) endpoint presets — `[[realtime]]`. Referenced by
    /// name from the `realtime` call app; credentials never leave this
    /// section (see `RealtimePreset`).
    #[serde(default)]
    pub realtime: Option<Vec<RealtimePreset>>,
    /// Graceful shutdown (drain) tuning — see `GracefulShutdownConfig`.
    #[serde(default)]
    pub graceful_shutdown: Option<GracefulShutdownConfig>,
    /// Rolling process handover (container rolling release) — see
    /// [`RollingConfig`]. Disabled by default, including when the
    /// `[rolling]` section is absent. Opt in with `[rolling] enabled = true`.
    #[serde(default = "default_rolling_config")]
    pub rolling: Option<RollingConfig>,
    /// `[cipher]` section: at-rest encryption of persisted sensitive values
    /// (CDR columns / CDR JSON files / config secrets). Section absent →
    /// encryption off (everywhere passthrough). See `CipherConfig`.
    #[serde(default)]
    pub cipher: Option<CipherConfig>,
    /// Maximum size (in bytes) for audio files downloaded over HTTP from the
    /// console (queue prompts, voicemail prompts, ...). Defaults to 20 MB.
    #[serde(default = "default_max_audio_download_bytes")]
    pub max_audio_download_bytes: u64,
}

/// The `[reporting]` section: scheduled report maintenance on this node.
///
/// The scheduler runs only when `enabled` is true. Disabled by default to
/// avoid every cluster node writing the same pre-aggregations on upgrade;
/// enable it on exactly one node (via `config.toml` or the console Reports
/// page). The flag is hot-reloaded from `config.toml` on every scheduler
/// poll, so toggling it needs no restart.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ReportingConfig {
    /// Default false. Set true on one cluster node to run the scheduled
    /// report pre-aggregation jobs.
    #[serde(default = "default_reporting_enabled", alias = "enable")]
    pub enabled: bool,
}

fn default_reporting_enabled() -> bool {
    false
}

impl Default for ReportingConfig {
    fn default() -> Self {
        Self { enabled: false }
    }
}

/// The `[cipher]` section.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CipherConfig {
    /// Remote encryption service (`[cipher.http]`). Absent → encryption
    /// globally off. Reload can enable or retarget it; disabling a running
    /// cipher via reload is refused (see `rustpbx_crypto::reload`).
    #[serde(default)]
    pub http: Option<rustpbx_crypto::http::CipherHttpConfig>,
    /// Display masking of sensitive CDR values on console read paths
    /// (`[cipher.masking]`). Independent of the storage cipher: it also
    /// masks plaintext deployments. See `MaskingConfig`.
    #[serde(default)]
    pub masking: Option<MaskingConfig>,
    /// Substrings marking config string values as cipher-managed regardless
    /// of their key name (`[cipher] value_markers`). A value containing any
    /// marker is sent for decryption at load / encryption on save — covers
    /// keys like `database_url` whose values embed credentials via
    /// placeholders (`mysql://user:KMS_SECRET[...]@host`).
    #[serde(default)]
    pub value_markers: Vec<String>,
    /// What a CDR-scope write does when a value cannot be encrypted or its
    /// ciphertext does not fit the column: `plaintext` (default — the
    /// call's record is never lost), `mask` (store the display-masked
    /// value), or `fail_closed` (refuse the write). Credential and config
    /// writes are always fail-closed regardless of this setting.
    #[serde(default)]
    pub on_encode_error: rustpbx_crypto::OnEncodeError,
}

impl CipherConfig {
    /// The section to run with when a reload tries to disable a cipher that
    /// is already active: the previously effective http endpoint is kept,
    /// while masking / markers / write policy come from the freshly loaded
    /// document (they must never be silently reset).
    pub fn retaining_active_http(
        active_http: Option<&rustpbx_crypto::http::CipherHttpConfig>,
        fresh: Option<CipherConfig>,
    ) -> Option<CipherConfig> {
        match (active_http.cloned(), fresh) {
            (None, fresh) => fresh,
            (http, Some(fresh)) => Some(CipherConfig { http, ..fresh }),
            (Some(http), None) => Some(CipherConfig {
                http: Some(http),
                ..Default::default()
            }),
        }
    }
}

/// `[cipher.masking]` section: bulk/default console reads surface masked
/// numbers; the reveal-phone endpoint is the only plaintext exit.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MaskingConfig {
    /// Mask sensitive CDR values on console read paths (list / CSV /
    /// detail / cdr-json download). Default false.
    #[serde(default)]
    pub enabled: bool,
    /// Per-operator reveal-phone rate limit (requests per minute).
    #[serde(default = "default_reveal_rate_limit_per_min")]
    pub reveal_rate_limit_per_min: u32,
}

fn default_reveal_rate_limit_per_min() -> u32 {
    30
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClusterPeer {
    pub addr: String,
    pub sip_port: u16,
    pub ami_port: u16,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClusterConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<ClusterPeer>,
    /// Session registry backend: "db" (cluster default), "memory", or
    /// "noop"/"disabled" to explicitly disable it even with cluster peers set.
    #[serde(default = "default_session_registry_backend")]
    pub session_registry_backend: String,
    /// TTL for session records.  A crashed node's sessions are reclaimed after
    /// this duration by the SWEA sweeper.  Default 3600s (1 hour).
    #[serde(default = "default_session_registry_ttl")]
    pub session_registry_ttl_secs: u64,
    /// Interval at which the per-node heartbeat refreshes owned sessions.
    /// Default 30s.
    #[serde(default = "default_session_registry_heartbeat")]
    pub session_registry_heartbeat_secs: u64,
    /// Hard ceiling for any session row regardless of heartbeat freshness:
    /// rows whose `started_at` is older than this are treated as ghosts and
    /// swept even while the node keeps heartbeating. Default 43200s (12h).
    #[serde(default = "default_session_max_age")]
    pub session_max_age_secs: u64,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            peers: Vec::new(),
            session_registry_backend: default_session_registry_backend(),
            session_registry_ttl_secs: default_session_registry_ttl(),
            session_registry_heartbeat_secs: default_session_registry_heartbeat(),
            session_max_age_secs: default_session_max_age(),
        }
    }
}

/// The `[cluster].peers` entry that IS this node, matched by exact
/// `addr:sip_port` against concrete (non-wildcard) listener addresses.
pub fn match_self_peer_by_listeners<'a>(
    peers: &'a [ClusterPeer],
    local_addr_strs: &[String],
) -> Option<&'a ClusterPeer> {
    peers.iter().find(|p| {
        let peer_sip_addr = format!("{}:{}", p.addr, p.sip_port);
        local_addr_strs.iter().any(|la| la == &peer_sip_addr)
    })
}

/// The `[cluster].peers` entry whose `addr` is one of the host's network
/// interface IPs. Used when listeners are wildcard-bound (`0.0.0.0`/`::`) and
/// report no concrete address, and at early startup before any listener
/// exists (node-identity resolution — see `utils::init_instance_identity`).
pub fn match_self_peer_by_interfaces<'a>(
    peers: &'a [ClusterPeer],
    interface_ips: &std::collections::HashSet<String>,
) -> Option<&'a ClusterPeer> {
    peers.iter().find(|p| interface_ips.contains(&p.addr))
}

fn default_session_registry_backend() -> String {
    "db".to_string()
}

fn default_session_registry_ttl() -> u64 {
    3600
}

fn default_session_registry_heartbeat() -> u64 {
    30
}

fn default_session_max_age() -> u64 {
    43200
}

fn default_max_audio_download_bytes() -> u64 {
    crate::utils::MAX_AUDIO_DOWNLOAD_BYTES
}

fn default_stats_interval() -> u64 {
    5
}

fn default_cdr_rollup_interval() -> u64 {
    300
}

fn default_locale() -> String {
    "en".to_string()
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LocaleInfo {
    pub name: String,
    pub native_name: String,
}

fn default_locales() -> std::collections::HashMap<String, LocaleInfo> {
    let mut m = std::collections::HashMap::new();
    m.insert(
        "en".to_string(),
        LocaleInfo {
            name: "English".to_string(),
            native_name: "English".to_string(),
        },
    );
    m.insert(
        "zh".to_string(),
        LocaleInfo {
            name: "Chinese".to_string(),
            native_name: "中文".to_string(),
        },
    );
    m.insert(
        "de".to_string(),
        LocaleInfo {
            name: "German".to_string(),
            native_name: "Deutsch".to_string(),
        },
    );
    m.insert(
        "ja".to_string(),
        LocaleInfo {
            name: "Japanese".to_string(),
            native_name: "日本語".to_string(),
        },
    );
    m.insert(
        "ar".to_string(),
        LocaleInfo {
            name: "Arabic".to_string(),
            native_name: "العربية".to_string(),
        },
    );
    m
}

pub const GLOBAL_KEY_NAME: &str = "global";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LicenseConfig {
    #[serde(default)]
    pub addons: HashMap<String, String>,
    #[serde(default)]
    pub keys: HashMap<String, String>,
    #[serde(default)]
    pub enforce: bool,
    #[serde(default)]
    pub public_key: Option<String>,
    #[serde(default = "default_true")]
    pub allow_global: bool,
    /// Authorized email for license keys restricted to a specific address.
    /// Sent along with the key during online verification.
    #[serde(default)]
    pub email: Option<String>,
}

impl Default for LicenseConfig {
    fn default() -> Self {
        Self {
            addons: HashMap::new(),
            keys: HashMap::new(),
            enforce: false,
            public_key: None,
            allow_global: true,
            email: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SecurityConfig {
    #[serde(default)]
    pub bans: BanConfig,
    #[serde(default)]
    pub alerts: AlertsConfig,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            bans: BanConfig::default(),
            alerts: AlertsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BanConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ban_max_failures")]
    pub max_failures: u32,
    #[serde(default = "default_ban_window_secs")]
    pub window_secs: u64,
    #[serde(default = "default_ban_durations")]
    pub ban_durations_secs: Vec<u64>,
    #[serde(default)]
    pub protected_cidrs: Vec<String>,
    /// An unauthenticated 401/407 challenge whose Call-ID never completes a
    /// successful authenticated retry within this window counts as one auth
    /// failure. `0` disables unauthenticated-challenge accounting.
    #[serde(default = "default_challenge_settle_secs")]
    pub challenge_settle_secs: u64,
    /// Periodic DB reconcile interval for cluster-wide ban state. `0` disables
    /// the background reconcile task.
    #[serde(default = "default_reconcile_interval_secs")]
    pub reconcile_interval_secs: u64,
}

impl Default for BanConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_failures: default_ban_max_failures(),
            window_secs: default_ban_window_secs(),
            ban_durations_secs: default_ban_durations(),
            protected_cidrs: Vec::new(),
            challenge_settle_secs: default_challenge_settle_secs(),
            reconcile_interval_secs: default_reconcile_interval_secs(),
        }
    }
}

fn default_ban_max_failures() -> u32 {
    5
}

fn default_ban_window_secs() -> u64 {
    600
}

fn default_ban_durations() -> Vec<u64> {
    vec![3600, 86400, 604800]
}

fn default_challenge_settle_secs() -> u64 {
    15
}

fn default_reconcile_interval_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AlertsConfig {
    #[serde(default)]
    pub webhook_url: Option<String>,
}

impl LicenseConfig {
    pub fn get_license_for_addon(&self, addon_id: &str) -> Option<(String, String)> {
        self.addons.get(addon_id).and_then(|key_name| {
            self.keys
                .get(key_name)
                .map(|key_value| (key_name.clone(), key_value.clone()))
        })
    }

}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ConsoleConfig {
    #[serde(default = "default_console_session_secret")]
    pub session_secret: String,
    #[serde(default = "default_console_base_path")]
    pub base_path: String,
    /// API prefix for REST endpoints (default: "/api")
    /// All REST API endpoints will be prefixed with this path
    #[serde(default = "default_console_api_prefix")]
    pub api_prefix: String,
    #[serde(default)]
    pub allow_registration: bool,
    #[serde(default)]
    pub require_mfa: bool,
    #[serde(default)]
    pub secure_cookie: bool,
    pub alpine_js: Option<String>,
    pub tailwind_js: Option<String>,
    pub chart_js: Option<String>,
    pub jssip_js: Option<String>,
    /// Default locale code, e.g. "en" or "zh"
    #[serde(default = "default_locale")]
    pub locale_default: String,
    /// Supported locales map: code -> LocaleInfo
    #[serde(default = "default_locales")]
    pub locales: std::collections::HashMap<String, LocaleInfo>,
    /// Static files HTTP path prefix (default: "/static")
    pub static_path: Option<String>,
    /// Static API tokens for authenticating to /api endpoints.
    /// Each token has an optional list of scopes (e.g. ["call.control", "recording"]).
    #[serde(default)]
    pub api_tokens: Vec<ApiTokenConfig>,
    /// DEVELOPMENT ONLY. When true, the forgot-password flow renders the
    /// generated reset link on the page (and at debug log level) instead of
    /// leaving delivery to an out-of-band channel such as e-mail. Never enable
    /// on a production instance: anyone who can reach the page could reset any
    /// account whose e-mail address they know.
    #[serde(default)]
    pub expose_reset_link_dev: bool,
    /// Source-address ACL for the console, notably who may reach the
    /// unauthenticated bootstrap that creates the first (superuser) account.
    #[serde(default)]
    pub acl: ConsoleAclConfig,
}

/// Source-address ACL for the console registration endpoints
/// (`[console.acl]`).
///
/// The FIRST console account is created on the unauthenticated `/register`
/// page and automatically becomes the superuser, so by default only loopback
/// sources may bootstrap. `[console.acl] bootstrap` replaces that default
/// with an explicit allow-list (it does not implicitly keep loopback).
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct ConsoleAclConfig {
    /// Sources allowed to create the first (superuser) account. Supports
    /// exact IPs, CIDR ranges, and "*" (any). Unset = loopback only.
    #[serde(default)]
    pub bootstrap: Option<Vec<String>>,
    /// Optional restriction for the whole `/register` endpoint (bootstrap
    /// and later self-registration alike). Unset = no extra restriction;
    /// the registration policy still governs whether signup is open.
    #[serde(default)]
    pub registration: Option<Vec<String>>,
}

impl ConsoleAclConfig {
    /// Entry match semantics mirror `AmiConfig::is_allowed`: exact address,
    /// CIDR range, or the "*" wildcard.
    fn entry_allows(entry: &str, ip: IpAddr) -> bool {
        let entry = entry.trim();
        entry == "*"
            || entry
                .parse::<IpAddr>()
                .is_ok_and(|allowed| allowed == ip)
            || entry
                .parse::<IpNet>()
                .is_ok_and(|network| network.contains(&ip))
    }

    /// May requests from `ip` create the first (superuser) account? An unset
    /// list means the conservative default: loopback only.
    pub fn bootstrap_allows(&self, ip: IpAddr) -> bool {
        match &self.bootstrap {
            None => ip.is_loopback(),
            Some(entries) => entries.iter().any(|entry| Self::entry_allows(entry, ip)),
        }
    }

    /// May requests from `ip` reach `/register` at all? An unset list adds no
    /// address restriction (the registration policy still governs whether
    /// signup is open); a configured list must match.
    pub fn registration_allows(&self, ip: IpAddr) -> bool {
        match &self.registration {
            None => true,
            Some(entries) => entries.iter().any(|entry| Self::entry_allows(entry, ip)),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ApiTokenConfig {
    pub token: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// What the token is for. Surfaced in audit entries written for this
    /// token ("actor"), so operators can tell deployments' API keys apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            session_secret: default_console_session_secret(),
            base_path: default_console_base_path(),
            api_prefix: default_console_api_prefix(),
            allow_registration: false,
            require_mfa: false,
            secure_cookie: false,
            alpine_js: None,
            tailwind_js: None,
            chart_js: None,
            jssip_js: None,
            locale_default: default_locale(),
            locales: default_locales(),
            static_path: None,
            api_tokens: Vec::new(),
            expose_reset_link_dev: false,
            acl: ConsoleAclConfig::default(),
        }
    }
}

#[derive(Debug, Deserialize, Clone, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum UserBackendConfig {
    Memory {
        users: Option<Vec<SipUser>>,
    },
    Http {
        url: String,
        method: Option<String>,
        username_field: Option<String>,
        realm_field: Option<String>,
        request_uri_field: Option<String>,
        headers: Option<HashMap<String, String>>,
        sip_headers: Option<Vec<String>>,
        /// If set, enables one-shot token auth: when the SIP request carries
        /// this header, the token is forwarded to the HTTP service for
        /// immediate validation (skipping the 401/407 Digest challenge).
        token_header: Option<String>,
        /// HTTP request timeout in milliseconds (applies to both token auth
        /// and Digest password lookup). Default: 5000.
        http_timeout_ms: Option<u64>,
        /// Number of retries on HTTP failure. Default: 1.
        http_retry_count: Option<u32>,
        /// Delay between retries in milliseconds. Default: 500.
        http_retry_delay_ms: Option<u64>,
        /// Token cache TTL in seconds. 0 = disabled. Default: 0.
        token_cache_ttl_secs: Option<u64>,
        /// Maximum token cache entries (LRU eviction). Default: 10000.
        token_cache_size: Option<usize>,
    },
    Plain {
        path: String,
    },
    Database {
        url: Option<String>,
        table_name: Option<String>,
        id_column: Option<String>,
        username_column: Option<String>,
        password_column: Option<String>,
        enabled_column: Option<String>,
        realm_column: Option<String>,
    },
    Extension {
        #[serde(default)]
        database_url: Option<String>,
        #[serde(default)]
        ttl: Option<u64>,
    },
}

#[derive(Debug, Deserialize, Clone, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum LocatorConfig {
    #[default]
    Memory,
    Http {
        url: String,
        method: Option<String>,
        username_field: Option<String>,
        expires_field: Option<String>,
        realm_field: Option<String>,
        headers: Option<HashMap<String, String>>,
    },
    Database {
        url: String,
    },
}

pub use crate::storage::S3Vendor;

pub const DEFAULT_CALL_RECORD_CHANNEL_CAPACITY: usize = 2048;
pub const DEFAULT_CALL_RECORD_BATCH_SIZE: usize = 32;

fn default_call_record_channel_capacity() -> usize {
    DEFAULT_CALL_RECORD_CHANNEL_CAPACITY
}

fn default_call_record_batch_size() -> usize {
    DEFAULT_CALL_RECORD_BATCH_SIZE
}

#[derive(Debug, Deserialize, Clone, Serialize)]
pub struct CallRecordConfig {
    /// Bounded channel capacity used between call producers and the manager.
    #[serde(default = "default_call_record_channel_capacity")]
    pub channel_capacity: usize,
    /// Maximum number of records passed to hooks and the saver at once.
    #[serde(default = "default_call_record_batch_size")]
    pub batch_size: usize,
    /// Record the queueing-wait histogram `cdr_queue_latency_seconds`
    /// (record enqueued → manager dequeued). The save/push time itself is
    /// excluded; disabled by default.
    #[serde(default)]
    pub track_queue_latency: bool,
    /// Local directory where overflow CDRs are written when the primary
    /// CDR channel is full/closed or the batch save failed after retries.
    /// Defaults to `./config/cdr-fallback` so an overloaded database never
    /// loses the record entirely; set it to an empty string to disable the
    /// local overflow archive.
    #[serde(default = "default_call_record_fallback_dir")]
    pub fallback_dir: Option<String>,
    /// Interval between fallback-archive replay scans in seconds. Each scan
    /// re-ingests the overflow CDR files written while the database was
    /// unavailable; `0` disables the replay worker.
    #[serde(default = "default_call_record_fallback_replay_interval_secs")]
    pub fallback_replay_interval_secs: u64,
    /// Maximum overflow files re-ingested per scan so a long outage cannot
    /// turn one recovery tick into an unbounded insert stampede.
    #[serde(default = "default_call_record_fallback_replay_batch")]
    pub fallback_replay_batch: usize,
    #[serde(flatten)]
    pub storage: CallRecordStorageConfig,
}

impl CallRecordConfig {
    /// The resolved overflow archive directory: trimmed, with the empty
    /// string meaning disabled (read-only filesystem escape hatch).
    pub fn resolved_fallback_dir(&self) -> Option<&str> {
        self.fallback_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Deserialize, Clone, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum CallRecordStorageConfig {
    Local {
        #[serde(default = "default_call_record_local_root")]
        root: String,
    },
    S3 {
        vendor: S3Vendor,
        bucket: String,
        region: String,
        /// Omit (or leave empty) together with `secret_key` for anonymous /
        /// public access to S3-compatible stores that don't require keys.
        #[serde(default)]
        access_key: Option<String>,
        /// Omit (or leave empty) together with `access_key` for anonymous /
        /// public access.
        #[serde(default)]
        secret_key: Option<String>,
        #[serde(default)]
        endpoint: Option<String>,
        #[serde(default = "default_call_record_root")]
        root: String,
        /// Deprecated and unused. Recording media upload is configured by `[recording]`.
        with_media: Option<bool>,
        /// Deprecated with `with_media`; accepted for config compatibility.
        keep_media_copy: Option<bool>,
    },
    Http {
        url: String,
        headers: Option<HashMap<String, String>>,
        /// HTTP method (default `POST`).
        #[serde(default)]
        method: Option<String>,
        /// Multipart field carrying the payload as a binary file part.
        #[serde(default)]
        file_field: Option<String>,
        /// Multipart field carrying the CDR JSON as text. Defaults to
        /// `calllog.json` to preserve the historical wire format.
        #[serde(default)]
        body_field: Option<String>,
        /// File name sent in the multipart part (binary mode only).
        #[serde(default)]
        file_name: Option<String>,
        /// MIME type of the binary payload.
        #[serde(default)]
        content_type: Option<String>,
        /// Extra text form fields; values support `{key}` placeholders.
        #[serde(default)]
        fields: Option<HashMap<String, String>>,
        /// Dot-path into a JSON response holding the uploaded object URL.
        #[serde(default)]
        response_url_path: Option<String>,
        /// Business-level success rule evaluated against the JSON response.
        #[serde(default)]
        response_success: Option<crate::http_util::SuccessRule>,
        /// TCP connect timeout in milliseconds.
        #[serde(default)]
        connect_timeout_ms: Option<u64>,
        /// Total request timeout in milliseconds.
        #[serde(default)]
        request_timeout_ms: Option<u64>,
        /// Deprecated and unused. Recording media upload is configured by `[recording]`.
        with_media: Option<bool>,
        /// Deprecated with `with_media`; accepted for config compatibility.
        keep_media_copy: Option<bool>,
    },
    Database {
        /// Database URL for call records.
        database_url: Option<String>,
        /// Table name for call records (default: "rustpbx_call_records").
        #[serde(default = "default_call_record_table")]
        table_name: String,
        /// When true, don't CREATE TABLE or run migrations on the table.
        #[serde(default)]
        skip_create_table: bool,
        /// Daily rotation mode. For SQLite: daily files ({path}-YYYYMMDD.db).
        /// For other databases: daily tables ({table}_YYYYMMDD).
        #[serde(default)]
        rotate: RotationMode,
    },
}

impl CallRecordStorageConfig {
    /// Build the generic HTTP upload config for `type = "http"`. The CDR JSON
    /// is sent as a multipart text field (default `calllog.json`) to preserve
    /// the historical wire format.
    pub fn http_upload_config(&self) -> Option<crate::http_util::HttpUploadConfig> {
        let CallRecordStorageConfig::Http {
            url,
            headers,
            method,
            file_field,
            body_field,
            file_name,
            content_type,
            fields,
            response_url_path,
            response_success,
            connect_timeout_ms,
            request_timeout_ms,
            ..
        } = self
        else {
            return None;
        };
        let url = url.trim();
        if url.is_empty() {
            return None;
        }
        Some(crate::http_util::HttpUploadConfig {
            url: url.to_string(),
            method: method.clone(),
            headers: headers.clone(),
            file_field: file_field.clone(),
            body_field: body_field
                .clone()
                .or_else(|| Some("calllog.json".to_string())),
            file_name: file_name.clone(),
            content_type: content_type.clone(),
            fields: fields.clone(),
            response_url_path: response_url_path.clone(),
            response_success: response_success.clone(),
            connect_timeout_ms: *connect_timeout_ms,
            request_timeout_ms: *request_timeout_ms,
        })
    }
}

#[derive(Debug, Deserialize, Clone, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RotationMode {
    #[default]
    None,
    Daily,
}

fn default_call_record_table() -> String {
    "rustpbx_call_records".to_string()
}

fn default_call_record_root() -> String {
    "cdr".to_string()
}

fn default_call_record_local_root() -> String {
    "./config/cdr".to_string()
}

/// Default overflow CDR archive directory: local best-effort storage so a
/// saturated database or a full channel never loses the record entirely.
fn default_call_record_fallback_dir() -> Option<String> {
    Some("./config/cdr-fallback".to_string())
}

fn default_call_record_fallback_replay_interval_secs() -> u64 {
    300
}

fn default_call_record_fallback_replay_batch() -> usize {
    200
}

pub use rustpbx_sipflow::config::{
    SipFlowClusterNode, SipFlowConfig, SipFlowSubdirs, SipFlowUploadConfig,
};

/// What a direct call to an extension in Do-Not-Disturb presence does.
#[derive(Debug, Deserialize, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum DndAction {
    /// DND is informational only: the phone rings as usual.
    #[default]
    Ignore,
    /// Fail the dial with `486 Busy Here` without ringing the phone, so
    /// call-forward-on-busy and the voicemail fallback apply. With
    /// `dialog_events`, BLF keys show the extension busy while DND is on.
    Busy,
}

#[derive(Debug, Deserialize, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
#[derive(PartialEq, Default)]
pub enum MediaProxyMode {
    /// All media goes through proxy
    All,
    /// Auto detect if media proxy is needed (webrtc to rtp)
    #[default]
    Auto,
    /// Only handle NAT (private IP addresses)
    Nat,
    /// Do not handle media proxy
    None,
    /// Bypass: rewrite SDP but let RTP flow directly between endpoints
    Bypass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTimerMode {
    Off,
    Supported,
    Always,
}

impl SessionTimerMode {
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn is_always(self) -> bool {
        matches!(self, Self::Always)
    }
}

fn default_contact_lan_use_bind() -> bool {
    true
}

/// RFC1918, loopback, and link-local ranges used when `local_networks` is unset.
pub fn default_local_networks() -> Vec<IpNet> {
    [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "::1/128",
        "fe80::/10",
    ]
    .iter()
    .filter_map(|s| s.parse().ok())
    .collect()
}

pub fn parse_local_networks(raw: &[String]) -> Vec<IpNet> {
    if raw.is_empty() {
        return default_local_networks();
    }
    raw.iter().filter_map(|s| s.trim().parse().ok()).collect()
}

/// Reserved ID of the built-in default network profile generated from top-level
/// global config. Extensions and unpinned trunks always use this profile.
pub const DEFAULT_NETWORK_PROFILE_ID: &str = "default";

#[derive(Clone, Debug)]
pub struct SipContactConfig {
    pub sip_external_ip: Option<String>,
    pub auto_sip_external_ip: Option<String>,
    /// RTP / interface bind IP from the network profile (NOT a separate SIP
    /// listener bind address — RustPBX binds a single SIP listener on
    /// `[proxy].addr`). Used only as the Contact host fallback when
    /// `[proxy].addr` is `0.0.0.0` or `sip_contact_always_bind` is true.
    pub rtp_bind_ip: Option<String>,
    pub local_networks: Vec<IpNet>,
    pub contact_lan_use_bind: bool,
    pub sip_contact_always_bind: bool,
}

impl Default for SipContactConfig {
    fn default() -> Self {
        Self {
            sip_external_ip: None,
            auto_sip_external_ip: None,
            rtp_bind_ip: None,
            local_networks: default_local_networks(),
            contact_lan_use_bind: true,
            sip_contact_always_bind: false,
        }
    }
}

/// Network egress profile (FreeSWITCH-style). Groups RTP/SDP and SIP Contact
/// settings for a logical network path (public WAN, overlay VPN, etc.).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct NetworkProfile {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub external_ip: Option<String>,
    pub auto_external_ip: Option<String>,
    pub sip_external_ip: Option<String>,
    pub auto_sip_external_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_networks: Vec<String>,
    #[serde(default)]
    pub contact_lan_use_bind: bool,
    #[serde(default)]
    pub sip_contact_always_bind: bool,
    /// RTP socket bind IP for legs using this profile.
    pub bind_ip: Option<String>,
    pub rtp_start_port: Option<u16>,
    pub rtp_end_port: Option<u16>,
}

impl NetworkProfile {
    pub fn sip_contact_config(&self) -> SipContactConfig {
        SipContactConfig {
            sip_external_ip: self.sip_external_ip.clone(),
            auto_sip_external_ip: self.auto_sip_external_ip.clone(),
            rtp_bind_ip: self.bind_ip.clone(),
            local_networks: parse_local_networks(&self.local_networks),
            contact_lan_use_bind: self.contact_lan_use_bind,
            sip_contact_always_bind: self.sip_contact_always_bind,
        }
    }

    pub fn effective_bind_ip<'a>(
        &'a self,
        proxy_bind: &'a str,
        rtp_bind: Option<&'a str>,
    ) -> &'a str {
        self.bind_ip
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| rtp_bind.filter(|s| !s.is_empty()))
            .unwrap_or(proxy_bind)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct RtpConfig {
    pub external_ip: Option<String>,
    pub auto_external_ip: Option<String>,
    pub bind_ip: Option<String>,
    pub start_port: Option<u16>,
    pub end_port: Option<u16>,
    pub webrtc_start_port: Option<u16>,
    pub webrtc_end_port: Option<u16>,
    pub ice_servers: Option<Vec<IceServer>>,
    /// Emit comfort noise instead of digital silence when a leg's egress has
    /// no source (defaults to true).
    #[serde(default = "default_comfort_noise")]
    pub comfort_noise: bool,
    /// Comfort-noise level in dBFS (default -35.0).
    #[serde(default = "default_comfort_noise_level_db")]
    pub comfort_noise_level_db: f32,
    /// Answer/offer SDP on plain-RTP legs advertises `a=ice-lite` (RFC 8445
    /// section 2.4). The PBX runs as a Controlled ICE-lite agent: it starts
    /// no connectivity checks and lets the remote full-ICE peer drive them.
    /// Required by strict full-ICE endpoints that never fall back to plain
    /// RTP (e.g. Microsoft Teams Direct Routing). Harmless for SIP endpoints
    /// without ICE support — they ignore the ICE attributes and keep using
    /// symmetric RTP. WebRTC legs always run full ICE regardless of this
    /// flag. Per-trunk (`[proxy.trunks.<name>] ice_lite`) and per-extension
    /// (`;+sip.ice` registration detection) override this global default.
    #[serde(default)]
    pub ice_lite: bool,
    /// Max seconds to wait for a WebRTC leg's ICE+DTLS before degrading the
    /// fast-path relay to transcoding. Unset = 5s. Raise it for clients on
    /// slow networks that need longer to bring media up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ready_timeout_secs: Option<u64>,
    /// Zero-inbound-RTP stall window on a connected bridge leg before the
    /// call is flagged `proxy.media_stalled` (CDR trace + RWI `call_error`).
    /// Unset = 15s; `0` disables stall detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_detect_secs: Option<u64>,
    /// Emit a `media_health` call-trace snapshot every N seconds while a
    /// bridge is active (bounded per call). Unset = 30s; `0` disables
    /// periodic snapshots (stall events are still emitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_trace_interval_secs: Option<u64>,
    /// Sliding media diagnostics; disabled periodic logs preserve quiet defaults.
    #[serde(default)]
    pub quality_stats: crate::media::quality_stats::QualityStatsConfig,
    #[serde(default)]
    pub volume_stats: crate::media::volume_stats::VolumeStatsConfig,
    /// In-band audio DTMF detection policy (`auto` | `on` | `off`, default
    /// `off`): `auto` runs the Goertzel detector on every leg that
    /// negotiated NO `telephone-event` (old phones / PSTN), so IVR /
    /// voicemail flows still receive key presses. Detected digits are tagged
    /// `source=inband` on the RWI `dtmf` event.
    #[serde(default)]
    pub inband_dtmf: crate::media::inband_dtmf::InbandDtmfMode,
}

fn default_comfort_noise() -> bool {
    true
}

fn default_comfort_noise_level_db() -> f32 {
    -35.0
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct MediaSection {
    /// Emit comfort noise instead of digital silence when a leg's egress has
    /// no source. Defaults to true.
    #[serde(default = "default_comfort_noise")]
    pub comfort_noise: bool,
    /// Comfort-noise level in dBFS (default -35.0).
    #[serde(default = "default_comfort_noise_level_db")]
    pub comfort_noise_level_db: f32,
    /// Advertise `a=ice-lite` on plain-RTP legs (see `RtpConfig::ice_lite`).
    /// Defaults to false.
    #[serde(default)]
    pub ice_lite: bool,
    /// Max seconds to wait for a WebRTC leg's ICE+DTLS before degrading the
    /// fast-path relay to transcoding (see
    /// `LegConfig::relay_ready_timeout`). Unset = 5s default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_ready_timeout_secs: Option<u64>,
    /// Zero-inbound-RTP window on a connected bridge leg before the call is
    /// flagged `proxy.media_stalled` (CDR trace + RWI `call_error`). Unset =
    /// 15s default. `0` disables stall detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_detect_secs: Option<u64>,
    /// Emit a `media_health` call-trace snapshot every N seconds while a
    /// bridge is active (bounded per call). Unset = 30s; `0` disables
    /// periodic snapshots (stall events are still emitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_trace_interval_secs: Option<u64>,
    /// Sliding media diagnostics; disabled periodic logs preserve quiet defaults.
    #[serde(default)]
    pub quality_stats: crate::media::quality_stats::QualityStatsConfig,
    #[serde(default)]
    pub volume_stats: crate::media::volume_stats::VolumeStatsConfig,
    /// In-band audio DTMF detection policy override (see
    /// `RtpConfig::inband_dtmf`). Defaults to `off`.
    #[serde(default)]
    pub inband_dtmf: crate::media::inband_dtmf::InbandDtmfMode,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HttpRouterConfig {
    pub url: String,
    pub headers: Option<HashMap<String, String>>,
    #[serde(default)]
    pub fallback_to_static: bool,
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LocatorWebhookConfig {
    pub url: String,
    #[serde(default)]
    pub events: Vec<String>,
    pub headers: Option<HashMap<String, String>>,
    pub timeout_ms: Option<u64>,
    /// Retries for the webhook HTTP push after a failed attempt (transport
    /// error, 5xx or 429). 0 = single attempt (default). Exponential backoff
    /// between attempts (200 ms base, doubling).
    #[serde(default)]
    pub retries: Option<u32>,
    /// Track event queueing latency (gateway enqueued -> webhook handler
    /// dequeued) in the `rwi_event_queue_latency_seconds` histogram.
    /// Excludes the HTTP push itself. Disabled by default — opt in
    /// explicitly.
    #[serde(default)]
    pub track_queue_latency: Option<bool>,
    /// Require a matching ACK for durable RWI events and use their confirmed
    /// wire types: a confirmed delivery succeeds only on HTTP 2xx AND an
    /// event-specific receipt — the receiver's JSON response body echoes the
    /// envelope's `event_id` back as `{"event_ack": "<event_id>"}`. Enable
    /// only on receivers that implement the receipt; defaults to plain HTTP
    /// 2xx (legacy wire contract).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_event_ack: Option<bool>,
}

/// Global recovery for Step IVR when the external provider cannot continue.
///
/// Rules are evaluated in descending `priority` order using the same
/// [`MatchConditions`] semantics as dialplan routes (`from.user`, `to.user`,
/// `header.X-Foo`, …). The first full match wins; otherwise `default` is used.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct IvrFallbackConfig {
    /// IVR name (resolved via `resolve_ivr_file`) when no rule matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<IvrFallbackRule>,
}

impl IvrFallbackConfig {
    /// True when at least one recovery target is configured.
    pub fn is_configured(&self) -> bool {
        self.default.as_ref().is_some_and(|s| !s.is_empty()) || !self.rules.is_empty()
    }
}

/// One match → target IVR entry for [`IvrFallbackConfig`].
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct IvrFallbackRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default, rename = "match")]
    pub match_conditions: MatchConditions,
    /// Built-in IVR name to jump to (`toivr:{target}`).
    pub target: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JwtAuthConfig {
    #[serde(default)]
    pub enabled: bool,
    pub secret: String,
    #[serde(default = "default_jwt_user_id_claim")]
    pub user_id_claim: String,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub audience: Option<String>,
    #[serde(default = "default_jwt_sip_header")]
    pub sip_header_name: String,
    #[serde(default)]
    pub check_local_user: bool,
    #[serde(default = "default_jwt_ws_token_param")]
    pub ws_token_param: String,
    /// Enable dev-console JWT/PhoneAuth token mint endpoints
    /// (`POST /cc/dev/jwt-preview`, `POST /cc/dev/phone-token`).
    /// Defaults to false — production should keep this off.
    #[serde(default)]
    pub dev_mint_enabled: bool,
}

fn default_jwt_user_id_claim() -> String {
    "userId".to_string()
}
pub(crate) fn default_jwt_sip_header() -> String {
    "X-Auth-Token".to_string()
}
fn default_jwt_ws_token_param() -> String {
    "token".to_string()
}

/// SSO login broker — brokers an enterprise SSO login into a native-app
/// deep link. Handlers only mount when `enabled = true` (commerce builds).
#[cfg(feature = "commerce")]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SsoConfig {
    #[serde(default)]
    pub enabled: bool,
    /// URL prefix for the SSO endpoints (`/authorize`, `/callback`, `/token`).
    #[serde(default = "default_sso_base_path")]
    pub base_path: String,
    /// Active upstream provider kind. Phase 1 supports `"jwt"`
    /// (third-party HS256 JWT handoff).
    #[serde(default = "default_sso_provider")]
    pub provider: String,
    /// Full deep-link URL handed back to the native app after login,
    /// e.g. `myapp://callback` or `corp://auth/sso`. The one-time code and
    /// client state are appended as query parameters.
    #[serde(default)]
    pub redirect_url: Option<String>,
    /// JIT-create a local console user on first SSO login (no roles).
    #[serde(default)]
    pub auto_provision: bool,
    /// Authorization-code lifetime. Default 60s.
    #[serde(default = "default_sso_code_ttl")]
    pub code_ttl_secs: u64,
    /// authorize → upstream-login → callback flow lifetime. Default 600s.
    #[serde(default = "default_sso_flow_ttl")]
    pub flow_ttl_secs: u64,
    /// Provider-specific settings; required when provider is "jwt".
    #[serde(default)]
    pub jwt: Option<SsoJwtConfig>,
}

#[cfg(feature = "commerce")]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SsoJwtConfig {
    pub secret: String,
    /// `passthrough` (default) returns the upstream JWT verbatim as
    /// access_token; `minted` issues a rustpbx-signed JWT instead.
    #[serde(default = "default_sso_token_mode")]
    pub token_mode: String,
    /// Claim carrying the enterprise user id (userId / mis_id / sub ...).
    #[serde(default = "default_jwt_user_id_claim")]
    pub user_id_claim: String,
    #[serde(default)]
    pub issuer: Option<String>,
    #[serde(default)]
    pub audience: Option<String>,
    /// Enterprise login page; PBX appends `state=<..>` and the upstream must
    /// 302 back to `{base}/callback?token=<jwt>&state=<same value>`.
    pub upstream_login_url: String,
    /// access_token TTL for minted mode. Default 3600s.
    #[serde(default = "default_sso_token_ttl")]
    pub token_ttl_secs: u64,
    /// refresh_token TTL for minted mode; 0 disables the refresh grant.
    /// Default 86400s. Ignored in passthrough mode.
    #[serde(default = "default_sso_refresh_ttl")]
    pub refresh_token_ttl_secs: u64,
}

#[cfg(feature = "commerce")]
fn default_sso_base_path() -> String {
    "/sso".to_string()
}
#[cfg(feature = "commerce")]
fn default_sso_provider() -> String {
    "jwt".to_string()
}
#[cfg(feature = "commerce")]
fn default_sso_code_ttl() -> u64 {
    60
}
#[cfg(feature = "commerce")]
fn default_sso_flow_ttl() -> u64 {
    600
}
#[cfg(feature = "commerce")]
fn default_sso_token_mode() -> String {
    "passthrough".to_string()
}
#[cfg(feature = "commerce")]
fn default_sso_token_ttl() -> u64 {
    3600
}
#[cfg(feature = "commerce")]
fn default_sso_refresh_ttl() -> u64 {
    86400
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IvrEndpointConfig {
    pub url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProxyConfig {
    pub modules: Option<Vec<String>>,
    pub addr: String,
    #[serde(default = "default_useragent")]
    pub useragent: Option<String>,
    #[serde(default = "default_callid_suffix")]
    pub callid_suffix: Option<String>,
    /// Length (hex chars) of freshly generated global session ids.
    /// 8..=32; the default 32 mirrors the legacy UUID v4 simple form.
    #[serde(default = "default_session_id_length")]
    pub session_id_length: usize,
    /// Wire format of the outgoing SIP `Session-ID` header: `native` stamps
    /// the internal id verbatim; `rfc7989` zero-pads it to 32 hex chars.
    #[serde(default)]
    pub session_id_header_mode: crate::call::session_id::SessionIdHeaderMode,
    /// Reuse id-shaped incoming SIP Call-IDs as the session id. When false,
    /// only `Session-ID` headers inherit and every originate gets a fresh id.
    #[serde(default = "default_session_id_inherit_callid")]
    pub session_id_inherit_callid: bool,
    /// Default custom inbound correlation header for the global session id.
    /// Trunk-sourced INVITEs consult it when the trunk itself has no
    /// `session_id_header` override. TRUNK-ONLY: registered clients and
    /// anonymous peers cannot merge calls by planting it. Values are any
    /// safe caller-chosen string: non-empty, at most 120 chars, characters
    /// from `A-Za-z0-9._@-` (safe as a Call-ID part, filename component, and
    /// DB value); unsafe or empty values are skipped with a warning. Non-hex
    /// values correlate through the internal channels (events / CDR /
    /// CallMeta) and skip the RFC wire channels (`Session-ID` header / UUI).
    #[serde(default)]
    pub session_id_default_header: Option<String>,
    /// Opt in to CUSTOM (non-hex) session-id ROOT linkage declared by LAN
    /// devices on CC UUI: a non-peer, non-trunk INVITE whose UUI carries
    /// `purpose=call-center`, a known `leg=` intent, and a
    /// `normalize_custom`-shaped data part gets that data part adopted as
    /// the logical-call root (`meta.root_session_id`). Default false — the
    /// data part must stay UUID-shaped, because custom business correlation
    /// strings are guessable and a planted root merges the call's events /
    /// CDR / trunk correlation header into another logical call. Opt in only
    /// for first-party device fleets that forward business correlation ids
    /// (e.g. restsend-call consult legs).
    #[serde(default)]
    pub session_id_device_custom_root: bool,
    /// Keep an occupied trusted trunk root as the logical session ID on
    /// re-entry (the G↔R multi-hop chain re-enters while the previous leg
    /// is still up — the overlap is structural, not a teardown race). The
    /// re-entering leg gets an INDEPENDENT call id for control, its CDR
    /// episode and recording upload; the first leg keeps owning the root
    /// call id (claimed atomically node- and cluster-wide). Default true.
    /// False derives an independent ID without root linkage (warn-logged).
    #[serde(default = "default_session_id_live_reentry_adopt")]
    pub session_id_live_reentry_adopt: bool,
    pub t1_timer: Option<u64>,
    pub t1x64_timer: Option<u64>,
    pub ssl_private_key: Option<String>,
    pub ssl_certificate: Option<String>,
    pub tls_ca_certificates: Option<String>,
    /// Idle timeout in seconds for stream (TCP/TLS/WS) connections: a
    /// connection with no inbound traffic for this long is closed and retired
    /// from the connection table, reclaiming half-open sockets whose peer
    /// vanished without a FIN. `0` disables. Defaults to 300 when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout: Option<u64>,
    pub udp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_ports: Option<Vec<u16>>,
    pub tcp_port: Option<u16>,
    pub tls_port: Option<u16>,
    pub ws_port: Option<u16>,
    pub acl_rules: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acl_files: Vec<String>,
    pub ua_white_list: Option<Vec<String>>,
    pub ua_black_list: Option<Vec<String>>,
    /// Reject requests whose User-Agent matches a well-known scanner/hacking
    /// tool (sipvicious, friendly-scanner, sipcli, ...) via case-insensitive
    /// substring match. Enabled by default; a non-empty `ua_white_list` match
    /// takes precedence and lets the request through.
    #[serde(default = "default_ua_block_scanners")]
    pub ua_block_scanners: bool,
    pub max_concurrency: Option<usize>,
    pub registrar_expires: Option<u32>,
    pub max_registrar_expires: Option<u32>,
    /// Upper bound (seconds) granted on SIP event-package subscriptions
    /// (presence / MWI SUBSCRIBE). The granted value is echoed in the 200 OK
    /// `Expires` header and the NOTIFY `Subscription-State` so clients that
    /// only read the 200 OK schedule refreshes correctly. Default 3600.
    #[serde(default)]
    pub max_subscription_expires: Option<u32>,
    /// Presence-state TTL sweep cadence (seconds): the background task that
    /// flips PUBLISHed states whose `Expires` lapsed back to Offline
    /// (subject to the registration-liveness guard). Default 60s; tests
    /// shrink it to bound waits. Clamped to 3..=600.
    #[serde(default)]
    pub presence_sweep_secs: Option<u32>,
    /// Locator REGISTER-expiry sweep cadence (seconds): reclaims bindings
    /// whose REGISTER lapsed without a goodbye and emits
    /// `LocatorEvent::Offline(expired)`. Default 15s. Clamped to 5..=300.
    #[serde(default)]
    pub locator_sweep_secs: Option<u32>,
    pub ensure_user: Option<bool>,
    #[serde(default = "default_user_backends")]
    pub user_backends: Vec<UserBackendConfig>,
    #[serde(default)]
    pub locator: LocatorConfig,
    pub locator_webhook: Option<LocatorWebhookConfig>,
    #[serde(default)]
    pub media_proxy: MediaProxyMode,
    /// Global failure-tone profile (`[proxy.audio_profile]`): the base
    /// `RingbackAudio` applied to every call. Per-trunk `ringback` overrides
    /// individual fields. When unset, built-in defaults are used. An explicitly
    /// declared but empty table disables the built-in failure audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_profile: Option<crate::proxy::routing::RingbackAudio>,
    pub audio_codecs: Option<Vec<String>>,
    #[serde(default)]
    pub frequency_limiter: Option<String>,
    #[serde(default)]
    pub realms: Option<Vec<String>>,
    #[serde(default = "default_sip_worker_threads")]
    pub sip_worker_threads: usize,
    #[serde(default = "default_media_worker_threads")]
    pub media_worker_threads: usize,
    /// Dedicated tokio worker threads for the RWI HTTP webhook push consumer.
    /// Isolates the webhook's outbound HTTP (and any backpressure from a slow
    /// router) from the SIP runtime shared by signalling, the HTTP route path
    /// and the CDR saver.
    #[serde(default = "default_rwi_webhook_worker_threads")]
    pub rwi_webhook_worker_threads: usize,
    /// RWI webhook event queue length: capacity of the broadcast channel
    /// between the gateway and the webhook handler. When more than this many
    /// events are queued, slow consumers skip ahead (Lagged) and the missed
    /// events are counted as dropped.
    #[serde(default = "default_rwi_webhook_channel_size")]
    pub rwi_webhook_channel_size: usize,
    pub ws_handler: Option<String>,
    pub ami_path: Option<String>,
    pub rwi_path: Option<String>,
    pub ice_servers_path: Option<String>,
    pub http_router: Option<HttpRouterConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<RouteRule>>,
    /// Serve the RFC 4235 dialog event package (`Event: dialog`, busy lamps)
    /// from the presence module. Off by default: the package exposes
    /// call-id/tags that could aid `Replaces` call takeover, so deployments
    /// that want BLF turn it on explicitly (RFC 4235 §6).
    #[serde(default)]
    pub dialog_events: bool,
    #[serde(default)]
    pub session_timer: bool,
    #[serde(default)]
    pub session_timer_always: bool,
    #[serde(default)]
    pub session_expires: Option<u64>,
    /// Advertise `Supported: 100rel` (RFC 3262 / PRACK) on outbound INVITEs by
    /// default. Disabled by default; per-trunk `support_prack` overrides this.
    #[serde(default)]
    pub support_prack: bool,
    /// Send RFC 4916 connected-line `UPDATE` requests with `P-Asserted-Identity`
    /// to the remaining parties when a transfer completes, so phones update
    /// their display from the transferor to the new remote party. Disabled by
    /// default; set to `true` to enable.
    #[serde(default)]
    pub send_display_update: bool,
    #[serde(default = "default_rtp_timeout")]
    pub rtp_timeout: Option<u64>,
    #[serde(default = "default_session_cmd_channel_capacity")]
    pub session_cmd_channel_capacity: usize,
    #[serde(default = "default_session_state_channel_capacity")]
    pub session_state_channel_capacity: usize,
    #[serde(default)]
    pub queues: HashMap<String, RouteQueueConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queues_files: Vec<String>,
    #[serde(default = "default_enable_latching")]
    pub enable_latching: bool,
    #[serde(default = "default_latching_probation_max_packets")]
    pub latching_probation_max_packets: Option<u8>,
    #[serde(default)]
    pub trunks: HashMap<String, TrunkConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trunks_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ivr_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ivr_files: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub ivr_endpoints: HashMap<String, IvrEndpointConfig>,
    /// Global Step-IVR recovery: when `/step` or `/fail` cannot continue the
    /// current provider session, match `from`/`to`/`headers` rules and jump to
    /// a built-in IVR; if no rule matches, use `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ivr_fallback: Option<IvrFallbackConfig>,
    /// Allow `ivr.exec` result webhooks to target private/loopback hosts.
    /// The webhook URL arrives via SIP INFO payload parameters (any in-call
    /// client can supply it), so the default keeps the SSRF guard: only
    /// public hosts are POSTed. Set `true` for trusted deployments and test
    /// harnesses whose receivers live on loopback/private addresses.
    #[serde(default)]
    pub ivr_exec_webhook_allow_private_hosts: bool,
    #[serde(default)]
    pub recording: Option<RecordingPolicy>,
    /// External realtime inspection service; offline transcript addon is independent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<crate::call::quality::QualityConfig>,
    #[serde(default = "default_generated_config_dir")]
    pub generated_dir: String,
    #[serde(default)]
    pub generated_db: bool,
    #[serde(default = "default_nat_fix")]
    pub nat_fix: bool,
    /// Trust out-of-dialog INVITEs whose From user has an ACTIVE REGISTRATION
    /// from the same source IP as the request. Browser SIP stacks (JsSIP and
    /// friends) answer REGISTER challenges with digest but fail the initial
    /// INVITE outright on 401/407 (AUTHENTICATION_ERROR, no retry), so a
    /// deployment serving browser phones must either exempt registered
    /// sources or the first call from every page load dies. Security note:
    /// the source-IP match means a caller must both claim the identity AND
    /// sit at the IP the registration came from. Default false.
    #[serde(default)]
    pub trust_registered_invite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addons: Option<Vec<String>>,
    #[serde(default = "default_passthrough_failure")]
    pub passthrough_failure: bool,
    /// Video codecs allowed for pass-through relay. H264, VP8, H265 and VP9
    /// are accepted; H264 and VP8 are enabled when this setting is omitted.
    /// Recording only muxes H264 — non-H264 video relays but is not recorded.
    #[serde(
        default = "default_video_codecs",
        deserialize_with = "deserialize_video_codecs"
    )]
    pub video_codecs: Vec<String>,
    #[serde(default = "default_dialog_auth_cache")]
    pub dialog_auth_cache: Option<AuthCacheConfig>,
    #[serde(default)]
    pub blind_transfer_use_refer: bool,
    /// Direct calls to an extension whose presence is `dnd`: `ignore`
    /// (default, ring as usual) or `busy` (486 without ringing, so
    /// call-forward-on-busy / voicemail take over). Queues skip DND agents
    /// regardless.
    #[serde(default)]
    pub dnd_action: DndAction,
    /// Directed call pickup feature code. When set (e.g. `"**"`), a call to
    /// `<prefix><extension>` answers the call currently ringing at that
    /// extension instead of routing normally. `None` (default) disables the
    /// feature code; BLF pickup (`INVITE` with `Replaces` naming a ringing
    /// dialog) works regardless.
    #[serde(default)]
    pub pickup_prefix: Option<String>,
    /// Execute inbound blind REFERs (no Replaces) inside the original session
    /// by swapping the B leg (`CallCommand::Transfer` → blind-transfer B2BUA)
    /// instead of originating a new session. One logical call therefore stays
    /// one session/CDR: root session-id inheritance, transfer-source
    /// recording, return-app fallbacks and the cluster session registry all
    /// keep working, and the transferor leg hangs up only after the new leg
    /// answers (restored untouched on failure).
    /// Attended (Replaces) REFERs to app targets (IVR/queue) run the
    /// in-session hand-off; failures roll back atomically. Default: enabled.
    #[serde(default = "default_true")]
    pub inbound_refer_in_session: bool,
    /// Generate the RFC 5806 `Diversion` header on forwarded calls (unconditional
    /// user forwarding and call-forward-on-busy / no-answer), re-rendering any
    /// diversion chain inherited from the inbound INVITE. Off by default —
    /// interconnect peers only expect it when they support call forwarding
    /// notification. Per-trunk `diversion_headers` overrides this.
    #[serde(default)]
    pub diversion_headers: bool,
    /// Generate the RFC 7044 `History-Info` header on forwarded calls (and
    /// advertise `Supported: histinfo`). Off by default. Per-trunk
    /// `history_info` overrides this.
    #[serde(default)]
    pub history_info: bool,
    /// Attended-transfer execution path: when enabled (default), the
    /// transferor's REFER(Replaces) is RELAYED to the transferee UA, which
    /// executes the standard transferee role — INVITE(Replaces) toward the
    /// target — and the replacement attaches in-session as a normal bridge
    /// (no conference room). When disabled (or the transferee's trunk
    /// disables `refer_replaces`, or the relay fails), the transfer falls
    /// back to the server-side transfer room.
    #[serde(default = "default_true")]
    pub refer_replaces_relay: bool,
    /// SIP conference factory URI. Disabled when unset.
    #[serde(default)]
    pub conference_factory_uri: Option<String>,
    /// Seconds an empty conference room may linger before a watchdog
    /// destroys it ("nobody joined / everyone left" safety net — also covers
    /// rooms whose media bridges all failed right after dial-in). `0`
    /// disables the watchdog. Default: 60.
    #[serde(default = "default_conference_empty_timeout_secs")]
    pub conference_empty_timeout_secs: u64,
    /// When enabled, app/transfer/RWI-originated calls whose target is not a
    /// registered internal contact are routed through the route table
    /// (match/rewrite/trunk selection) just like inbound calls. Default off —
    /// legacy direct-dial behavior is preserved unless explicitly enabled.
    /// For blind transfers this also enables the queue/application hand-off:
    /// a bare number whose route resolves to a queue or application (IVR,
    /// ...) starts that flow in-session — both for CTI/API transfers
    /// (`CallCommand::Transfer`) and phone-initiated REFERs.
    #[serde(default)]
    pub route_originated_calls: bool,

    /// When enabled, direct extension-to-extension (P2P) calls to a callee
    /// with multiple registered devices ring ALL of them in parallel (first to
    /// answer wins; the remaining forks are cancelled). When disabled, only the
    /// most recently registered device is rung. Default: enabled.
    #[serde(default = "default_parallel_fork")]
    pub parallel_fork: bool,

    /// Global default max ring/setup time (seconds) before a no-answer call is
    /// rejected with 408. `0` or unset disables the ring timeout entirely — the
    /// call rings until answered or the caller cancels. Per-trunk and per-route
    /// `max_ring_time` override this value. Hot-reloadable (new calls only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ring_time: Option<u64>,

    #[serde(default)]
    pub dos_enabled: bool,
    #[serde(default = "default_dos_max_cps")]
    pub dos_max_cps_per_ip: u32,
    #[serde(default = "default_dos_max_concurrent")]
    pub dos_max_concurrent_per_ip: u32,
    #[serde(default = "default_dos_scan_threshold")]
    pub dos_scan_probe_threshold: u32,
    #[serde(default = "default_dos_scan_block_secs")]
    pub dos_scan_block_duration_secs: u64,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,

    #[serde(default = "default_uri_max_length")]
    pub uri_max_length: usize,
    #[serde(default)]
    pub uri_reject_malformed: bool,
    #[serde(default)]
    pub emergency: Option<EmergencyConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtc_cname: Option<String>,
    #[serde(default)]
    pub jwt_auth: Option<JwtAuthConfig>,
    #[serde(default)]
    pub hold_music: Option<String>,
    /// PBX-wide queue wait music (`[proxy] queue_hold_music`). Fills the
    /// queue wait audio when the queue itself has no
    /// `[proxy.queues.<name>.hold].audio_file`; per-queue config wins.
    ///
    /// When unset, the queue wait audio falls back to the built-in guzheng
    /// loop `sounds/queue-waiting-8k.wav` (see
    /// [`ProxyConfig::queue_wait_music`]) — a queued caller should hear
    /// waiting music, **not** the agent ringback. The ringback
    /// (`sounds/phone-calling.wav`) is reserved for the phase where an agent
    /// leg is actually ringing (`queue_agent_ringback_enabled`), so
    /// "waiting in queue" and "an agent is ringing" are two distinct
    /// sounds.
    #[serde(default)]
    pub queue_hold_music: Option<String>,
    /// Allow pre-connect queue transfer prompts, including queue and escalation overrides.
    #[serde(default = "default_true")]
    pub queue_transfer_prompt_enabled: bool,
    /// Allow comfort announcements while waiting; failure prompts are unaffected.
    #[serde(default = "default_true")]
    pub queue_comfort_prompt_enabled: bool,
    /// Allow busy failure announcements before executing the queue fallback.
    #[serde(default = "default_true")]
    pub queue_busy_prompt_enabled: bool,
    /// Play the built-in local ringback after an agent leg returns 180 Ringing.
    #[serde(default)]
    pub queue_agent_ringback_enabled: bool,
    /// Allow no-answer announcements before executing the queue fallback.
    #[serde(default = "default_true")]
    pub queue_no_answer_prompt_enabled: bool,
    /// PBX-wide voicemail greeting (`[proxy] voicemail_greeting`). Used when
    /// the dialplan app params carry no `greeting_path` of their own;
    /// overrides the built-in `sounds/voicemail/greeting.wav`.
    #[serde(default)]
    pub voicemail_greeting: Option<String>,
}

/// Emergency number routing configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct EmergencyConfig {
    pub enabled: bool,
    #[serde(default = "default_emergency_numbers")]
    pub numbers: Vec<String>,
    pub emergency_trunk: String,
}

fn default_emergency_numbers() -> Vec<String> {
    vec![
        "110".to_string(),
        "119".to_string(),
        "120".to_string(),
        "122".to_string(),
        "911".to_string(),
        "999".to_string(),
    ]
}

fn default_dos_max_cps() -> u32 {
    100
}
fn default_dos_max_concurrent() -> u32 {
    500
}
fn default_dos_scan_threshold() -> u32 {
    50
}
fn default_dos_scan_block_secs() -> u64 {
    600
}
fn default_uri_max_length() -> usize {
    256
}
fn default_parallel_fork() -> bool {
    true
}
fn default_conference_empty_timeout_secs() -> u64 {
    60
}
fn default_true() -> bool {
    true
}
fn default_session_cmd_channel_capacity() -> usize {
    256
}
fn default_session_state_channel_capacity() -> usize {
    256
}

fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

fn default_sip_worker_threads() -> usize {
    let n = available_parallelism();
    // Half the cores, capped at 12. The old fixed 4 starved under load: with
    // recording enabled the SIP runtime accumulated a 90k-task backlog at
    // >3.3k concurrent calls while all 4 workers sat idle in futex waits
    // (lock/queue convoy), surfacing as 408 INVITE timeouts and multi-second
    // DB-pool queueing. SIP and media runtimes never peak simultaneously, so
    // oversubscribing both against the core count is safe.
    (n / 2).clamp(2, 12)
}

fn default_media_worker_threads() -> usize {
    let n = available_parallelism();
    let sip = default_sip_worker_threads();
    if n > sip { n - sip } else { 1 }
}

fn default_rwi_webhook_worker_threads() -> usize {
    2
}

fn default_rwi_webhook_channel_size() -> usize {
    crate::rwi::webhook::WEBHOOK_CHANNEL_SIZE
}

fn default_auth_cache_size() -> usize {
    10000
}

fn default_auth_cache_ttl_seconds() -> u64 {
    3600 // 1 hour
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthCacheConfig {
    /// Whether to enable in-dialog authentication caching. Default: true.
    #[serde(default = "default_auth_cache_enabled")]
    pub enabled: bool,
    /// Maximum number of cached authenticated dialogs (LRU cache size). Default: 10000.
    #[serde(default = "default_auth_cache_size")]
    pub cache_size: usize,
    /// TTL (time-to-live) in seconds for cached entries. Default: 3600.
    #[serde(default = "default_auth_cache_ttl_seconds")]
    pub ttl_seconds: u64,
}

fn default_auth_cache_enabled() -> bool {
    true
}

fn default_dialog_auth_cache() -> Option<AuthCacheConfig> {
    Some(AuthCacheConfig::default())
}

impl Default for AuthCacheConfig {
    fn default() -> Self {
        Self {
            enabled: default_auth_cache_enabled(),
            cache_size: default_auth_cache_size(),
            ttl_seconds: default_auth_cache_ttl_seconds(),
        }
    }
}

fn default_passthrough_failure() -> bool {
    true
}

pub(crate) fn default_video_codecs() -> Vec<String> {
    vec!["H264".to_string(), "VP8".to_string()]
}

fn deserialize_video_codecs<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let codecs = Vec::<String>::deserialize(deserializer)?;
    if let Some(codec) = codecs.iter().find(|codec| {
        !codec.eq_ignore_ascii_case("H264")
            && !codec.eq_ignore_ascii_case("VP8")
            && !codec.eq_ignore_ascii_case("H265")
            && !codec.eq_ignore_ascii_case("VP9")
    }) {
        return Err(serde::de::Error::custom(format!(
            "unsupported video codec `{codec}`; supported codecs are H264, VP8, H265 and VP9"
        )));
    }
    Ok(codecs)
}

#[derive(Default)]
pub struct DialplanHints {
    /// Caller URI explicitly rewritten by the matched forward route
    /// (`from.user` / `from.host` rewrites). Transfer legs re-dial through
    /// the matched route and present this instead of the original caller.
    pub rewritten_caller: Option<rsipstack::sip::Uri>,
    pub enable_recording: Option<bool>,
    pub recording: Option<RecordingPolicy>,
    pub bypass_media: Option<bool>,
    pub max_duration: Option<std::time::Duration>,
    pub max_ring_time: Option<std::time::Duration>,
    /// Call-wide max ring/setup time across all sequential targets (failover
    /// attempts). Overrides `[proxy].max_ring_time` for the whole call and
    /// never triggers a retry when it expires. Separate from `max_ring_time`,
    /// which limits an individual target's attempt in a multi-target sequence.
    pub call_max_ring_time: Option<std::time::Duration>,
    pub enable_sipflow: Option<bool>,
    pub allow_codecs: Option<Vec<String>>,
    pub extensions: http::Extensions,
    pub disable_ice_servers: Option<bool>,
    /// Media mode override from trunk config
    pub media_mode: Option<MediaProxyMode>,
    /// Video policy from trunk config
    pub video_policy: Option<crate::proxy::routing::VideoPolicy>,
    /// T.38 UDPTL relay (mode B) override from the trunk config.
    pub t38_relay: Option<bool>,
    /// Per-trunk override for the advertised external IP (SDP c=/o= and ICE).
    pub external_ip: Option<String>,
    /// Per-trunk override for the local bind IP.
    pub bind_ip: Option<String>,
    /// Per-trunk ICE-lite override (from `[proxy.trunks.<name>] ice_lite` or the
    /// console `metadata.sbc.ice_lite`). `Some(true)` forces `a=ice-lite` on
    /// this session's plain-RTP legs; `Some(false)` explicitly disables it.
    pub ice_lite: Option<bool>,
    /// Custom SDP attribute pass-through gate (from
    /// `[proxy.trunks.<name>] passthrough_custom_sdp_attrs` or the console
    /// `metadata.sbc.passthrough_custom_sdp_attrs`). `None`/`true` keeps
    /// vendor-specific `a=` lines flowing across the B2BUA rewrite in both
    /// directions; `false` strips them. Source and destination trunks merge
    /// with AND semantics (`Some(false)` always wins), so a single disabled
    /// trunk disables pass-through for the whole call.
    pub passthrough_custom_sdp_attrs: Option<bool>,
    /// Resolved network profile id stamped during routing (from trunk.profile).
    pub network_profile_id: Option<String>,
    /// Per-trunk ringback/early-media audio configuration
    pub ringback: Option<crate::proxy::routing::RingbackAudio>,
    /// Busy-wait (camp-on) policy from a forward route's `[busy_wait]` table.
    /// Applied by the call session when the callee rejects with 486 Busy.
    pub busy_wait: Option<crate::proxy::routing::RouteBusyWaitConfig>,
    /// Resolved diversion-header policy (per-trunk overrides over globals),
    /// stamped during routing. `None` when no trunk/route policy applies —
    /// the session then falls back to the global proxy config.
    pub diversion_policy: Option<crate::proxy::routing::DiversionPolicy>,
    /// Per-trunk override to advertise `Supported: 100rel` (RFC 3262 / PRACK)
    /// on outbound INVITEs. `None` inherits global `proxy.support_prack`.
    pub support_prack: Option<bool>,
    /// Concurrency slots acquired during routing policy enforcement. The
    /// session releases them on hangup to avoid leaking the concurrency budget.
    pub concurrency_holds: Vec<crate::call::policy::ConcurrencyHold>,
    /// All concurrent-call permits acquired during routing.
    /// Tenant, carrier, and trunk permits share this call-lifetime lease.
    pub concurrent_call_lease: crate::call::concurrent_call_limiter::ConcurrentCallLease,
}

impl std::fmt::Debug for DialplanHints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialplanHints")
            .field("enable_recording", &self.enable_recording)
            .field("recording", &self.recording)
            .field("bypass_media", &self.bypass_media)
            .field("max_duration", &self.max_duration)
            .field("max_ring_time", &self.max_ring_time)
            .field("call_max_ring_time", &self.call_max_ring_time)
            .field("enable_sipflow", &self.enable_sipflow)
            .field("disable_ice_servers", &self.disable_ice_servers)
            .field("media_mode", &self.media_mode)
            .field("video_policy", &self.video_policy)
            .field("external_ip", &self.external_ip)
            .field("bind_ip", &self.bind_ip)
            .field("ice_lite", &self.ice_lite)
            .field(
                "passthrough_custom_sdp_attrs",
                &self.passthrough_custom_sdp_attrs,
            )
            .field("busy_wait", &self.busy_wait)
            .field("diversion_policy", &self.diversion_policy)
            .field("support_prack", &self.support_prack)
            .finish()
    }
}

/// One routed destination: the INVITE to send (callee, rewritten caller,
/// destination, credential, headers), its dialplan hints, and when a failure
/// on it may advance to the next target.
pub struct RouteTarget {
    pub option: InviteOption,
    pub hints: Option<DialplanHints>,
    /// None never advances to the next target.
    pub retry_policy: Option<crate::proxy::routing::RetryPolicy>,
}

impl RouteTarget {
    pub fn new(option: InviteOption, hints: Option<DialplanHints>) -> Self {
        Self { option, hints, retry_policy: None }
    }
}

#[allow(clippy::large_enum_variant)]
pub enum RouteResult {
    /// Ordered targets. A single target dials exactly as before; later targets
    /// are tried only when the failed target's retry policy allows it.
    /// An empty list has no destination and must not fall back to direct dialing.
    Forward(Vec<RouteTarget>),
    Queue {
        option: InviteOption,
        queue: QueuePlan,
        hints: Option<DialplanHints>,
    },
    Application {
        option: InviteOption,
        app_name: String,
        app_params: Option<serde_json::Value>,
        auto_answer: bool,
        hints: Option<DialplanHints>,
    },
    NotHandled(InviteOption, Option<DialplanHints>),
    Abort(StatusCode, Option<String>),
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct AmiConfig {
    pub allows: Option<Vec<String>>,
}

/// `[graceful_shutdown]` — drain-then-exit behaviour shared by the AMI
/// `/shutdown` endpoint and SIGTERM/SIGINT (docker stop / systemctl stop).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GracefulShutdownConfig {
    /// Fallback max seconds to wait for active calls to finish before the
    /// remaining ones are hung up through their sessions (so every CDR
    /// completes) and the process exits — when the caller did not give an
    /// explicit timeout (signal-triggered drains, AMI `/shutdown` without
    /// `timeout_secs`).
    #[serde(default = "default_graceful_shutdown_drain_timeout")]
    pub drain_timeout_secs: u64,
    /// Start the process already draining (maintenance hold: new calls are
    /// rejected (503) and WS upgrades refused — REGISTER/CANCEL keep
    /// passing — so the node takes no call traffic until a restart without
    /// the flag). Default `false`.
    #[serde(default)]
    pub enabled_at_startup: bool,
    /// Post-drain artifact flush budget in seconds: after the active calls
    /// have drained, the call-record producers (CDR/recording/sipflow
    /// uploads, CDR-webhook deliveries) get this window to finish before
    /// the runtime token is cancelled and the process exits. Without it
    /// the last call's recording is killed mid-upload on every drain
    /// (rolling handover, docker stop). Default 120s; `0` waits forever.
    #[serde(default = "default_graceful_shutdown_artifact_flush_secs")]
    pub artifact_flush_secs: u64,
}

impl Default for GracefulShutdownConfig {
    fn default() -> Self {
        Self {
            drain_timeout_secs: default_graceful_shutdown_drain_timeout(),
            enabled_at_startup: false,
            artifact_flush_secs: default_graceful_shutdown_artifact_flush_secs(),
        }
    }
}

fn default_graceful_shutdown_drain_timeout() -> u64 {
    // Aligned with max_call_duration (3600s): a rolling-handover drain must
    // never force-kill a call that would have ended naturally. Ops note:
    // `docker stop -t` must exceed this value or SIGKILL defeats the drain.
    3600
}

fn default_graceful_shutdown_artifact_flush_secs() -> u64 {
    // Room for one large recording (a max-duration call's WAV is tens of
    // MB) over a slow uplink; typical uploads finish in seconds so this
    // only bites when the storage endpoint is actually unreachable.
    120
}

impl GracefulShutdownConfig {
    /// Effective drain timeout: `None` (wait indefinitely) only when the
    /// user explicitly configured zero.
    pub fn effective_timeout(&self) -> Option<std::time::Duration> {
        (self.drain_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.drain_timeout_secs))
    }

    /// Effective artifact-flush budget: `None` (wait indefinitely) only
    /// when the user explicitly configured zero.
    pub fn effective_artifact_flush(&self) -> Option<std::time::Duration> {
        (self.artifact_flush_secs > 0)
            .then(|| std::time::Duration::from_secs(self.artifact_flush_secs))
    }
}

/// `[rolling]` — rolling process handover for container deployments.
///
/// The successor (new release) container starts first and waits for the
/// public ports; `docker stop` on the predecessor triggers a handover
/// instead of a plain drain: the predecessor keeps serving its live calls
/// while the successor takes over every public listener, and in-dialog SIP
/// destined to the predecessor's calls is relayed over loopback HTTP until
/// the drain completes. Protocol lives in [`crate::rolling`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RollingConfig {
    #[serde(default = "default_rolling_enabled")]
    pub enabled: bool,
    /// Loopback-only listener the PREDECESSOR serves during the handover
    /// window (`/rolling/relay_ingress`, `/rolling/manifest`, plus the full
    /// management router for AMI forwards). Host-network deployments must
    /// pick a port that no other node uses. Default 18181.
    #[serde(default = "default_rolling_predecessor_port")]
    pub predecessor_port: u16,
    /// How long the successor keeps retrying the final port binds after the
    /// predecessor announces the handover. The idle wait BEFORE that
    /// ("new container up" → "docker stop old") is unbounded — the
    /// successor hello-pings while it waits. Default 60s.
    #[serde(default = "default_rolling_bind_wait_secs")]
    pub bind_wait_secs: u64,
    /// Push the predecessor's registration table to the successor at
    /// handover. Only meaningful for memory-locator deployments (DB-backed
    /// locators already share registrations). Default false.
    #[serde(default)]
    pub handoff_registrations: bool,
    /// Successor → predecessor hello heartbeat interval in seconds. The
    /// predecessor only accepts a handover when a heartbeat arrived within
    /// 3× this window. Default 2s.
    #[serde(default = "default_rolling_hello_interval_secs")]
    pub hello_interval_secs: u64,
    /// How long the PREDECESSOR keeps serving its handed-over calls during
    /// the drain window before hanging them up and finishing the handover.
    /// Hitting the cap hangs up the remaining live calls through their
    /// sessions so every CDR completes before exit — the in-flight record
    /// is never orphaned. Default 3600s (== the per-call max duration).
    #[serde(default = "default_rolling_drain_cap_secs")]
    pub drain_cap_secs: u64,
    /// Answer 5xx while draining — 503 to out-of-dialog requests other than
    /// REGISTER / INVITE / CANCEL, 500 to every OPTIONS — so a load balancer
    /// that probes this node takes it out of rotation. Default true.
    ///
    /// Turn it off when nothing probes this node that way. In a rolling
    /// handover the successor already owns the public listeners, so these
    /// replies reach only clients that still hold a connection on the
    /// draining process: they do no routing work and merely turn requests
    /// that succeed in steady state into errors for the rest of the window
    /// (rolling_guard, dev-1 2026-12-10: OPTIONS 200 → 500, MESSAGE 200 →
    /// 503, SUBSCRIBE 501 → 503).
    #[serde(default = "default_rolling_drain_reply_5xx")]
    pub drain_reply_5xx: bool,
}

/// Rolling handover is disabled by default. Opt in with `[rolling] enabled = true`.
fn default_rolling_enabled() -> bool {
    false
}

/// Absent `[rolling]` section uses the disabled default.
fn default_rolling_config() -> Option<RollingConfig> {
    Some(RollingConfig::default())
}

fn default_rolling_predecessor_port() -> u16 {
    18181
}

fn default_rolling_bind_wait_secs() -> u64 {
    60
}

fn default_rolling_drain_reply_5xx() -> bool {
    true
}

fn default_rolling_drain_cap_secs() -> u64 {
    3600
}

fn default_rolling_hello_interval_secs() -> u64 {
    2
}

impl Default for RollingConfig {
    fn default() -> Self {
        Self {
            enabled: default_rolling_enabled(),
            predecessor_port: default_rolling_predecessor_port(),
            bind_wait_secs: default_rolling_bind_wait_secs(),
            handoff_registrations: false,
            hello_interval_secs: default_rolling_hello_interval_secs(),
            drain_cap_secs: default_rolling_drain_cap_secs(),
            drain_reply_5xx: default_rolling_drain_reply_5xx(),
        }
    }
}

impl RollingConfig {
    /// A successor heartbeat older than this is treated as absent.
    pub fn hello_fresh_window(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.hello_interval_secs * 3)
    }

    /// How long the successor keeps trusting the predecessor's manifest
    /// (call-id set) after the last refresh.
    pub fn manifest_fresh_window(&self) -> std::time::Duration {
        std::time::Duration::from_secs(10)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OutboundConfig {
    #[serde(default = "default_outbound_enabled")]
    pub enabled: bool,
    #[serde(default = "default_outbound_max_concurrent")]
    pub max_concurrent: usize,
    #[serde(default = "default_outbound_ring_timeout")]
    pub default_ring_timeout: u64,
    #[serde(default = "default_outbound_answer_timeout")]
    pub default_answer_timeout: u64,
    #[serde(default = "default_outbound_webhook_timeout")]
    pub default_webhook_timeout: u64,
}

impl Default for OutboundConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent: 100,
            default_ring_timeout: 30,
            default_answer_timeout: 60,
            default_webhook_timeout: 5,
        }
    }
}

fn default_outbound_enabled() -> bool {
    true
}
fn default_outbound_max_concurrent() -> usize {
    100
}
fn default_outbound_ring_timeout() -> u64 {
    30
}
fn default_outbound_answer_timeout() -> u64 {
    60
}
fn default_outbound_webhook_timeout() -> u64 {
    5
}

/// One configured realtime (AI voice) endpoint — `[[realtime]]`.
///
/// Presets let dialplans / app params reference an endpoint by `name`
/// without ever carrying the credential: the `api_key` lives here (or in
/// the `OPENAI_API_KEY` / `REALTIME_API_KEY` env fallback) and travels only
/// in the WebSocket upgrade headers, never in URLs, logs or CDRs.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RealtimePreset {
    /// Preset name referenced by app params (`{"preset": "support-bot"}`).
    pub name: String,
    /// WebSocket endpoint (`ws://` / `wss://`).
    pub url: String,
    /// Wire protocol: `openai` (default) or `pcm` (raw PCM16 + DTMF JSON,
    /// same format as `voip_bridge:`).
    #[serde(default)]
    pub protocol: Option<String>,
    /// Credential for the upgrade `Authorization` header. Config/env only —
    /// never settable from app params.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Provider model id (OpenAI: `?model=` query).
    #[serde(default)]
    pub model: Option<String>,
    /// Provider voice id (OpenAI `session.update`).
    #[serde(default)]
    pub voice: Option<String>,
    /// System prompt (OpenAI `session.update` instructions).
    #[serde(default)]
    pub instructions: Option<String>,
    /// WebSocket-side PCM sample rate in Hz (openai default 24000, pcm 8000).
    #[serde(default)]
    pub sample_rate: Option<u32>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Hang the call up when the realtime WebSocket closes (default true).
    #[serde(default)]
    pub hangup_on_disconnect: Option<bool>,
    /// Extra query parameters appended to the WebSocket URL (plain-WS
    /// endpoints route by query — e.g. `agent_id`, `tenant`). OpenAI's
    /// `model` stays a dedicated field and is appended too.
    #[serde(default)]
    pub query: HashMap<String, String>,
    /// Extra upgrade headers for the WebSocket handshake (plain-WS
    /// endpoints authenticate by header — e.g. an `X-Api-Key`-style name). The OpenAI
    /// `Authorization: Bearer` from `api_key` stays a dedicated header and
    /// is merged alongside these.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Tools the AI may invoke during the call, keyed by tool name
    /// (`[realtime.tools.<name>]`). One builtin is understood: `hangup`
    /// ends the call. Any other name is an operator-defined tool: the
    /// model's function call is broadcast to the business side as a RWI
    /// `realtime_event` (`function_call`) and acknowledged to the model so
    /// the conversation can continue — the PBX itself executes nothing.
    /// Config-only on purpose: tool wiring is an operator decision, not
    /// per-call app-param input.
    #[serde(default)]
    pub tools: BTreeMap<String, RealtimeToolConfig>,
}

/// One tool definition under `[realtime.tools.<name>]`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct RealtimeToolConfig {
    /// Shown to the model. Builtins get a sensible default when omitted.
    #[serde(default)]
    pub description: Option<String>,
    /// JSON-schema `properties` for the function's arguments; wrapped into
    /// a full object schema when announced to the provider.
    #[serde(default)]
    pub parameters: Option<serde_json::Map<String, serde_json::Value>>,
}

impl AmiConfig {
    pub fn is_allowed(&self, addr: &str) -> bool {
        if let Some(allows) = &self.allows {
            let ip = addr.parse::<IpAddr>().ok();

            allows.iter().any(|allow| {
                let allow = allow.trim();

                allow == addr
                    || allow == "*"
                    || ip.is_some_and(|ip| {
                        allow
                            .parse::<IpNet>()
                            .is_ok_and(|network| network.contains(&ip))
                    })
            })
        } else {
            addr == "127.0.0.1" || addr == "::1" || addr == "localhost"
        }
    }
}

impl ProxyConfig {
    /// Presence TTL sweep cadence, clamped to a safe range (a too-tight
    /// loop would spin the locator liveness queries; a too-loose one makes
    /// stale publications linger).
    pub fn clamped_presence_sweep_secs(&self) -> u32 {
        self.presence_sweep_secs.unwrap_or(60).clamp(3, 600)
    }

    /// Locator expiry sweep cadence, clamped (the sweep also feeds the
    /// offline reason pipeline — sub-second loops would flood it).
    pub fn clamped_locator_sweep_secs(&self) -> u32 {
        self.locator_sweep_secs.unwrap_or(15).clamp(5, 300)
    }

    /// Subscription expiry ceiling (seconds) for presence/MWI SUBSCRIBE,
    /// floored so a typo'd near-zero value cannot thrash clients with
    /// immediate refresh loops.
    pub fn clamped_max_subscription_expires(&self) -> u32 {
        self.max_subscription_expires.unwrap_or(3600).max(60)
    }

    /// Audio the queue app plays while the caller is **waiting** for an
    /// agent (queued / no agent available / between attempts).
    ///
    /// Priority: `queue_hold_music` > built-in
    /// [`DEFAULT_QUEUE_WAIT_AUDIO`](crate::call::DEFAULT_QUEUE_WAIT_AUDIO)
    /// (an original piano loop shipped with the PBX). The agent-ringback
    /// phase keeps its own sound (`DEFAULT_QUEUE_HOLD_AUDIO`, gated by
    /// `queue_agent_ringback_enabled`), so a caller can tell "I am queued"
    /// (waiting music) from "an agent's phone is ringing" (ringback).
    pub fn queue_wait_music(&self) -> Option<String> {
        Some(
            self.queue_hold_music
                .clone()
                .unwrap_or_else(|| crate::call::DEFAULT_QUEUE_WAIT_AUDIO.to_string()),
        )
    }

    pub fn session_timer_mode(&self) -> SessionTimerMode {
        if !self.session_timer {
            SessionTimerMode::Off
        } else if self.session_timer_always {
            SessionTimerMode::Always
        } else {
            SessionTimerMode::Supported
        }
    }

    /// The SIP realm for constructed URIs: first configured realm, else the
    /// proxy's advertised address.
    pub fn first_realm(&self) -> String {
        self.realms
            .as_ref()
            .and_then(|v| v.first().cloned())
            .unwrap_or_else(|| self.addr.clone())
    }

    pub fn normalize_realm(realm: &str) -> &str {
        let realm = if let Some(pos) = realm.find(':') {
            &realm[..pos]
        } else {
            realm
        };
        if realm.is_empty() || realm == "*" || realm == "127.0.0.1" || realm == "::1" {
            "localhost"
        } else {
            realm
        }
    }

    pub fn select_realm(&self, request_host: &str) -> String {
        let requested = request_host.trim();
        let normalized = ProxyConfig::normalize_realm(requested);
        if let Some(realms) = self.realms.as_ref() {
            if let Some(existing) = realms
                .iter()
                .find(|realm| realm.as_str() == requested || realm.as_str() == normalized)
            {
                return existing.clone();
            }
            if let Some(first) = realms.first()
                && !first.is_empty()
            {
                return first.clone();
            }
        }

        if requested.is_empty() {
            normalized.to_string()
        } else {
            requested.to_string()
        }
    }

    pub fn use_db_config(&self) -> bool {
        self.generated_db
    }

    pub fn generated_root_dir(&self) -> PathBuf {
        let trimmed = self.generated_dir.trim();
        if trimmed.is_empty() {
            return PathBuf::from("./config");
        }
        PathBuf::from(trimmed)
    }

    pub fn generated_trunks_dir(&self) -> PathBuf {
        self.generated_root_dir().join("trunks")
    }

    pub fn generated_routes_dir(&self) -> PathBuf {
        self.generated_root_dir().join("routes")
    }

    pub fn generated_queue_dir(&self) -> PathBuf {
        if let Some(dir) = self
            .queue_dir
            .as_ref()
            .map(|path| path.trim())
            .filter(|path| !path.is_empty())
        {
            PathBuf::from(dir)
        } else {
            self.generated_root_dir().join("queue")
        }
    }

    pub fn generated_ivr_dir(&self) -> PathBuf {
        if let Some(dir) = self
            .ivr_dir
            .as_ref()
            .map(|path| path.trim())
            .filter(|path| !path.is_empty())
        {
            PathBuf::from(dir)
        } else {
            self.generated_root_dir().join("ivr")
        }
    }

    pub fn generated_acl_dir(&self) -> PathBuf {
        self.generated_root_dir().join("acl")
    }

    pub fn generated_cc_dir(&self) -> PathBuf {
        self.generated_root_dir().join("cc")
    }

    pub fn all_udp_ports(&self) -> Vec<u16> {
        let mut ports = self.udp_port.into_iter().collect::<Vec<_>>();
        if let Some(extra) = &self.udp_ports {
            for p in extra {
                if !ports.contains(p) {
                    ports.push(*p);
                }
            }
        }
        ports
    }

    pub fn ensure_recording_defaults(&mut self) -> bool {
        let mut fallback = false;

        if let Some(policy) = self.recording.as_mut() {
            fallback |= policy.ensure_defaults();
        }

        for trunk in self.trunks.values_mut() {
            if let Some(policy) = trunk.recording.as_mut() {
                fallback |= policy.ensure_defaults();
            }
        }
        fallback
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            presence_sweep_secs: None,
            locator_sweep_secs: None,
            ivr_exec_webhook_allow_private_hosts: false,
            acl_rules: Some(vec!["allow all".to_string(), "deny all".to_string()]),
            ua_white_list: Some(vec![]),
            ua_black_list: Some(vec![]),
            ua_block_scanners: default_ua_block_scanners(),
            addr: "0.0.0.0".to_string(),
            session_id_length: default_session_id_length(),
            session_id_header_mode: Default::default(),
            session_id_device_custom_root: false,
            session_id_live_reentry_adopt: true,
            dialog_events: false,
            session_id_inherit_callid: default_session_id_inherit_callid(),
            session_id_default_header: None,
            modules: Some(vec![
                "acl".to_string(),
                "auth".to_string(),
                "registrar".to_string(),
                "call".to_string(),
                "presence".to_string(),
            ]),
            useragent: default_useragent(),
            callid_suffix: default_callid_suffix(),
            t1_timer: None,
            t1x64_timer: None,
            ssl_private_key: None,
            ssl_certificate: None,
            tls_ca_certificates: None,
            stream_idle_timeout: None,
            udp_port: Some(5060),
            udp_ports: None,
            tcp_port: None,
            tls_port: None,
            ws_port: None,
            max_concurrency: None,
            registrar_expires: Some(30),
            max_registrar_expires: Some(50),
            max_subscription_expires: Some(3600),
            ensure_user: Some(true),
            enable_latching: true,
            latching_probation_max_packets: default_latching_probation_max_packets(),
            user_backends: default_user_backends(),
            locator: LocatorConfig::default(),
            locator_webhook: None,
            media_proxy: MediaProxyMode::default(),
            audio_profile: None,
            audio_codecs: None,
            frequency_limiter: None,
            realms: Some(vec![]),
            ws_handler: None,
            ami_path: None,
            rwi_path: None,
            ice_servers_path: None,
            http_router: None,
            routes_files: Vec::new(),
            acl_files: Vec::new(),
            routes: None,
            session_timer: true,
            session_timer_always: false,
            session_expires: Some(600),
            support_prack: false,
            send_display_update: false,
            rtp_timeout: default_rtp_timeout(),
            session_cmd_channel_capacity: default_session_cmd_channel_capacity(),
            session_state_channel_capacity: default_session_state_channel_capacity(),
            queues: HashMap::new(),
            queues_files: Vec::new(),
            trunks: HashMap::new(),
            trunks_files: Vec::new(),
            queue_dir: None,
            ivr_dir: None,
            ivr_files: Vec::new(),
            ivr_endpoints: HashMap::new(),
            ivr_fallback: None,
            recording: None,
            quality: None,
            generated_dir: default_generated_config_dir(),
            generated_db: false,
            nat_fix: true,
            trust_registered_invite: false,
            addons: None,
            passthrough_failure: true,
            video_codecs: default_video_codecs(),
            dialog_auth_cache: default_dialog_auth_cache(),
            blind_transfer_use_refer: false,
            dnd_action: DndAction::Ignore,
            pickup_prefix: None,
            inbound_refer_in_session: true,
            diversion_headers: false,
            history_info: false,
            refer_replaces_relay: true,
            conference_factory_uri: None,
            conference_empty_timeout_secs: default_conference_empty_timeout_secs(),
            route_originated_calls: false,
            parallel_fork: default_parallel_fork(),
            max_ring_time: None,
            dos_enabled: false,
            dos_max_cps_per_ip: default_dos_max_cps(),
            dos_max_concurrent_per_ip: default_dos_max_concurrent(),
            dos_scan_probe_threshold: default_dos_scan_threshold(),
            dos_scan_block_duration_secs: default_dos_scan_block_secs(),
            trusted_proxies: Vec::new(),
            uri_max_length: default_uri_max_length(),
            uri_reject_malformed: false,
            emergency: None,
            contact_username: None,
            rtc_cname: None,
            jwt_auth: None,
            hold_music: None,
            queue_hold_music: None,
            queue_transfer_prompt_enabled: true,
            queue_comfort_prompt_enabled: true,
            queue_busy_prompt_enabled: true,
            queue_agent_ringback_enabled: false,
            queue_no_answer_prompt_enabled: true,
            voicemail_greeting: None,
            sip_worker_threads: default_sip_worker_threads(),
            media_worker_threads: default_media_worker_threads(),
            rwi_webhook_worker_threads: default_rwi_webhook_worker_threads(),
            rwi_webhook_channel_size: default_rwi_webhook_channel_size(),
        }
    }
}

impl Default for UserBackendConfig {
    fn default() -> Self {
        Self::Memory { users: None }
    }
}

impl Default for CallRecordConfig {
    fn default() -> Self {
        Self {
            channel_capacity: default_call_record_channel_capacity(),
            batch_size: default_call_record_batch_size(),
            track_queue_latency: false,
            fallback_dir: default_call_record_fallback_dir(),
            fallback_replay_interval_secs: default_call_record_fallback_replay_interval_secs(),
            fallback_replay_batch: default_call_record_fallback_replay_batch(),
            storage: CallRecordStorageConfig::Local {
                #[cfg(target_os = "windows")]
                root: "./config/cdr".to_string(),
                #[cfg(not(target_os = "windows"))]
                root: "./config/cdr".to_string(),
            },
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            audit: None,
            http_addr: default_config_http_addr(),
            http_gzip: false,
            trust_forward_headers: false,
            https_addr: None,
            ssl_certificate: None,
            ssl_private_key: None,
            log_level: None,
            log_file: None,
            stats_log: None,
            stats_interval: default_stats_interval(),
            cdr_rollup_interval: default_cdr_rollup_interval(),
            reporting: ReportingConfig::default(),
            log_rotation: String::new(),
            http_access_skip_paths: Vec::new(),
            proxy: ProxyConfig::default(),
            callrecord: None,
            ice_servers: None,
            media: None,
            ami: Some(AmiConfig::default()),
            graceful_shutdown: None,
            rolling: Some(RollingConfig::default()),
            external_ip: None,
            auto_external_ip: None,
            sip_external_ip: None,
            auto_sip_external_ip: None,
            local_networks: Vec::new(),
            contact_lan_use_bind: default_contact_lan_use_bind(),
            sip_contact_always_bind: false,
            network_profiles: Vec::new(),
            default_network_profile: None,
            rtp_start_port: default_config_rtp_start_port(),
            rtp_end_port: default_config_rtp_end_port(),
            webrtc_port_start: default_config_webrtc_start_port(),
            webrtc_port_end: default_config_webrtc_end_port(),
            #[cfg(feature = "console")]
            console: None,
            rwi: None,
            database_url: default_database_url(),
            database_pool: DatabasePoolConfig::default(),
            recording: None,
            demo_mode: false,
            instance_id: None,
            storage: None,
            sipflow: None,
            licenses: None,
            #[cfg(feature = "commerce")]
            sso: None,
            addons: HashMap::new(),
            security: None,
            mail: None,
            rwi_webhook: None,
            cluster: None,
            outbound: None,
            realtime: None,
            cipher: None,
            max_audio_download_bytes: default_max_audio_download_bytes(),
        }
    }
}

impl Config {
    /// Drain timeout used by signal-triggered graceful shutdowns and by
    /// AMI `/shutdown` calls that omit `timeout_secs`. Section absent →
    /// default 300s; `drain_timeout_secs = 0` → `None` (wait forever).
    pub fn graceful_shutdown_timeout(&self) -> Option<std::time::Duration> {
        match &self.graceful_shutdown {
            Some(c) => c.effective_timeout(),
            None => Some(std::time::Duration::from_secs(300)),
        }
    }

    /// Post-drain artifact flush budget (recordings/CDRs/sipflow
    /// uploads). Section absent → default 120s; `artifact_flush_secs = 0`
    /// → `None` (wait forever).
    pub fn artifact_flush_timeout(&self) -> Option<std::time::Duration> {
        match &self.graceful_shutdown {
            Some(c) => c.effective_artifact_flush(),
            None => Some(std::time::Duration::from_secs(
                default_graceful_shutdown_artifact_flush_secs(),
            )),
        }
    }

    /// Whether the process should boot already draining (maintenance
    /// hold). See `GracefulShutdownConfig::enabled_at_startup`.
    pub fn start_draining_at_startup(&self) -> bool {
        self.graceful_shutdown
            .as_ref()
            .is_some_and(|c| c.enabled_at_startup)
    }

    pub fn load(path: &str) -> Result<Self, Error> {
        let contents =
            std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {}", e, path))?;
        let doc: toml::Value = toml::from_str(&contents)?;
        if doc.get("cipher").and_then(|c| c.get("http")).is_some() {
            // The sync loader runs before any async runtime exists (one-shot
            // CLI commands), so the remote cipher cannot serve it. Values
            // stay as envelopes; the async boot path decrypts them.
            tracing::warn!(
                "sync Config::load cannot decrypt [cipher.http] values; \
                 use the async boot path for the server process"
            );
        }
        let mut config: Self = doc.try_into()?;
        if std::env::var("RUSTPBX_DEMO_MODE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false)
        {
            config.demo_mode = true;
        }
        config.ensure_recording_defaults();
        Ok(config)
    }

    pub async fn load_async(path: &str) -> Result<Self, Error> {
        let contents = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| anyhow::anyhow!("{}: {}", e, path))?;
        Self::from_document_async(&contents).await
    }

    /// Parse + deserialize a config document, decrypting `[cipher.http]`
    /// protected values through the config-scoped cipher first. The key
    /// material lives on the remote service, so there is no bootstrap
    /// problem: the section itself stays plaintext.
    pub async fn from_document_async(contents: &str) -> Result<Self, Error> {
        let section: Option<CipherConfig> = toml::from_str::<toml::Value>(contents)?
            .get("cipher")
            .cloned()
            .and_then(|value| value.try_into().ok());
        let handles = rustpbx_crypto::build_from_config(section.as_ref().and_then(|c| c.http.as_ref()))
            .map_err(|e| anyhow::anyhow!("cipher init failed: {e}"))?;
        let markers = section
            .as_ref()
            .map(|c| c.value_markers.clone())
            .unwrap_or_default();
        Self::from_document_async_with(contents, handles.config, markers)
            .await
    }

    /// [`Self::load_async`] with a caller-built config cipher (see
    /// [`Self::from_document_async_with`]).
    pub async fn load_async_with_cipher(
        path: &str,
        config_cipher: std::sync::Arc<dyn rustpbx_crypto::FieldCipher>,
        value_markers: Vec<String>,
    ) -> Result<Self, Error> {
        let contents = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| anyhow::anyhow!("{}: {}", e, path))?;
        Self::from_document_async_with(&contents, config_cipher, value_markers).await
    }

    /// [`Self::from_document_async`] with a caller-built config cipher.
    /// Embedders supplying an in-process implementation (dynamic key
    /// fetch + local crypto) call this instead of relying on
    /// `[cipher.http]`; the same handles are then passed to
    /// [`crate::app::AppStateBuilder::with_cipher`].
    pub async fn from_document_async_with(
        contents: &str,
        config_cipher: std::sync::Arc<dyn rustpbx_crypto::FieldCipher>,
        value_markers: Vec<String>,
    ) -> Result<Self, Error> {
        let mut doc: toml::Value = toml::from_str(contents)?;
        if config_cipher.is_enabled() {
            rustpbx_crypto::walk::decode_toml_values(
                config_cipher.as_ref(),
                &value_markers,
                &mut doc,
            )
            .await
            .map_err(|e| anyhow::anyhow!("cipher decrypt of config failed: {e}"))?;
        }
        let mut config: Self = doc.try_into()?;
        if std::env::var("RUSTPBX_DEMO_MODE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false)
        {
            config.demo_mode = true;
        }
        config.ensure_recording_defaults();
        Ok(config)
    }

    pub fn rtp_config(&self) -> RtpConfig {
        let media = self.media.as_ref();
        RtpConfig {
            external_ip: self.external_ip.clone(),
            auto_external_ip: self.auto_external_ip.clone(),
            bind_ip: Some(self.proxy.addr.clone()),
            start_port: self.rtp_start_port,
            end_port: self.rtp_end_port,
            webrtc_start_port: self.webrtc_port_start,
            webrtc_end_port: self.webrtc_port_end,
            // Shared-secret entries are issued on demand for browsers. Avoid
            // caching expiring credentials in the PBX's long-lived RTP config.
            ice_servers: self.ice_servers.as_ref().map(|servers| {
                servers
                    .iter()
                    .filter(|entry| entry.secrete.is_none())
                    .map(|entry| entry.server.clone())
                    .collect()
            }),
            comfort_noise: media
                .map(|m| m.comfort_noise)
                .unwrap_or_else(default_comfort_noise),
            comfort_noise_level_db: media
                .map(|m| m.comfort_noise_level_db)
                .unwrap_or_else(default_comfort_noise_level_db),
            ice_lite: media.map(|m| m.ice_lite).unwrap_or(false),
            relay_ready_timeout_secs: media.and_then(|m| m.relay_ready_timeout_secs),
            stall_detect_secs: media.and_then(|m| m.stall_detect_secs),
            media_trace_interval_secs: media.and_then(|m| m.media_trace_interval_secs),
            quality_stats: media.map(|m| m.quality_stats.clone()).unwrap_or_default(),
            volume_stats: media.map(|m| m.volume_stats.clone()).unwrap_or_default(),
            // The media section may override the platform default; absent →
            // `off` (serde default of `InbandDtmfMode`).
            inband_dtmf: media
                .map(|m| m.inband_dtmf)
                .unwrap_or_default(),
        }
    }

    /// Resolve browser ICE configuration at the current Unix time (seconds).
    /// Static entries are preserved; shared-secret TURN credentials are minted
    /// per request and are not cached in the server-side RTP configuration.
    pub fn browser_ice_servers(&self, now: u64) -> Result<Vec<IceServer>> {
        mint_ice_servers(self.ice_servers.as_deref().unwrap_or(&[]), now)
    }

    pub fn sip_contact_config(&self) -> SipContactConfig {
        SipContactConfig {
            sip_external_ip: self.sip_external_ip.clone(),
            auto_sip_external_ip: self.auto_sip_external_ip.clone(),
            rtp_bind_ip: None,
            local_networks: parse_local_networks(&self.local_networks),
            contact_lan_use_bind: self.contact_lan_use_bind,
            sip_contact_always_bind: self.sip_contact_always_bind,
        }
    }

    /// Build the default network profile from top-level global RTP / SIP
    /// Contact settings. Used when `default_network_profile` is unset (or does
    /// not match any named `[[network_profile]]`).
    pub fn default_network_profile(&self) -> NetworkProfile {
        NetworkProfile {
            id: DEFAULT_NETWORK_PROFILE_ID.to_string(),
            label: Some("Default".to_string()),
            description: Some("Derived from top-level RTP/SIP Contact settings".to_string()),
            external_ip: self.external_ip.clone(),
            auto_external_ip: self.auto_external_ip.clone(),
            sip_external_ip: self.sip_external_ip.clone(),
            auto_sip_external_ip: self.auto_sip_external_ip.clone(),
            local_networks: self.local_networks.clone(),
            contact_lan_use_bind: self.contact_lan_use_bind,
            sip_contact_always_bind: self.sip_contact_always_bind,
            bind_ip: None,
            rtp_start_port: self.rtp_start_port,
            rtp_end_port: self.rtp_end_port,
        }
    }

    /// Resolve the active default network profile: if `default_network_profile`
    /// names a configured `[[network_profile]]`, return it; otherwise build
    /// the default profile from top-level global config.
    pub fn resolved_default_network_profile(&self) -> NetworkProfile {
        self.default_network_profile
            .as_deref()
            .and_then(|id| self.network_profile(id))
            .unwrap_or_else(|| self.default_network_profile())
    }

    pub fn default_network_profile_id(&self) -> String {
        self.default_network_profile
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or(DEFAULT_NETWORK_PROFILE_ID)
            .to_string()
    }

    /// Look up a user-configured named `[[network_profile]]` by id.
    pub fn network_profile(&self, id: &str) -> Option<NetworkProfile> {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.network_profiles
            .iter()
            .find(|p| p.id == trimmed)
            .cloned()
    }

    pub fn recorder_path(&self) -> String {
        self.recording
            .as_ref()
            .map(|policy| policy.recorder_path())
            .unwrap_or_else(default_config_recorder_path)
    }

    pub fn ensure_recording_defaults(&mut self) -> bool {
        let mut fallback = false;

        if let Some(policy) = self.recording.as_mut() {
            fallback |= policy.ensure_defaults();
        }

        fallback |= self.proxy.ensure_recording_defaults();

        fallback
    }

    pub fn config_dir(&self) -> std::path::PathBuf {
        self.proxy.generated_root_dir()
    }

    /// Returns the configured static files HTTP path prefix.
    /// Defaults to "/static" when not configured.
    #[cfg(feature = "console")]
    pub fn static_path(&self) -> String {
        self.console
            .as_ref()
            .and_then(|c| c.static_path.clone())
            .unwrap_or_else(|| "/static".to_string())
    }

    /// Returns the configured static files HTTP path prefix.
    /// Defaults to "/static" when the console feature is not compiled.
    #[cfg(not(feature = "console"))]
    pub fn static_path(&self) -> String {
        "/static".to_string()
    }
}

// ===================================================================
// Tests
// ===================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_drain_reply_5xx_defaults_on_and_can_be_turned_off() {
        // Default: on (load balancers that probe with OPTIONS rely on it).
        assert!(RollingConfig::default().drain_reply_5xx);
        // (`[rolling]` is deserialized as this struct.)
        let cfg = toml::from_str::<RollingConfig>("enabled = true\n").expect("parse");
        assert!(cfg.drain_reply_5xx);
        // Explicit opt-out for nodes that nothing probes this way.
        let cfg = toml::from_str::<RollingConfig>("enabled = true\ndrain_reply_5xx = false\n")
            .expect("parse");
        assert!(!cfg.drain_reply_5xx);
    }

    #[test]
    fn console_acl_bootstrap_defaults_to_loopback_only() {
        let acl = ConsoleAclConfig::default();
        assert!(acl.bootstrap_allows("127.0.0.1".parse().unwrap()));
        assert!(acl.bootstrap_allows("::1".parse().unwrap()));
        assert!(!acl.bootstrap_allows("192.168.1.10".parse().unwrap()));
        // Missing ConnectInfo leaves the 0.0.0.0 placeholder, which must not
        // pass the loopback default (fail-closed).
        assert!(!acl.bootstrap_allows("0.0.0.0".parse().unwrap()));
    }

    #[test]
    fn console_acl_bootstrap_explicit_list_is_authoritative() {
        let acl = ConsoleAclConfig {
            bootstrap: Some(vec!["192.168.1.0/24".into(), "10.0.0.5".into()]),
            registration: None,
        };
        assert!(acl.bootstrap_allows("192.168.1.10".parse().unwrap()));
        assert!(acl.bootstrap_allows("10.0.0.5".parse().unwrap()));
        // An explicit list replaces the implicit loopback allowance.
        assert!(!acl.bootstrap_allows("127.0.0.1".parse().unwrap()));
        assert!(!acl.bootstrap_allows("192.168.2.10".parse().unwrap()));

        let any = ConsoleAclConfig {
            bootstrap: Some(vec!["*".into()]),
            registration: None,
        };
        assert!(any.bootstrap_allows("203.0.113.9".parse().unwrap()));
    }

    #[test]
    fn console_acl_registration_unset_adds_no_restriction() {
        let acl = ConsoleAclConfig::default();
        assert!(acl.registration_allows("203.0.113.9".parse().unwrap()));

        let gated = ConsoleAclConfig {
            bootstrap: None,
            registration: Some(vec!["10.0.0.0/8".into()]),
        };
        assert!(gated.registration_allows("10.1.2.3".parse().unwrap()));
        assert!(!gated.registration_allows("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn console_acl_parses_from_toml() {
        let raw = r#"
[console]
base_path = "/console"

[console.acl]
bootstrap = ["192.168.1.0/24", "::1"]
registration = ["10.0.0.0/8"]
"#;
        let doc: toml::Value = toml::from_str(raw).expect("parse config");
        let console: ConsoleConfig = doc["console"].clone().try_into().expect("console section");
        let acl = console.acl;
        assert!(acl.bootstrap_allows("192.168.1.10".parse().unwrap()));
        assert!(acl.bootstrap_allows("::1".parse().unwrap()));
        assert!(!acl.bootstrap_allows("127.0.0.1".parse().unwrap()));
        assert!(!acl.bootstrap_allows("10.9.9.9".parse().unwrap()));
        assert!(acl.registration_allows("10.9.9.9".parse().unwrap()));
        assert!(!acl.registration_allows("192.168.1.10".parse().unwrap()));

        // Without an [console.acl] section the bootstrap default stays
        // loopback-only and registration is unrestricted.
        let bare: ConsoleConfig = toml::from_str("").expect("parse empty console");
        assert!(bare.acl.bootstrap_allows("127.0.0.1".parse().unwrap()));
        assert!(!bare.acl.bootstrap_allows("192.168.1.10".parse().unwrap()));
        assert!(bare.acl.registration_allows("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn recording_policy_parses_sources_and_record_ringing() {
        let raw = r#"
[recording]
enabled = true
type = "s3"
bucket = "default-recordings"
endpoint = "http://minio:9000"
record_ringing = true

[recording.sources.agent]
bucket = "isc_sr"
endpoint = "https://v2-isc.example.com"
access_key = "ak"
secret_key = "sk"

[recording.sources.ivr]
bucket = "test1"

[recording.sources.ringing]
bucket = "test2"
"#;
        let doc: toml::Value = toml::from_str(raw).expect("parse recording config");
        let policy: RecordingPolicy = doc["recording"].clone().try_into().expect("policy");
        assert!(policy.record_ringing_enabled());
        let sources = policy.sources.expect("sources");
        assert_eq!(sources.len(), 3);
        assert_eq!(sources["agent"].bucket, "isc_sr");
        assert_eq!(
            sources["agent"].endpoint.as_deref(),
            Some("https://v2-isc.example.com")
        );
        // bucket is required per entry; every other field is optional.
        assert_eq!(sources["ivr"].bucket, "test1");
        assert!(sources["ivr"].endpoint.is_none());
        assert_eq!(sources["ringing"].bucket, "test2");
    }

    #[test]
    fn addon_sections_parse_as_raw_toml() {
        let raw = r#"
http_addr = "127.0.0.1:8088"

[proxy]
addr = "127.0.0.1"
udp_port = 15060

[addons.fraud_guard]
enabled = true
daily_cap_usd = 500

[addons."with.dots"]
nested = { key = "value" }
"#;
        let config: Config = toml::from_str(raw).expect("parse config with addon sections");
        let section = config.addons.get("fraud_guard").expect("fraud_guard section");
        assert_eq!(section.get("enabled"), Some(&toml::Value::Boolean(true)));
        assert_eq!(section.get("daily_cap_usd"), Some(&toml::Value::Integer(500)));
        assert!(config.addons.contains_key("with.dots"));
        assert!(config.addons.get("missing").is_none());
    }

    #[test]
    fn config_without_addon_sections_defaults_to_empty() {
        let config: Config = toml::from_str(
            "http_addr = \"127.0.0.1:8088\"\n[proxy]\naddr = \"127.0.0.1\"\nudp_port = 15060",
        )
        .unwrap();
        assert!(config.addons.is_empty());
        assert!(Config::default().addons.is_empty());
    }

    #[test]
    fn recording_policy_without_new_fields_keeps_defaults() {
        let raw = r#"
[recording]
enabled = true
type = "s3"
bucket = "default-recordings"
"#;
        let doc: toml::Value = toml::from_str(raw).expect("parse minimal recording config");
        let policy: RecordingPolicy = doc["recording"].clone().try_into().expect("policy");
        // Unset flag → historical behavior (discard-on-answer, record option
        // gated); no sources → everything uploads to the main bucket.
        assert!(!policy.record_ringing_enabled());
        assert!(policy.sources.is_none());
    }

    #[test]
    fn auto_start_except_empty_covers_everything() {
        let policy = RecordingPolicy::default();
        assert!(policy.auto_start_covers_app(Some("ivr")));
        assert!(policy.auto_start_covers_app(Some("queue")));
        assert!(policy.auto_start_covers_app(None));
    }

    #[test]
    fn auto_start_except_ivr_exempts_only_ivr() {
        let policy = RecordingPolicy {
            auto_start_except: vec!["ivr".into()],
            ..Default::default()
        };
        // IVR-routed calls are exempt: the flow records via its smart-node
        // `record start` instead of a full-call auto recorder.
        assert!(!policy.auto_start_covers_app(Some("ivr")));
        assert!(!policy.auto_start_covers_app(Some("IVR")));
        assert!(!policy.auto_start_covers_app(Some(" ivr ")));
        // Non-application flows (plain dial / queue / bridge) stay covered.
        assert!(policy.auto_start_covers_app(None));
        assert!(policy.auto_start_covers_app(Some("queue")));
        assert!(policy.auto_start_covers_app(Some("voicemail")));
    }

    #[test]
    fn auto_start_except_can_list_multiple_apps() {
        let policy = RecordingPolicy {
            auto_start_except: vec!["ivr".into(), "queue".into()],
            ..Default::default()
        };
        assert!(!policy.auto_start_covers_app(Some("ivr")));
        assert!(!policy.auto_start_covers_app(Some("queue")));
        assert!(policy.auto_start_covers_app(Some("voicemail")));
        assert!(policy.auto_start_covers_app(None));
    }

    #[test]
    fn test_turn_rest_ice_servers_match_miuturn() {
        let config: Config = toml::from_str(
            r#"
            [[ice_servers]]
            urls = ["stun:stun.example.com:3478"]
            [[ice_servers]]
            urls = ["turn:turn.example.com:3478", "turns:turn.example.com:5349"]
            secrete = "interop-secret"
            [[ice_servers]]
            urls = ["turn:static.example.com:3478"]
            username = "static-user"
            credential = "static-password"
            [[ice_servers]]
            urls = ["turn:second.example.com:3478"]
            secrete = "second-secret"
            username = "agent"
            lifetime = 120
            [proxy]
            addr = "127.0.0.1"
        "#,
        )
        .unwrap();
        let servers = config.browser_ice_servers(4_102_441_200).unwrap();
        assert_eq!(servers.len(), 4);
        assert_eq!(
            servers[0],
            IceServer::new(vec!["stun:stun.example.com:3478".to_string()])
        );
        assert_eq!(
            servers[2],
            IceServer::new(vec!["turn:static.example.com:3478".to_string()])
                .with_credential("static-user", "static-password")
        );
        assert_eq!(
            servers[1].urls,
            vec!["turn:turn.example.com:3478", "turns:turn.example.com:5349"]
        );
        assert_eq!(servers[1].username.as_deref(), Some("4102444800:rustpbx"));
        // Independent HMAC-SHA1 test vector, also checked by miuturn's auth test.
        assert_eq!(
            servers[1].credential.as_deref(),
            Some("+dOIp7n9DHzIT8uNfVz8tNFZoLs=")
        );
        assert_eq!(servers[3].urls, vec!["turn:second.example.com:3478"]);
        assert_eq!(servers[3].username.as_deref(), Some("4102441320:agent"));
        assert_eq!(
            servers[3].credential.as_deref(),
            Some("N0aMpuJsuGx1vnor9b2IygKfbeE=")
        );
        assert_eq!(
            config.rtp_config().ice_servers,
            Some(vec![servers[0].clone(), servers[2].clone()])
        );
        let refreshed = config.browser_ice_servers(4_102_441_201).unwrap();
        assert_eq!(refreshed[1].username.as_deref(), Some("4102444801:rustpbx"));
        assert_ne!(refreshed[1].credential, servers[1].credential);
        assert!(!format!("{:?}", config.ice_servers).contains("interop-secret"));
        assert!(!format!("{:?}", config.ice_servers).contains("second-secret"));

        let saved = toml::to_string(&config).unwrap();
        assert!(!saved.contains("turn_rest"));
        let restored: Config = toml::from_str(&saved).unwrap();
        assert_eq!(
            restored.browser_ice_servers(4_102_441_200).unwrap(),
            servers
        );
    }

    #[test]
    fn test_turn_rest_static_ice_servers_unchanged() {
        let config = Config::default();
        assert!(config.browser_ice_servers(0).unwrap().is_empty());
        assert!(config.rtp_config().ice_servers.is_none());
        let config: Config = toml::from_str(
            r#"
            [[ice_servers]]
            urls = ["stun:stun.example.com:3478"]
            [[ice_servers]]
            urls = ["turn:static.example.com:3478"]
            username = "user"
            credential = "password"
            credential_type = "oauth"
            [proxy]
            addr = "127.0.0.1"
        "#,
        )
        .unwrap();
        let expected = vec![
            IceServer::new(vec!["stun:stun.example.com:3478".to_string()]),
            IceServer::new(vec!["turn:static.example.com:3478".to_string()])
                .with_credential("user", "password")
                .credential_type(rustrtc::IceCredentialType::Oauth),
        ];
        assert_eq!(config.browser_ice_servers(0).unwrap(), expected);
        assert_eq!(config.rtp_config().ice_servers, Some(expected));
    }

    #[test]
    fn test_turn_rest_custom_lifetime_and_invalid_config() {
        let settings = r#"
            urls = ["turn:turn.example.com:3478"]
            secrete = "private-secret"
            username = "agent"
            lifetime = 120
        "#;
        let turn: IceServerConfig = toml::from_str(settings).unwrap();
        let mut config = Config {
            ice_servers: Some(vec![turn]),
            ..Config::default()
        };
        assert_eq!(
            config.browser_ice_servers(1000).unwrap()[0]
                .username
                .as_deref(),
            Some("1120:agent")
        );
        assert_eq!(config.rtp_config().ice_servers, Some(vec![]));
        assert!(config.browser_ice_servers(u64::MAX).is_err());
        for invalid_setting in [
            "secrete = ''",
            "urls = []",
            "urls = ['stun:example.com']",
            "urls = ['turn:']",
            "username = ''",
            "username = 'agent:extra'",
            "lifetime = 0",
            "credential = 'static-password'",
            "credential_type = 'oauth'",
        ] {
            let mut fields: toml::Table = toml::from_str(settings).unwrap();
            fields.extend(toml::from_str::<toml::Table>(invalid_setting).unwrap());
            config.ice_servers = Some(vec![fields.try_into().unwrap()]);
            let error = config.browser_ice_servers(1000).unwrap_err().to_string();
            assert!(!error.contains("private-secret"));
        }
    }

    #[test]
    fn test_turn_rest_hex_encoding_matches_miuturn_short_term() {
        let settings = |encoding: &str| {
            format!(
                r#"
                urls = ["turn:turn.example.com:3478"]
                secrete = "interop-secret"
                username = "rustpbx"
                lifetime = 3600
                encoding = "{encoding}"
                "#
            )
        };
        // miuturn's ShortTermCredentialManager verifies lowercase-hex
        // HMAC-SHA1 passwords over the same digest that coturn-style Base64
        // entries carry (see test_turn_rest_ice_servers_match_miuturn).
        let hex_entry: IceServerConfig = toml::from_str(&settings("hex")).unwrap();
        let servers = mint_ice_servers(&[hex_entry.clone()], 4_102_441_200).unwrap();
        assert_eq!(servers[0].username.as_deref(), Some("4102444800:rustpbx"));
        assert_eq!(
            servers[0].credential.as_deref(),
            Some("f9d388a7b9fd0c7cc84fcb8d7d5cfcb4d159a0bb")
        );
        // Explicit Base64 stays equivalent to the no-encoding default.
        let base64_entry: IceServerConfig = toml::from_str(&settings("base64")).unwrap();
        let default_entry = IceServerConfig {
            encoding: None,
            ..hex_entry.clone()
        };
        assert_eq!(
            mint_ice_servers(&[base64_entry], 4_102_441_200).unwrap(),
            mint_ice_servers(&[default_entry], 4_102_441_200).unwrap()
        );
        // The encoding survives a config roundtrip.
        let config = Config {
            ice_servers: Some(vec![hex_entry]),
            ..Config::default()
        };
        let saved = toml::to_string(&config).unwrap();
        assert!(saved.contains("encoding = \"hex\""));
        let restored: Config = toml::from_str(&saved).unwrap();
        assert_eq!(
            restored.browser_ice_servers(4_102_441_200).unwrap(),
            config.browser_ice_servers(4_102_441_200).unwrap()
        );
    }

    #[test]
    fn test_video_codecs_default_and_override() {
        let default_config: ProxyConfig = toml::from_str("addr = \"::\"").unwrap();
        assert_eq!(default_config.video_codecs, vec!["H264", "VP8"]);

        let configured: ProxyConfig = toml::from_str(
            r#"
            addr = "::"
            video_codecs = ["H264", "VP8"]
            "#,
        )
        .unwrap();
        assert_eq!(configured.video_codecs, vec!["H264", "VP8"]);

        // Pass-through codecs beyond the defaults: H265 / VP9 relay like
        // H264 / VP8 (name-matched negotiation, no transcoding).
        let extended: ProxyConfig = toml::from_str(
            r#"
            addr = "::"
            video_codecs = ["H264", "VP8", "H265", "VP9"]
            "#,
        )
        .unwrap();
        assert_eq!(
            extended.video_codecs,
            vec!["H264", "VP8", "H265", "VP9"]
        );

        let unsupported = toml::from_str::<ProxyConfig>(
            r#"
            addr = "::"
            video_codecs = ["AV1"]
            "#,
        )
        .expect_err("unsupported video codec must fail configuration parsing");
        assert!(
            unsupported
                .to_string()
                .contains("supported codecs are H264, VP8, H265 and VP9")
        );
    }

    #[test]
    fn test_all_udp_ports_preserves_default_primary_port() {
        let config = ProxyConfig::default();

        assert_eq!(config.all_udp_ports(), vec![5060]);
    }

    #[test]
    fn test_recording_type_sipflow_and_file_media_helpers() {
        assert!(crate::config::RecordingType::Local.is_file_media());
        assert!(crate::config::RecordingType::Http.is_file_media());
        assert!(crate::config::RecordingType::S3.is_file_media());
        assert!(!crate::config::RecordingType::Sipflow.is_file_media());

        let policy: RecordingPolicy =
            toml::from_str("enabled = true\ntype = \"sipflow\"\n").unwrap();
        assert_eq!(
            policy.effective_recording_type(),
            crate::config::RecordingType::Sipflow
        );
        assert!(!policy.uploads_recording());

        let policy: RecordingPolicy = toml::from_str("enabled = true\ntype = \"local\"\n").unwrap();
        assert!(policy.uploads_recording());
        assert_eq!(
            policy.new_recording_config().recording_type,
            crate::config::RecordingType::Local
        );
    }

    #[test]
    fn test_all_udp_ports_is_empty_when_udp_configuration_is_omitted() {
        let config: ProxyConfig = toml::from_str(
            r#"
            addr = "::"
            tls_port = 5061
            "#,
        )
        .unwrap();

        assert_eq!(config.udp_port, None);
        assert_eq!(config.udp_ports, None);
        assert!(config.all_udp_ports().is_empty());
    }

    #[test]
    fn test_all_udp_ports_uses_explicit_additional_ports_without_primary() {
        let mut config = ProxyConfig::default();
        config.udp_port = None;
        config.udp_ports = Some(vec![5062, 5064, 5062]);

        assert_eq!(config.all_udp_ports(), vec![5062, 5064]);
    }

    #[test]
    fn test_all_udp_ports_combines_primary_and_unique_additional_ports() {
        let mut config = ProxyConfig::default();
        config.udp_port = Some(5060);
        config.udp_ports = Some(vec![5060, 5062, 5064, 5062]);

        assert_eq!(config.all_udp_ports(), vec![5060, 5062, 5064]);
    }

    #[test]
    fn test_proxy_tls_ca_certificates_path_is_parsed() {
        let config: ProxyConfig = toml::from_str(
            r#"
            addr = "0.0.0.0"
            tls_port = 5061
            tls_ca_certificates = "/etc/ssl/certs/ca-certificates.crt"
            "#,
        )
        .unwrap();

        assert_eq!(
            config.tls_ca_certificates.as_deref(),
            Some("/etc/ssl/certs/ca-certificates.crt")
        );
    }

    #[test]
    fn test_callrecord_batch_config() {
        let callrecord: CallRecordConfig = toml::from_str(
            r#"
            type = "http"
            url = "https://example.com/cdr"
            channel_capacity = 4096
            batch_size = 128
            "#,
        )
        .unwrap();
        assert_eq!(callrecord.channel_capacity, 4096);
        assert_eq!(callrecord.batch_size, 128);
        assert!(matches!(
            callrecord.storage,
            CallRecordStorageConfig::Http { .. }
        ));

        let defaulted: CallRecordConfig = toml::from_str(
            r#"
            type = "local"
            root = "./cdr"
            "#,
        )
        .unwrap();
        assert_eq!(
            defaulted.channel_capacity,
            DEFAULT_CALL_RECORD_CHANNEL_CAPACITY
        );
        assert_eq!(defaulted.batch_size, DEFAULT_CALL_RECORD_BATCH_SIZE);
        // The overflow archive is on by default: a saturated DB or a full
        // channel must never lose the record entirely.
        assert_eq!(
            defaulted.fallback_dir.as_deref(),
            Some("./config/cdr-fallback")
        );
        assert!(
            crate::callrecord::LocalFileOverflowHandler::from_config(&defaulted).is_some(),
            "the default config must enable the local overflow handler"
        );
        // The replay worker is on by default at a 300s cadence, 200 files
        // per scan.
        assert_eq!(defaulted.fallback_replay_interval_secs, 300);
        assert_eq!(defaulted.fallback_replay_batch, 200);

        // An explicit empty string disables the archive (escape hatch for
        // read-only filesystems).
        let disabled: CallRecordConfig = toml::from_str(
            r#"
            type = "local"
            root = "./cdr"
            fallback_dir = ""
            "#,
        )
        .unwrap();
        assert_eq!(disabled.fallback_dir.as_deref(), Some(""));
        assert!(crate::callrecord::LocalFileOverflowHandler::from_config(&disabled).is_none());
    }

    #[test]
    fn test_full_config_parses_callrecord_s3() {
        let toml_str = r#"
            http_addr = "0.0.0.0:8080"

            [proxy]
            addr = "0.0.0.0"

            [callrecord]
            type = "s3"
            vendor = "aliyun"
            bucket = "my-bucket"
            region = "oss-cn-hangzhou"
            access_key = "ak"
            secret_key = "sk"
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");
        assert!(
            config.callrecord.is_some(),
            "callrecord should be Some when [callrecord] section is present"
        );
        assert!(matches!(
            config.callrecord.as_ref().unwrap().storage,
            CallRecordStorageConfig::S3 { .. }
        ));
    }

    /// 排队/等坐席两段声音（产品 2026-11-14）：等待音优先
    /// `queue_hold_music`，其次 `hold_music`；只有坐席腿真的 180 时才换
    /// 成 `DEFAULT_QUEUE_HOLD_AUDIO` 回铃音（由 `queue_agent_ringback_enabled`
    /// 门控）——避免"排队"被听成"坐席在振铃"。
    #[test]
    fn queue_wait_music_defaults_to_the_builtin_loop_and_prefers_queue_hold() {
        // Unconfigured: the built-in piano loop, never the agent ringback.
        let mut p = ProxyConfig::default();
        assert_eq!(
            p.queue_wait_music().as_deref(),
            Some(crate::call::DEFAULT_QUEUE_WAIT_AUDIO)
        );
        assert_ne!(
            p.queue_wait_music().as_deref(),
            Some(crate::call::DEFAULT_QUEUE_HOLD_AUDIO)
        );
        // `hold_music` alone no longer leaks into the queue waiting audio.
        p.hold_music = Some("sounds/moh/hold.wav".into());
        assert_eq!(
            p.queue_wait_music().as_deref(),
            Some(crate::call::DEFAULT_QUEUE_WAIT_AUDIO)
        );
        // Explicit queue music wins.
        p.queue_hold_music = Some("sounds/moh/queue.wav".into());
        assert_eq!(p.queue_wait_music().as_deref(), Some("sounds/moh/queue.wav"));
        // The built-in file is shipped alongside the ringback.
        let builtin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config")
            .join(crate::call::DEFAULT_QUEUE_WAIT_AUDIO);
        assert!(
            builtin.is_file(),
            "missing built-in queue waiting music: {}",
            builtin.display()
        );
    }

    #[test]
    fn test_proxy_parses_global_audio_defaults() {
        let toml_str = r#"
            [proxy]
            addr = "0.0.0.0"
            hold_music = "sounds/hold.wav"
            queue_hold_music = "sounds/moh/kzmusic.wav"
            queue_transfer_prompt_enabled = false
            queue_comfort_prompt_enabled = false
            queue_busy_prompt_enabled = false
            queue_agent_ringback_enabled = true
            queue_no_answer_prompt_enabled = false
            voicemail_greeting = "sounds/voicemail/custom.wav"
        "#;
        let config: Config = toml::from_str(toml_str).expect("config should parse");
        assert_eq!(
            config.proxy.queue_hold_music.as_deref(),
            Some("sounds/moh/kzmusic.wav")
        );
        assert_eq!(
            config.proxy.voicemail_greeting.as_deref(),
            Some("sounds/voicemail/custom.wav")
        );
        assert_eq!(config.proxy.hold_music.as_deref(), Some("sounds/hold.wav"));
        assert!(!config.proxy.queue_transfer_prompt_enabled);
        assert!(!config.proxy.queue_comfort_prompt_enabled);
        assert!(!config.proxy.queue_busy_prompt_enabled);
        assert!(config.proxy.queue_agent_ringback_enabled);
        assert!(!config.proxy.queue_no_answer_prompt_enabled);

        // Unset keys stay None — old configs keep working unchanged.
        let empty: Config =
            toml::from_str("[proxy]\naddr = \"0.0.0.0\"\n").expect("minimal config");
        assert!(empty.proxy.queue_hold_music.is_none());
        assert!(empty.proxy.voicemail_greeting.is_none());
        assert!(empty.proxy.hold_music.is_none());
        assert!(empty.proxy.queue_transfer_prompt_enabled);
        assert!(empty.proxy.queue_comfort_prompt_enabled);
        assert!(empty.proxy.queue_busy_prompt_enabled);
        assert!(!empty.proxy.queue_agent_ringback_enabled);
        assert!(empty.proxy.queue_no_answer_prompt_enabled);
    }

    #[test]
    fn test_config_parses_s3_without_credentials_as_anonymous() {
        let toml_str = r#"
            http_addr = "0.0.0.0:8080"

            [proxy]
            addr = "0.0.0.0"

            [callrecord]
            type = "s3"
            vendor = "minio"
            bucket = "public"
            region = "us-east-1"
            endpoint = "http://127.0.0.1:9000"

            [recording]
            enabled = true
            type = "s3"
            vendor = "minio"
            bucket = "public"
            region = "us-east-1"
            endpoint = "http://127.0.0.1:9000"

            [sipflow]
            type = "local"
            root = "./sipflow"

            [sipflow.upload]
            type = "s3"
            vendor = "minio"
            bucket = "public"
            region = "us-east-1"
            endpoint = "http://127.0.0.1:9000"
            root = "sipflow"
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");

        let CallRecordStorageConfig::S3 {
            access_key,
            secret_key,
            ..
        } = &config.callrecord.expect("callrecord").storage
        else {
            panic!("expected s3 callrecord storage");
        };
        assert!(access_key.is_none());
        assert!(secret_key.is_none());

        let policy = config.recording.expect("recording policy");
        assert!(policy.access_key.is_none());
        assert!(policy.secret_key.is_none());

        let upload = match config.sipflow.expect("sipflow") {
            SipFlowConfig::Local { upload, .. } => upload,
            SipFlowConfig::Remote { .. } => panic!("expected local sipflow backend"),
        };
        let Some(SipFlowUploadConfig::S3 {
            access_key,
            secret_key,
            ..
        }) = upload
        else {
            panic!("expected s3 sipflow upload");
        };
        assert!(access_key.is_none());
        assert!(secret_key.is_none());
    }

    #[test]
    fn test_full_config_without_callrecord() {
        let toml_str = r#"
            http_addr = "0.0.0.0:8080"

            [proxy]
            addr = "0.0.0.0"
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");
        assert!(
            config.callrecord.is_none(),
            "callrecord should be None when [callrecord] section is absent"
        );
    }

    #[test]
    fn test_recording_signed_url_expiry_parsing() {
        // Explicit value parses and survives round-trip.
        let toml_str = r#"
            [proxy]
            addr = "0.0.0.0"

            [recording]
            enabled = true
            type = "s3"
            bucket = "my-bucket"
            region = "oss-cn-hangzhou"
            access_key = "ak"
            secret_key = "sk"
            endpoint = "https://oss-cn-hangzhou.aliyuncs.com"
            signed_url_expiry_secs = 3600
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");
        let policy = config.recording.expect("recording policy should parse");
        assert_eq!(policy.signed_url_expiry_secs, Some(3600));
        assert_eq!(policy.effective_signed_url_expiry_secs(), 3600);

        // Absent value falls back to the 24h default.
        let config: Config =
            toml::from_str("[proxy]\naddr = \"0.0.0.0\"\n[recording]\nenabled = true\n")
                .expect("Config should parse");
        let policy = config.recording.expect("recording policy should parse");
        assert_eq!(policy.signed_url_expiry_secs, None);
        assert_eq!(policy.effective_signed_url_expiry_secs(), 86_400);

        // Values beyond the SigV4 7-day limit are clamped (90 days -> 7 days).
        let config: Config = toml::from_str(
            "[proxy]\naddr = \"0.0.0.0\"\n[recording]\nsigned_url_expiry_secs = 7776000\n", // 90 days
        )
        .expect("Config should parse");
        let policy = config.recording.expect("recording policy should parse");
        assert_eq!(
            policy.effective_signed_url_expiry_secs(),
            crate::storage::MAX_PRESIGN_EXPIRY_SECS
        );
    }

    #[test]
    fn test_recording_http_upload_scheme_fields() {
        let toml_str = r#"
            [proxy]
            addr = "0.0.0.0"

            [recording]
            enabled = true
            type = "http"
            url = "https://host/upload/{key}"
            file_field = "filecontent"
            file_name = "{key}"
            content_type = "application/octet-stream"
            fields = { call_id = "{call_id}" }
            response_url_path = "data.url"
            response_success = { path = "code", equals = 0 }
            connect_timeout_ms = 3000
            request_timeout_ms = 10000
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");
        let policy = config.recording.expect("recording policy should parse");
        let http = policy.http_upload_config().expect("http upload config");
        assert_eq!(http.url, "https://host/upload/{key}");
        assert_eq!(http.file_field.as_deref(), Some("filecontent"));
        assert_eq!(http.file_name.as_deref(), Some("{key}"));
        assert_eq!(
            http.content_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(http.response_url_path.as_deref(), Some("data.url"));
        assert_eq!(
            http.response_success
                .as_ref()
                .map(|rule| (rule.path.as_str(), rule.equals.clone())),
            Some(("code", serde_json::json!(0)))
        );
        assert_eq!(http.connect_timeout_ms, Some(3000));
        assert_eq!(http.request_timeout_ms, Some(10000));
    }

    #[test]
    fn test_recording_http_upload_defaults_preserve_wire_format() {
        let policy: RecordingPolicy =
            toml::from_str("enabled = true\ntype = \"http\"\nurl = \"http://host/recording\"\n")
                .expect("recording policy should parse");
        let http = policy.http_upload_config().expect("http upload config");
        assert_eq!(http.file_field.as_deref(), Some("recording"));
        assert_eq!(http.content_type.as_deref(), Some("audio/wav"));
        assert!(http.body_field.is_none());
    }

    #[test]
    fn test_callrecord_http_upload_defaults_to_text_field() {
        let toml_str = r#"
            [proxy]
            addr = "0.0.0.0"

            [callrecord]
            type = "http"
            url = "http://crm/cdr-hook"
        "#;
        let config: Config = toml::from_str(toml_str).expect("Config should parse");
        let callrecord = config.callrecord.expect("callrecord should parse");
        let http = callrecord
            .storage
            .http_upload_config()
            .expect("http upload config");
        assert_eq!(http.url, "http://crm/cdr-hook");
        assert_eq!(http.body_field.as_deref(), Some("calllog.json"));
        assert!(http.file_field.is_none());
    }

    #[test]
    fn test_select_realm() {
        let mut config = ProxyConfig::default();
        config.realms = Some(vec!["example.com".to_string(), "test.com".to_string()]);

        // Exact match
        assert_eq!(config.select_realm("example.com"), "example.com");
        // Match with port (should return normalized/existing realm)
        assert_eq!(config.select_realm("example.com:5060"), "example.com");
        // Match with different port
        assert_eq!(config.select_realm("test.com:8888"), "test.com");
        // No match, return first realm if configured
        assert_eq!(config.select_realm("other.com"), "example.com");
        // No match with port, return first realm if configured
        assert_eq!(config.select_realm("other.com:5060"), "example.com");
    }

    #[test]
    fn test_session_timer_mode_defaults_to_supported_when_enabled() {
        #[derive(Deserialize)]
        struct SessionTimerWrapper {
            session_timer: bool,
            #[serde(default)]
            session_timer_always: bool,
        }

        let disabled: SessionTimerWrapper = toml::from_str("session_timer=false").unwrap();
        assert!(!disabled.session_timer);
        assert!(!disabled.session_timer_always);

        let enabled: SessionTimerWrapper = toml::from_str("session_timer=true").unwrap();
        assert!(enabled.session_timer);
        assert!(!enabled.session_timer_always);
    }

    #[test]
    fn test_session_timer_mode_defaults_to_supported() {
        // RFC 4028 session timer is ON by default (Supported mode): a silently
        // disconnected peer (e.g. WebRTC over WS closed without BYE) is detected
        // via the refresh/expiry cycle instead of leaking the session forever.
        let config = ProxyConfig::default();
        assert_eq!(config.session_timer_mode(), SessionTimerMode::Supported);
        assert_eq!(config.session_expires, Some(600));
    }

    #[test]
    fn test_session_timer_mode_uses_always_flag() {
        let mut config = ProxyConfig::default();

        // Default: timer on in Supported mode (off only when explicitly set).
        assert_eq!(config.session_timer_mode(), SessionTimerMode::Supported);

        config.session_timer_always = true;
        assert_eq!(config.session_timer_mode(), SessionTimerMode::Always);

        config.session_timer = false;
        assert_eq!(config.session_timer_mode(), SessionTimerMode::Off);
    }

    #[test]
    fn test_support_prack_defaults_off_and_deserializes() {
        assert!(!ProxyConfig::default().support_prack);

        let omitted: ProxyConfig = toml::from_str("addr = \"127.0.0.1\"").unwrap();
        assert!(!omitted.support_prack);

        let enabled: ProxyConfig =
            toml::from_str("addr = \"127.0.0.1\"\nsupport_prack = true").unwrap();
        assert!(enabled.support_prack);
    }

    #[test]
    fn test_send_display_update_defaults_off_and_deserializes() {
        assert!(!ProxyConfig::default().send_display_update);

        let omitted: ProxyConfig = toml::from_str("addr = \"127.0.0.1\"").unwrap();
        assert!(!omitted.send_display_update);

        let enabled: ProxyConfig =
            toml::from_str("addr = \"127.0.0.1\"\nsend_display_update = true").unwrap();
        assert!(enabled.send_display_update);
    }

    #[test]
    fn test_rtp_config_uses_proxy_addr_for_bind_ip() {
        let mut config = Config::default();
        config.proxy.addr = "198.51.100.10".to_string();
        config.external_ip = Some("203.0.113.10".to_string());

        let rtp_config = config.rtp_config();

        assert_eq!(rtp_config.bind_ip.as_deref(), Some("198.51.100.10"));
        assert_eq!(rtp_config.external_ip.as_deref(), Some("203.0.113.10"));
    }

    /// `[media] ice_lite` is the global ICE-lite knob: absent → false
    /// (legacy behavior), `true` flows into the runtime RtpConfig that the
    /// proxy server consumes.
    #[test]
    fn test_media_ice_lite_flows_into_rtp_config() {
        let config: Config = toml::from_str(r#"proxy = { addr = "127.0.0.1" }"#).unwrap();
        assert!(!config.rtp_config().ice_lite, "default must stay off");
        assert!(!config.rtp_config().quality_stats.enabled);

        let config: Config = toml::from_str(
            r#"
            proxy = { addr = "127.0.0.1" }
            [media]
            ice_lite = true
            [media.volume_stats]
            enabled = true
            [media.quality_stats]
            enabled = true
            sample_interval_ms = 500
            window_ms = 2000
            log_interval_ms = 2000
        "#,
        )
        .unwrap();
        assert!(config.rtp_config().ice_lite);
        assert!(config.rtp_config().quality_stats.enabled);
        assert!(config.rtp_config().volume_stats.enabled);
        assert_eq!(config.rtp_config().quality_stats.sample_interval_ms, 500);
        assert!(
            toml::from_str::<Config>(
                r#"proxy={addr="127.0.0.1"}
            [media.quality_stats]
            sample_interval_ms=1
        "#
            )
            .is_err()
        );
    }

    #[test]
    fn test_cdr_rollup_interval_parsing() {
        let config: Config = toml::from_str(r#"proxy={addr="127.0.0.1"}"#).unwrap();
        assert_eq!(config.cdr_rollup_interval, 300);
        let config: Config = toml::from_str(
            r#"cdr_rollup_interval = 0
            proxy={addr="127.0.0.1"}"#,
        )
        .unwrap();
        assert_eq!(config.cdr_rollup_interval, 0);
    }

    /// Trunk-level override parsing: `ice_lite` is optional per trunk and
    /// serializes compactly (skipped) when absent.
    #[test]
    fn test_trunk_ice_lite_parsing() {
        let raw = r#"
            [teams]
            dest = "sip:pstn.teams.microsoft.com:5061"
            ice_lite = true
            [plain]
            dest = "sip:carrier.example.com"
        "#;
        let trunks: HashMap<String, crate::proxy::routing::TrunkConfig> =
            toml::from_str(raw).unwrap();
        let teams = trunks.get("teams").expect("teams trunk");
        assert_eq!(teams.ice_lite, Some(true));
        let plain = trunks.get("plain").expect("plain trunk");
        assert_eq!(plain.ice_lite, None);
        let serialized = toml::to_string(plain).unwrap();
        assert!(
            !serialized.contains("ice_lite"),
            "absent override must not serialize:\n{serialized}"
        );
    }

    #[test]
    fn test_network_profile_toml_roundtrip() {
        let raw = r#"
            proxy = { addr = "127.0.0.1" }
            default_network_profile = "wan"

            [[network_profile]]
            id = "wan"
            label = "Public WAN"
            external_ip = "203.0.113.10"
            sip_external_ip = "203.0.113.11"
            local_networks = ["10.0.0.0/8"]
            rtp_start_port = 12000
            rtp_end_port = 12010

            [[network_profile]]
            id = "overlay"
            external_ip = "100.64.0.5"
            bind_ip = "100.64.0.5"
        "#;
        let config: Config = toml::from_str(raw).unwrap();
        assert_eq!(config.network_profiles.len(), 2);
        assert_eq!(config.default_network_profile_id(), "wan");
        assert_eq!(config.resolved_default_network_profile().id, "wan");
        let wan = config.network_profile("wan").unwrap();
        assert_eq!(wan.external_ip.as_deref(), Some("203.0.113.10"));
        assert_eq!(
            wan.sip_contact_config().sip_external_ip.as_deref(),
            Some("203.0.113.11")
        );
        let overlay = config.network_profile("overlay").unwrap();
        assert_eq!(
            overlay.effective_bind_ip("0.0.0.0", Some("192.168.1.5")),
            "100.64.0.5"
        );
        let no_bind = NetworkProfile {
            id: "x".to_string(),
            label: None,
            description: None,
            external_ip: None,
            auto_external_ip: None,
            sip_external_ip: None,
            auto_sip_external_ip: None,
            local_networks: vec![],
            contact_lan_use_bind: true,
            sip_contact_always_bind: false,
            bind_ip: None,
            rtp_start_port: None,
            rtp_end_port: None,
        };
        assert_eq!(
            no_bind.effective_bind_ip("10.0.0.1", Some("192.168.1.5")),
            "192.168.1.5"
        );
        assert_eq!(no_bind.effective_bind_ip("10.0.0.1", None), "10.0.0.1");
    }

    #[test]
    fn test_resolved_default_network_profile_when_empty() {
        let config = Config::default();
        let profile = config.resolved_default_network_profile();
        assert_eq!(profile.id, "default");
    }

    #[test]
    fn test_sip_contact_config_parses_local_networks() {
        let raw = r#"
            proxy = { addr = "127.0.0.1" }
            local_networks = ["192.168.50.0/24"]
            sip_external_ip = "203.0.113.20"
            contact_lan_use_bind = true
            sip_contact_always_bind = false
        "#;
        let config: Config = toml::from_str(raw).unwrap();
        let sip = config.sip_contact_config();
        assert_eq!(sip.sip_external_ip.as_deref(), Some("203.0.113.20"));
        assert!(sip.contact_lan_use_bind);
        assert!(!sip.sip_contact_always_bind);
        assert_eq!(sip.local_networks.len(), 1);
        assert!(sip.local_networks[0].contains(&"192.168.50.10".parse::<IpAddr>().unwrap()));
    }

    #[test]
    fn test_sip_contact_config_default_local_networks_when_empty() {
        let config = Config::default();
        let sip = config.sip_contact_config();
        assert!(!sip.local_networks.is_empty());
        assert!(
            sip.local_networks
                .iter()
                .any(|n| n.contains(&"10.1.2.3".parse::<IpAddr>().unwrap()))
        );
    }

    #[cfg(feature = "commerce")]
    #[test]
    fn test_cluster_config_default_is_none() {
        let config = Config::default();
        assert!(config.cluster.is_none());
    }

    #[cfg(feature = "commerce")]
    #[test]
    fn test_cluster_peer_roundtrip() {
        let peer = ClusterPeer {
            addr: "10.0.0.2".to_string(),
            sip_port: 5060,
            ami_port: 8080,
        };
        let toml_str = toml::to_string(&peer).unwrap();
        let parsed: ClusterPeer = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.addr, "10.0.0.2");
        assert_eq!(parsed.sip_port, 5060);
        assert_eq!(parsed.ami_port, 8080);
    }

    #[cfg(feature = "commerce")]
    #[test]
    fn test_cluster_config_toml_roundtrip() {
        let config = ClusterConfig {
            peers: vec![
                ClusterPeer {
                    addr: "10.0.0.2".to_string(),
                    sip_port: 5060,
                    ami_port: 8080,
                },
                ClusterPeer {
                    addr: "10.0.0.3".to_string(),
                    sip_port: 5061,
                    ami_port: 8081,
                },
            ],
            session_registry_backend: "db".to_string(),
            session_registry_ttl_secs: 3600,
            session_registry_heartbeat_secs: 30,
            session_max_age_secs: 43200,
        };
        let toml_str = toml::to_string(&config).unwrap();
        let parsed: ClusterConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.peers.len(), 2);
        assert_eq!(parsed.peers[0].addr, "10.0.0.2");
        assert_eq!(parsed.peers[1].addr, "10.0.0.3");
    }

    #[test]
    fn test_match_self_peer_by_listeners() {
        let peers = vec![
            ClusterPeer {
                addr: "10.0.0.2".to_string(),
                sip_port: 5060,
                ami_port: 8080,
            },
            ClusterPeer {
                addr: "10.0.0.3".to_string(),
                sip_port: 5061,
                ami_port: 8081,
            },
        ];
        let listeners = vec!["10.0.0.3:5061".to_string()];
        assert_eq!(
            match_self_peer_by_listeners(&peers, &listeners).map(|p| p.addr.as_str()),
            Some("10.0.0.3")
        );
        assert!(match_self_peer_by_listeners(&peers, &[]).is_none());
    }

    #[test]
    fn test_match_self_peer_by_interfaces() {
        let peers = vec![ClusterPeer {
            addr: "10.0.0.2".to_string(),
            sip_port: 5060,
            ami_port: 8080,
        }];
        let ips: std::collections::HashSet<String> =
            ["10.0.0.2".to_string(), "127.0.0.1".to_string()].into();
        assert_eq!(
            match_self_peer_by_interfaces(&peers, &ips).map(|p| p.addr.as_str()),
            Some("10.0.0.2")
        );
        let empty: std::collections::HashSet<String> = Default::default();
        assert!(match_self_peer_by_interfaces(&peers, &empty).is_none());
    }

    #[cfg(feature = "commerce")]
    #[test]
    fn test_cluster_config_empty_peers() {
        let config = ClusterConfig::default();
        assert!(config.peers.is_empty());
        let toml_str = toml::to_string(&config).unwrap();
        let parsed: ClusterConfig = toml::from_str(&toml_str).unwrap();
        assert!(parsed.peers.is_empty());
    }

    #[test]
    fn test_cluster_config_session_registry_defaults() {
        // Defaults: backend "db", TTL 3600, heartbeat 30, max-age 43200 — and
        // they survive a TOML round-trip (fields are always available, not
        // commerce-gated).
        let cfg = ClusterConfig::default();
        assert_eq!(cfg.session_registry_backend, "db");
        assert_eq!(cfg.session_registry_ttl_secs, 3600);
        assert_eq!(cfg.session_registry_heartbeat_secs, 30);
        assert_eq!(cfg.session_max_age_secs, 43200);

        let toml_str = toml::to_string(&cfg).unwrap();
        let parsed: ClusterConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.session_registry_backend, "db");
        assert_eq!(parsed.session_registry_ttl_secs, 3600);
        assert_eq!(parsed.session_registry_heartbeat_secs, 30);
        assert_eq!(parsed.session_max_age_secs, 43200);
    }

    #[test]
    fn test_cluster_config_session_registry_overrides() {
        let toml_str = r#"
            peers = []
            session_registry_backend = "memory"
            session_registry_ttl_secs = 120
            session_registry_heartbeat_secs = 10
            session_max_age_secs = 3600
        "#;
        let parsed: ClusterConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(parsed.session_registry_backend, "memory");
        assert_eq!(parsed.session_registry_ttl_secs, 120);
        assert_eq!(parsed.session_registry_heartbeat_secs, 10);
        assert_eq!(parsed.session_max_age_secs, 3600);
    }

    #[test]
    fn test_cluster_config_session_registry_disabled() {
        let toml_str = r#"
            peers = [{ addr = "10.0.0.2", sip_port = 5060, ami_port = 8080 }]
            session_registry_backend = "disabled"
        "#;
        let parsed: ClusterConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(parsed.session_registry_backend, "disabled");
        assert_eq!(parsed.peers.len(), 1);
    }

    /// Regression: `Config::clone` used to round-trip through TOML which is
    /// expensive (called on every server bootstrap and config reload). The
    /// derive(d Clone implementation must produce a deeply-equal copy while
    /// avoiding the serialization hop. We assert equality on a representative
    /// field set covering primitives, Vec, nested config and Option types.
    #[test]
    fn test_config_clone_preserves_all_fields() {
        let mut original = Config::default();
        original.http_addr = "127.0.0.1:8080".to_string();
        original.http_gzip = true;
        original.http_access_skip_paths = vec!["/health".to_string(), "/metrics".to_string()];
        original.proxy.addr = "127.0.0.1:5060".to_string();
        original.proxy.useragent = Some("TestPBX/1.0".to_string());
        original.database_url = "sqlite://test.db".to_string();
        original.demo_mode = true;
        original.ami = Some(AmiConfig {
            allows: Some(vec!["10.0.0.0/8".to_string()]),
        });
        original.recording = Some(RecordingPolicy::default());

        let cloned = original.clone();

        // Equality is intentionally checked via TOML round-trip serialization
        // (not PartialEq, which is not derived) so we exercise the same
        // surface the previous implementation relied on, but at clone time we
        // no longer pay that cost.
        let original_toml = toml::to_string(&original).unwrap();
        let cloned_toml = toml::to_string(&cloned).unwrap();
        assert_eq!(original_toml, cloned_toml, "Config::clone lost data");

        // Mutating the clone must not bleed into the original (deep copy).
        let mut cloned2 = original.clone();
        cloned2.http_addr = "0.0.0.0:9999".to_string();
        assert_ne!(original.http_addr, cloned2.http_addr);
        assert_eq!(original.http_addr, "127.0.0.1:8080");
    }

    /// Mock config-scope cipher service for the bootstrap test below.
    async fn spawn_mock_cipher_service() -> String {
        use axum::routing::post;
        async fn handle(
            axum::Json(request): axum::Json<serde_json::Value>,
        ) -> axum::Json<serde_json::Value> {
            let op = request["op"].as_str().unwrap_or_default().to_string();
            let items: Vec<String> = request["items"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or_default().to_string())
                        .collect()
                })
                .unwrap_or_default();
            let out: Vec<String> = items
                .iter()
                .map(|item| match op.as_str() {
                    "enc" => format!("e1.cfg.{item}"),
                    _ => item.strip_prefix("e1.cfg.").map(str::to_string).unwrap_or_else(|| item.clone()),
                })
                .collect();
            axum::Json(serde_json::json!({ "items": out }))
        }
        let app = axum::Router::new().route("/cipher", post(handle));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/cipher", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.ok(); });
        address
    }

    #[tokio::test]
    async fn from_document_async_decrypts_envelope_values_through_the_cipher() {
        let endpoint = spawn_mock_cipher_service().await;
        let doc = format!(
            r#"
http_addr = "127.0.0.1:8080"

[proxy]
addr = "::"

[cipher.http]
endpoint = "{endpoint}"

[console]
session_secret = "e1.cfg.sk-real-secret"
"#
        );
        let config = Config::from_document_async(&doc).await.expect("decrypt config");
        // The envelope value arrived decrypted; the [cipher] section itself
        // stays untouched (bootstrap).
        assert_eq!(config.console.as_ref().unwrap().session_secret, "sk-real-secret");
        assert_eq!(
            config.cipher.as_ref().unwrap().http.as_ref().unwrap().endpoint,
            endpoint
        );
    }

    /// Boot-document decryption must reach every secret-bearing runtime
    /// surface: console signing, TURN REST credential minting (ice_servers)
    /// and object-storage credentials (storage / sipflow upload). The
    /// behavioral pin is the exact coturn-compatible HMAC vector — an
    /// envelope string used as the TURN secret would silently mint garbage.
    #[tokio::test]
    async fn boot_decryption_covers_turn_and_object_storage_secrets() {
        let endpoint = spawn_mock_cipher_service().await;
        let doc = format!(
            r#"
[proxy]
addr = "127.0.0.1"

[cipher.http]
endpoint = "{endpoint}"

[console]
session_secret = "e1.cfg.console-signing-secret"

[[ice_servers]]
urls = ["stun:stun.example.com:3478"]
[[ice_servers]]
urls = ["turn:turn.example.com:3478", "turns:turn.example.com:5349"]
secrete = "e1.cfg.interop-secret"

[storage]
type = "s3"
vendor = "aliyun"
bucket = "oss-bucket"
access_key = "e1.cfg.oss-ak"
secret_key = "e1.cfg.oss-sk"
endpoint = "https://oss-cn.aliyuncs.com"

[sipflow]
type = "local"
root = "/tmp/sipflow-test"

[sipflow.upload]
type = "s3"
vendor = "aliyun"
bucket = "flow-bucket"
access_key = "e1.cfg.flow-ak"
secret_key = "e1.cfg.flow-sk"
endpoint = "https://oss-cn.aliyuncs.com"
root = "flows"
"#
        );
        let config = Config::from_document_async(&doc).await.expect("decrypt config");

        assert_eq!(
            config.console.as_ref().unwrap().session_secret,
            "console-signing-secret"
        );
        assert_eq!(
            config.ice_servers.as_ref().unwrap()[1].secrete.as_deref(),
            Some("interop-secret")
        );
        match config.storage.as_ref().unwrap() {
            StorageConfig::S3 {
                access_key,
                secret_key,
                ..
            } => {
                assert_eq!(access_key.as_deref(), Some("oss-ak"));
                assert_eq!(secret_key.as_deref(), Some("oss-sk"));
            }
            other => panic!("unexpected storage config: {other:?}"),
        }
        let sipflow_upload = match config.sipflow.as_ref().unwrap() {
            SipFlowConfig::Local { upload, .. } => upload.as_ref().unwrap(),
            other => panic!("unexpected sipflow config: {other:?}"),
        };
        match sipflow_upload {
            SipFlowUploadConfig::S3 {
                access_key,
                secret_key,
                ..
            } => {
                assert_eq!(access_key.as_deref(), Some("flow-ak"));
                assert_eq!(secret_key.as_deref(), Some("flow-sk"));
            }
            other => panic!("unexpected sipflow upload config: {other:?}"),
        }

        // Behavioral: minting uses the DECRYPTED secret — the credential must
        // equal the reference vector for "interop-secret" (see
        // test_turn_rest_ice_servers_match_miuturn).
        let servers = config.browser_ice_servers(4_102_441_200).unwrap();
        assert_eq!(servers[1].username.as_deref(), Some("4102444800:rustpbx"));
        assert_eq!(
            servers[1].credential.as_deref(),
            Some("+dOIp7n9DHzIT8uNfVz8tNFZoLs=")
        );
    }
    /// Config-scope in-process fake: `e1.cfg.<value>`.
    struct InjectedCipher;

    #[async_trait::async_trait]
    impl rustpbx_crypto::FieldCipher for InjectedCipher {
        fn is_encoded(&self, value: &str) -> bool {
            value.starts_with("e1.cfg.")
        }

        async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values.iter().map(|v| format!("e1.cfg.{v}")).collect())
        }

        async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
            Ok(values
                .iter()
                .map(|v| v.strip_prefix("e1.cfg.").map(str::to_string).unwrap_or_else(|| v.to_string()))
                .collect())
        }
    }

    /// Embedders supply their own (in-process) cipher: no `[cipher.http]` is
    /// needed, and a value under a plain key (`database_url`) that carries
    /// the cipher's form is decrypted as well.
    #[tokio::test]
    async fn from_document_async_with_decrypts_via_an_injected_cipher() {
        let doc = r#"
database_url = "e1.cfg.mysql://u:p@h/db"

[proxy]
addr = "127.0.0.1"

[console]
session_secret = "e1.cfg.sk-real"
"#;
        let config =
            Config::from_document_async_with(doc, std::sync::Arc::new(InjectedCipher), Vec::new())
                .await
                .expect("decrypt with the injected cipher");
        assert_eq!(config.console.as_ref().unwrap().session_secret, "sk-real");
        assert_eq!(config.database_url, "mysql://u:p@h/db");
        assert!(config.cipher.is_none(), "no [cipher] section is required");
    }

    #[tokio::test]
    async fn load_async_with_cipher_reads_and_decrypts_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[proxy]\naddr = \"127.0.0.1\"\n\n[console]\nsession_secret = \"e1.cfg.sk-file\"\n",
        )
        .unwrap();
        let config = Config::load_async_with_cipher(
            path.to_str().unwrap(),
            std::sync::Arc::new(InjectedCipher),
            Vec::new(),
        )
        .await
        .expect("load with the injected cipher");
        assert_eq!(config.console.as_ref().unwrap().session_secret, "sk-file");
    }

    #[test]
    fn on_encode_error_parses_from_the_cipher_section() {
        let config: Config = toml::from_str(
            "[proxy]\naddr = \"::\"\n\n[cipher]\non_encode_error = \"fail_closed\"\n",
        )
        .unwrap();
        assert_eq!(
            config.cipher.unwrap().on_encode_error,
            rustpbx_crypto::OnEncodeError::FailClosed
        );
        let default: Config = toml::from_str("[proxy]\naddr = \"::\"\n\n[cipher]\n").unwrap();
        assert_eq!(
            default.cipher.unwrap().on_encode_error,
            rustpbx_crypto::OnEncodeError::Plaintext
        );
    }

    /// Review BUG-7: when a reload refuses to disable an active cipher, the
    /// freshly loaded masking / markers / write policy are kept — only the
    /// http endpoint is pinned to the active one.
    #[test]
    fn retaining_active_http_keeps_the_fresh_masking_and_policy() {
        let active = rustpbx_crypto::http::CipherHttpConfig {
            endpoint: "http://old/".into(),
            token: None,
            timeout_ms: 2000,
        };
        let fresh = CipherConfig {
            http: None,
            masking: Some(MaskingConfig {
                enabled: true,
                reveal_rate_limit_per_min: 7,
            }),
            value_markers: vec!["KMS_SECRET[".into()],
            on_encode_error: rustpbx_crypto::OnEncodeError::Mask,
        };
        let retained =
            CipherConfig::retaining_active_http(Some(&active), Some(fresh)).unwrap();
        assert_eq!(retained.http.as_ref().unwrap().endpoint, "http://old/");
        let masking = retained.masking.as_ref().unwrap();
        assert!(masking.enabled);
        assert_eq!(masking.reveal_rate_limit_per_min, 7);
        assert_eq!(retained.value_markers, vec!["KMS_SECRET[".to_string()]);
        assert_eq!(retained.on_encode_error, rustpbx_crypto::OnEncodeError::Mask);
        // Deleting the entire `[cipher]` section on reload must still keep the
        // previously active `[cipher.http]` instead of silently disabling it.
        let retained_from_none =
            CipherConfig::retaining_active_http(Some(&active), None).unwrap();
        assert_eq!(
            retained_from_none.http.as_ref().unwrap().endpoint,
            "http://old/"
        );
        assert!(retained_from_none.masking.is_none());
        assert!(retained_from_none.value_markers.is_empty());
        // Neither active nor freshly configured → stays None.
        assert!(CipherConfig::retaining_active_http(None, None).is_none());
    }

    #[test]
    fn reporting_defaults_disabled_and_parses_toggle() {
        let absent: Config = toml::from_str("[proxy]\naddr = \"127.0.0.1\"\n").unwrap();
        assert!(
            !absent.reporting.enabled,
            "scheduled reporting defaults off"
        );
        assert!(!Config::default().reporting.enabled);

        let enabled: Config =
            toml::from_str("[proxy]\naddr = \"127.0.0.1\"\n[reporting]\nenabled = true\n")
                .unwrap();
        assert!(enabled.reporting.enabled);

        let disabled: Config =
            toml::from_str("[proxy]\naddr = \"127.0.0.1\"\n[reporting]\nenabled = false\n")
                .unwrap();
        assert!(!disabled.reporting.enabled);

        let alias: Config =
            toml::from_str("[proxy]\naddr = \"127.0.0.1\"\n[reporting]\nenable = true\n")
                .unwrap();
        assert!(alias.reporting.enabled);
    }
}

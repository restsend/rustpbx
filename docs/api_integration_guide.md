# RustPBX API Integration Guide

RustPBX provides a comprehensive set of HTTP APIs and Webhooks designed to make it a fully programmable **Software Defined PBX (SD-PBX)**. This guide details how to integrate your external business logic (CRM, ERP, AI assistants, billing systems) with RustPBX.

---

## 🏗️ Architecture Overview

RustPBX interacts with external systems in two ways:

1.  **Inbound API (REST)**: Your system calls RustPBX to manage resources (extensions, trunks) or control active calls.
2.  **Outbound Webhooks**: RustPBX calls your system to make routing decisions, report events, or authenticate users.

| Mechanism | Direction | Type | Use Case |
| :--- | :--- | :--- | :--- |
| **Console API** | Inbound | REST | CRUD extensions, download recordings, system config |
| **Active Call Control** | Inbound | REST | Live hangup, transfer, mute, force-accept |
| **AMI API** | Inbound | REST | Health checks, hot-reload, raw dialog inspection |
| **HTTP Router** | Outbound | Webhook | Dynamic call routing (per-INVITE decision) |
| **User Backend** | Outbound | Webhook | External SIP authentication (OAuth/LDAP proxy) |
| **Locator Webhook** | Outbound | Webhook | Real-time registration/unregistration events |
| **Call Record Push** | Outbound | Webhook | Push CDR JSON + Audio files to external server |

---

## 📡 1. Outbound Webhooks (RustPBX → Your Server)

### 1.1 HTTP Router (Dynamic Call Routing)
**The most powerful extension point.** Instead of static routing rules, RustPBX asks your API "Receive call from A to B, what should I do?".

- **Trigger**: Every incoming SIP INVITE.
- **Config**:
  ```toml
  [proxy.http_router]
  url = "https://your-api.com/pbx/route"
  fallback_to_static = true       # If your API fails, use internal routes
  timeout_ms = 5000
  [proxy.http_router.headers]
  X-API-Key = "secret-token"
  ```

**Request (POST)**:
```json
{
  "call_id": "ab39-551-229",
  "from": "<sip:1001@pbx.com>",
  "to": "<sip:200@pbx.com>",
  "source_addr": "1.2.3.4:5060",
  "source_trunk": "carrier-a",  // Trunk the call arrived on; null unless inbound from a trunk
  "direction": "inbound",  // inbound | outbound | internal
  "method": "INVITE",
  "uri": "sip:200@pbx.com",
  "headers": {
    "User-Agent": "Yealink T54W",
    "X-Client-ID": "998877"
  },
  "body": "v=0\r\n..." // Full SDP body
}
```

**Response**:
```json
{
  "action": "forward",            // Actions: forward | reject | abort | spam | not_handled
  "targets": [
    "sip:1001@192.168.1.50:5060", // Target 1 (Extension)
    "sip:1002@192.168.1.51:5060"  // Target 2 (Mobile App)
  ],
  "strategy": "parallel",         // parallel (Ring All) | sequential (Failover)
  "record": true,                 // Enable recording for this call
  "record_start_at": "media",    // media (includes early media) | answer (wait for 200)
  "timeout": 30,                  // Ring timeout in seconds
  "media_proxy": "auto",          // all | auto | nat | none | bypass
  "headers": {                    // Inject custom SIP headers into the INVITE sent to B
    "X-Call-Reason": "support-ticket-123"
  }
}
```

`record_start_at` overrides `[recording].auto_start_at` for this call.
When omitted, the global value is inherited; if neither is set, `media` is the
default. The field may also be returned without `record` to override the timing
while retaining the global recording enablement policy.

**Sequential failover and RTP interface selection**:

```json
{
  "action": "forward",
  "strategy": "sequential",
  "targets": [
    {"uri": "sip:1001@192.0.2.10:5060", "retry_policy": {"status_codes": [408, 503]}},
    {
      "uri": "sip:1001@192.0.2.11:5060",
      "retry_policy": {"status_codes": []}
    }
  ],
  "media_proxy": "all",
  "rtp_config": {
    "bind_ip": "10.0.0.10",
    "external_ip": "203.0.113.10"
  }
}
```

Targets may mix SIP URI strings and objects containing `uri` and an optional
`retry_policy`. Retry policies are configured only per target. The
failed target's policy decides whether to try the next target: `status_codes`
accepts final SIP failure codes 300–699, and an empty list stops failover.
A string target or an object without a policy preserves legacy HTTP routing:
advance after any failure.
Each target is tried once in order; this does not retry the HTTP webhook request.
An answer or caller cancellation stops dialing. Parallel dialing rings targets
concurrently and ignores retry policies. `max_ring_time` bounds the entire
sequence, while `timeout` limits call duration.

`rtp_config` supports `bind_ip` (the local RTP/SRTP socket interface) and
`external_ip` (the address advertised in SDP). Both accept IPv4 or IPv6 literals;
the bind address must exist on the PBX host. Omitted or null fields inherit
server settings. These are call-wide settings and stay the same across retries.
Use `media_proxy: "all"` when media must pass through this interface; direct or
bypass media does not bind a proxy RTP socket. WebRTC continues to gather ICE
candidates across interfaces and does not use this fixed bind IP. Other RTC
settings retain their existing server defaults; this object does not expose the
full RTC configuration. Invalid IPs, unknown `rtp_config` fields or invalid retry codes cause a SIP 500 routing error.
Malformed target URIs are skipped, preserving existing HTTP routing behavior.

**Trunk targets**: a target can name a configured trunk instead of a URI, and
the trunk supplies the rest of its configuration:

```json
{
  "action": "forward",
  "strategy": "sequential",
  "targets": [
    {"trunk": "carrier-a"},
    {"trunk": "carrier-b", "callee": "8613800000000"},
    {"trunk": "carrier-c", "retry_policy": {"status_codes": [503]}}
  ]
}
```

- `trunk` (required) names the trunk. An unknown or disabled trunk fails the
  call with SIP 500.
- `callee` (optional) is the number to dial; it defaults to the dialed user. A
  bare user is qualified with the trunk's destination host.
- `retry_policy` (optional) overrides the trunk's own
  [retry policy](trunk-retry.md). Without either, the target never advances,
  as with any other routed trunk target.

The trunk is applied as the static routing rules apply it: destination and
transport, credentials, host rewrite, codecs, network profile and media IPs,
`max_ring_time` and the call record's trunk attribution. In sequential dialing,
the trunk's `max_ring_time` limits its own attempt, including when there is only
one target. The top-level response `max_ring_time` limits the entire call setup
across all attempts. If omitted, the proxy's global ring timeout applies. The
response's `caller` and `headers` apply to trunk targets too. A target cannot
name both `uri` and `trunk`. A lone trunk target with its own `max_ring_time`
uses sequential dialing even when the response requests `parallel`. Parallel
dialing uses the trunk's destination and credentials only. The call-wide limit
also applies to parallel dialing.

For a call that arrived on a trunk (`source_trunk`), that trunk's network path
(network profile, media IPs, ICE-lite) applies to every sequential target, as
with static routing; a trunk target's own settings take precedence, and the
response's `rtp_config` addresses take precedence over both. A profile still
supplies what `rtp_config` does not set (RTP port range, SIP Contact address).

### 1.2 User Backend (SIP Authentication)
Delegate SIP registration password checking to your external DB or API.

- **Trigger**: SIP REGISTER or INVITE with auth.
- **Config**:
  ```toml
  [[proxy.user_backends]]
  type = "http"
  url = "https://your-api.com/pbx/auth"
  username_field = "u"
  realm_field = "r"
  ```

**Request (GET)**: `https://your-api.com/pbx/auth?u=1001&r=pbx.com`

**Response (200 OK)**:
```json
{
  "id": 1001,
  "username": "1001",
  "password": "hashed_password_or_plaintext", // HA1 hash preferred
  "display_name": "John Doe",
  "email": "john@pbx.com",
  "allow_guest_calls": false
}
```
**Response (403 Forbidden)**:
```json
{ "reason": "invalid_password", "message": "Account locked" }
```

### 1.3 Locator Webhook (Presence Events)
Real-time notification when devices come online or go offline.

- **Config**:
  ```toml
  [proxy.locator_webhook]
  url = "https://your-api.com/pbx/events"
  events = ["registered", "unregistered", "offline"]
  ```

**Payload**:
```json
{
  "event": "registered",
  "timestamp": "2026-02-18T00:20:34+08:00",
  "location": {
    "aor": "sip:1001@1.2.3.4:12345",
    "home_proxy": "10.0.0.12:5060",
    "destination": "TLS 1.2.3.4:12345",
    "supports_webrtc": false,
    "transport": "TLS",
    "user_agent": "MicroSIP/3.21.3",
    "expires": 3600
  }
}
```

`registered` and `unregistered` events contain one `location`. An `offline`
event contains a `locations` array because a transport close or expiry sweep
can remove multiple bindings at once.

| Field | Meaning |
| --- | --- |
| `event` | `registered`, `unregistered`, or `offline` |
| `timestamp` | RFC 3339 timestamp in the **server's local timezone** (e.g. `+08:00`; `+00:00` when the host has no `TZ`) when RustPBX constructs the webhook payload |
| `aor` | Device Contact URI from the REGISTER `Contact` header; this is not necessarily the user's canonical identity |
| `home_proxy` | Advertised SIP address of the RustPBX node that accepted and owns the registration |
| `destination` | Device network address observed by RustPBX, including transport when available |
| `supports_webrtc` | Whether the registered device is treated as a WebRTC endpoint |
| `transport` | SIP transport used by the registration, such as `UDP`, `TCP`, `TLS`, `WS`, or `WSS` |
| `user_agent` | REGISTER `User-Agent` value when provided |
| `expires` | Registration lifetime in seconds |

The REGISTER Request-URI is not included in the locator webhook. It can be the
same address as `home_proxy` in a direct, single-node deployment, but can differ
when clients register through a domain, load balancer, SIP proxy, or NAT. Use
`home_proxy` when identifying the RustPBX node that owns the registration.

Example `offline` payload:

```json
{
  "event": "offline",
  "timestamp": "2026-02-18T00:21:34+08:00",
  "locations": [
    {
      "aor": "sip:1001@1.2.3.4:12345",
      "home_proxy": "10.0.0.12:5060",
      "destination": "TLS 1.2.3.4:12345",
      "supports_webrtc": false,
      "transport": "TLS",
      "user_agent": "MicroSIP/3.21.3",
      "expires": 3600
    }
  ]
}
```

### 1.4 CDR Event Push and Recording Upload
Push call details immediately after a call ends. Recording media upload is configured separately.

- **Config**:
  ```toml
  [recording]
  enabled = true
  auto_start = true
  auto_start_at = "media"
  type = "http"
  path = "./config/recorders"
  url = "https://your-api.com/pbx/recording"

  [callrecord]
  type = "http"
  url = "https://your-api.com/pbx/cdr"
  # Maximum concurrent post-call CDR save/upload/hook tasks. Default: 64, minimum: 1.
  max_concurrent = 64
  # Accepted for compatibility, but ignored. Use [recording] for media upload.
  with_media = true
  ```

**CDR format**: `multipart/form-data`
- Field `calllog.json`: The full CDR JSON (see next section).

**Recording format**: `multipart/form-data`
- File field `recording`: The recorded WAV file.
- Fields `call_id` and `track_id`: Recording metadata.

---

## 🔌 2. Inbound REST API (You → RustPBX)

**Base URL**: `http://<rustpbx-ip>:8080/console`  
**Authentication**: Session cookie (login via the console UI) or a static
API token:

```toml
[console]
api_tokens = [
  { token = "my-api-token", scopes = ["calls", "records", "routing"] }
]
```

```http
Authorization: Bearer my-api-token
```

### 2.1 Active Call Control
Manage calls that are currently in progress.

**List Active Calls**:
REST endpoints are mounted under the console `api_prefix`
(default `/api`, configured via `[console].api_prefix`).

`GET {api_prefix}/calls/active`

**Control a Call**:
`POST {api_prefix}/calls/active/{call_id}/commands`

**Payloads**:
1. **Hangup**:
   ```json
   { "action": "hangup", "reason": "admin_kick" }
   ```
2. **Blind Transfer**:
   ```json
   { "action": "transfer", "target": "sip:1002@pbx.com" }
   ```
3. **Mute/Unmute**:
   ```json
   { "action": "mute", "track_id": "audio-0" } // use 'unmute' to reverse
   ```
4. **Force Answer** (for ringing channels):
   ```json
   { 
     "action": "accept", 
     "sdp": "v=0..." // Server-generated SDP answer
   }
   ```

**Session User Data**:

Attach arbitrary business context (CRM ticket, customer profile, ...) to an
active call. The value must be a JSON object (≤ 16 KiB) and replaces the
whole object on every write (replace-all semantics). It is keyed by the
call's `session_id` and:

- rides every subsequent call-scoped RWI event / webhook under `user_data`,
- is announced via the `call_userdata_updated` event on each change,
- is persisted into the CDR `metadata["user_data"]` when the call ends,
- is replicated to every cluster node (`event_type=user_data`); `PUT/GET` that
  land on a non-owner node are forwarded to the owning node automatically.

`PUT {api_prefix}/calls/active/{session_id}/userdata`

```json
{ "crm_id": "C-1001", "customer": { "tier": "gold" } }
```

Response: `200` with `{ "message": "User data updated", "data": { ... } }`,
`404` when the call is unknown/finished, `400` when the body is not a JSON
object, `413` when the payload exceeds 16 KiB.

`GET {api_prefix}/calls/active/{session_id}/userdata` — read the current
object (empty object when nothing was set).

### 2.1.1 Live Call Transcription (SSE)
Subscribe to text emitted by an external quality service for an active call.
Effective `[proxy.quality] enabled = true` (or a wholesale route/tenant policy)
starts inspection automatically after answer by default; `start_when = "early_media"` enables an earlier start after provisional SDP. SSE subscriptions never start or
stop inspection. `text`, `calltrace`, and `hangup` service responses are forwarded,
recorded, and executed respectively; there are no separate ASR or action switches.
The SSE endpoint returns `503` if the event gateway is unavailable.

**Endpoint**: `GET /cc/calls/{call_id}/transcript` (SSE, text-only events:
`started` / `segment` / `error` / `ended`)

The same segments are also delivered as standard RWI events
(`transcript_started` / `transcript_segment` / `transcript_error` /
`transcript_ended`) to webhooks / RWI WebSocket subscribers.

Full protocol, config and examples: [Live Transcript SSE API](live_transcript_api.md)

### 2.2 System Management (CRUD)

| Resource | Endpoint | Methods | Description |
| :--- | :--- | :--- | :--- |
| **Extensions** | `{api_prefix}/extensions` | `GET`, `POST`, `PUT`, `DELETE` | Manage SIP users |
| **Trunks** | `{api_prefix}/sip-trunk` | `GET`, `POST`, `PUT`, `DELETE` | Manage upstream carriers |
| **Routes** | `{api_prefix}/routing` | `GET`, `POST`, `PUT`, `DELETE` | Manage dial plan rules |
| **CDRs** | `{api_prefix}/call-records` | `GET`, `POST` (Search) | Query history |
| **Recording** | `{api_prefix}/call-records/{id}/recording` | `GET` | Stream audio file |
| **SIP Flow** | `{api_prefix}/call-records/{id}/sip-flow` | `GET` | Get PCAP-like ladder diagram JSON |

### 2.3 AMI (Admin Interface)
Low-level system operations. Protected by IP whitelist (`[ami].allows` in config).

**Base URL**: `http://<rustpbx-ip>:8080/ami/v1`

- **Health**: `GET /health` - System vital stats (uptime, active calls, load).
- **Reload**: `POST /reload/trunks`, `/reload/routes`, `/reload/acl`, `/reload/proxy`, `/reload/recording` - Hot reload config without restart (`/reload/proxy` also hot-reloads `trust_forward_headers`, `log_level`, and `[ami].allows`; `/reload/recording` hot-reloads `[recording]` path, scopes, upload targets, and retry worker; both fail closed on invalid directives or upload targets).
- **Unified reload**: `GET /reload` lists every reloadable section with its effect class; `POST /reload` with `{"sections": ["trunks", "recording", "queue"], "sync_cluster": true}` runs the unified pipeline (validate → swap → notify) and returns one outcome per section (`ok`/`error`, overall `ok`/`partial`/`error`). An empty body reloads every known section (core + addon). The legacy per-section endpoints remain and share the same implementation. `/reload/app` stays the listener/pool-level rebuild path.
- **Log level**: `GET /log_level`, `PUT /log_level` (`{"level": "debug", "revert_after_secs": 600}`), `DELETE /log_level` - Inspect, change, or temporarily raise the runtime log filter with auto-revert (pass `?sync_cluster=true` to apply to cluster peers).
- **Shutdown**: `POST /shutdown` - Graceful shutdown (stops accepting new calls, waits for active ones).
- **Dialogs**: `GET /dialogs` - Raw dump of internal SIP dialog states (for debugging).
- **SipFlow signaling**: `GET /sipflow/flow/{call_id}` - Query SIP ladder data.
- **SipFlow media**: `GET /sipflow/media/{call_id}` - Export call media as WAV.

SipFlow endpoints support optional time range query parameters:

- `start`: range start time
- `end`: range end time

Accepted formats:

- RFC3339 datetime, e.g. `2026-04-16T10:00:00+08:00`
- Unix timestamp (seconds), e.g. `1713232800`

Example:

```http
GET /ami/v1/sipflow/flow/abc123?start=2026-04-16T10:00:00%2B08:00&end=2026-04-16T10:30:00%2B08:00
GET /ami/v1/sipflow/media/abc123?start=1713232800&end=1713234600
```

---

## 🛠️ Integration Workflows

### Scenario A: CRM Click-to-Dial
1. User clicks phone number in CRM.
2. CRM backend sends `POST /api/v1/commands` (Future feature) OR uses AMI to originate call.
3. *Current workaround*: CRM sends SIP REFER to RustPBX or uses a dedicated "Click-to-Dial" SIP extension that the web-app registers as.

### Scenario B: AI Voice Assistant
1. Inbound call hits RustPBX.
2. **HTTP Router** sends INVITE details to AI backend.
3. AI Backend returns `{"action": "forward", "targets": ["sip:ai-bot-service@internal"]}`.
4. RustPBX routes audio to the AI bot via SIP/RTP.

### Scenario C: Billing System
1. **User Backend** authenticates user, checking balance > 0.
2. Call proceeds.
3. On hangup, **CDR Push** sends via HTTP POST to Billing System.
4. Billing system calculates duration * rate and deducts balance.

### Scenario D: Compliance Recording

`[recording].enabled` turns media capture on. `[recording].type` selects where
media goes: `local` / `http` / `s3` write a WAV (uploaded by `[recording]`);
`sipflow` writes RTP into the `[sipflow]` backend (uploaded by
`[sipflow.upload].media`). SIP signalling is captured whenever `[sipflow]` is
configured. `auto_start_at = "media"` (default) installs the recorder after the
first caller-media setup; use `"answer"` to wait for the final 200.
`discard_unanswered = true` deletes the WAV recording of a call that was never
answered (early media only) instead of keeping and uploading it; SipFlow
captures are not affected.

#### Option 1: Full SipFlow (RTP + SIP)

```toml
[recording]
enabled = true
type = "sipflow"
auto_start = true
auto_start_at = "media"

[sipflow]
type = "local"
root = "./config/sipflow"

[sipflow.upload]
type = "s3"
vendor = "aliyun"
bucket = "my-bucket"
region = "oss-cn-hangzhou"
endpoint = "https://oss-cn-hangzhou.aliyuncs.com"
root = "recordings"
media = true
signaling = true
```

WAV is generated on-demand from stored RTP via `GET /sipflow/media/{call_id}`
and uploaded by `[sipflow.upload]`. Signalling is uploaded as JSONL to the same
target.

#### Option 2: WAV file + SipFlow signalling

```toml
[recording]
enabled = true
type = "local"   # or "http" / "s3"
auto_start = true
auto_start_at = "media"
path = "./config/recorders"

[sipflow]
type = "local"
root = "./config/sipflow"

[sipflow.upload]
signaling = true
media = false
```

Media stays on the `[recording]` path; SipFlow stores SIP only (no RTP).

#### Option 3: WAV only (no SIP ladder)

```toml
[recording]
enabled = true
type = "local"
auto_start = true
# No [sipflow] section — WAV only, no signalling capture
```

## Outbound Dial (SSE)

`POST {ami_path}/outbound/dial` originates a call and streams every RWI
event for it over one SSE connection. Full request/response contract and
the `[outbound]` config: see [Outbound Dial SSE API](outbound_dial_api.md).

`on_answer` selects what happens once the dialed party answers:
`execute_flow` (default), `bridge_to_leg`, `enqueue`, `app`, `webhook`, or
`dial` for click-to-dial — dial the user's own phone as `destination`, and once
it answers the PBX dials `on_answer.destination` and connects both:

```json
{
  "destination": "sip:1001@pbx.local",
  "caller_id": "sip:4000@pbx.local",
  "on_answer": { "type": "dial", "destination": "sip:+4930123456@pbx.local" }
}
```

## External realtime quality inspection

For deployment, the v1 WebSocket wire protocol, an example service, wholesale policy precedence, and database queries, see [the realtime quality deployment guide](api_integration_guide_zh.md#实时语音质检部署服务协议与结果查询).

The console exposes **Settings → Proxy settings → Realtime quality inspection**. It persists `[proxy.quality]` in the active TOML configuration and reloads it for new calls. Wholesale tenant and route-item policies live under `[addons.wholesale.quality]` and currently require a process restart when changed. They are not stored as tenant database columns.

Set `start_when = "early_media"` under `[proxy.quality]` to begin inspection once provisional SDP negotiates media. The default, `start_when = "accepted"`, waits for answer. Early-media mode also starts on answer if no early media was received, and answering does not restart an existing inspection. The per-call quality plan can override `start_when`. Inspection still requires `enabled = true` and anchored media. For RWI and HTTP outbound originate, the first dialed endpoint is the session's caller/A leg; use `sides = "caller"` or `"both"` to inspect its audio.

A connection carries one leg's decoded mono PCM16LE at the sample rate declared by its initial `start` JSON message. Services send WebSocket Ping every 10 seconds; the PBX defaults to closing inspection after 15 seconds without an incoming message. Closing inspection does not hang up the phone call. Use an explicit `hangup` event to terminate the call.

Voicemail observations use `calltrace` with `kind: "quality"`, `code: "quality.voicemail_detected"`, and `detail.method: "asr"` or `"beep"`. These are stored in `rustpbx_call_records.metadata.trace`. Service-requested termination is attributed in the terminal End trace by `detail.source: "realtime_quality"` and `detail.reason`. Join `wholesale_cdrs` by `call_id` to inspect billing; there is no dedicated voicemail column or automatic tag.

### Standalone quality service deployment

The service is maintained in [miuda-ai/realtime-quality](https://github.com/miuda-ai/realtime-quality). Its README covers native Linux x86_64 / macOS arm64 packages, external checksum-verified English and Indonesian streaming models, configurable keywords and beep frequencies, systemd deployment, and release CI. See [the deployment section in the Chinese guide](api_integration_guide_zh.md#8-独立质检服务部署) for PBX connection setup. Models and audio are excluded from source and release packages. Both targets use GitHub-hosted runners: macOS 15 arm64 and Ubuntu with a Debian 12 build container. No self-hosted Mac runner is required.

# RWI Events Developer Reference

> Source code: `src/rwi/event.rs` (event structs) and `src/rwi/proto.rs` (EventCallContext / RecordingMetadata) | Protocol version: `1.0`

---

## 1. Overview

RustPBX streams real-time call, IVR, recording, queue, agent, and extension events through the RWI (Real-time WebSocket Interface). Developers can receive events via two channels:

| Channel | Protocol | Use Case |
|---------|----------|----------|
| **WebSocket subscription** | `ws(s)://<host>/rwi/v1` | Real-time bidirectional interaction (bots, softphones, dashboards) |
| **Webhook callback** | HTTP POST | Async notifications (CRM, recording systems, analytics) |

### Dispatch Methods

| Method | Recipient | Meaning |
|--------|-----------|---------|
| `call_owner` | WS session owning the call_id | Per-call fine-grained events |
| `fan_out` | All WS sessions subscribed to the context | Incoming call notifications, IVR events |
| `broadcast` | All online WS sessions | Global events (agent state, DN registration, etc.) |
| `webhook` | Configured HTTP endpoint | All events forwarded (filterable) |

---

## 2. Connection & Authentication

### WebSocket

```
GET /rwi/v1 HTTP/1.1
Upgrade: websocket
Authorization: Bearer <token>
```

Or via query parameter: `GET /rwi/v1?token=<token>`

### Webhook Configuration (rustpbx.toml)

```toml
[rwi_webhook]
url = "https://myapp.example.com/rwi-events"
timeout_ms = 5000
headers = { Authorization = "Bearer your-token" }
# Retries after a failed push (transport error, 5xx or 429). Other 4xx are
# permanent and return immediately. Backoff doubles from 200 ms. Hard cap 5.
retries = 2
# Opt-in: track event queueing latency (enqueued -> handler dequeued) in the
# rwi_event_queue_latency_seconds histogram. Disabled by default.
track_queue_latency = true
# empty = all events (recommended). To allow-list, use valid event types.
# Note: agent status is "agent_state_changed" (the old "dn_state_changed" was
# removed); recording data (download URL, file size) is delivered via
# "recording_metadata_available" — exactly one event per recording artifact
# (segmented files, or the whole-call SipFlow artifact); "record_stopped" is
# the real-time event and carries no final URL ("record_end" has been removed).
# Example allow-list:
# events = ["call_hangup", "record_stopped", "recording_metadata_available", "agent_state_changed"]
events = []
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `url` | String | (required) | HTTP endpoint receiving POST requests |
| `timeout_ms` | u64 | 5000 | HTTP request timeout in milliseconds (per attempt) |
| `headers` | HashMap | (optional) | Custom HTTP headers sent with every request |
| `events` | Vec\<String\> | [] (all) | Event type whitelist; empty forwards all events |
| `retries` | u32 | 0 | Retries after a failed push (transport error, 5xx, 429); hard cap 5; exponential backoff from 200 ms |
| `track_queue_latency` | bool | false | Record the queueing-wait histogram `rwi_event_queue_latency_seconds` |

The webhook handler runs on a dedicated tokio runtime so its HTTP push never
contends with the SIP runtime. The worker count and the event queue length
are configured under `[proxy]`:

| Key | Default | Description |
|-----|---------|-------------|
| `[proxy] rwi_webhook_worker_threads` | 2 | Dedicated tokio workers for the webhook push consumer |
| `[proxy] rwi_webhook_channel_size` | 512 | Event queue length (broadcast channel capacity) |

### Webhook Metrics

| Metric | Type | Labels | Description |
|-------|------|--------|-------------|
| `rwi_event_enqueued_total` | Counter | `event_type` | Events pushed into the queue by gateway dispatch |
| `rwi_events_pushed_total` | Counter | `event_type` | Events delivered with a 2xx response |
| `rwi_events_push_failed_total` | Counter | `event_type` | Pushes that errored or returned non-2xx |
| `rwi_events_push_retries_total` | Counter | `event_type` | Retry attempts after a failed push |
| `rwi_events_dropped_total` | Counter | - | Events lost to queue lag (consumer fell behind) |
| `rwi_event_queue_size` | Gauge | - | Configured queue capacity |
| `rwi_event_queue_current` | Gauge | - | Events currently queued (sampled every 5 s) |
| `rwi_event_queue_latency_seconds` | Histogram | `event_type` | Queueing wait (enqueued -> handler dequeued); opt-in via `track_queue_latency` |

---

## 3. Envelope Format

### WebSocket Event

Event fields are flattened directly as top-level JSON keys, with an
embedded `event_type` key identifying the event:

```json
{
  "event_type": "call_ringing",
  "call_id": "call-abc123",
  "caller_name": "330909",
  "callee_name": "9242000001",
  "direction": "inbound"
}
```

> There is no `"rwi"` or event-name wrapper object; clients dispatch on the
> `event_type` field.

### Webhook Envelope

```json
{
  "rwi": "1.0",
  "timestamp": "2026-09-10T16:54:18.312004+08:00",
  "call_id": "call-abc123",
  "event_type": "call_ringing",
  "event_id": "0b8dfa2e-6f6a-4c72-9d1e-3a4d1f9e7b55",
  "event": {
    /* same as the WS event content, minus event_type —
       the envelope's top-level event_type is the single source of truth */
  }
}

| Field | Type | Description |
|-------|------|-------------|
| `rwi` | string | Protocol version `"1.0"` |
| `timestamp` | string | RFC 3339 timestamp in the **server's local timezone** (e.g. `+08:00`; `+00:00` when the host has no `TZ`). The same instant may carry a different offset on nodes in different timezones — normalize to UTC before comparing |
| `call_id` | string | Call identifier (empty string for broadcast-only events) |
| `event_type` | string | snake_case event type name |
| `event_id` | string | UUID v4 idempotency key: stable across redelivery/retry of the same event, so receivers can dedupe |
| `event` | object | Event payload with fields flattened directly (**no `event_type` key** — the top-level one governs) |

---

## 4. Flat Call Context (EventCallContext)

All call-scoped events use `#[serde(flatten)]` to embed the following fields **directly into the event JSON** (no nested object). `None` values are automatically omitted.

| Field | Type | Description |
|-------|------|-------------|
| `caller` | Option\<String\> | Caller SIP URI |
| `callee` | Option\<String\> | Callee SIP URI |
| `caller_name` | Option\<String\> | Calling party number (normalized digits) |
| `callee_name` | Option\<String\> | Dialed number / DNIS |
| `direction` | Option\<String\> | `inbound` / `outbound` / `internal` |
| `trunk` | Option\<String\> | SIP trunk name |
| `app_id` | Option\<String\> | IVR application ID |
| `routing_target` | Option\<String\> | Current routing target |
| `agent_id` | Option\<String\> | CC agent identifier — present **only** when the call actually involves a registered CC agent |
| `agent_name` | Option\<String\> | CC agent display name (same condition as `agent_id`) |
| `queue_id` | Option\<String\> | Queue the call is being served by, when any |
| `transfer_source` | Option\<Object\> | **Transfer-flow origin marker** — present only once the call entered a transfer flow (blind / consult / three-way), see the section below |
| `root` | Option\<Object\> | Root call identity (see below) |

**Root call (`root`)** — nested object identifying the root call of this call
tree:

| Field | Type | Description |
|-------|------|-------------|
| `caller` | Option\<String\> | Root call caller SIP URI |
| `caller_name` | Option\<String\> | Root call caller name |
| `callee` | Option\<String\> | Root call callee SIP URI |
| `callee_name` | Option\<String\> | Root call callee name |
| `call_id` | Option\<String\> | Root call identifier |
| `start_time` | Option\<String\> | Root call start time (RFC3339) |

Populated with the session's own call context (`root = self`). Transferred
legs that run in a separate session keep their own context — there is no
cross-session root propagation.

**Notes**: the flat context carries `agent_id`/`agent_name` **only when the
call actually involves a registered CC agent** — the CC session hook resolves
and publishes the attribution (canonical agent id, resolved from endpoint →
primary_endpoint → agent_id) and the proxy session syncs it into the call
meta. Calls without CC agent involvement never carry agent-related values.
This is how the former separate `cc_ringing` / `cc_answered` / `cc_hangup` /
`cc_held` / `cc_unheld` events are now expressed: as the unified `call_*`
lifecycle events enriched with agent context.

**Notes**:
- `ani` vs `caller`: `ani` is a plain number (for business logic), `caller` is the full SIP URI
- `dnis` vs `callee`: same distinction
- Context is injected by `CallMetaStore` at gateway dispatch time — event producers never fill it manually

### transfer_source (transfer-flow origin marker, injected on every event)

`transfer_source` is a nested object (same fields as on `call_transferred`, see that
section's table). **From the moment a transfer intent stashes it, every event of the
call carrying that `call_id` includes it automatically** — not just
`call_transferred`: the transfer/consult target leg's `call_ringing` /
`call_answered` / `call_held` / `call_hangup`, the three-way `conference_*` events,
even `queue_*`. Calls that never entered a transfer flow omit the field entirely
(default none, never an explicit null).

Injection timing per flow:

| Flow | First carried | Content |
|------|---------------|---------|
| Blind (device REFER / CTI / Replaces takeover) | REFER/command acceptance | Snapshot taken BEFORE the session mutates: IVR node / serving queue / transferring agent |
| Consult (CTI `/consult`) | before the consult leg dials | The transferring agent (keep-first: never overwrites an earlier snapshot) |
| Consult (device-dialed INVITE, UUI `leg=consult/transfer`) | at the consult session's creation | `agent` + the dialing party (From user, i.e. the transferring agent); the root session's meta is back-filled on the same node |
| Three-way merge (CTI consultmerge / REFER into a room) | when the transfer flow started | Same as consult |

**Child-leg inheritance**: when a child call_id's own meta carries no origin, the
enrichment falls back to the root session's `transfer_source` — every leg of the
logical call reports the same transfer origin. An explicit `transfer_source` on the
event itself (`call_transferred`) always wins and is never overwritten.

**Consumers distinguish flows** (restsend-call single-step / multi-step / conference):

- Blind single-step: the original `call_id`'s event stream carries `transfer_source`
  from acceptance onwards;
- Consult / multi-step: the consult leg's events carry `transfer_source` (the marker
  correlates an independent call_id back to the logical call); leg-level events also
  carry `leg_role=consult`;
- Three-way / conference: the `conference_*` event family and the related `call_*`
  events carry `transfer_source`.

Known cluster limitation: `transfer_source` does not propagate across nodes (each
node keeps its own CallMetaStore); the agent node's child-leg events correlate via
`leg_role` + the root `call_id`.

### user_data (session user data injection)

On top of the fields above, the gateway injects the **session user data**
object into **every call-scoped event** under the `user_data` key (a nested
object, not flattened):

| Field | Type | Description |
|-------|------|-------------|
| `user_data` | Option\<Object\> | Session user data — replaced wholesale via REST `PUT /calls/active/{session_id}/userdata` or the RWI `call.set_userdata` command; omitted when unset |

Business systems can write CRM ticket ids, customer profiles, etc. at any
point of the call; every subsequent event (including webhooks) then carries
the object automatically, and it is persisted into the CDR
`metadata["user_data"]` when the call ends. Replacements are announced via
the `call_userdata_updated` event (carrying the full new value).

**Cluster**: `user_data` is replicated to every node over the cluster event
channel (`event_type=user_data`), so events emitted on a node a call migrated
to still carry it. REST `PUT/GET /calls/active/{session_id}/userdata` is
handled locally first and forwarded to the owning node (session-registry
routing, with fan-out fallback) when this node does not host the session.
Events on a transferred child session fall back to the root session's
(`CallMeta.session_id`) `user_data`.

### Field Overlap Explanation

Some events (e.g., `RecordStopped`, `IvrNodeEntered`) carry their own `ani`/`dnis` fields. When an event's own field is `None`, `enrich()` automatically backfills from context. Webhook consumers always receive the merged result.

---

## 5. Subscription & Session Resume

### Subscribe to Contexts

```json
{
  "rwi": "1.0",
  "action_id": "sub-001",
  "action": "session.subscribe",
  "params": { "contexts": ["queue:support", "agent:*"] }
}
```

| Context Format | Description |
|----------------|-------------|
| `queue:<queue_id>` | Subscribe to queue events |
| `agent:<agent_id>` | Subscribe to agent events |
| `*` | Wildcard — receive all broadcast events |

### Session Resume (Reconnection)

```json
{
  "rwi": "1.0",
  "action_id": "resume-001",
  "action": "session.resume",
  "params": {}
}
```

Server buffers the latest 1000 events (60-second retention). After
reconnection, all cached events are replayed (`call.resume` with a `call_id`
replays just that call's events). Clients dedupe on `call_id` + `event_type`
as needed.

### Webhook Delivery Semantics (no sender-side dedup since 2026-10)

The webhook handler performs NO sender-side deduplication: every event the
gateway produces is delivered, including same-type bursts emitted
back-to-back at flow end (the `ivr_step_trace` terminal entry + the
`session_end` entry). The former `(call_id, timestamp, event_type)` key
silently dropped the tail of a same-microsecond burst, so consumers lost the
flow's `end` marker — it has been removed. Duplicate deliveries (cluster
multi-owner forwarding, retry redelivery) are the receiver's job, keyed on
the envelope's `event_id` idempotency key.

---

## 6. Complete Event Dictionary

> In the tables below, `+ctx` means the event carries flat context fields.
> `?` indicates an `Option<T>` field — omitted from JSON when `null`.

### 6.1 Call Lifecycle

#### call_created

Dispatch: call_owner

A call was created and entered the dialing (calling) phase — emitted for
inbound INVITEs and API originates (`call.originate` / outbound dial) alike.
First event in any call flow.

| Field | Type | Description |
|-------|------|-------------|
| `leg_id` | Option\<String\> | The leg the call was created for: the caller leg of an inbound session (`caller`); omitted for API originates (no leg registry pre-answer) |
| `leg_role` | Option\<String\> | The leg's role (`caller`) |
| `call_id` | String | Unique call identifier |
| `context` | String | Dialplan context |
| `caller` | String | Caller SIP URI |
| `callee` | String | Callee SIP URI |
| `trunk` | Option\<String\> | SIP trunk name |
| `sip_headers` | Map\<String, String\> | Every SIP header of the creating request, minus transport/dialog headers with typed representations (Via, Call-ID, CSeq, Content-Length/Type, From, To, User-Agent, Allow, Max-Forwards); route-injected headers replace same-name entries. Inbound: the initial INVITE. Originate: the actual outgoing INVITE (agent-supplied custom headers + trunk-injected headers) |
| `caller_name` | Option\<String\> | Calling party number |
| `callee_name` | Option\<String\> | Dialed number / DNIS |
| `called_phone` | Option\<String\> | Actual called number (outbound scenario) |
| `app_id` | Option\<String\> | IVR application ID |
| `routing_target` | Option\<String\> | Routing target |
| `uuid` | Option\<String\> | Global UUID (for recording linkage) |
| `routing_path` | Option\<Vec\<String\>\> | Routing path |
| `session_id` | Option\<String\> | Enrichment: logical-call root session id |
| `direction` | Option\<String\> | Enrichment: `inbound` / `outbound` / `internal` |
| `agent_id` | Option\<String\> | Enrichment: originating agent ID — **only when the call was initiated by a registered CC agent** (CTI click-to-call, agent-initiated consult legs, ...). Written before `call_created` is emitted, so it does not depend on the ringing-stage hook |
| `agent_name` | Option\<String\> | Enrichment: originating agent display name (same condition as `agent_id`) |

> **Note**: all call-scoped events carry the same `direction` context field
> (injected by `CallMetaStore` enrichment). Use enrichment `session_id` for
> multi-leg correlation. Agent-initiated outbound calls (invites) carry the
> originating agent (`agent_id` / `agent_name`) starting from `call_created`.

```json
{
  "rwi": "1.0",
  "call_created": {
    "call_id": "call-abc",
    "context": "inbound",
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "direction": "inbound",
    "trunk": "trunk_sip",
    "sip_headers": { "X-Tenant": "corp_a" },
    "session_id": "call-abc",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "called_phone": null,
    "app_id": "ivr_sales",
    "routing_target": "queue:support",
    "uuid": "uuid-abc-123",
    "routing_path": ["menu:root", "queue:level1"]
  }
}
```

#### call_ringing / call_answered / call_unbridged / call_no_answer / call_busy

Dispatch: call_owner

**`call_answered` is per leg**: every leg answer emits its own event with that
leg's `leg_id` + `leg_role` (`"caller"` = caller pickup under a queue/IVR app;
`"agent"` = queue-dispatched agent leg; `"callee"` = direct-answer callee; in
API originates the outgoing INVITE leg IS the session's `caller` leg). A
Hold → Connected resume is NOT an answer (`call_unheld` describes it).

A **session-scoped duplicate** (`leg_id` omitted, at most one at the
agent / remote connect moment) is still emitted — **deprecated**, removed in
the next version; migrate to the leg-level events (filter `leg_id != null`).
Child-leg sessions never emit the session-scoped duplicate; their leg-level
event carries the leg.

| Field | Type | Description |
|-------|------|-------------|
| `leg_id` | Option\<String\> | The leg that answered (omitted on the session-scoped duplicate) |
| `leg_role` | Option\<String\> | `agent` \| `consult` \| `transfer` \| `caller` \| `callee` |
| `call_id` | String | Call identifier |
| `early_media` | bool | `call_ringing` only: `true` = provisional response carried SDP (183 Session Progress or 180 with SDP, i.e. early media); `false` = plain 180 Ringing. The former separate `call_early_media` event was merged into this field |
| *+ctx* | | Flat context fields |

> Queue/IVR timeline: the caller pickup (app answer) emits
> `call_answered{leg_role:"caller"}`; the queue-agent connect emits
> `call_answered{leg_role:"agent"}` + the session-scoped duplicate — that
> moment is the agent connect.

**`call_no_answer` / `call_busy`** (originate setup failures, 408/480/487 /
486/600): they describe the outgoing INVITE leg — the session's `caller` leg.

| Field | Type | Description |
|-------|------|-------------|
| `leg_id` | Option\<String\> | Omitted — no leg registry entry exists pre-answer |
| `leg_role` | Option\<String\> | `caller` |
| `call_id` | String | Call identifier |
| *+ctx* | | Flat context fields |

```json
{
  "rwi": "1.0",
  "call_ringing": {
    "call_id": "call-abc",
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "direction": "inbound",
    "agent_id": "1001",
    "queue_id": "support"
  }
}
```

> When the call involves a registered CC agent, the context carries
> `agent_id`/`agent_name`/`queue_id` — this replaces the former separate
> `cc_ringing` / `cc_answered` events. `call_ringing` is emitted **once per
> provisional response**; consumers tell ringback from early media by the
> `early_media` flag instead of a separate event.

#### call_held / call_unheld

Dispatch: call_owner

A call leg was put on hold / retrieved from hold (explicit Hold command or an
inbound re-INVITE with `sendonly`/`inactive`). These replace the former
`cc_held` / `cc_unheld` events; agent attribution arrives via the flat
context when a CC agent participates.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `leg_id` | String | Held/resumed leg (`caller` / `callee` / ...) |
| *+ctx* | | Flat context fields |

#### call_userdata_updated

Dispatch: call_owner

The session user data object was **replaced wholesale** (REST
`PUT /calls/active/{session_id}/userdata` or RWI `call.set_userdata`).
Carries the complete new object — consumers track changes by replacing their
local copy (no incremental merge semantics). The new value also rides every
subsequent call-scoped event under `user_data` and is persisted into the CDR
`metadata["user_data"]` when the call ends.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call session identifier (session_id) |
| `user_data` | Object | Full new user data (JSON object, ≤ 16 KiB serialized) |
| *+ctx* | | Flat context fields |

#### call_bridged

Dispatch: call_owner (both legs receive it)

| Field | Type | Description |
|-------|------|-------------|
| `leg_a` | String | A-leg call_id |
| `leg_b` | String | B-leg call_id |

#### call_error

Dispatch: call_owner when an owner exists; early routing/auth failures with no session are broadcast (visible to webhook / WS subscribers).

Unified event for every call-affecting subsystem failure: routing failures, outbound REST calls on the call path, step-IVR next action, TTS, queue/CC scheduling, auth/ACL, locator, etc. Each `call_error` also:
- logs at the level implied by `severity` (`info`/`warn`/`error`);
- appends a `TraceKind::Error` entry to the CDR `metadata["trace"]` (with `code`/`severity`/`detail`).

| Field | Type | Description |
|------|------|------|
| `call_id` | String | Call/session identifier |
| `session_id` | Option\<String\> | Root session id (omitted for pre-session failures) |
| `stage` | String | Failure stage: `routing` / `rest_api` / `ivr_step` / `tts` / `queue` / `cc` / `auth` / `acl` / `locator` / `media` / `conference` |
| `app` | String | Owning subsystem from the error registry (`CallErrInfo::app`), e.g. `queue`, `tts`, `http_router` |
| `code` | String | Stable hierarchical registry code, e.g. `tts.synthesis_failed`, `queue.no_agents` |
| `severity` | String | `info` / `warn` / `error` (drives log level) |
| `message` | String | Human-readable message |
| `sip_status` | Option\<u16\> | Related SIP status, if any |
| `detail` | Option\<Object\> | Structured runtime detail (url, target, attempts, agent_id, ...) |

Level convention: hard failures (routing / REST / step-IVR / TTS / queue unavailable) are `error`; policy rejections (ACL/CPS) are `warn`; `busy` (`acl.busy_action`) and `spam` (`http_router.spam`) are `info`.

#### call_hangup

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `reason` | Option\<String\> | Hangup reason (see table below) |
| `hangup_by` | Option\<String\> | Normalized initiator: `agent` \| `caller` \| `callee` \| `system` \| `transfer` \| `unknown`. Decided by the **actual remote role of the SIP dialog that sent the FIRST BYE**: remote is an agent leg (queue dispatch / agent bridge / the seat on a direct outbound A leg) → `agent`; outbound customer hung up → `callee`; inbound customer hung up → `caller`. SIP dialog position alone is no longer the criterion. |
| `sip_status` | Option\<u16\> | SIP response code |
| `duration_secs` | Option\<u64\> | Talk time in seconds (answer → hangup); omitted when the call was never answered |
| *+ctx* | | Flat context fields |

**reason values**:

| Value | Description |
|-------|-------------|
| `caller` | Caller hung up |
| `callee` | Callee hung up |
| `refer` | REFER transfer hangup |
| `system` | System hangup |
| `autohangup` | Auto hangup (timeout) |
| `noAnswer` | No answer (408/480/487) |
| `rejected` | Rejected/busy (486/600/603) |
| `canceled` | Canceled (487) |
| `failed` | Generic failure (other 4xx) |
| `serverUnavailable` | Server unavailable (5xx) |
| `rtpTimeout` | RTP timeout |

```json
{
  "rwi": "1.0",
  "call_hangup": {
    "call_id": "call-abc",
    "reason": "caller",
    "hangup_by": "caller",
    "sip_status": null,
    "duration_secs": 42,
    "caller": "sip:13800138000@pbx.local",
    "callee": "sip:4000@pbx.local",
    "caller_name": "13800138000",
    "callee_name": "4000",
    "direction": "inbound",
    "agent_id": "1001",
    "queue_id": "support"
  }
}
```

> **CC agent calls**: when the call involved a registered CC agent, the hangup
> context carries `agent_id` / `agent_name` / `queue_id` (and `hangup_by`
> reports `agent` for agent-initiated hangups). This replaces the former
> separate `cc_hangup` event.

> Historically there was a separate `cc_hangup` event (before that,
> `cc_ended` carrying `reason` as the Debug form of the internal enum, e.g.
> `"ByCallee"`). Both were first normalized to match `call_hangup`, then
> folded into `call_hangup` entirely.

##### Migration table: former `cc_*` events → unified `call_*`

The CC addon's separate call lifecycle events were removed. Agent context now
arrives via the flat context enrichment (`agent_id` / `agent_name` /
`queue_id`) on the core events, present **only when a registered CC agent
participates**:

| Former event | Unified expression | Notes |
|---|---|---|
| `cc_ringing` | `call_ringing` (+ctx) | `early_media` is the core event's own flag; one event per provisional response |
| `cc_answered` | `call_answered` (+ctx) | Fires per leg at every answer moment; the former single session-scoped event (no-app `accept_call`, originate 200 OK, queue-agent leg connect) is now the deprecated duplicate |
| `cc_hangup` | `call_hangup` (+ctx, `duration_secs`) | `reason`/`hangup_by` keep the same vocabulary; `duration_secs` is omitted (not 0) for unanswered calls |
| `cc_held` | `call_held` (+ctx) | `leg_id` unchanged |
| `cc_unheld` | `call_unheld` (+ctx) | `leg_id` unchanged |

Dispatch changed from broadcast to `call_owner`; webhook / event-tap delivery
is unaffected (all dispatch modes forward there). Events now also enter the
resume cache (replayable after reconnect). **Webhook allow-lists**
(`[rwi_webhook].events`) referencing `cc_*` names must be updated to the
`call_*` names — unknown names silently filter everything out.

### 6.2 Transfer Events

#### call_transferred / call_transfer_accepted

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `transfer_target` | Option\<String\> | Original transfer target string (e.g. `queue:queue-name?target=skillgroup:tech-support_G`, or the bare number of a route-table hand-off). `None` when the target is unavailable (e.g. SIP REFER Replaces takeover). |
| `transfer_target_type` | Option\<String\> | Resolved target kind: `queue` \| `ivr` \| `route_point` \| `voicemail` \| `conference` \| `bridge` \| `sip`. Omitted when unknown. |
| `transfer_source` | Option\<Object\> | Transfer-flow origin. Carried explicitly on `call_transferred` (the origin at completion time); **all other call_* events receive it via the flat context** (present throughout once the flow started) — see §4 transfer_source. |
| *+ctx* | | Flat context fields |

`transfer_source` nested fields (all optional):

| Field | Type | Description |
|-------|------|-------------|
| `source_type` | String | `ivr` (transfer out of a running IVR flow) \| `queue` (transfer by a queue-served agent) \| `agent` (transfer attributed to a known agent leg). Only these three values are produced today. |
| `name` | Option\<String\> | Source IVR name (e.g. `main-ivr`) or queue name (e.g. `sales`); unused on the `agent` branch (see `agent_name`) |
| `ivr_node_id` | Option\<String\> | IVR node the call was at when transferred |
| `agent_id` | Option\<String\> | Agent that initiated the transfer, when known |
| `agent_name` | Option\<String\> | Display name of the transferring agent — present only when `agent_id` came from the CC-hook resolution (id and name are published as a pair); fallback-derived ids (leg endpoint / connected callee) carry no name |

Example — blind transfer from an IVR node into a queue:

```json
{
  "event_type": "call_transferred",
  "call_id": "a1b2c3",
  "transfer_target": "queue:sales",
  "transfer_target_type": "queue",
  "transfer_source": {
    "source_type": "ivr",
    "name": "main-ivr",
    "ivr_node_id": "menu-2"
  }
}
```

Example — transfer initiated directly by an agent (no IVR/queue context):

```json
{
  "event_type": "call_transferred",
  "call_id": "a1b2c3",
  "transfer_target": "sip:1003@rustpbx.com",
  "transfer_target_type": "sip",
  "transfer_source": {
    "source_type": "agent",
    "agent_id": "1002",
    "agent_name": "Bob"
  }
}
```

Notes:

- Blind transfers to in-session application targets (`queue:` / `ivr:` /
  `toivr:` / `voicemail:` / `conference:`) emit `call_transferred` when the
  hand-off completes; SIP-URI targets emit on dial/REFER success.
- A blind transfer to a **bare number** that the route table maps to a queue
  or application starts that flow in-session (target type `queue` / `ivr`,
  original number kept in `transfer_target`). Gated by
  `proxy.route_originated_calls` for both CTI/API transfers and phone REFERs.
- CC consult completion (`/consult/{tid}/complete`) attributes its
  `call_transferred` to the initiating agent the same way
  (`transfer_source.source_type = "agent"`).
- The REFER target leg created by a blind transfer never emits a
  `call_created` of its own, but it inherits the transferring agent's
  `agent_id` / `agent_name`, so its later events (`call_answered`,
  `call_hangup`, ...) keep the agent context.

#### call_transfer_failed

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `sip_status` | Option\<u16\> | SIP status code |
| `reason` | Option\<String\> | Failure reason |
| `transfer_target` | Option\<String\> | Original transfer target string (see above) |
| `transfer_target_type` | Option\<String\> | Resolved target kind (see above) |
| *+ctx* | | Flat context fields |

#### consult_switched

Dispatch: broadcast

Emitted when the talking party flips between customer and consult target
during an owner-anchored consultative transfer.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `transfer_id` | String | Transfer transaction ID |
| `talking_to` | String | Current talking party: `customer` \| `consult` |
| *+ctx* | | Flat context fields |

#### conference_auth_result

Dispatch: broadcast

Customer's DTMF response to the conference-authorization IVR
(`conference_auth` flow).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `transfer_id` | String | Transfer transaction ID |
| `result` | String | `authorized` \| `denied` \| `timeout` |
| *+ctx* | | Flat context fields |

### 6.3 Media Events

#### media_hold_started / media_hold_stopped

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| *+ctx* | | Flat context fields |

> `media_stream_started` / `media_stream_stopped` were removed together with
> the `media.stream_start` / `media.inject_start` commands. Real-time
> bidirectional PCM now uses `call.transfer` → a `voip_bridge:` WebSocket
> endpoint (inbound and outbound calls); these events no longer exist.

#### media_ringback_passthrough_started

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `source` | String | Source leg call_id |
| `target` | String | Target leg call_id |

> Only the `started` event exists; no `stopped` event is emitted when the
> ringback pass-through ends (no such definition in code).

#### media_play_started / media_play_finished

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `leg_id` | Option\<String\> | Target leg |
| `track_id` | String | Playback track ID |
| `interrupted` | bool | `media_play_finished` only: whether interrupted by DTMF |
| *+ctx* | | Flat context fields |

#### dtmf

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `digit` | String | DTMF digit (`0`-`9`, `*`, `#`) |
| `leg_id` | Option\<String\> | Leg that generated the DTMF |
| `extra` | Option\<Object\> | Extra data (extension field, defaults to `null`) |
| *+ctx* | | Flat context fields |

#### dtmf_collected / dtmf_collection_timeout

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `leg_id` | String | Leg that provided the digits |
| `digits` | String | `dtmf_collected` only: collected digit string |
| *+ctx* | | Flat context fields |

---

### 6.4 Recording Events

#### record_started / record_paused / record_resumed

Dispatch: call_owner

> Trigger: Via `RecordStart` / `RecordPause` / `RecordResume` / `RecordStop` RWI commands. **Not automatic** — recording does not start automatically when a call is answered. There is no `record_failed` event — start/stop failures are returned as command errors.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `unique_id` | Option\<String\> | Recording unique identifier (UUID v4, `record_started` only; identical to the id later carried by `record_stopped` / `recording_metadata_available`, for reconciliation) |
| *+ctx* | | Flat context fields |

#### record_stopped (Enhanced)

Dispatch: call_owner

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `duration_secs` | Option\<u64\> | Recording duration in seconds |
| `filename` | Option\<String\> | Recording filename |
| `unique_id` | Option\<String\> | Recording unique identifier (UUID v4, **generated per recording segment**, not the `call_id`; identical across `record_started` / `recording_metadata_available` for the same recording) |
| `file_size` | Option\<u64\> | File size in bytes |
| `download_url` | Option\<String\> | Download URL |
| `caller_name` | Option\<String\> | Calling party number |
| `callee_name` | Option\<String\> | Dialed number |
| `called_phone` | Option\<String\> | Actual called number |
| `call_type` | Option\<String\> | `inbound`/`outbound`/`internal`/`consult` |
| `agent_id` | Option\<String\> | Agent ID |
| `agent_name` | Option\<String\> | Agent name |
| `call_start_time` | Option\<String\> | Call start timestamp (ISO 8601) |
| `call_end_time` | Option\<String\> | Call end timestamp |
| `upload_time` | Option\<String\> | Upload completion timestamp |
| `switch_flag` | Option\<String\> | Site identifier (e.g., `ks`, `bj`) |

> Note: `record_stopped` does not carry full typed flat context; CallMetaStore
> enrichment still injects `session_id` (and other missing keys). Former field
> `root_call_id` was removed.
>
> **Version compatibility**: in ≤ 0.5.0 `unique_id` was (incorrectly) filled
> with the `call_id`; since 0.5.1 `unique_id` is a **UUID generated per
> recording segment** (consistent across `record_started` /
> `recording_metadata_available`, for reconciliation). Consumers that used to
> correlate via `unique_id == call_id` must use the `call_id` field instead.

```json
{
  "rwi": "1.0",
  "record_stopped": {
    "call_id": "call-abc",
    "duration_secs": 51,
    "filename": "uuid_2026-05-14_08-11-49.mp3",
    "unique_id": "0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1",
    "file_size": 149517,
    "download_url": "https://storage.example.com/rec.mp3",
    "caller_name": "330909",
    "callee_name": "9242000001",
    "called_phone": "018659727661",
    "call_type": "outbound",
    "agent_id": "451447",
    "agent_name": "luoxiaofeng90_v",
    "call_start_time": "2026-05-14T08:11:35Z",
    "call_end_time": "2026-05-14T08:12:26Z",
    "upload_time": "2026-05-14T16:14:46Z",
    "switch_flag": "ks",
    "session_id": "call-root-42"
  }
}
```

#### recording_metadata_available

Dispatch: call_owner

Triggered when the recording file upload completes, containing full metadata.

> **Segmented recording**: each recording segment of a call (IVR slice, agent
> slice, …) emits **its own** event once uploaded — `filename` /
> `download_url` / `file_size` describe that segment only, and `extra`
> carries `seq` (per-call recording counter), `label` (agent id or IVR name),
> `segment_type`, `segment_id`, `started_at` / `ended_at` next to the
> call-level metadata. Each segment notifies independently — there is no call-level summary event (see the notification contract below).
>
> **`full` flag**: every `recording_metadata_available` payload carries a
> boolean `metadata.full` — `false` on per-segment (file) events; `true` only
> on the whole-call SipFlow artifact event (when the call has no local
> segment files).
>
> **Notification contract (breaking change)**: each call receives exactly one
> completion notification per recording artifact — a segmented call (e.g. an
> IVR slice + an agent slice) emits one event per slice with no call-level
> aggregate, and `record_end` has been removed. Consumers needing a per-call
> rollup can read `recording_segments` from the CDR, which remains a native
> JSON array, unchanged.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `metadata` | RecordingMetadata | Recording metadata (see below) |

**RecordingMetadata fields** (typed fields + `extra` pass-through bag):

| Field | Type | Description |
|-------|------|-------------|
| `unique_id` | Option\<String\> | Recording unique identifier (UUID v4, the `uniqId` acceptance field; identical to the id carried by the segment's `record_started` / `record_stopped`) |
| `full` | bool | `true` on the call-level aggregate event (all segments uploaded); `false` on per-segment events. Defaults to `false` when absent (tolerant deserialization) |
| `filename` | String | Recording filename |
| `file_size` | u64 | File size in bytes |
| `download_url` | Option\<String\> | Download URL |
| `caller_name` / `callee_name` | Option\<String\> | Caller / callee numbers |
| `call_type` | String | Call type |
| `call_start_time` / `call_end_time` / `upload_time` | Option\<String\> | Call start / end / upload time |
| *(any other key)* | String | `extra` pass-through bag (`#[serde(flatten)]`): flat string keys written by addons (`agent_id`, `queue_id`, `tenant_id`, `switch_flag`, ...) are forwarded verbatim; the core does not name them |

> Note: `unique_id` is a typed field; each per-segment upload event carries
> that segment's own id. Business fields like `agent_id` depend on the addon
> writing them into `extra`.

> `agent_id` / `agent_name` are populated from the session extensions when the
> call was routed to a CC agent (`agent_id` is the canonical agent id resolved
> via endpoint → primary_endpoint → agent_id; `agent_name` is the agent display
> name). For calls without CC agent involvement they are absent.

RWI WebSocket frame (flat payload, `event_type` injected by the gateway):

```json
{
  "event_type": "recording_metadata_available",
  "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
  "metadata": {
    "filename": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
    "file_size": 153344,
    "unique_id": "0e1c8a52-6f1e-4c8d-9a52-6ff5b0f5f9b1",
    "download_url": "./config/recorders/20260910/0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
    "caller_name": "330909",
    "callee_name": "1001",
    "call_type": "inbound",
    "call_start_time": "2026-09-10T08:54:01.155781+00:00",
    "call_end_time": "2026-09-10T08:54:48.155781+00:00",
    "upload_time": "2026-09-10T08:54:18.157941+00:00",
    "full": false,
    "segment_id": "9c1f02ab",
    "queue_id": "support",
    "label": "1001",
    "agent_name": "Agent 1001",
    "agent_id": "1001",
    "started_at": "2026-09-10T08:54:18.155781+00:00",
    "segment_type": "agent",
    "seq": "2",
    "ended_at": "2026-09-10T08:54:46.155781+00:00"
  }
}
```

Webhook delivery wraps the same payload in an envelope (`webhook.rs`: `rwi` /
`event_id` idempotency key / `timestamp` / nested `event`, which carries no
`event_type` key):

```json
{
  "rwi": "1.0",
  "event_id": "6b1f0a44-2f0e-4a3e-8e5d-9c7b1d2e3f45",
  "timestamp": "2026-09-10T16:54:18.312004+08:00",
  "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
  "event_type": "recording_metadata_available",
  "event": {
    "call_id": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40",
    "metadata": {
      "filename": "0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
      "file_size": 153344,
      "download_url": "./config/recorders/20260910/0b7e6f4c-5b58-4a1e-9d2f-c3a8b19e7d40_02_1001.wav",
      "caller_name": "330909",
      "callee_name": "1001",
      "call_type": "inbound",
      "call_start_time": "2026-09-10T08:54:01.155781+00:00",
      "call_end_time": "2026-09-10T08:54:48.155781+00:00",
      "upload_time": "2026-09-10T08:54:18.157941+00:00",
      "full": false,
      "segment_id": "9c1f02ab",
      "queue_id": "support",
      "label": "1001",
      "agent_name": "Agent 1001",
      "agent_id": "1001",
      "started_at": "2026-09-10T08:54:18.155781+00:00",
      "segment_type": "agent",
      "seq": "2",
      "ended_at": "2026-09-10T08:54:46.155781+00:00"
    }
  }
}
```

> The examples above are the actual serialized output of the agent segment
> (`cargo test segment_metadata_wire_shape -- --nocapture`): the seq inside
> `filename` is zero-padded to two digits (`_02_`); every `extra` value is a
> string (`seq` serializes as `"2"`); `extra` key order is unspecified
> (HashMap); typed fields that are `None` are omitted entirely (e.g. no
> `caller_name`/`callee_name` when the CDR carries no SIP parties).
> `download_url`: `type=local` yields the archive path
> (`{path}/{YYYYMMDD}/{filename}`); `type=http`/`s3` yield the upload /
> preconstructed URL. Addon pass-through keys (wholesale `switch_flag`, …)
> are appended verbatim; there is no typed `unique_id` field. Without
> segmented recording (whole-call recording / SipFlow) the event keeps its
> legacy single-event shape and `metadata` carries no `seq` / `label` /
> `segment_*` keys — only the typed `full: true` marker (call-level
> aggregate).
>
> **CDR-only keys never enter the event payload**: `trace` (console
> timeline), `recording_segments` (full segment array), `media_quality`
> (RTP quality stats), `self_ip` (node IP — the gateway injects `node_ip`
> at the event level instead), and `session_id` (duplicated by the
> event-level `session_id` context field) stay in the CDR `metadata` for
> the console only; the `metadata` pass-through bag strips them. The
> `recording_segments` key on the aggregate event is unaffected (kept as
> the aggregate-event discriminator).

#### record_end (removed)

> **⚠️ Breaking change (recording notification de-duplication)**: `record_end` is no longer emitted. Each call now receives exactly **one `recording_metadata_available` per recording artifact** (one per segmented file; one for the whole-call SipFlow artifact). The former call-level aggregate on segmented calls and the `record_end` summary have been removed. Consumers needing a per-call rollup should aggregate segment events by `call_id`, or read `recording_segments` from the CDR. Historical field reference:
>
> | Field | Type | Description |
> |-------|------|-------------|
> | `call_id` | String | Call identifier |
> | `url` | Option\<String\> | Upload URL (if uploaded), local file path (no upload), or SipFlow media file URL |
> | `duration_secs` | u64 | Recording duration (seconds) |
> | `file_size` | u64 | File size (bytes) |

---

### 6.5 IVR Events

All IVR events carry flat context fields.

#### ivr_node_entered

Dispatch: fan_out_to_context

Call enters an IVR node (menu, prompt, etc.).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `node_id` | String | Node ID |
| `node_name` | String | Node name |
| `node_type` | String | Node type (`menu`, `prompt`, `transfer`, etc.) |
| `app_id` | String | IVR application ID |
| `entry_time` | String | Entry timestamp (ISO 8601) |
| `caller_name` | Option\<String\> | Calling party number |
| `callee_name` | Option\<String\> | Dialed number |
| `routing_target` | Option\<String\> | Routing target |
| `previous_node_id` | Option\<String\> | Previous node ID |
| *+ctx* | | Flat context fields |

#### ivr_node_exited

Dispatch: fan_out_to_context

Call exits an IVR node.

> **Also emitted on session termination**: when the sip_session is terminated mid-flow (caller hangup, system cancel, etc.), the built-in (tree-mode) IVR emits this event to record the node the caller was on. In that case `hangup_reason` is populated (e.g. `cancelled`, `remote_hangup`, `hangup`, `error`) and `call_result` is `"hangup"`.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `node_id` | String | Node ID |
| `node_name` | String | Node name |
| `result_value` | Option\<String\> | User DTMF or branch result |
| `duration_ms` | u32 | Node dwell time in milliseconds |
| `exit_time` | String | Exit timestamp |
| `next_node_id` | Option\<String\> | Next node ID (populated on Menu jumps; empty on terminal nodes) |
| `hangup_reason` | Option\<String\> | Hangup reason (on session termination: `cancelled`/`remote_hangup`/`hangup`, etc.) |
| `call_result` | Option\<String\> | Call result |
| `end` | Option\<bool\> | **End marker**: `true` when this node's action terminated the flow (hangup/transfer/jump/exit) or the session terminated on it; omitted when the flow continues |
| *+ctx* | | Flat context fields |


#### ivr_flow_completed

Dispatch: fan_out_to_context

IVR flow completes (terminal action executed: Transfer, Queue, Voicemail, Hangup).

> **Also emitted on session termination**: when the built-in (tree-mode) IVR is terminated mid-flow by the sip_session (caller hangup `remote_hangup`, system cancel `cancelled`, etc.), it is emitted with `final_result` set to the termination reason and `total_nodes_traversed` populated. `final_result` values: `transferred`, `queue`, `voicemail`, `hangup`, `abandoned`, `cancelled`, `remote_hangup`, `error`, etc.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `app_id` | String | IVR application ID |
| `total_nodes_traversed` | u32 | Total nodes traversed |
| `total_duration_ms` | u32 | Total IVR duration in milliseconds |
| `final_result` | String | Final result (`transferred`, `voicemail`, `abandoned`, `cancelled`, `remote_hangup`, etc.) |
| `completion_time` | String | Completion timestamp |
| `final_routing_target` | Option\<String\> | Final routing target |
| `end` | bool | Always `true` — this event IS the flow's end marker, so consumers can filter uniformly on `end` across IVR events |
| *+ctx* | | Flat context fields |

```json
{
  "rwi": "1.0",
  "ivr_flow_completed": {
    "call_id": "call-abc",
    "app_id": "ivr-sales",
    "total_nodes_traversed": 3,
    "total_duration_ms": 15200,
    "final_result": "transferred",
    "completion_time": "2026-05-14T17:55:00Z",
    "final_routing_target": "queue:support",
    "caller": "13800138000",
    "direction": "inbound"
  }
}
```

#### ivr_step_trace

Dispatch: fan_out_to_context

Step-mode IVR trace event. Emitted on each provider round-trip or action execution completion.

> **Session-end entry (`session_end`)**: when the IVR session ends (including caller hangup `RemoteHangup` and system cancel `Cancelled`), an extra trace entry with `trigger.type="session_end"` is emitted. `action_type`/`step_id`/`step_name` record the last executed node, and `end_reason`/`end_detail` describe how the whole session ended. The external provider `/end` webhook is called on **every session termination — including caller hangup (`user_hangup`)**; only a system cancellation (`Cancelled`, shutdown) skips the POST, avoiding a restart storm against providers (the local trace event is always emitted).
>
> **next / end protocol (per-node execution markers)**: each step event answers "which node ran, where does the flow go next / did it end":
> - A successor node exists → the event carries `next_node_id`/`next_step_id` (identical values in step mode — the successor's `step_id`; events are emitted once the successor resolves, so the pointer is always present);
> - No successor (hangup/jump terminal node) → the step event carries `end: true`;
> - Caller hangup mid-flow → the last step's trigger is rewritten to `user_hangup` and carries `end: true`; the following `session_end` entry carries `end: true` as well.
>
> **Single completion event**: each step — including waiting steps (playback, digit collection, transfer awaiting result) — emits exactly **one** trace entry upon completion. The `trigger` keeps the step's original trigger source (e.g. `phone_collected`, `dtmf`) with its detail; a non-null `step_end_time` marks completion. No intermediate or duplicate events are emitted.
>
> **Exactly-once lifecycle contract**: within one logical IVR flow (including voip_bridge round-trips, queue returns, and JumpIvr jumps), `trigger.type="session_start"` and `trigger.type="session_end"` each appear **exactly once**:
> - `session_start` only on the first node's trace entry at the flow's true first entry;
> - resumable hand-offs (voip_bridge, queue return, JumpIvr) do **not** trigger `session_end` (the flow has not ended);
> - the hand-off reason travels on the **hand-off node's own completion entry** instead: its `end_reason` is `transfer` / `transfer_to_queue` / `transfer_to_ivr` and `end_detail` carries the hand-off target (e.g. `toivr:39230?...`). Consumers can thus tell "the IVR segment ended because it jumped" apart from the final outcome — the terminal reason remains the flow's single `session_end`;
> - if the caller hangs up, the RTP watchdog fires, or the successor fails to start while the flow is suspended, the proxy synthesizes the single compensating `session_end` (`user_hangup` on caller hangup, `timeout` on RTP inactivity, `hangup` on system teardown, `error` on start failure; node context from the bridge trace context);
> - when the flow resumes after suspension, the resumed first node carries a `resume` trigger (no buffered digits) or `dtmf` (buffered digits) — never a second `session_start`.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `session_id` | String | Session ID |
| `caller` | String | Caller |
| `callee` | String | Callee |
| `step_index` | u32 | Step index: incremented on every provider `/step` round-trip (first node is 1); terminal actions (Transfer/Hangup/Exit) and record-control steps increment once more before recording. Proxy-derived entries (bridge DTMF) carry the same value via `_rst_step_index`; 0 when there is no node context |
| `trigger` | Object | Structured trigger info for this step, see below |
| `action_type` | String | Action type (e.g., `Transfer`, `Prompt`, `DtmfMenu`) |
| `action_json` | Option\<String\> | Action details JSON |
| `duration_ms` | u64 | Step execution duration (ms), always present |
| `error` | Option\<String\> | Error message |
| `step_id` | Option\<String\> | Current node ID, returned by provider via ActionNode.step_id |
| `step_name` | Option\<String\> | Current node name, returned by provider via ActionNode.step_name |
| `step_start_time` | Option\<String\> | Current step start time (ISO UTC), always present. Regular steps are stamped by the executor when the action is dispatched (forwarded via the bridge URI's `_rst_step_start_time`); derived entries (bridge DTMF, `session_end`, …) fall back to a single clock capture at emission (serving as both start and end) so `step_end_time >= step_start_time` always holds |
| `step_end_time` | Option\<String\> | Current step end time (ISO UTC), always present — it marks step completion (i.e. the event has been emitted) |
| `extra` | Option\<JSON Object\> | Transparent passthrough data from provider. Provider returns the complete object in ActionNode.extra each time; RustPBX stores and outputs it as-is |
| `sip_headers` | Option\<Map\<String, String\>\> | Whitelisted SIP headers of the call |
| `end_reason` | Option\<String\> | Present on two entry kinds only: ① the `session_end` entry — the flow's final end reason (`normal`, `transfer`, `transfer_to_queue`, `hangup`, `user_hangup`, `timeout`, `error`, etc.); ② the terminal step entry of a resumable hand-off (bridge/queue with return_app, JumpIvr) — `transfer` / `transfer_to_queue` / `transfer_to_ivr` with `end_detail` carrying the hand-off target (that hand-off produces no `session_end`, see the exactly-once contract above) |
| `end_detail` | Option\<String\> | Companion detail for `end_reason` (e.g. transfer target, error message) |
| `next_node_id` | Option\<String\> | The successor node's `step_id` — always present while the flow continues (events are emitted once the successor resolves); omitted on terminal steps and `session_end` entries |
| `next_step_id` | Option\<String\> | The successor node's `step_id` — identical to `next_node_id` in step mode; both names are emitted so consumers can key on either |
| `end` | Option\<bool\> | **End marker**: `true` marks the flow's last observable step — a terminal action (hangup/transfer/jump/exit), the `session_end` entry, or a step cut short by caller hangup / cancellation / error. Resumable hand-offs (queue/bridge with return_app, JumpIvr resume) carry no `end`; the flow continues in the successor via the `resume` trigger |

> **`trigger` field**:
>
> Describes what caused the current step to execute, as an object:
>
> ```json
> { "type": "dtmf", "detail": { "digit": "2" } }
> ```
>
> | Sub-field | Type | Description |
> |-----------|------|-------------|
> | `type` | String | Trigger source type: `session_start`, `session_end`, `resume`, `dtmf`, `dtmf_menu`, `dtmf_menu_timeout`, `audio_complete`, `action_execute`, `chained`, `api_response`, `phone_collected`, `recording_complete`, `input_voice`, `error`, `dtmf_menu_invalid`, `unknown`. `resume` marks a flow resuming from a bridge/queue/JumpIvr suspension without buffered digits |
> | `detail` | Option\<JSON Object\> | Structured trigger detail, omitted when none. Common values: DTMF → `{"digit":"2"}`; API response → `{"status":200}`; phone collection → `{"number":"13800138000"}` |
>
> **Timing fields**:
> - `step_start_time` — when the current step started (previous step end or session start)
> - `step_end_time` — when the step ended; present on every entry (completion marker)
>
> **Duration fields**:
> - `duration_ms` — step execution duration (ms), always present, includes provider round-trip and action execution time

---

### 6.6 Queue / ACD Events

> **Event origin**: Queue-related events come in two families, produced by different subsystems and may co-occur:
> - **`queue_*` (queue lifecycle)**: produced by the Queue app (`src/call/app/queue.rs`, via `gw.broadcast`). Covers the generic lifecycle: join, ringing, connected, abandon, timeout, fallback. (The former ACD-engine `queue_*` bridge was removed — it never fired in production.)
> - **`skill_group_*` (skill-group scheduling decisions + full analytics signals)**: produced **exclusively** by the CC addon's ACD adapter (`src/addons/cc/agent_registry_adapter.rs`) when the queue asks the ACD for an agent. Fires only when the CC addon is active and skill routing is used.
>
> Typical event sequence for a skill-group-routed call (with a no-answer retry round):
> ```
> queue_joined
> → skill_group_call_joined (reason=immediate|waited)     ← full-fidelity join signal (one per queue round)
> → skill_group_candidates_found → skill_group_agent_assigned (attempt=1)
> → queue_agent_offered → queue_agent_no_answer ↔ skill_group_agent_no_answer (attempt=1)
> → skill_group_call_joined (reason=immediate)            ← requeue round joins again
> → skill_group_candidates_found → skill_group_agent_assigned (attempt=2)
> → queue_agent_offered → queue_agent_connected ↔ skill_group_agent_connected (attempt=2)
> → queue_left{connected} ↔ skill_group_call_left{connected}
> ```
>
> **Dequeue semantics (Option-A contract)**: `queue_left` is a TERMINAL event — it fires
> only when the call finally leaves the queue (connected / abandoned / timeout / fallback /
> overflow), never at assignment or ring time. The assignment signal is
> `skill_group_agent_assigned` (carrying the `attempt` round).
>
> **Downstream analytics migration**: the `skill_group_*` family fully covers the `queue_*`
> analytics surface; the e2e parity contract (`RwiTimeline::assert_skill_group_parity`)
> guarantees the two families never diverge. Mapping:
>
> | queue_* | skill_group_* replacement | Notes |
> |---|---|---|
> | queue_joined | skill_group_call_joined | Full join count (one per queue round, requeue rounds re-announce; instant assigns included; `call_queued` alone undercounts) |
> | queue_position_changed | skill_group_position_changed | (the former has no producer anymore) |
> | queue_agent_offered | skill_group_agent_assigned + attempt | Assignment round |
> | queue_agent_no_answer / rejected | skill_group_agent_no_answer / rejected | Same attempt, same leg |
> | queue_agent_connected | skill_group_agent_connected | attempt + wait_secs (SLA) |
> | queue_left{connected} | skill_group_call_left{connected} | Full group history + queue_depth |
> | queue_left{abandoned} | skill_group_call_abandoned | waited_secs |
> | queue_left{timeout/fallback} | skill_group_service_unavailable | fallback_action |
>
> `skill_group_call_abandoned` fires when the caller hangs up while still queued; `skill_group_service_unavailable` fires on queue timeout or fallback. Both are reported by the Queue app through the `AgentRegistry` lifecycle hooks (`notify_call_abandoned` / `notify_call_timeout` / `notify_call_fallback`), which the CC adapter maps to the RWI events.

All queue events carry flat context fields.

> **session_id correlation (since 2026-08)**: all call-scoped events
> (`queue_*` / `skill_group_*` / `call_*`) are enriched from
> CallMetaStore with a top-level `session_id` — the root logical-call id
> (first INVITE Call-ID; stable across transfer / dispatch / consult).
> `call_id` is the current leg and changes for transfer children.
> Former typed field `root_call_id` was removed. See
> [session_id_correlation.md](./session_id_correlation.md).

#### queue_joined

Dispatch: call_owner / broadcast

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| *+ctx* | | Flat context fields |

#### queue_position_changed

Dispatch: broadcast (relayed by the CC ACD bridge; the core Queue app does not emit it separately)

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `position` | usize | Current queue position |
| *+ctx* | | Flat context fields |

#### queue_agent_offered / queue_agent_connected

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `agent_id` | String | Agent ID |
| *+ctx* | | Flat context fields |

#### queue_left

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `reason` | Option\<String\> | Leave reason - see the table below |
| *+ctx* | | Flat context fields |

**`reason` values (one per emitting site in the code, revised 2026-12-29)**

| `reason` | Meaning | Caller abandonment? | Skill-group event | Pinned by |
|---|---|---|---|---|
| `connected` | An agent answered; the call leaves the queue | No | `skill_group_call_left{connected}` | `an_answered_queue_call_reports_no_abandonment` (cc e2e) |
| `abandoned` | The caller hung up before connecting (including a hangup racing a command error, and the unavailable decision before a busy / no-answer / timeout fallback) | **Yes** (abandon counter +1) | `skill_group_call_abandoned` | `caller_hangup_before_first_poll_emits_paired_abandoned_terminal`, `caller_hangup_right_after_the_queue_answers_closes_the_entry_exactly_once` (cc e2e), `test_fallback_transfer_records_the_abandonment_exactly_once` |
| `overflow` | Sequential overflow stage change: leaves the current stage and queues into the next one - **not** a terminal | No | `skill_group_call_queued` (new group) | `test_sequential_overflow_switches_stage` |
| `error` | The queue app exited with a bare error and NO recorded caller hangup (session command channel full or closed, system fault); pairs the join, the entry stays open | No | none | `command_channel_full_without_caller_hangup_cleans_up_without_abandoning`, `session_death_without_caller_hangup_cleans_up_without_abandoning` |
| `cancelled` | A system cancel with no recorded caller hangup (node shutdown, session drop, a server-side stop to re-route the call) | No | none | `system_cancel_without_caller_hangup_pairs_the_join_without_abandoning` |

> **Exactly-once contract**: every TERMINAL `queue_left` of one queue entry (one
> `queue_joined`) is produced exactly once. The queue app's own exit and the
> session-side completion (a caller hangup that arrives after the app was
> already gone) share one atomic entry marker, so neither order duplicates
> (`the_apps_own_exit_does_not_emit_after_the_session_completed_the_entry`,
> `on_exit_twice_emits_the_abandoned_terminal_once`). A call may therefore carry
> TWO `queue_left` events: `error` first (the app died, join paired), then
> `abandoned` once the caller hangs up
> (`caller_hangup_after_a_bare_error_exit_completes_the_abandoned_pair_once`).
> Consumers distinguish by `reason` or dedupe terminals, and must accept
> `error` / `cancelled` as legal values.
>
> **Business time**: the `abandoned` `queue_left` and `skill_group_call_abandoned`
> are stamped with the caller's hangup instant (recorded by the session and
> carried along with the exit cause), not the emission time - never later than
> the root `call_hangup`, whatever the arrival order
> (`abandoned_terminals_carry_the_recorded_hangup_time_not_the_emission_time`;
> asserted every round by the cc e2e).

#### queue_wait_timeout

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| *+ctx* | | Flat context fields |

> Voicemail redirection after wait-timeout has no dedicated event — it is
> expressed as `queue_fallback_executed` with `action = "voicemail"`. The
> `queue_voicemail_redirected` event listed in earlier revisions of this
> document does not exist.

#### queue_candidates_found

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `candidates` | Vec\<String\> | Candidate agent list |
| *+ctx* | | Flat context fields |

#### queue_agent_offered

Dispatch: broadcast

> Formerly emitted as `queue_agent_ringing` by the ACD bridge; the duplicate
> name was consolidated — one agent ring is always reported as
> `queue_agent_offered` regardless of the driver (built-in queue app or ACD
> engine).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `agent_id` | String | Agent ID |
| *+ctx* | | Flat context fields |

#### queue_agent_no_answer / queue_agent_rejected

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `agent_id` | String | Agent ID |
| `attempt` | u32 | Attempt number |
| `leg_id` | Option\<String\> | Session leg of the failed dial — carried by the built-in queue app for both events; the ACD-bridge path omits it |
| *+ctx* | | Flat context fields |

#### queue_fallback_executed

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `queue_id` | String | Queue ID |
| `action` | String | Fallback action executed |
| `reason` | String | Reason |
| *+ctx* | | Flat context fields |

#### queue_alert

Dispatch: broadcast (no call_id)

| Field | Type | Description |
|-------|------|-------------|
| `queue_id` | String | Queue ID |
| `alert_type` | String | Alert type |
| `message` | String | Alert message |

#### skill_group_candidates_found

Dispatch: broadcast

Emitted when the ACD scheduler finds candidate agents for a skill group.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | Option\<String\> | Skill group ID (`Some` for the explicit `skill-group:{id}` path; `None` for autonomous skill routing) |
| `candidates` | Vec\<String\> | Candidate agent ID list |
| *+ctx* | | Flat context fields |

#### skill_group_agent_assigned

Dispatch: broadcast

Emitted when the ACD scheduler decides to assign an agent to the call. This fires
for an ACD `Assign` decision **and** for the strategy-picked first agent when no
inline ACD policy is configured ("first agent selected by the strategy").

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | Option\<String\> | Skill group ID |
| `agent_id` | String | Assigned agent ID |
| `dispatch_reason` | String | `regular` / `forced_available` / `overflow` |
| `attempt` | u32 | **Assignment round** (1-based): increments on re-assignments after a no-answer retry or an overflow stage switch — consumers can tell which attempt this is without counting offers |
| *+ctx* | | Flat context fields |

#### skill_group_call_joined

Dispatch: broadcast

**Full-fidelity join signal**: fires for EVERY queue entry, exactly once per
QUEUE ROUND — the initial join AND every requeue round after a ring terminal
(no-answer / rejected ends the round; the next round's first result-bearing
scheduling activity joins again). Duplicate triggers WITHIN one round (the
overflow NoAgent + AgentAssigned pair) still announce exactly once; instant
assignments included. Queue VOLUME/DEPTH analytics must count this event
(`skill_group_call_queued` only fires for calls that actually waited).
Announced right BEFORE its trigger event (the round's first result-bearing
scheduling activity). Wait-retention polls are the SAME queue stay and do not
re-announce.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `position` | Option\<u32\> | Position at join (waited calls only) |
| `ewt_secs` | Option\<u32\> | Estimated wait seconds at join (waited calls only) |
| `queue_depth` | u32 | Calls waiting in the group at join (local view) |
| `reason` | String | `immediate` (assigned in the same round) / `waited` |

#### skill_group_position_changed

Dispatch: broadcast

Fires when a wait-retention re-resolve finds the position actually MOVED
(unchanged positions do not emit).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `position` | u32 | New 1-based position |
| `queue_depth` | u32 | Current waiting count (local view) |

#### skill_group_agent_no_answer / skill_group_agent_rejected

Dispatch: broadcast

The assigned agent leg timed out without answering (no_answer) or rejected the
call with 486 (rejected). Pairs with `queue_agent_no_answer` /
`queue_agent_rejected`: same `attempt`, same `leg_id`.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `agent_id` | String | The agent that missed / rejected |
| `attempt` | u32 | The assignment round (aligns with `skill_group_agent_assigned.attempt`) |
| `leg_id` | Option\<String\> | Agent leg ID (same leg as the queue-side event) |
| `leg_role` | Option\<String\> | `agent` |

> Note: a 486 can arrive before any 180 — a REJECTED round may have NO
> `queue_agent_offered` (the phone never rang), though the assignment always
> precedes the dial.

#### skill_group_agent_connected

Dispatch: broadcast

The assigned agent ANSWERED — the ring round's success terminal. Pairs with
`queue_agent_connected`.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `agent_id` | String | The answering agent |
| `attempt` | u32 | The round that connected (SLA: which attempt answered) |
| `wait_secs` | u64 | Seconds from join to connect |
| `leg_id` | Option\<String\> | Agent leg ID |
| `leg_role` | Option\<String\> | `agent` |

#### skill_group_call_left

Dispatch: broadcast

**Connected-path terminal**: the connected call left the queue. Pairs with
`queue_left{reason:"connected"}` and carries the full skill-group history.
Abandoned/timeout/fallback paths keep their own events (`skill_group_call_abandoned`
/ `skill_group_service_unavailable`).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `reason` | String | `connected` (the only value today) |
| `wait_secs` | u64 | Seconds from join to connect |
| `queue_depth` | u32 | Waiting count at leave (local view) |
| `skill_groups` | Option\<Vec\<String\>\> | ALL groups queued in (join order) |

#### skill_group_no_agent

Dispatch: broadcast

Emitted when the ACD scheduler cannot provide an agent for the skill group.

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | Option\<String\> | Skill group ID |
| `reason` | String | Reason (`no_candidates` no matching agent / `acd_blocked` blocked by ACD policy / `no_strategy_match` strategy picked none) |
| *+ctx* | | Flat context fields |

#### skill_group_call_queued

Dispatch: broadcast

Emitted when the call enters the skill-group queue because no agent was
immediately available. Fires on an ACD `Wait` decision (with real `position`/
`ewt_secs`) **or**, when no ACD policy is configured, whenever routing finds no
currently available agent (best-effort `position`/`ewt_secs`).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `position` | usize | Queue position |
| `ewt_secs` | u32 | Estimated wait time (seconds) |
| `reason` | String | `no_agent_available` \| `all_busy` \| `skill_mismatch` \| `capacity_full` |
| *+ctx* | | Flat context fields |

#### skill_group_call_abandoned

Dispatch: broadcast

Emitted when the caller hangs up while still waiting in the skill-group queue
(before any agent answered).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `waited_secs` | u64 | Time waited before abandoning |
| `position` | usize | Queue position at abandon |
| *+ctx* | | Flat context fields |

#### skill_group_service_unavailable

Dispatch: broadcast

Emitted when a queued call could not be serviced (queue timeout or fallback).

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `skill_group_id` | String | Skill group ID |
| `reason` | String | `exhausted_retries` \| `no_matching_skill` \| `overflow_chain_end` \| `schedule_off_hours` \| `timeout` |
| `attempts` | u32 | Retry attempts |
| `waited_secs` | u64 | Time waited |
| `fallback_action` | String | Executed fallback action |
| *+ctx* | | Flat context fields |

---

### 6.7 Agent State Events

#### agent_state_changed

Dispatch: broadcast

Agent state machine transition.

| Field | Type | Description |
|-------|------|-------------|
| `agent_id` | String | Agent ID |
| `from_status` | String | Previous status |
| `to_status` | String | New status |
| `call_id` | Option\<String\> | Associated call ID |
| `agent_name` | Option\<String\> | Agent display name |
| `agent_extension` | Option\<String\> | Agent extension number |
| `caller` | Option\<String\> | Caller / directory number |
| `team_id` | Option\<String\> | Team ID |
| `duration_secs` | Option\<u32\> | Duration in previous status |
| `reason_code` | Option\<String\> | Reason code (e.g., `CALL`, `BREAK`, `TRAINING`) |

**Agent status values**:

| Status | Description | Can transition to |
|--------|-------------|-------------------|
| `offline` | Disconnected | `idle`, `away`, `dnd` |
| `idle` | Ready to accept calls | `ringing`, `away`, `dnd`, `offline` |
| `away` | Online but not accepting (break) | `idle`, `dnd`, `offline` |
| `dnd` | Do not disturb (meeting/training) | `idle`, `away`, `offline` |
| `ringing` | Ringing (call_id present) | `busy` (answer), `idle` (no answer) |
| `busy` | On a call (call_id present) | `wrapup` |
| `wrapup` | After-call work | `idle`, `away`, `dnd` |
| `custom:<name>` | Custom status | `idle`, `away`, `dnd`, `offline` |

```json
{
  "rwi": "1.0",
  "agent_state_changed": {
    "agent_id": "agent-001",
    "from_status": "idle",
    "to_status": "busy",
    "call_id": "call-abc",
    "agent_name": "Alice",
    "agent_extension": "8001",
    "caller": "8001",
    "team_id": "sales",
    "duration_secs": 300,
    "reason_code": "CALL"
  }
}
```

#### agent_registered / agent_unregistered

Dispatch: broadcast

Emitted when an agent signs in / out (registry write or SIP registration bridge).

**agent_registered**:

| Field | Type | Description |
|-------|------|-------------|
| `agent_id` | String | Agent ID |
| `agent_name` | Option\<String\> | Agent display name |
| `agent_extension` | Option\<String\> | Bound extension |
| `team_id` | Option\<String\> | Team ID |

**agent_unregistered**:

| Field | Type | Description |
|-------|------|-------------|
| `agent_id` | String | Agent ID |
| `agent_name` | Option\<String\> | Agent display name |
| `reason_code` | Option\<String\> | Logout reason code |

#### presence_state_changed

Dispatch: broadcast

SIP PUBLISH presence state change (emitted on every local PUBLISH).

| Field | Type | Description |
|-------|------|-------------|
| `identity` | String | Presence identity (extension / AOR) |
| `from_status` | String | Previous status |
| `to_status` | String | New status |
| `note` | Option\<String\> | Optional note |
| `agent_id` | Option\<String\> | Associated agent ID, when resolvable |

---

### 6.8 Conference Events

#### conference_created / conference_destroyed

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference room ID |

#### conference_joined / conference_left

Dispatch: call_owner

Emitted when a member dials into (or leaves) a conference room via the
conference application (`conference:` target). Distinct from the
`conference_member_*` family, which is produced by conference control
commands (mute, kick, …).

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `call_id` | String | Member call ID |
| `leg_id` | String | Member leg |

> `conference_left` currently has a type definition but **no emission point**
> (reserved); `conference_joined` is emitted when a member joins.

#### conference_member_joined / conference_member_left / conference_member_muted / conference_member_unmuted

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `call_id` | String | Member call ID |
| *+ctx* | | Flat context fields |

#### conference_ended_by_host

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `host_call_id` | String | Host call ID |
| `removed_call_ids` | Vec\<String\> | Removed member call IDs |
| *+ctx* | | Flat context fields |

#### conference_ended_by_host

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `host_call_id` | String | Host call ID |
| `removed_call_ids` | Vec\<String\> | Removed member call IDs |
| *+ctx* | | Flat context fields |

> No `conference_auto_ended` event exists (earlier revisions of this document
> were incorrect); conference teardown by the host is expressed by this event.

#### conference_error

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `error` | String | Error message |

> The consult flow does not emit `conference_consult_dialing` /
> `conference_consult_connected` (earlier revisions were incorrect); the real
> event is `consult_switched` (§6.2).

#### conference_merge_requested / conference_merged / conference_merge_failed

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call ID (`merge_requested` includes `consultation_call_id`) |
| `conf_id` | String | Conference ID (`merged`/`merge_failed`) |
| `consultation_call_id` | String | `merge_requested` only: consultation call ID |
| `reason` | String | `merge_failed` only: failure reason |
| *+ctx* | | Flat context fields |

#### conference_seat_replace_started / ...succeeded / ...failed

Dispatch: broadcast

| Field | Type | Description |
|-------|------|-------------|
| `conf_id` | String | Conference ID |
| `old_call_id` | String | Old member call ID |
| `new_call_id` | String | New member call ID |
| `reason` | String | `failed` only: failure reason |

**Seat replacement event sequence (success path)**:
1. `conference_seat_replace_started`
2. `conference_member_left` (old member leaves)
3. `conference_member_joined` (new member joins)
4. `conference_seat_replace_succeeded`

> No `conference_seat_replace_rollback_failed` event exists (earlier revisions
> were incorrect); the family has exactly started/succeeded/failed.

---

### 6.9 Supervisor Events

#### supervisor_listen_started / supervisor_whisper_started / supervisor_barge_started / supervisor_takeover_started

| Field | Type | Description |
|-------|------|-------------|
| `supervisor_call_id` | String | Supervisor call ID |
| `target_call_id` | String | Target call ID |

#### supervisor_mode_stopped

| Field | Type | Description |
|-------|------|-------------|
| `supervisor_call_id` | String | Supervisor call ID |
| `target_call_id` | String | Target call ID |

---

### 6.10 SIP Signaling Events

#### sip_message_received / sip_notify_received

| Field | Type | Description |
|-------|------|-------------|
| `call_id` | String | Call identifier |
| `content_type` | String | Content type |
| `body` | String | Message body |
| `event` | String | `sip_notify_received` only: SIP Event header |
| *+ctx* | | Flat context fields |

---

### 6.11 Session System Events

#### realtime_event

Dispatch: broadcast

> Passthrough event stream from a realtime (AI voice) WebSocket bridge. The core is transport-only — tool execution and business logic belong to subscribers. Start the bridge via `call.app_start` (`app_name = "realtime"`); with `hangup_on_disconnect` (default true) an endpoint close hangs the call up.

| Field | Type | Notes |
|-------|------|-------|
| `call_id` | String | Call id |
| `kind` | String | See table |
| `data` | object | Kind-specific payload |
| *+ctx* | | flattened context |

| `kind` | `data` | Notes |
|--------|--------|-------|
| `connected` | `{protocol, sample_rate}` | WS connected, handshake done |
| `session_ready` | `{}` | Endpoint session ready (OpenAI `session.created`) |
| `transcript_delta` | `{text}` | AI speech transcript delta |
| `transcript_final` | `{text}` | Caller speech transcript final |
| `function_call` | `{name, arguments, call_id}` | Model tool call — **passthrough only** |
| `speech_started` / `speech_stopped` | `{}` | Server VAD on caller speech |
| `barge_in` | `{reason:"speech_started"}` | Playout muted + `response.cancel` sent; buffered audio discarded |
| `error` | `{message}` | Endpoint error |
| `disconnected` | `{reason}` | WS closed (`WsClosed`/`WsError`/`Cancelled`) |


> No `call_ownership_changed` event exists (earlier revisions of this document
> were incorrect); call ownership / takeover is expressed through supervisor
> commands and their `supervisor_*_started` events.

#### session.resume / call.resume (command results, not events)

| Field | Type | Description |
|-------|------|-------------|
| `replayed_count` | u64 | Number of replayed cached events |
| `events` | array | Replayed entries (`timestamp` / `call_id` / `event`) |

---

## 7. Event Quick Reference

| Event Type | Dispatch | call_id | Context |
|------------|----------|---------|---------|
| `call_created` | context fan-out for inbound INVITE; owner for originate | yes | own fields; inbound context is `default`; use `session.attach_call` to claim ownership |
| `call_ringing` | owner | yes | +ctx (+`early_media`; one event per provisional response; carries agent_id when an agent is involved — there is no separate `call_early_media` event) |
| `call_answered` | owner | yes | +ctx |
| `call_bridged` | owner | leg_a | — |
| `call_unbridged` | owner | yes | +ctx |
| `call_transferred` | owner | yes | +ctx |
| `call_transfer_accepted` | owner | yes | +ctx |
| `call_transfer_failed` | owner | yes | +ctx |
| `consult_switched` | broadcast | yes | +ctx |
| `conference_auth_result` | broadcast | yes | +ctx |
| `call_hangup` | owner | yes | +ctx (+`duration_secs`) |
| `call_no_answer` | owner | yes | +ctx |
| `call_busy` | owner | yes | +ctx |
| `call_error` | owner; broadcast for pre-session failures | yes | Unified subsystem error (stage/app/code/severity/detail), also written to the CDR trace |
| `call_held` | owner | yes | +ctx |
| `call_unheld` | owner | yes | +ctx |
| `media_hold_started` | owner | yes | +ctx |
| `media_hold_stopped` | owner | yes | +ctx |
| `media_ringback_passthrough_started` | owner | yes | — |
| `media_play_started` | owner | yes | +ctx |
| `media_play_finished` | owner | yes | +ctx |
| `record_started` | owner | yes | +ctx |
| `record_paused` | owner | yes | +ctx |
| `record_resumed` | owner | yes | +ctx |
| `record_stopped` | owner | yes | own fields + enrich |
| `recording_metadata_available` | owner | yes | own fields + enrich (segmented recording: one per segment + one legacy aggregate per call whose extra carries the `recording_segments` JSON string) |
| `transcript_started` | owner | yes | own fields |
| `transcript_segment` | owner | yes | own fields + enrich |
| `transcript_error` | owner | yes | own fields + enrich |
| `transcript_ended` | owner | yes | own fields |
| `dtmf` | owner | yes | +ctx |
| `dtmf_collected` | owner | yes | +ctx |
| `dtmf_collection_timeout` | owner | yes | +ctx |
| `ivr_node_entered` | fan_out | yes | +ctx |
| `ivr_node_exited` | fan_out | yes | +ctx |
| `ivr_flow_completed` | fan_out | yes | +ctx |
| `ivr_step_trace` | fan_out | yes | — |
| `queue_joined` | owner/broadcast | yes | +ctx |
| `queue_position_changed` | — (superseded by skill_group_position_changed) | yes | +ctx |
| `queue_agent_offered` | broadcast | yes | +ctx |
| `queue_agent_connected` | broadcast | yes | +ctx |
| `queue_left` | broadcast | yes | +ctx |
| `queue_wait_timeout` | broadcast | yes | +ctx |
| `realtime_event` | broadcast | yes | +ctx (kind/data passthrough, see 6.11) |
| `queue_candidates_found` | broadcast | yes | +ctx |
| `queue_agent_offered` | broadcast | yes | +ctx |
| `queue_agent_no_answer` | broadcast | yes | +ctx |
| `queue_agent_rejected` | broadcast | yes | +ctx |
| `queue_fallback_executed` | broadcast | yes | +ctx (voicemail redirection is `action = "voicemail"`, no dedicated event) |
| `queue_alert` | broadcast | — | — |
| `skill_group_candidates_found` | broadcast | yes | +ctx |
| `skill_group_agent_assigned` | broadcast | yes | +ctx |
| `skill_group_no_agent` | broadcast | yes | +ctx |
| `skill_group_call_joined` | broadcast | yes | +ctx |
| `skill_group_position_changed` | broadcast | yes | +ctx |
| `skill_group_agent_no_answer` | broadcast | yes | +ctx |
| `skill_group_agent_rejected` | broadcast | yes | +ctx |
| `skill_group_agent_connected` | broadcast | yes | +ctx |
| `skill_group_call_left` | broadcast | yes | +ctx |
| `skill_group_call_queued` | broadcast | yes | +ctx |
| `skill_group_call_abandoned` | broadcast | yes | +ctx |
| `skill_group_service_unavailable` | broadcast | yes | +ctx |
| `agent_state_changed` | broadcast | optional | +ctx |
| `agent_registered` | broadcast | — | — |
| `agent_unregistered` | broadcast | — | — |
| `presence_state_changed` | broadcast | — | — |
| `call_held` | owner | yes | +ctx |
| `call_unheld` | owner | yes | +ctx |
| `conference_created` | broadcast | — | — |
| `conference_joined` | owner | yes | +ctx |
| `conference_left` | — (defined, not emitted) | yes | +ctx |
| `conference_member_joined` | broadcast | yes | +ctx |
| `conference_member_left` | broadcast | yes | +ctx |
| `conference_member_muted` | broadcast | yes | +ctx |
| `conference_member_unmuted` | broadcast | yes | +ctx |
| `conference_destroyed` | broadcast | — | — |
| `conference_ended_by_host` | broadcast | — | +ctx |
| `conference_error` | broadcast | — | — |
| `conference_merge_requested` | broadcast | yes | +ctx |
| `conference_merged` | broadcast | yes | +ctx |
| `conference_merge_failed` | broadcast | yes | +ctx |
| `conference_seat_replace_started` | broadcast | yes | — |
| `conference_seat_replace_succeeded` | broadcast | yes | — |
| `conference_seat_replace_failed` | broadcast | yes | — |
| `supervisor_listen_started` | owner | — | — |
| `supervisor_whisper_started` | owner | — | — |
| `supervisor_barge_started` | owner | — | — |
| `supervisor_takeover_started` | owner | — | — |
| `supervisor_mode_stopped` | owner | — | — |
| `sip_message_received` | owner | yes | +ctx |
| `sip_notify_received` | owner | yes | +ctx |

---

## 8. Developer Examples

### Python Webhook Receiver

```python
from http.server import HTTPServer, BaseHTTPRequestHandler
import json

class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(length))

        event_type = body["event_type"]
        call_id = body["call_id"]

        print(f"[{event_type}] call_id={call_id}")

        if event_type == "recording_metadata_available":
            meta = body["event"]  # same flat payload as the WS event
            print(f"  download: {meta['download_url']}")
            print(f"  file_size: {meta['file_size']}")

        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"status":"ok"}')

HTTPServer(("0.0.0.0", 8080), Handler).serve_forever()
```

### Python WebSocket Real-time Listener

```python
import asyncio, json
from websockets import connect

async def main():
    async with connect(
        "ws://pbx.example.com/rwi/v1",
        additional_headers={"Authorization": "Bearer your-token"},
        subprotocols=["rwi-v1"],
    ) as ws:
        await ws.send(json.dumps({
            "rwi": "1.0",
            "action_id": "sub-001",
            "action": "session.subscribe",
            "params": {"contexts": ["*"]}
        }))

        async for msg in ws:
            payload = json.loads(msg)
            for key, data in payload.items():
                if key == "rwi":
                    continue
                print(f"[{key}] {json.dumps(data, ensure_ascii=False)}")

asyncio.run(main())
```

### JavaScript / Node.js

```javascript
const ws = new WebSocket("ws://pbx.example.com/rwi/v1", "rwi-v1", {
  headers: { Authorization: "Bearer your-token" }
});

ws.onopen = () => {
  ws.send(JSON.stringify({
    rwi: "1.0",
    action_id: "sub-001",
    action: "session.subscribe",
    params: { contexts: ["*"] }
  }));
};

ws.onmessage = (event) => {
  const payload = JSON.parse(event.data);
  for (const [eventType, eventData] of Object.entries(payload)) {
    if (eventType === "rwi") continue;
    console.log(`[${eventType}] call=${eventData.call_id}`, eventData);
  }
};
```

---

## 9. Auxiliary Structures

These structs are used as nested references and are not emitted as standalone events.

### IvrNodeInfo

| Field | Type | Description |
|-------|------|-------------|
| `node_id` | String | Node ID |
| `node_name` | String | Node name |
| `node_type` | String | Node type |
| `routing_target` | Option\<String\> | Routing target |
| `previous_node_id` | Option\<String\> | Previous node ID |
| `next_node_id` | Option\<String\> | Next node ID |
| `duration_ms` | Option\<u32\> | Dwell time |
| `result_value` | Option\<String\> | DTMF/result |

### IvrFlowContext

| Field | Type | Description |
|-------|------|-------------|
| `app_id` | String | IVR application ID |
| `routing_path` | Vec\<String\> | Routing path |
| `service_type` | Option\<String\> | Service type |
| `customer_type` | Option\<String\> | Customer type |

---

**Document version**: v1.0  
**Last updated**: 2026-06-23  
**Source code**: `src/rwi/event.rs`

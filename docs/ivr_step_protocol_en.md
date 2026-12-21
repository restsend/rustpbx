# Step Mode IVR — Build Your Custom Provider

> Use an external HTTP service to control the IVR flow step by step.  
> Call events (DTMF, timeout, audio complete, ...) are POSTed to your URL.  
> You reply with `ActionNode` — what to do next.

---

## 1. Quick Start

```bash
# 1. Start the reference Python provider
python3 examples/unified_ivr_provider.py 8080

# 2. Simulate a call entering the IVR
curl -X POST http://localhost:8080/ivr/step \
  -H "Content-Type: application/json" \
  -d '{"session_id":"call_001","caller":"1001","callee":"2000","event":{"type":"session_start"}}'

# → returns: { "type": "prompt", "file": "sounds/ivr/welcome.wav", ... }

# 3. Simulate a DTMF keypress
curl -X POST http://localhost:8080/ivr/step \
  -H "Content-Type: application/json" \
  -d '{"session_id":"call_001","caller":"1001","callee":"2000","event":{"type":"dtmf","digit":"1"}}'
```

---

## 2. How It Works

```
Call enters IVR
      │
      ▼
POST {url}/start          ──→ your provider (session notification, fire‑and‑forget)
POST {url}  (session_start) ──→ your provider ──→ ActionNode
      │                                               │
      ▼ execute action                                │
 [play prompt]                                         │
      │                                               │
      ▼ audio complete                                 │
POST {url}  (audio_complete) ──→ your provider ────────┘
      │
      ▼
  ... repeat until terminal action (transfer / hangup / queue)
      │
      ▼
POST {url}/end            ──→ your provider (session cleanup, fire‑and‑forget)
```

| Endpoint | Called When | Expects Response? |
|----------|-------------|-------------------|
| `POST {url}` | Every IVR step | ✅ `ActionNode` |
| `POST {url}/start` | Session starts | ❌ fire-and-forget (headers are sent, body is `SessionContext`) |
| `POST {url}/end` | Session ends (any reason) | ❌ fire-and-forget (body: `{"reason": "...", "detail": "..."}` — see §6 End Reason Tags) |
| `POST {url}/fail` | Node execute failure (still in IVR) | ✅ recovery `ActionNode` (see §8) |

---

## 3. Request Format — ProviderContext

```json
{
  "session_id": "call_abc123",
  "caller": "1001",
  "callee": "2000",
  "direction": "inbound",
  "tenant_id": null,
  "ivr_id": "proj_42",
  "variables": {
    "user_phone": "13800138000",
    "api_result": "{\"balance\": 100}"
  },
  "event": {
    "type": "dtmf",
    "digit": "1"
  }
}
```

### ProviderContext fields

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | `string` | Unique per call |
| `caller` | `string` | Calling party number |
| `callee` | `string` | Called party number |
| `direction` | `"inbound"` or `"outbound"` | Call direction |
| `tenant_id` | `string` or `null` | Tenant identifier |
| `ivr_id` | `string` or `null` | IVR project identifier for tracing |
| `variables` | `Map<string, string>` | Session variables (see §Variables) |
| `event` | `ProviderEvent` or `null` | The event that triggered this step |
| `transferred_from` | `string` or `null` | Whether this session was entered via a transfer: `"ivr"` (JumpIvr / IVR-to-IVR jump), `"agent"`, or `"queue"` (queue return-back); `null` for a fresh entry. When `"ivr"`, `variables` also carries `source_ivr` (originating IVR short code) and `source_node` (originating node ID); when `"queue"`, it carries `source_queue` (queue name) |

### ProviderEvent types

| `type` | Extra fields | Triggered When |
|--------|--------------|----------------|
| `session_start` | (none) | Call enters the IVR |
| `dtmf` | `digit: string` | User presses a DTMF key |
| `dtmf_timeout` | (none) | Digit collection timed out with no input |
| `audio_complete` | `interrupted: bool` | Playback finished. `interrupted=true` if DTMF arrived during playback |
| `api_response` | `status: u16`, `body: json` | `api` action returned. `body` is a raw JSON value. |
| `phone_collected` | `number: string` | Phone number input collection complete |
| `recording_complete` | `url: string`, `duration_secs: u64` | Recording/voicemail capture finished |
| `recording_started` | `segment_type: string`, `segment_id: string` | Mid-call `record_start` accepted; ask for next action immediately |
| `recording_stopped` | `reason: string?` | Mid-call `record_stop` accepted; ask for next action immediately |
| `input_voice` | `text: string`, `confidence: f32` | ASR recognition result (confidence 0.0–1.0) |
| `error` | `reason: string` | An execution error occurred, e.g. TTS playback failed (TTS service not configured and edge-cli fallback unavailable) — see §Error Handling |
| `dtmf_menu_invalid` | `digit: string` | Menu mode: user pressed a key not in `entries`, and no `invalid_action` was set |
| `dtmf_menu_timeout` | (none) | Menu mode: no key pressed before timeout, and no `timeout_action` was set |
| `resume` | `resume_from_step_id: string?` | **Continuation**, not a fresh entry: the first request of a resumed flow after a `voip_bridge` ended with no buffered digits. Uses `resume` instead of a second `session_start` (see [Resume Event](#resume-event--continuation-of-a-suspended-flow) below) |

#### Resume Event — continuation of a suspended flow

When a node hands the media to an external service via `voip_bridge` (e.g. a TTS
bridge), the IVR executor suspends. When the bridge closes, rustpbx restarts an
IVR instance to **continue** the same logical flow:

- **Buffered digits exist**: the first request is still `{"type":"dtmf"}` (keys
  the caller pressed while the bridge owned the media).
- **No buffered digits** (prompt finished / remote close / timeout): the first
  request is `{"type":"resume","resume_from_step_id":"…"}`. `resume_from_step_id`
  is the `step_id` of the node the bridge was suspended on; it **may be absent**
  (queue return / JumpIvr carry no bridge context) — consumers must not rely on
  its presence.
- `resume` is **not** a repeated `session_start`: the logical flow's
  `session_start` is emitted exactly once, at its true first entry. On `resume`
  a provider must continue from its stored per-session position — **never**
  restart from the entry node; replaying the menu is precisely the regression
  this event eliminates.
- Stateless-provider fallback signals: the request `variables` also carry
  `ivr_status=resuming` and `ivr_resume_from_step_id=<suspended node>` (the
  latter only for bridge suspensions).
- Compatibility: legacy providers that cannot accept the `resume` type can set
  `resume_event_mode = "session_start"` in the provider config to keep the old
  wire format. If a `resume` request is rejected by the remote (non-2xx / parse
  failure), rustpbx auto-downgrades that `/step` endpoint to `session_start`
  (for the process lifetime) and retries once with `session_start`.

---

## 4. Response — ActionNode

Every response is a JSON object with a `"type"` field. Two categories:

### Terminal Actions (IVR exits after executing)

```json
{ "type": "transfer",       "target": "2001" }
{ "type": "transfer",       "target": "ivr:other_ivr", "params": {"order_id":"123"} }
{ "type": "hangup",         "prompt": null }
{ "type": "queue",          "target": "support" }
{ "type": "voicemail",      "target": "1001" }
{ "type": "play_and_hangup","prompt": "goodbye.wav", "code": 200 }
{ "type": "jump_ivr",       "route_point": "other_ivr", "params": {"key":"val"} }
{ "type": "route_to_agent", "target": "9200", "skill_group_id": "sales" }
{ "type": "voip_bridge",    "create_room_uri": "wss://...", "headers": {...}, "timeout_ms": 30000 }
```

### Non-terminal Actions (execute, wait for next event, then call provider again)

```json
{ "type": "prompt",        "file": "hello.wav",    "interruptible": true }
{ "type": "dtmf_menu",     "greeting": "menu.wav", "entries": {...} }
{ "type": "collect_dtmf",  "min_digits": 1,        "max_digits": 4, "timeout_ms": 5000 }
{ "type": "input_phone",   "prompt": "enter.wav" }
{ "type": "input_voice",   "scene": "order",       "timeout_ms": 8000 }
{ "type": "api",           "url": "https://api.example.com", "method": "POST", "timeout": 10 }
{ "type": "torecord",      "prompt": "leave_msg.wav", "beep": true }
{ "type": "record_start",  "segment_type": "ivr", "id": "seg1", "beep": false }
{ "type": "record_stop" }
```

> Mid-call recording: `record_start` / `record_stop` work at any time — the
> capture tap is armed for every call, no `[recording].enabled` required.
> Segments are auto-named `{root_session_id}_{seq}_{label}.wav`: `seq` is the
> per-call recording counter and `label` resolves to the answering agent id
> (after agent connect) or the IVR name (while inside an IVR), falling back to
> `segment_type`. Slices are recorded in CDR `metadata.recording_segments`,
> and one `recording_metadata_available` event is emitted per segment on
> upload. Call `record_stop` before `transfer` / REFER so the current slice
> closes cleanly. `torecord` remains the voicemail-style capture that waits
> for `recording_complete`.

### Transparent Passthrough Fields

Every `ActionNode` response can include three optional top-level fields for node identification and data passthrough:

```json
{
  "type": "prompt",
  "file": "hello.wav",
  "step_id": "1000602002200750100",
  "step_name": "欢迎语",
  "extra": {
    "tenantId": "didi",
    "gvpFlow": "CTCDaiJiaKeFu",
    "callPath": "F_11,F",
    "businessType": "6",
    "customerType": "1",
    "routePoint": "39325"
  }
}
```

| Field | Type | Description |
|-------|------|-------------|
| `step_id` | `string` or null | Node identifier — stored and emitted in `ivr_step_trace` events as `step_id` |
| `step_name` | `string` or null | Node name — stored and emitted as `step_name` |
| `extra` | `JSON Object` or null | Transparent passthrough data — provider returns the complete object each time; RustPBX stores it and includes it verbatim in every subsequent `ivr_step_trace` event |

> **Passthrough behavior**: After `session_start`, the provider should include `extra` in every response. RustPBX stores the latest `extra` value and echoes it in all `ivr_step_trace` events until the provider updates it. The `step_id` and `step_name` from the most recent provider response are used for the current step's trace.

### Next Chaining

Non-terminal actions can include a `next` field to chain multiple actions without a round-trip:

```json
{
  "type": "prompt",
  "file": "hello.wav",
  "interruptible": true,
  "next": {
    "type": "dtmf_menu",
    "greeting": "menu.wav",
    "timeout_ms": 5000,
    "entries": {
      "1": { "type": "transfer", "target": "2001" },
      "2": { "type": "queue", "target": "support" }
    }
  }
}
```

RustPBX plays the prompt → on audio complete → automatically executes the dtmf_menu (no POST to your provider between them).

---

## 5. Action Types — Reference

### Terminal actions

| type | Purpose | Required | Optional | Notes |
|------|---------|----------|----------|-------|
| `transfer` | Blind‑transfer the call to a SIP URI, extension, or another IVR | `target: string` | `params: Map<string,string>`, `return_to_ivr: string` | When `target` is an `ivr:` URI, `params` are passed as session variables. `return_to_ivr` (IVR id) specifies which IVR to return to when the B‑leg hangs up |
| `queue` | Send the caller into an ACD queue | `target: string` | `return_to_ivr: string` | When `return_to_ivr` is set (an IVR id), the call returns to that IVR if no agent answers or when the connected agent hangs up |
| `voicemail` | Forward the caller to a user's voicemail | `target: string` | — | The call leaves the IVR |
| `hangup` | Terminate the call | — | `prompt: string or null` | If `prompt` is set, plays audio before hanging up |
| `play_and_hangup` | Play an announcement then hang up with a SIP status code | — | `prompt: string or null`, `code: u16 or null` | `code` is the SIP response code (e.g. 486 busy, 404 not found) |
| `jump_ivr` | Jump to another named IVR route point | `route_point: string` | `params: Map<string,string>` | Equivalent to `transfer` with `target="ivr:{route_point}"`. `params` are passed as session variables to the target IVR |
| `route_to_agent` | Route the call to a human agent via skill‑based routing | `target: string` | `skill_group_id: string`, `key_id: string`, `channel_code: string` | Uses the contact‑center routing engine |
| `voip_bridge` | Bridge call audio to an external WebSocket endpoint as raw PCM16 | `create_room_uri: string` | `headers: Map<string,string>`, `timeout_ms: u64` | See [voip_bridge_en.md](voip_bridge_en.md) |

> **Passing data between IVRs**: Both `transfer` (with `target="ivr:other_ivr"`) and `jump_ivr` support a `params` field. These params are URL-encoded as a query string on the target URI (e.g. `ivr:other_ivr?order_id=123`) and parsed on the receiving end. The target IVR merges them into session variables, making them available for `$var$` substitution and included in `ProviderContext.variables` sent to the external step provider. This enables seamless IVR-to-IVR context propagation without external state management.

### Non-terminal actions

| type | Purpose | Required | Optional | Notes |
|------|---------|----------|----------|-------|
| `prompt` | Play an audio file or TTS | — | `file: string`, `tts_text: string`, `tts_voice: string`, `interruptible: bool` (default: false), `record_name_list: string` | `file` and `tts_text` are mutually exclusive. Next event: `audio_complete` |
| `dtmf_menu` | Play a greeting and wait for DTMF, resolve locally via `entries` | — | `greeting: string`, `greeting_text: string`, `entries: Map<string,ActionNode>`, `timeout_ms: u64` (default: 5000), `max_retries: u32` (default: 3), `timeout_action: ActionNode`, `invalid_action: ActionNode` | If `entries` is non‑empty, DTMF is handled locally. Otherwise DTMF is forwarded to provider as `dtmf_menu_invalid`/`dtmf_menu_timeout`. Next event: `dtmf`, `dtmf_timeout`, or terminal action matched in entries |
| `collect_dtmf` | Collect a fixed number of DTMF digits | — | `min_digits: usize` (default: 3), `max_digits: usize` (default: 4), `timeout_ms: u64` (default: 5000), `terminator: string` (e.g. `"#"`), `prompt: string` | Result stored in session variable `dtmf_input`. Next event: `dtmf` (per digit) or `dtmf_timeout` |
| `input_phone` | Collect a phone number (11 digits by default) | — | `prompt: string`, `min_digits: usize` (default: 11), `max_digits: usize` (default: 11) | Result stored in session variable `phone_number`. Next event: `phone_collected` |
| `input_voice` | ASR voice input | `scene: string` | `timeout_ms: u64` (default: 5000) | If ASR is unavailable, returns a `WaitFor` to the IVR executor, which then sends an `error` event to the provider. Next event: `input_voice` |
| `api` | Call an external HTTP API | `url: string` | `method: string` (default: `"GET"`), `headers: Map<string,string>`, `variables: string` (comma‑separated variable names to pass), `timeout: u64` (default: 10, seconds), `get_dynamic_tree: bool` | The response body is returned as `api_response.body`. Next event: `api_response` |
| `torecord` | Capture a voice recording / voicemail message | — | `prompt: string`, `beep: bool` (default: false), `max_duration_secs: u32 or null` | Recording is saved to `recordings/{session_id}/{timestamp}.wav`. Next event: `recording_complete` |
| `record_start` | Start a mid-call recording segment (no wait) | — | `segment_type` / `type_id: string` (default `ivr`), `id: string`, `beep: bool`, `max_duration_secs: u32` | No `[recording].enabled` required. File: `{root_session_id}_{seq}_{label}.wav` (`label` auto-resolves to the agent id / IVR name, falling back to `segment_type`). Next: provider asked immediately (`recording_started`) |
| `record_stop` | Stop the active mid-call segment | — | `reason: string` | Prefer before `transfer`/REFER. Next: provider asked immediately (`recording_stopped`) |

### DtmfMenu local resolution (in step mode)

When `entries` is non‑empty, DTMF is resolved locally without calling your provider:

```
User presses a key
  ├── key in entries?       → execute mapped ActionNode immediately
  ├── invalid_action set?   → play it, retry; if retries exhausted, execute invalid_action
  └── no invalid_action?    → forward DTMF to provider as `dtmf_menu_invalid` event
```

When `timeout_action` is set, timeout executes it; otherwise sends `dtmf_menu_timeout` to provider.

### DTMF event filtering (early DTMF)

RustPBX filters out DTMF events that arrive when the IVR is **not expecting user input**. This prevents stray key presses during audio playback from derailing the flow.

| IVR State | DTMF Behavior |
|-----------|---------------|
| Playing a `prompt` (non-interruptible) | **Ignored** — the digit is silently dropped |
| Playing a `prompt` (interruptible) | Interrupts playback, digit forwarded to provider |
| `dtmf_menu` greeting playing | Resolved locally via `entries` (barge-in) |
| `dtmf_menu` greeting finished (`awaiting_dtmf`) | Resolved locally or forwarded to provider |
| `collect_dtmf` / `input_phone` in progress | Consumed by the digit collector |
| Any terminal action executing | **Ignored** |

> **Note:** If your provider expects to receive every DTMF digit regardless of state, make sure the preceding action is `dtmf_menu` or `collect_dtmf`, not a plain `prompt`. A `prompt` followed by `collect_dtmf` via `next` chaining is the recommended pattern — the `prompt` plays first, and only after audio completes does the `collect_dtmf` step begin accepting digits.
>
> **Tree-mode counterpart:** A tree-mode menu's `unknown_key_action` (e.g. `collect_extension`) is now also triggered by unmapped digits while the greeting is playing — it interrupts the greeting and starts collection immediately (parallel direct dial). Step mode has no such state machine; providers remain in control per the table above. See `docs/ivr_tree_direct_dial.md`.

---

## 6. Building a Provider

### State Machine Pattern (Python)

Your provider is a per-call state machine. The reference implementation at `examples/unified_ivr_provider.py`:

```python
class IvrSession:
    def __init__(self, caller, callee):
        self.step = "start"
        self.retries = 0

    def next_action(self, event) -> dict:
        ev_type = event.get("type", "")

        # Step 1: initial greeting + DTMF menu (chained in one response)
        if self.step == "start":
            self.step = "menu"
            return {
                "type": "prompt",
                "file": "sounds/ivr/welcome.wav",
                "interruptible": True,
                "next": {
                    "type": "dtmf_menu",
                    "greeting": "sounds/ivr/menu.wav",
                    "timeout_ms": 5000,
                    "entries": {
                        "1": { "type": "transfer", "target": "2001" },
                        "2": { "type": "queue", "target": "support" },
                        "0": { "type": "transfer", "target": "operator" },
                    },
                },
            }

        # Step 2: handle DTMF from the menu
        if self.step == "menu":
            if ev_type == "dtmf":
                digit = event.get("digit", "")
                if digit == "1":  return {"type": "transfer", "target": "2001"}
                if digit == "2":  return {"type": "queue", "target": "support"}
                if digit == "0":  return {"type": "transfer", "target": "operator"}
                self.retries += 1
                if self.retries >= 3:
                    return {"type": "hangup"}
                return {"type": "prompt", "file": "sounds/ivr/invalid.wav",
                        "next": {"type": "repeat"}}
            if ev_type == "dtmf_timeout":
                return {"type": "prompt", "file": "sounds/ivr/timeout.wav",
                        "next": {"type": "repeat"}}

        return {"type": "hangup"}  # fallback
```

### HTTP Server Skeleton

```python
from http.server import HTTPServer, BaseHTTPRequestHandler
import json

class Handler(BaseHTTPRequestHandler):
    sessions = {}

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        sid = body.get("session_id", "")

        if self.path == "/ivr/step/start":
            self.sessions[sid] = IvrSession(body.get("caller"), body.get("callee"))
            self._json(200, {"status": "ok"})

        elif self.path == "/ivr/step/end":
            self.sessions.pop(sid, None)
            self._json(200, {"status": "ok"})

        else:  # /ivr/step (main endpoint)
            session = self.sessions.get(sid)
            if not session:
                session = self.sessions[sid] = IvrSession("unknown", "unknown")
            node = session.next_action(body.get("event", {}))
            self._json(200, node)

    def _json(self, status, data):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(data).encode())
```

### Three Endpoints

Your provider serves three POST endpoints. RustPBX calls them automatically:

**`POST {url}`** (every step) — Receive `ProviderContext`, return `ActionNode`.
- Headers: `Content-Type: application/json` + any custom headers from config.
- Request body: `ProviderContext` (see §3).
- Response body: `ActionNode` (see §4).
- Retry: if the request fails (timeout, 5xx, network error), RustPBX retries up to `max_retries` times.

**`POST {url}/start`** (session start) — Optional notification. No response expected.
- Body: `SessionContext` (`session_id`, `caller`, `callee`, `direction`, `tenant_id`, `ivr_id`).
- Fire-and-forget: no retry, response ignored.

**`POST {url}/end`** (session end) — Notification sent when the IVR session ends for any reason. No response expected.
- Fire-and-forget: no retry, response ignored.
- Body is structured JSON with `reason` (machine-readable tag) and optional `detail`:

```json
{
  "session_id": "call_abc123",
  "reason": "transfer",
  "detail": "2001"
}
```

#### End reason tags

| `reason` | `detail` | Triggered When |
|----------|----------|----------------|
| `"normal"` | `null` | IVR completed all steps without transfer (e.g. `hangup` action) |
| `"transfer"` | target (e.g. `"2001"`) | Call transferred to an agent or extension via `transfer` action |
| `"transfer_to_queue"` | queue name (e.g. `"support"`) | Call sent to an ACD queue via `queue` action |
| `"transfer_to_ivr"` | route point (e.g. `"main"`) | Call jumped to another IVR via `jump_ivr` action |
| `"hangup"` | `null` | System (PBX) initiated hangup |
| `"user_hangup"` | `null` | User / remote party hung up |
| `"error"` | error message | Error during IVR execution (e.g. provider unreachable after all retries) |

> **Example responses** for common scenarios:
>
> User hangs up during menu:
> ```json
> { "session_id": "call_1", "reason": "user_hangup", "detail": null }
> ```
>
> Caller presses `1` → transfer to agent `2001`:
> ```json
> { "session_id": "call_1", "reason": "transfer", "detail": "2001" }
> ```
>
> IVR flow completed, system hangs up:
> ```json
> { "session_id": "call_1", "reason": "normal" }
> ```
> *(when `detail` is `null` it is omitted from the JSON body)*

**`POST {url}/dtmf-match`** (optional) — Called when a `DtmfMenu` entry matches locally and the action is executed without a round-trip. Fire-and-forget, no response expected.
- Body: `{"digit": "1", "action": {"type": "transfer", "target": "2001"}}`
- This keeps your provider informed about user input even though no `ProviderEvent` is sent.

---

## 7. Variable Substitution

Any `$var_name$` in string fields is replaced from session variables:

```json
{ "type": "transfer", "target": "$agent_extension$" }
{ "type": "api", "url": "https://api.example.com/status/$session_id$" }
```

### Pre-defined variables

| Variable | Source |
|----------|--------|
| `session_id` | Session identifier |
| `caller` | Calling party number |
| `callee` | Called party number |
| `direction` | Call direction |
| `tenant_id` | Tenant identifier |
| `dtmf_input` | Result from `collect_dtmf` |
| `phone_number` | Result from `input_phone` |
| `api_status` | HTTP status from `api` action |
| `api_result` | Response body from `api` action |

Any variables returned in `ProviderContext.variables` by the provider are also available.

When an IVR is entered via `transfer` (with `target="ivr:other_ivr"`) or `jump_ivr`, any `params` from the source action are merged into session variables before the first `ProviderEvent::SessionStart` is sent. This means the target IVR's provider immediately sees these values in `ProviderContext.variables` and can use `$param_name$` substitution in its responses.

In addition, RustPBX **auto-injects the transfer origin**: for an IVR entered via a jump/transfer, `ProviderContext.transferred_from` is set to `"ivr"` (or `"agent"` / `"queue"`), and `variables` carries the matching origin keys — `source_ivr` (originating IVR short code) and `source_node` (originating node ID) for `"ivr"`, `source_queue` (queue name) for `"queue"` (queue return-back). Providers can use this to distinguish a resumed/jumped-in session from a fresh entry without manual param plumbing.

---

## 8. Error Handling & Retry

| Scenario | Behavior |
|----------|----------|
| **Provider HTTP timeout** (per‑request timeout = `retry.timeout_ms`, default 1000ms) | Retry, up to `retry.max_retries` (default 3). Between retries: wait `retry.delay_ms` (default 100ms). |
| **Provider returns 5xx** | Same as timeout — retry loop. |
| **All `/step` retries exhausted** | If `[proxy.ivr_fallback]` is configured → session IVR fallback (see below). Otherwise execute `retry.fallback` (default: `{"type":"hangup","prompt":"sounds/error.wav"}`). |
| **Node execute failure** (transfer/bridge start error, tree-only action, etc.) | `POST {url}/fail` with a `fail` event; provider returns a recovery `ActionNode`. If `/fail` also fails → session IVR fallback. |
| **Provider returns invalid JSON / unknown action type** | Treated as `/step` failure → same as exhausted retries. |
| **Provider returns tree‑mode only action** (`repeat`/`back`/`play`/`menu`/`collect_extension`/`collect`/`webhook`) | Not executed → `/fail` path. |

### `/fail` endpoint

When a node fails while the call is still in the Step IVR session, RustPBX posts the same `ProviderContext` shape as `/step`, with:

```json
{
  "type": "fail",
  "reason": "transfer start failed",
  "failed_step_id": "optional",
  "failed_step_name": "optional",
  "failed_action": "Transfer"
}
```

Respond with an `ActionNode` to continue the **same** provider session. Do not rely on `/fail` for TTS `error` recovery — that still uses `POST {url}` with `{"type":"error",...}`.

### Session IVR fallback (`[proxy.ivr_fallback]`)

Used when the current Step provider cannot continue (`/step` exhausted, `/fail` failed, or starting a target IVR failed). Match rules use the same `from`/`to`/`header.*` semantics as dialplan routes; first match (by `priority` desc) wins, else `default`.

```toml
[proxy.ivr_fallback]
default = "default"

[[proxy.ivr_fallback.rules]]
name = "vip"
priority = 100
match = { "from.user" = "^9", "to.user" = "4000" }
target = "builtin_vip_step"

[[proxy.ivr_fallback.rules]]
priority = 50
match = { "header.X-Tenant" = "acme" }
target = "acme_ivr"
```

RustPBX jumps via `toivr:{target}` and sets `ivr_fallback_used=1` so fallback is applied at most once per call. A second failure plays `sounds/error.wav` and hangs up.

### TTS Audio Fallback

When a `prompt` action contains `tts_text` but no TTS service is configured:

1. RustPBX attempts to synthesize via **edge-cli** (Microsoft Edge TTS CLI) as a built-in fallback.
2. If edge-cli succeeds, the audio plays normally.
3. If edge-cli is not available or fails, RustPBX sends an `error` event (`{"type":"error","reason":"TTS service not available"}`) to your provider. Your provider should handle this event and return a fallback action (e.g. a `file`-based prompt, or a different flow).

**Important:** Do not return another `tts_text`-based prompt in response to an `error` event — this would cause the same TTS failure again, and RustPBX will send another `error` event (no infinite loop due to the error → fallback → terminal action chain).

---

## 9. Configuration

### Route params (used at runtime)

```json
{
  "mode": "step",
  "url": "http://localhost:8080/ivr/step",
  "headers": {
    "Authorization": "Bearer token123"
  },
  "retry": {
    "max_retries": 5,
    "timeout_ms": 2000,
    "delay_ms": 250,
    "fallback": { "type": "transfer", "target": "operator" }
  },
  "name": "my-step-ivr"
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `url` | string | — | Provider HTTP endpoint (POST); `/start`, `/end`, `/fail` are derived from it |
| `headers` | `Map<string,string>` | `{}` | Custom HTTP headers sent on every provider call |
| `retry.max_retries` | u32 | `3` | Max retry attempts |
| `retry.timeout_ms` | u64 | `1000` | Per‑request timeout in **milliseconds** |
| `retry.delay_ms` | u64 | `100` | Delay between failed attempts in **milliseconds** |
| `retry.fallback` | ActionNode | `{"type":"hangup","prompt":"sounds/error.wav"}` | Same-session action when `/step` retries fail **and** `[proxy.ivr_fallback]` is not configured |
| `name` | string | `"step_ivr"` | Display name for tracing |
| `max_flow_restarts` | u32 | `3` | Re-entry loop guard: how many times the **same** IVR flow may restart within `reentry_window_secs` without real caller input before the call is diverted to `[proxy.ivr_fallback]` (or hung up). `0` disables the guard |
| `reentry_window_secs` | u64 | `60` | Window in which consecutive re-entries of the same flow are counted as a restart loop. Re-entries spaced further apart reset the counter |

#### Flow termination contract & re-entry loop guard

Every provider flow **must** end with a terminal action that takes the call somewhere else (`hangup` / `play_and_hangup` / `transfer` / `queue` / `bridge`). A flow that ends with a non-terminal node (or a plain `exit`) leaves the call up, and the session may re-enter the same IVR (queue `return_to_ivr`, route-point hops, `start_app` returns). Because each re-entry POSTs a fresh `/start`, a **stateless** provider would repeat its last node forever — producing endless `start → step → end` cycles.

RustPBX guards against this — with node-level progress detection so the per-node bridge progression is never misjudged:

* **Fresh re-entries** (no `ivr_resumed` marker: a plain re-entry after `exit`, `start_app` returns) count immediately; once the count exceeds `max_flow_restarts` within `reentry_window_secs` without real DTMF input, the next entry is blocked **before** `/start`.
* **Resumed entries** (`ivr_resumed=1`: voip_bridge / queue `return_to_ivr` returns, JumpIvr resume — the per-node progression of one logical flow) are judged by node identity: if the FIRST node of the new cycle carries the **same `step_id`** as the previous cycle's first node, the repeated-node counter grows; a **different `step_id`** means the provider is advancing through its flow and always resets the counter. A node without a `step_id` cannot prove progress and counts conservatively.

When the guard fires, the call is routed to `[proxy.ivr_fallback]` (at most once, like any other fallback), else `sounds/error.wav` plays and the call hangs up. Real caller input — a live DTMF event or digits buffered on a bridge return — resets the counter. The trace carries an `ivr_fallback` entry with `reason="reentry_loop"` and `ivr_end_reason=ivr_reentry_loop` is published.

### Published step.json (IVR Editor creates this, for reference)

```json
{
  "mode": "step",
  "name": "My IVR",
  "url": "https://provider.example.com/ivr/step",
  "headers": { "Authorization": "Bearer token123" },
  "retry": {
    "max_retries": 3,
    "timeout_ms": 1000,
    "delay_ms": 100
  }
}
```

### Route config (TOML)

```toml
[[routes]]
name = "my_step_ivr"
to_user = "*99"
app = "ivr"
app_params = { mode = "step", url = "http://localhost:8080/ivr/step" }
```

---

## 10. Testing & Debugging

### curl

```bash
SESSION="test_$(date +%s)"
# Session start
curl -X POST http://localhost:8080/ivr/step \
  -H "Content-Type: application/json" \
  -d "{\"session_id\":\"$SESSION\",\"caller\":\"1001\",\"callee\":\"2000\",\"event\":{\"type\":\"session_start\"}}"

# Simulate DTMF
curl -X POST http://localhost:8080/ivr/step \
  -H "Content-Type: application/json" \
  -d "{\"session_id\":\"$SESSION\",\"event\":{\"type\":\"dtmf\",\"digit\":\"1\"}}"

# Simulate audio complete
curl -X POST http://localhost:8080/ivr/step \
  -H "Content-Type: application/json" \
  -d "{\"session_id\":\"$SESSION\",\"event\":{\"type\":\"audio_complete\",\"interrupted\":false}}"
```

### Traces (RustPBX side)

Every step is recorded. View in: IVR Editor → Debug → select session. Each entry shows the exact `ProviderContext` sent and the `ActionNode` returned, with timing.

RWI subscribers receive trace entries in real-time (event type: `ivr_step_trace`).

#### `ivr_step_trace` next / end protocol (per-node execution markers)

Each step event payload carries three additional fields that express "where the flow goes after this node / whether it ended":

| Field | When present | Meaning |
|---|---|---|
| `next_node_id` / `next_step_id` | Flow continues | Identifier of the successor node (identical values in step mode — the successor's `step_id`; both names are emitted so consumers can key on either). Events are emitted once the successor resolves, so **whenever a next node exists, the pointer is present** |
| `end` | Flow terminated | `true` marks the flow's last observable step: a terminal action (hangup / transfer / jump / exit), the session-end entry, or a step cut short by caller hangup / cancellation / error |

Semantics:

- Each per-node event of the "execute one node → auto-fetch the next" loop carries `next_node_id`/`next_step_id` and no `end`;
- **Hangup or jump nodes** (no successor) → `end: true` (transfers also carry `end_reason`/`end_detail`);
- **Caller hangs up mid-flow**: the final notification is still emitted — the last step's trigger is rewritten to `user_hangup`, followed by a `session_end` entry with `end: true` + `end_reason: user_hangup`;
- **Resumable hand-offs** (queue/bridge with return_app, jump_ivr resume) do NOT end the flow: no `end` marker, no `session_end`; the resumed successor continues the event stream via the `resume` trigger (exactly-once);
- Provider `POST {url}/end`: **every session termination notifies the provider — including caller hangup (`user_hangup`)**; only a system cancellation (shutdown) skips the POST.

### Reference Implementation

`examples/unified_ivr_provider.py` — complete Python provider, zero external dependencies. Covers: session state machine, Prompt → DtmfMenu → Transfer/Queue/Hangup, DTMF timeout handling, invalid digit retry with 3-strike hangup, plus a WebSocket PCM16 bridge echo server and SIP INFO body builders (`ivr.exec`).

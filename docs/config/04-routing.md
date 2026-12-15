# Routing

Routing determines how calls are processed. 

## Static Routes (`[[proxy.routes]]`)
Defined in TOML. Evaluated in order of `priority` (higher first); among rules with the same
priority, the longer destination prefix (`"to.user_prefix"`) first; then definition order.
The first rule that matches decides the call.

```toml
[[proxy.routes]]
name = "Internal Calls"
priority = 100
direction = "any" # inbound, outbound, any

# Match Conditions (Regex supported)
[proxy.routes.match]
"to.user" = "^10[0-9]{2}$"
# "from.host" = "internal.net"
# "header.X-My-Header" = "secret"

# Optional Rewrites
[proxy.routes.rewrite]
"to.host" = "127.0.0.1"

# Action fields are flattened into the route:
# action = "forward"
# dest = "trunk-name"
# select = "sequential"
```

### Route Rule Fields

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `name` | string | required | Route name |
| `description` | string | `""` | Optional description |
| `priority` | int | `0` | Evaluation order (higher = first) |
| `source_trunks` | [string] | `[]` | Match only if call arrived via these trunk names |
| `source_trunk_ids` | [int] | `[]` | Match only if call arrived via these trunk IDs |
| `match` | table | required | Match conditions (regex on SIP fields) |
| `rewrite` | table | none | Optional SIP header/user/host rewrites |
| `codecs` | [string] | `[]` | Restrict allowed codecs for this route |
| `disable_ice_servers` | bool | `false` | Disable ICE for this route |
| `policy` | string | none | Billing policy reference |
| `disabled` | bool | `false` | Disable route without removing it |
| *flattened action fields* | — | — | See RouteAction below |

### Match Conditions

Keys under `[proxy.routes.match]`. The first matching rule decides the call — there is no
fall-through to a later rule when the matched rule's trunks fail.

| Key | Matches the | Value |
|-----|-------------|-------|
| `"to.user"` | callee user (the dialled number) | regex; a string without regex characters is an exact match |
| `"to.user_prefix"` | callee user | **literal prefix**, never a regex (`"+86"` is a prefix here, where as a `"to.user"` pattern it is a regex error) |
| `"from.user"` / `"from.host"` | caller user / host | regex |
| `"to.host"` / `"to.port"` | callee host / port | regex |
| `"request_uri.user"` / `"request_uri.host"` / `"request_uri.port"` | Request-URI parts | regex |
| `"header.<Name>"` | that SIP header on the INVITE | regex; the rule fails when the header is absent |

`"to.user_prefix"` is how number-plan and least-cost tables are written: thousands of
rules on nested prefixes, each a plain string comparison. **Ordering among rules of one
priority is by prefix length** — `1380` is tried before `138`, whatever order the rules were
written or stored in — and an explicit `priority` overrides that. Specificity is only defined
between prefix rules: a rule without a prefix keeps its position relative to its peers, after
the prefixed rules of its priority, and a regex `"to.user"` counts as "no prefix" — so when
mixing regex and prefix rules at one priority, state the intent with priorities.

What follows the prefix is capture group 1 for the rewrites (group 0 is the whole number), so
the ordinary rewrite rules strip or replace it:

```toml
[[proxy.routes]]
name = "Outside line"
priority = 100
[proxy.routes.match]
"to.user_prefix" = "9"
[proxy.routes.rewrite]
"to.user" = "{1}"        # 913800123456 → 13800123456
```

An empty prefix matches every number. In the database (the console's routing page) the same
key is stored in the route's match filters as `to_user_prefix`; `_`, `-` and `.` in a key are
read alike.

### RouteAction Fields

Flattened into the route (not nested under `[proxy.routes.action]`).

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `action` | string | `""` | `forward`, `reject`, `queue`, `app`, or omitted for local |
| `dest` | string | none | Target trunk or SIP URI (for `forward`) |
| `select` | string | `"rr"` | Target selection: `"rr"` (round-robin), `"sequential"`, `"parallel"` |
| `hash_key` | string | none | Consistent hashing key for destination selection |
| `reject` | table | none | Rejection for the `reject` action, e.g. `{ code = 486, reason = "Busy Here" }`: SIP status code and optional reason phrase. Without it the call is rejected with `403` |
| `queue` | string | none | Queue name for `queue` action |
| `app` | string | none | Application name (e.g., `"ivr"`) |
| `app_params` | table | none | Application-specific parameters (JSON) |
| `auto_answer` | bool | `true` | Auto-answer the call before routing to app |
| `busy_wait` | table | none | Busy-wait (camp-on) policy for forward routes — see below |

### Forwarding Example
Forward specific prefix to a trunk.

```toml
[[proxy.routes]]
name = "Outbound US"
priority = 10

[proxy.routes.match]
"to.user" = "^1[2-9][0-9]{9}$"

# Route action fields are flattened:
action = "forward"
dest = "provider-trunk" # Name of a defined trunk
select = "sequential"
```

### Queue Route
Send traffic to a call queue.

```toml
[[proxy.routes]]
name = "Support Line"

[proxy.routes.match]
"to.user" = "support"

# Route action fields are flattened:
action = "queue"
queue = "support-queue" # Name of queue config
```

### Busy-Wait Route (camp-on)
When a dest-less forward route targets a local extension, the extension's
registered contact is dialed directly. Adding a `[busy_wait]` table enables
camp-on: when the extension rejects with **486 Busy**, the caller is parked
with looping hold audio (183 early media) and the extension is re-dialed every
`retry_interval_secs`. Once the extension becomes free the call connects
automatically; when `max_wait_secs` elapses the caller is rejected with 486
(the configured busy tone from `[proxy.audio_profile]` plays first, e.g. the
Chinese `sounds/failure-busy-zh.wav` announcement).

```toml
[[proxy.routes]]
name = "busy-wait-1001"
priority = 10

[proxy.routes.match]
"to.user" = "1001"

[proxy.routes.busy_wait]
enabled = true            # default true; set false to disable without deleting the table
max_wait_secs = 60        # total wait budget; 0 = wait indefinitely
retry_interval_secs = 5   # delay between re-dial attempts (minimum 1s)
hold_audio = "sounds/phone-calling.wav"  # optional; default MOH audio
```

Notes:
- Only **486 Busy** triggers camp-on. Other failures (offline/no-answer) still
  reject immediately with their configured failure tone.
- A non-busy failure during the wait (the extension goes offline, errors …)
  ends the wait and rejects with that status.
- If the caller hangs up while waiting, the session ends immediately (no
  further re-dials, no leaked state).

### Importing and exporting routes (console)

The routing page exports every route as CSV and imports them back. A CSV row
is the tabular form of a route:

- **The columns in the header are the fields an import writes — nothing
  else.** A sheet with `name` and `to_user_prefix` changes exactly those of
  the named routes. The export carries every column, so exporting and
  importing back changes nothing (only a route's notes have no column).
- `name` is the key: a row whose name exists updates that route, any other
  creates one.
- Within a column the cell is authoritative: an empty cell clears the value.
- Importing is all-or-nothing — one bad line and nothing is written. The
  console checks the file first and reports what it would do, the prefix
  containments the imported routes take part in included.

Columns: `name` (required), `description`, `owner`, `direction` (`inbound` |
`outbound`), `priority`, `active` (`true` | `false`), `to_user_prefix`,
`to_user`, `from_user`, `from_host`, `to_host`, `request_uri_user`,
`header.<Name>`, `source_trunk`, `target_type` (`sip_trunk` | `queue` |
`voicemail` | `ivr` | `realtime`), `trunks` (`name` or `name:weight`,
separated by `|`), `select` (`roundrobin` | `weighted` | `hash`), `hash_key`,
`target` (the queue, voicemail, IVR or realtime destination),
`rewrite_to_user`, `rewrite_from_user`, `rewrite_to_host`, `rewrite_from_host`,
`rewrite_request_uri_user`, `rewrite_request_uri_host`,
`rewrite_header.<Name>`. Up to 20,000 rows a file.

The same endpoints serve scripts: `GET <api_prefix>/routing/export.csv` and
`POST <api_prefix>/routing/import` with `{"csv": "<text>", "dry_run": true}`
(or `false` to write). Reload routes after an import.

### Prefix containments

Routes with a callee-number prefix nest — `138` contains `1380` — and the
routing page lists every containment between the active ones
(`GET <api_prefix>/routing/containment`; `?prefix=138&priority=100` adds a
draft). Within one priority the longer prefix is tried first (*longest prefix
wins*). A wider prefix on a **higher** priority is tried before the nested
rule and takes every one of its calls: the nested rule *can never match*, and
the routing stack warns about it. A wider rule with other conditions (a
source trunk, caller, headers) takes the nested rule's calls only where those
hold. Two rules with the same prefix and priority: the one stored first (the
lower id) is tried first. The quick-create form checks a drafted prefix
against the stored routes before you save it.

## HTTP Dynamic Router (`proxy.http_router`)
Ask an external service for routing instructions per call. 

Management and testing of the HTTP Router are available in the **Web Console** (**Settings > Proxy Settings**). The "Test router" button sends a sample INVITE payload to your service to ensure it responds with a valid routing JSON.

```toml
[proxy.http_router]
url = "http://route-engine/decision"
timeout_ms = 500
fallback_to_static = true # If HTTP fails, use static routes
headers = { "X-Api-Key" = "secret" }
```

### Protocol Details

**Request Payload (JSON POST):**
```json
{
  "call_id": "...",
  "from": "sip:alice@...",
  "to": "sip:bob@...",
  "source_addr": "1.2.3.4:5060",
  "direction": "internal",
  "method": "INVITE",
  "uri": "sip:1001@example.com",
  "headers": {
    "User-Agent": "Linphone/...",
    "X-Custom-Info": "..."
  },
  "body": ""
}
```

**Response Payload (JSON):**
| Field | Type | Description |
|-------|------|-------------|
| `action` | string | `forward`, `reject`, `abort`, `not_handled`, `spam` |
| `targets` | [string] | List of SIP URIs (required for `forward`) |
| `strategy`| string | `sequential` or `parallel` (default `sequential`) |
| `status` | int | SIP Status Code (for `reject`, `abort`, default `403`) |
| `reason` | string | Reason phrase (for `reject`, `abort`, `spam`) |
| `record` | bool | Whether to record this call |
| `timeout`| int | Maximum call duration in seconds (default: 3600) |
| `max_ring_time`| int | Max ring time in seconds for call setup/ringback phase. `0` or unset disables the ring timeout (ring until answered or cancelled). No clamping is applied. Overrides the global `[proxy] max_ring_time` and the route/trunk value |
| `rtp_timeout` | int | RTP timeout per direction in seconds — if no audio received on either direction for this duration, call is terminated. Overrides proxy-level `rtp_timeout`. Set to `0` to disable. (default: uses proxy config, 30s) |
| `media_proxy` | string | Media proxy mode: `auto`, `all`, `none`, `nat` |
| `headers` | object | Custom SIP headers to add to the outgoing INVITE (key-value) |
| `caller` | string | Caller override for the callee leg (From header). Accepts a full SIP URI (`sip:88888888@pbx.example.com`), a `user@host` shorthand, or a bare user qualified with the caller's realm. Omit to keep the authenticated caller. An unparseable value fails the call with `500 Server Internal Error` |
| `with_original_headers` | bool | Per-route override of the header passthrough, in both directions (original INVITE → callee INVITE, callee 18x/200 → caller): `true` copies all custom headers (unparsed `X-`/`P-` headers such as `X-Smart2Agent` or `P-Early-Media`) (equivalent to `header_passthrough.mode = "all"`); `false` copies none. When omitted, the internal-vs-trunk resolution applies — internal destinations copy all custom headers, external trunks per their `header_passthrough` config (default: none). Standard SIP headers are never copied. |
| `extensions` | object | Custom key-value pairs stored in the dialplan (useful for CDRs) |

### Python Example (Flask)
```python
from flask import Flask, request, jsonify

app = Flask(__name__)

@app.route("/decision", methods=["POST"])
def route_call():
    data = request.json
    call_to = data.get("to", "")
    
    # Custom business logic: route 1xxx to internal extensions
    if "sip:1" in call_to:
        return jsonify({
            "action": "forward",
            "targets": [call_to.replace("sip:", "sip:ext_")],
            "strategy": "sequential",
            "record": True,
            "media_proxy": "all",  # Force media proxy
            "headers": {
                "X-Custom-Info": "Routed-By-Python"
            },
            "extensions": {
                "account_id": "ACC123",
                "customer_tier": "gold"
            }
        })
    
    # Reject everything else
    return jsonify({
        "action": "reject",
        "status": 403,
        "reason": "Forbidden"
    })

if __name__ == "__main__":
    app.run(port=5000)
```

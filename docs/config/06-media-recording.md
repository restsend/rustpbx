# Media, Recording & CDR

## Media Proxy

Controls how RTP traffic is handled. Configurable at two levels:

### Server-level (`[proxy]`)

Sets the default for all calls. Trunk-level config overrides this when present.

```toml
[proxy]
# Modes: 
# - "auto": Bridge RTP only when necessary (e.g. WebRTC <-> UDP, or NAT detected)
# - "all":  Always bridge RTP (B2BUA style)
# - "nat":  Bridge only if private IP is detected
# - "none": Direct media (signaling only)
# - "bypass": SDP rewrite only, RTP direct (experimental)
media_proxy = "auto"

# Codec Negotiation
codecs = ["opus", "pcmu", "pcma", "g729"]

# RTP external/bind IP
# external_ip = "203.0.113.1"   # IP advertised in SDP c=/o= and ICE candidates
# auto_external_ip = "http://ifconfig.me"  # Auto-detect external IP
# bind_ip = "0.0.0.0"           # Local RTP socket bind address

# RTP port range
# rtp_start_port = 10000
# rtp_end_port   = 20000

# Latching (learn callee's actual RTP address from first received packet)
# enable_latching = true
# latching_probation_max_packets = 6
```

### Per-trunk override (`[proxy.trunks.<name>]`)

Overrides the server-level `media_proxy` for calls routed through this trunk.
Useful when some trunks need different media handling (e.g. overlay-network call
termination, or forcing anchor for NAT-prone endpoints).

```toml
[proxy.trunks.overlay_trunk]
dest = "sip:overlay.example:5060"

# Trunk-level media mode (overrides server's media_proxy):
# - "auto":           bridge only for app/queue flows
# - "none":           no media proxy (SDP passthrough, RTP direct)
# - "bypass":         SDP rewrite only, RTP direct
# - "force_transcode": always bridge through PBX (equivalent to server "all")
media_mode = "force_transcode"

# Per-trunk SDP IP override (overrides server's external_ip):
# Use when this trunk terminates on an overlay network (Tailscale/WireGuard)
# that needs a different advertised IP than the public NAT address.
external_ip = "100.64.10.1"
bind_ip = "100.64.10.2"

# Codecs (overrides server-level codecs)
codec = ["opus", "pcmu"]
```

For anchored media, each leg resolves its media network independently from the
global RTP / `default_network_profile` baseline: an inbound trunk's explicit
`profile`, `external_ip`, and `bind_ip` override only the original caller's
(A-leg) media network, and an outbound trunk's settings override only B-leg's
network. Extension legs (or trunks without explicit network overrides) stay on
the global / default-profile media network rather than inheriting the other
leg's trunk settings. Direct trunk addresses override its profile; profile RTP
port ranges also apply to that leg. For example, a LAN extension or inbound
`wan` profile can advertise its own interface/public IP on A-leg while an
outbound `ims` profile advertises an IMS interface address on B-leg. These media
overrides do not change SIP Contact/Via selection. An established caller
transport stays unchanged when an outbound attempt is retried on another trunk.

### Testing per-leg networks with SIPp

Run two real SIPp processes through the PBX's ACL, routing, and call modules:

```sh
SIPP_BIN=/opt/homebrew/bin/sipp cargo test --lib sipp_two_legs_media_network -- --ignored --nocapture
```

Omit `SIPP_BIN` when `sipp` is on PATH. The test uses dynamic loopback SIP ports
and does not need a second physical network card or interface aliases.

The test runs four calls:

| Case | A-leg bind / advertised IP | B-leg bind / advertised IP |
| --- | --- | --- |
| `localhost` | `127.0.0.1` / `127.0.0.1` | `127.0.0.1` / `127.0.0.1` |
| `lan_and_localhost` | detected local IPv4 / same IP | `127.0.0.1` / `127.0.0.1` |
| `distinct_advertised` | detected local IPv4 / `203.0.113.10` | detected local IPv4 / `198.51.100.20` |
| `extension_to_trunk` (no inbound trunk) | detected local IPv4 / `203.0.113.10` (default profile) | detected local IPv4 / `198.51.100.20` |

A uses RTP ports 20000–24998; B uses 25000–29998. SIPp validates A's 183 and
200 SDP and B's INVITE SDP, then completes ACK/BYE. The harness also checks
that A's early and final SDP use the same RTP port. No caller RTP is sent,
matching a caller without microphone input.

Logs, effective profiles, and substituted scenarios are saved under
`target/sipp-media-network/<case>/`. The two XML files are templates; the
harness substitutes their expected addresses before starting SIPp.

Explicit loopback RTP binds work for localhost calls, but rustrtc deliberately
keeps their advertised address on loopback, even if `external_ip` is different.
Use a real local interface or wildcard binding to test external-IP mapping.
The documentation-range addresses in the third case test SDP advertisement
only; this test does not verify public NAT reachability or audio delivery.

### Latching

When `enable_latching = true` (default), the PBX learns a callee's actual RTP
address from the first received packet, even if the callee's SDP advertises a
private LAN IP. This makes `media_proxy = "auto"` or `"force_transcode"` work
correctly with NAT'd endpoints without needing explicit SDP rewriting.

**Server-level defaults:**
```toml
[proxy]
enable_latching = true
latching_probation_max_packets = 6
```

**Per-trunk override:**
```toml
[proxy.trunks.example]
enable_latching = false
```

### ICE-lite (`ice_lite`)

Answer/offer SDP on **plain-RTP legs** advertises `a=ice-lite` (RFC 8445 §2.4).
The PBX then runs as a *Controlled ICE-lite* agent: it starts no connectivity
checks and answers the remote full-ICE peer's checks against the candidates in
its SDP.

**When to use it:**

- Strict full-ICE endpoints that never fall back to plain RTP when the answer
  lacks ICE attributes — most notably **Microsoft Teams Direct Routing**, which
  requires the SBC side to answer as ICE-lite.
- PBX deployments behind NAT where the peer's full ICE agent should discover
  the correct return path via checks instead of relying on the SDP address.

**Behavior and safety:**

- Endpoints **without** ICE support ignore the ICE attributes entirely and keep
  using direct RTP + symmetric latching — enabling the flag does not break
  plain SIP phones.
- **WebRTC legs are unaffected**: browsers always run full ICE + DTLS, and the
  flag is forced off for them (and for SDES/Srtp legs) regardless of config.
- A non-ICE peer sending RTP before checks complete keeps media flowing; the
  PBX's ICE-lite answerer accepts RTP from the peer's signaling address and
  latches.

**Server-level default (`[media]`):**
```toml
[media]
ice_lite = false
```

**Per-trunk override** — wins over the global default and the per-extension
detection:
```toml
[proxy.trunks.teams]
dest = "sip:pstn.teams.microsoft.com:5061"
ice_lite = true   # false = explicitly off; unset = inherit global
```
Console: *Trunk → Media Options → ICE-Lite* (persisted as `metadata.sbc.ice_lite`).

**Per-extension (automatic):** extensions that registered with the RFC 5768
`;+sip.ice` Contact parameter on a non-WebSocket transport are answered as
ICE-lite automatically — no configuration needed. WebSocket/WebRTC endpoints
are excluded since they always negotiate full ICE.

| Scenario | Global `[media] ice_lite` | Trunk `ice_lite` | Caller registered `;+sip.ice` | Session RTP legs |
|----------|---------------------------|------------------|-------------------------------|------------------|
| Plain carrier trunk | off (default) | — | — | no ICE attributes (legacy) |
| Teams Direct Routing trunk | off | `true` | — | `a=ice-lite` on this trunk's legs |
| ICE-capable extension (UDP/TCP) | off | — | yes | `a=ice-lite` answers |
| Trunk opt-out for detected caller | off | `false` | yes | off (trunk wins) |
| Global rollout | `true` | — | — | `a=ice-lite` everywhere (RTP legs) |

### Custom SDP attribute pass-through (`passthrough_custom_sdp_attrs`)

Trunking peers often attach vendor-specific SDP attributes (e.g.
`a=x-switch-context`, `a=carrier-id`) to their offers and answers. By default
rustpbx carries these **custom (non-standard) `a=` attributes across the B2BUA
rewrite in both directions**: attributes from the caller's INVITE reach the
trunk's INVITE, and attributes from the trunk's answer reach the caller's
200 OK. Media-level attributes stay in their media section (sections are
matched by `a=mid`, falling back to order); session-level attributes stay
session-level. Standard attributes (`rtpmap`, `fmtp`, `ice-*`, `candidate`,
direction, …) are never touched by this switch — they follow their own RFC
semantics.

Two reasons to turn it off per trunk (`passthrough_custom_sdp_attrs = false`):

- The peer rejects calls on unexpected SDP lines (strict parsers).
- Internal attribute names must not leak towards the peer (or vice versa).

Stripping applies in **both** directions for that trunk: its own custom
attributes never leave towards the peer, and the SDP it receives carries none
from the other side. Source and destination trunks AND together — a call
through a disabled source trunk **or** a disabled destination trunk is
stripped end to end.

```toml
[proxy.trunks.strict-pstn]
dest = "sip:pstn.example.com:5060"
passthrough_custom_sdp_attrs = false   # default (unset) = pass through
```

Console: persisted as `metadata.sbc.passthrough_custom_sdp_attrs`.

### Choosing the right combination (Bug 1 + 2 scenarios)

| Scenario | Server `media_proxy` | Trunk `media_mode` | Trunk `external_ip` | Result |
|----------|---------------------|--------------------|--------------------|--------|
| Normal SIP trunk (public) | `auto` (default) | — | — | Bypass for direct calls, anchor for app/queue |
| Overlay-network trunk | `auto` | `force_transcode` | `100.64.x.x` | Anchored through PBX, overlay IP in SDP |
| Outbound trunk (NAT'd callee) | `auto` | `force_transcode` | — | Anchored + latching handles NAT |
| Direct extension calls | `auto` | — | — | Bypass, SIP handles NAT naturally |

### Relay-only WebRTC legs (`relay_only`)

Per-dialplan switch (`media.relay_only`, default `false`). When enabled, the
call's WebRTC legs advertise — and only check — TURN **relay** candidates:
host and server-reflexive candidates are omitted from the SDP answer, so the
remote peer can only reach the PBX through the TURN allocation.

#### When to use it: the EIP NAT case

A PBX host behind a 1:1 NAT (e.g. a cloud elastic IP) exhibits a specific
failure mode with WebRTC caller legs:

- The pair "browser srflx ↔ PBX host (NAT'd)" **passes a single STUN binding
  check**, so the browser (ICE controlling) nominates it and the SIP call
  proceeds normally.
- The following **DTLS handshake datagrams never arrive** at the PBX — the
  NAT/firewall passes small STUN payloads, but drops the DTLS payload that
  follows on flows the PBX has not initiated outbound itself.
- Result: SIP `200 OK` answered, `PC state New → Failed` ~30 s later, zero
  media from the caller leg, empty recording. The same agent **answering** a
  PBX-initiated call works, because there the PBX (ICE controlling) sends the
  first packet and registers the NAT flow.

Setting `relay_only = true` moves DTLS onto the `browser → TURN → PBX` path,
which bypasses the NAT entirely.

```toml
# dialplan media config (route `media` section / API dialplans)
[media]
relay_only = true
# Requires ICE servers with a turn: URL (server [rtp] ice_servers or the
# dialplan ice_servers) — relay-only without a TURN server yields no usable
# candidates.
```

**Operational notes**

- TURN becomes the media path for relay-only calls: size the coturn box
  (bandwidth ≈ 2 × audio bitrate per call) and monitor it; if TURN is down,
  relay-only calls cannot establish media.
- Rollback is immediate: set `relay_only = false` and the legs return to
  standard RFC 5245 candidate handling.
- Calls failing this way are visible in CDRs: answered calls that end with
  zero media on a leg are flagged with error code `proxy.leg_media_incomplete`
  (call-record `metadata.error_code` / trace event `media_issue`).
- Related ICE option: `prefer_srflx_over_natted_host` (server side — controls
  check ordering when the PBX itself is the controlling agent).

**Diagnostics** (rustrtc ≥ 0.3.133): debug logs `ClientHello decoded`
(offered cipher suites), `Buffering out-of-order handshake message` /
`Handshake message reassembled`, and the
`Received DTLS packet but no receiver registered — dropped` counter localize
the failure to browser-side / reception race / network drop.

## Recording Policy

> **[recording] and [sipflow] are mutually exclusive for RTP capture.**
> The default configuration uses `[sipflow]` for both SIP signalling and RTP
> audio capture. Only configure `[recording]` when you specifically need the
> legacy live WAV recorder. See [08-sipflow.md](08-sipflow.md) for details.

Control when calls are recorded. Can be set at top-level `[recording]` or per-proxy `[proxy.recording]` (proxy-level overrides top-level).

`[recording]` controls the live WAV recorder. When enabled, the recorder always writes a local WAV first. Set `type = "http"` or `type = "s3"` only to upload that local WAV after the call completes.

Recording configuration has priority over SipFlow RTP recording. If a top-level `[recording]` or per-proxy `[proxy.recording]` section is configured, it owns the recording decision:

- `enabled = true`: use the live WAV recorder and optional `[recording]` upload.
- `enabled = false`: do not record RTP media.
- SipFlow SIP message capture still works when `[sipflow]` is enabled.
- SipFlow RTP capture and `[sipflow.upload]` recording export are disabled for that call.

Only omit the recording section entirely when you want SipFlow to capture RTP audio and/or `[sipflow.upload]` to act as the recording source.

```toml
# Top-level recording config (applies to all proxies unless overridden)
[recording]
enabled = false

# Recording upload mode: "local" (default), "http", or "s3".
type = "local"

# Record these directions
directions = ["inbound", "outbound", "internal"]

# Auto-start recording on answer
auto_start = true

# Storage path for raw audio files
path = "./recordings"

# Optional local filename template. Supported tokens:
# {session_id}, {caller}, {callee}, {direction}, {timestamp}
filename_pattern = "{session_id}"

# Fine-grained filters
caller_allow = ["1001", "1002"]
caller_deny = ["anonymous"]
callee_allow = []
callee_deny = ["911"]

# Recording quality
samplerate = 16000      # Resampled 16-bit PCM WAV output rate (Hz); optional
ptime = 20              # File-recorder flush interval (ms); default 500
# Stereo channel assignment (stereo recordings only):
#   caller_left   (default) caller → left, callee → right
#   callee_left             callee → left, caller → right
#   external_left           external party → left, internal → right; falls back
#                           to caller-left when both sides are the same realm
#   external_right          external party → right, internal → left; the mirror
#                           of external_left (falls back to caller-right)
# stereo_mode = "external_left"
# Deprecated direct swap (true ≡ callee_left); honoured only when no layer
# configures stereo_mode:
# stereo_swap = false

# Hybrid mode: force legacy WAV recorder even when [sipflow] is active
# When true, SipFlow captures signalling only; [recording] handles media
# force_file = true

# SIP signalling JSONL sidecar (written next to the WAV file). Default true.
# Without a [sipflow] backend, every recorded call also writes a lightweight
# {session_id}.jsonl (same schema as SipFlow export_jsonl) capturing the SIP
# messages of the call. It is uploaded together with the WAV when
# type = "http"|"s3", and powers the console "SIP flow" view/download.
# Set signaling = false to record WAV only, with no JSONL sidecar or upload.
# signaling = true

# Or configure per-proxy
[proxy.recording]
enabled = true
directions = ["inbound"]
auto_start = true
```

File recording settings also apply to on-demand recording. Per-call overrides take precedence over the server recording policy. An explicit `samplerate` (8000–192000 Hz) selects resampled 16-bit PCM WAV; omitting it preserves the codec-based WAV output. `ptime` must be positive and controls file flushing, not RTP packetization. `stereo_mode = "external_left"` places the external party on the left channel of stereo recordings and `stereo_mode = "external_right"` on the right (the mirror) — both resolved per call from the inbound trunk context, the call direction (realm-derived), and the originate topology — falling back to caller-left / caller-right respectively when both sides are internal or both external. These settings do not change SipFlow packet capture (sipflow recordings honour `stereo_mode` by swapping capture legs, so exports inherit it).

### Per-scope decisions (`[recording.scopes]`)

Decide recording per kind of call, instead of — or on top of — the `directions` /
`caller_*` / `callee_*` selectors:

```toml
[recording]
enabled = true

[recording.scopes]
whole_call = false                 # every call, whatever its shape
extension_to_extension = true      # calls between two local users
three_way = true                   # calls that grow into a conference
cluster_child_leg = false          # legs adopted from a cluster peer
agent_leg = true                   # (contact center) the agent's own leg
```

A call is classified once, when it is set up; joining a conference re-checks it. The most
specific scope that is set decides outright, and only when none is set do the selectors
above apply — so a policy without `scopes` behaves exactly as before.

- `extension_to_extension` narrows `whole_call` for internal calls only.
- `three_way = false`: conferences are not recorded. `three_way = true`: the conference is
  recorded as **one** file, by the first session to join that has a recording of its own;
  the other participants end their own recordings when they join.
- `cluster_child_leg`: in a cluster, a queue's agent leg this node took for a call another
  node dispatched. **One whole-call recording per call, made by the node that owns the call:**
  when the dispatching node has the call's full-call recorder running it says so on the leg,
  and this node records nothing of it — neither a second full-call file nor, for the contact
  center, an agent segment on top of it. Only when the dispatching node does not record the
  call do this node's own rules apply to the leg. `cluster_child_leg = true` asks this node
  for a copy of its leg regardless; `false` never records one. Both nodes need this version:
  a leg from an older dispatcher is recorded by this node's rules, as before.
- `agent_leg` (contact center builds): whether an agent's leg is recorded as its own
  segment. It yields when the call's full-call auto recorder is configured to run (a
  segment is never stacked on it), and — once set — it decides over the console recording
  toggle and the `cc.toml` default.

**Note:** `whole_call = true` is an explicit "record everything". It covers conferences
too, which then follow the single-file rule above.

### Where the policy comes from (one resolver)

Every consumer — the dialplan builder, the session that installs the
recorder, the conference scope check, originate ringback, CDR reporting —
resolves the policy through one function
(`SipServerInner::effective_recording_policy`), so a call is recorded under
exactly one policy. Its layers, low to high; a higher layer wins only where
it is set:

1. the configuration file (`[proxy.recording]`, else top-level `[recording]`);
2. the console **Storage → recording** settings — these rewrite the live
   policy and so replace layer 1 as a whole;
3. the call's route layer — the route rule's / trunk's / queue's
   `recording` block, merged field by field. `scopes` merge per key, so a
   route may flip one scope without restating the rest.

Per-call recordings (RWI `record.start`, app recordings, the contact-center
agent segment) are not layers of this chain: they start their own segments
on top of whatever it resolves to.

The console renders the five known scopes as three-way switches
(Record / Skip / Inherit) and keeps any other scope already in the file
(an addon's own) across a save; a save that does not touch the scope block
never rewrites `[recording.scopes]`.

### HTTP Recording Upload
```toml
[recording]
enabled = true
auto_start = true
type = "http"
path = "./recordings"
url = "https://archive.example.com/recording"
# headers = { "Authorization" = "Bearer token" }
```

`type = "http"` is a generic, configurable multipart uploader. The defaults
(`POST`, multipart field `recording`, file name = local file name, MIME
`audio/wav`, plus `call_id` / `track_id` form fields) preserve the historical
wire format. Any third-party upload API can be described declaratively:

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `url` | String | required | Endpoint. May contain `{key}` (replaced with the file name, raw concatenation) |
| `method` | Option\<String\> | `POST` | HTTP method |
| `headers` | Option\<Map\> | None | Extra headers (values support placeholders) |
| `file_field` | Option\<String\> | `recording` | Multipart field carrying the binary payload |
| `body_field` | Option\<String\> | None | Send the payload as this text field instead of a binary file part (mutually exclusive with `file_field`) |
| `file_name` | Option\<String\> | local file name | Multipart file name template |
| `content_type` | Option\<String\> | `audio/wav` | MIME type of the binary payload |
| `fields` | Option\<Map\> | `{call_id, track_id}` | Extra text form fields; values support `{call_id}` / `{track_id}` / `{filename}` / `{key}` |
| `response_url_path` | Option\<String\> | None | Dot-path into a JSON response holding the uploaded URL (e.g. `data.url`). When unset, an `http`-looking body is used, otherwise the request URL |
| `response_success` | Option\<Table\> | None | Business success rule `{ path = "code", equals = 0 }`; when unset any 2xx succeeds |
| `connect_timeout_ms` | Option\<u64\> | 3000 | TCP connect timeout |
| `request_timeout_ms` | Option\<u64\> | 10000 | Total request timeout |

Example matching a key-based resource API:

```toml
[recording]
enabled = true
type = "http"
url = "https://upload.example.com/resources/{key}"
file_field = "filecontent"
file_name = "{key}"
content_type = "application/octet-stream"
fields = { call_id = "{call_id}", track_id = "{track_id}" }
response_url_path = "data.url"
response_success = { path = "code", equals = 0 }
connect_timeout_ms = 3000
request_timeout_ms = 10000
```

Response handling: a 2xx response is success unless `response_success` is set.
The stored URL is extracted from `response_url_path` when configured, else a
response body starting with `http`, else the request URL (with `{key}`
substituted). Non-2xx responses and failed `response_success` checks write the
usual `.upload_failed.*` marker and are retried by the retry worker.

### S3 Recording Upload
```toml
[recording]
enabled = true
auto_start = true
type = "s3"
path = "./recordings"
vendor = "minio" # aws, gcp, azure, aliyun, tencent, minio, digitalocean
bucket = "recordings"
region = "us-east-1"
access_key = "MINIO_ACCESS_KEY"
secret_key = "MINIO_SECRET_KEY"
endpoint = "http://minio:9000"
root = "recordings"
```

For Aliyun OSS, set `vendor = "aliyun"` and provide the complete virtual-hosted
endpoint, including the bucket name. Leave `bucket` and `region` unset;
the client uses the endpoint unchanged:

```toml
vendor = "aliyun"
endpoint = "https://my-bucket.oss-cn-beijing.aliyuncs.com"
```

This applies to both `[recording]` and `[sipflow.upload]`. AccessKey credentials
are still required. The `root` setting is an object-key prefix inside the
bucket. No bucket or region is inferred, and regional endpoints are not
rewritten. Other vendors retain their existing addressing behavior.

When `[recording] type = "http"` or `type = "s3"` is used, the CDR may be written before the media upload finishes. The database `recording_url` is updated after the upload succeeds. The local CDR JSON keeps the local recorder path in `recordingUrl` and the recorder metadata in `recorder[]`.

### Per-Source Upload Targets (sources)

With `type = "s3"`, `[recording.sources.<source>]` routes recordings from
different sources to different S3-compatible buckets. `<source>` is the
canonical source tag: `full` (whole-call) / `ivr` / `agent` / `consult`
(attended transfer) / `ringing` (outbound ringback) / `voicemail` (reserved;
voicemail keeps using `[voicemail.storage]`) / `external` (custom
`segment_type` tags, CSAT, and other catch-alls).

Each entry is a fully independent S3 target (its own vendor/endpoint/
credentials/prefix — nothing is inherited from the main section). Sources
without a mapping, and entries whose storage fails to build, upload to the
default bucket configured by the main `[recording]` fields. The bucket each
recording actually landed in is visible in the CDR `recorder[].extra.uploadUrl`
and the `recording_metadata_available` event's `download_url`.

```toml
[recording]
type = "s3"
bucket = "default-recordings"     # default bucket for unmapped sources
endpoint = "http://minio:9000"
access_key = "..."
secret_key = "..."

[recording.sources.agent]         # agent recordings → isc_sr on a separate platform
bucket = "isc_sr"
endpoint = "https://v2-isc.example.com"
access_key = "..."
secret_key = "..."
root = "agent"                    # optional object-key prefix (independent of main root)

[recording.sources.ivr]           # IVR recordings → test1
bucket = "test1"

[recording.sources.ringing]       # outbound ringback segments → test2
bucket = "test2"
```

Notes:

- Only effective with `type = "s3"`; `sources` under `local`/`http` modes is
  ignored with a warning.
- The console recording page presigns downloads against each bucket
  individually — no extra configuration needed.
- `.upload_failed.*` markers record the source tag so retries target the same
  per-source bucket.
- Hot-reload friendly: saving from the console (or reloading the config)
  rebuilds the Storage of every bucket.

### Video Call Recording (`[recording.video]`)

When enabled, a call whose negotiated SDP carries an **H264** video m-line
(`video_policy = "pass_through"` keeps video on the legs) additionally
records **each leg's video as its own MP4 file** next to the audio artifact:

- `{base}_caller.mp4` / `{base}_callee.mp4` — one file per leg, containing
  exactly the media that leg sent (mirrors the stereo WAV convention).
- Recording starts at the **first keyframe (IDR)**: a mid-call start waits
  for the next natural IDR (typically well under one GOP, ~1–2 s) and drops
  pre-IDR frames, so files are decodable from their first sample.
- The MP4 files ride the same lifecycle as the audio WAV: CDR `recorder[]`
  segments (with `media_kind = "video"`), `recording_metadata_available`
  events, the console call-record detail page (per-leg video players), and
  the upload hooks — S3/OSS/HTTP uploads set `content-type: video/mp4` by
  extension, and per-source targets (`[recording.sources.*]`) apply to the
  companion files unchanged.
- The console playback endpoint streams MP4 with HTTP Range support
  (`GET /call-records/{id}/recording?segment={unique_id}`).

Scope notes:

- **Audio stays in the WAV artifact** — the MP4 files are video-only. This
  is a deliberate ecosystem constraint: no pure-Rust MP4 muxer supports
  Opus and no pure-Rust AAC encoder exists, and RustPBX avoids new C
  dependencies by default.
- **VP8-only calls** degrade to the audio-only WAV (logged once per call).
  VP9/WebM are future work.
- Packet loss degrades individual frames (decoders skip to the next IDR)
  rather than corrupting the file; the video capture queue drops under
  saturation while audio recording is never starved.

```toml
[recording]
enabled = true
type = "s3"
bucket = "recordings"

[recording.video]
enabled = true
codec = "h264"   # only h264 today; VP8 calls fall back to audio-only
```

### Outbound Ringback Recording (record_ringing)

`[recording].record_ringing = true` enables the system-managed outbound
ringback stage:

- **Every originate call** starts a `segment_type = "ringing"` recording as
  soon as early media (180/183) arrives — no per-request `record` option
  required.
- The ringback segment is **kept when the call is answered** (historically it
  was deleted on answer and only survived for unanswered calls): the slice
  finalizes as a first-class artifact — `record_stopped` /
  `recording_metadata_available` events (`source = "ringing"`) plus a CDR
  `recorder[]` entry — and the conversation segment starts afterwards. Pair it
  with `[recording.sources.ringing]` to send ringback audio to its own bucket.
- Unanswered calls (reject / timeout / cancel) behave exactly as before: the
  ringback slice is kept and uploaded.

```toml
[recording]
type = "s3"
bucket = "recordings"
record_ringing = true

[recording.sources.ringing]
bucket = "ringings"
```

Without `record_ringing` (default false) the behavior is unchanged from
previous versions: ringback is captured only for originates carrying a
`record` option, and the slice is deleted when the call is answered.

### On-Demand Segmented Recording

Every media leg carries a recording capture tap, so any call can start/stop
recording **mid-call** — even when `[recording] enabled = false` and no
recording policy matched the call. This powers stage-based recording such as
"record only the IVR stage" or "record once an agent answers" without arming
whole-call recording.

Triggers:

- IVR nodes `record_start` / `record_stop` (see the IVR step protocol docs)
- RWI `record.start` / `record.stop` (also inline on `call.originate`)
- Console / CTI HTTP APIs (`POST /calls/active/{session_id}/commands`,
  `POST /cc/calls/{call_id}/record`)
- In-dialog SIP INFO (`application/vnd.rustpbx+json`,
  `{"action": "record.start", "params": {...}}`)

Auto-generated segment file names follow `{path}/{root_session_id}_{seq}_{label}.wav`:

- `seq` — 1-based per-call recording counter; bumped automatically when a file
  with the candidate name already exists (segments started on different legs
  of the same logical call — e.g. around transfers — share the root session
  id).
- `label` — resolved at start time: explicit `label` parameter →
  `resolved_agent_id` / `agent_id` session extension (set when a CC agent
  answers) → `ivr` session extension (set while the call is inside an IVR) →
  `segment_type`.

Example: an inbound call records one slice inside the main IVR and another
once the agent answers → `abc123_1_main-ivr.wav`, `abc123_2_1001.wav`.

Each completed segment is listed in the CDR
(`metadata.recording_segments`, one entry with `seq` / `label` /
`segment_type` / `segment_id` / start/end times per slice). On upload, one
`recording_metadata_available` RWI/webhook event is emitted **per segment**
(`filename` / `download_url` / `file_size` describe that segment; `extra`
carries `seq` / `label` / `segment_type` next to the call-level metadata).
each segment notifies independently — there is no call-level summary event; `record_end` has been removed. Every event carries a first-class `source` field (`ivr` / `agent` / `consult` / `ringing` / `voicemail` / `full` / `external`). Upload works the same as
whole-call recordings (`type = "local"|"http"|"s3"`, `.upload_failed.*`
markers + retry worker).

Contact-center agent segments: cc.toml accepts

```toml
[recording]
record_on_agent_connect = true
```

With this on, the CC addon starts a `segment_type = "agent"` segment
automatically when an agent answers (labeled with the agent id) and closes it
when the agent leg leaves while the customer call continues (CSAT survey,
return-to-IVR). Sessions already recording (policy full-call recording or a
previous segment) are left untouched.

### SIP Signaling JSONL Sidecar

When `[recording] enabled = true` is used **without** a `[sipflow]` backend (or with `force_file = true`), each recorded call additionally writes a SIP signalling sidecar next to the WAV file:

- Path: `{path}/{session_id}.jsonl` (or `{path}/{session_id}_{call_id}.jsonl` for extra legs).
- Format: one JSON object per line, **byte-identical schema to SipFlow `export_jsonl`**:

```json
{"timestamp":1753000000123456,"seq":0,"leg":null,"msg_type":"Sip","src_addr":"192.168.1.10:5060","dst_addr":"","payload":"INVITE sip:1001@pbx SIP/2.0\r\n..."}
```

| Field | Type | Description |
|-------|------|-------------|
| `timestamp` | u64 | Unix microseconds |
| `seq` | u64 | Capture sequence number |
| `leg` | null / i32 | Media leg (null for SIP messages) |
| `msg_type` | string | Always `"Sip"` |
| `src_addr` / `dst_addr` | string | Transport address (one side filled per direction) |
| `payload` | string | Full SIP message text |

- Upload: with `type = "http"` or `type = "s3"` the JSONL is uploaded together with the WAV (same storage path); local files are deleted only after a successful upload. On failure a sibling `.upload_failed.{filename}` marker is written.
- Console: the CDR detail page's "SIP flow" view/download falls back to this file when no SipFlow backend is configured.
- Disable: set `signaling = false` in `[recording]` to skip the sidecar (and its upload) entirely — only the WAV is recorded/uploaded.

## CDR (Call Detail Records)

### Database CDR (always on)

Every call is automatically persisted to the `rustpbx_call_records` table in your configured database. This is the primary CDR mechanism and requires no extra configuration — the Web Console "Call Records" page reads from this table.

As long as `database_url` is set (which is always required), call records will be written.

### Optional CDR sinks (`[callrecord]`)

The `[callrecord]` section is **optional**. It adds a secondary raw-CDR sink on top of the always-on database persistence. Omit this section entirely if you only need database CDRs (the common case).

`max_concurrent` controls how many post-call CDR save/upload/hook tasks may run at once. The default is `64`; values below `1` are clamped to `1`.

Common pipeline options (independent of the storage type):

| Key | Default | Description |
|---|---|---|
| `channel_capacity` | 2048 | Bounded queue length between call producers and the CDR manager. Producers drop (and count `cdr_records_dropped_total`) when full. |
| `batch_size` | 64 | Max records per manager batch. |
| `track_queue_latency` | false | Record the `cdr_queue_latency_seconds` histogram (queueing wait only — save/push time excluded). |

The pipeline exports Prometheus metrics (`cdr_records_enqueued_total`,
`cdr_records_pushed_total`, `cdr_records_push_failed_total`,
`cdr_records_dropped_total`, `cdr_queue_size`, `cdr_queue_current`,
`cdr_queue_latency_seconds`) — see [observability.md](../observability.md#call-record-cdr-pipeline).

### Database
Writes CDR JSON to a separate database table (default: `call_records`).

```toml
[callrecord]
type = "database"
# database_url = "sqlite://cdr.sqlite3"     # Optional: separate database
# table_name = "call_records"               # Optional: custom table name
max_concurrent = 64
```

### Optional storage types

All examples below are **optional** add-ons. The database CDR (above) is always active regardless.

### Local Filesystem
```toml
[callrecord]
type = "local"
root = "./cdr_archive"
max_concurrent = 64
```

### S3 Compatible Object Storage
Uploads CDR JSON to AWS S3, MinIO, DigitalOcean Spaces, etc.

```toml
[callrecord]
type = "s3"
vendor = "minio" # aws, gcp, azure, digitalocean, etc.
bucket = "my-recordings"
region = "us-east-1"
# S3 Credentials
access_key = "MINIO_ACCESS_KEY"
secret_key = "MINIO_SECRET_KEY"
endpoint = "http://minio:9000" # needed for non-AWS
root = "/daily-records"
max_concurrent = 64

# Deprecated and ignored. Recording media upload is configured by [recording].
with_media = true
keep_media_copy = false
```

### HTTP Webhook
Send CDR JSON to an endpoint.
```toml
[callrecord]
type = "http"
url = "http://my-crm/cdr-hook"
max_concurrent = 64

# Deprecated and ignored. Recording media upload is configured by [recording].
with_media = true
keep_media_copy = false
```

HTTP CDR delivery uses `multipart/form-data` with the CDR JSON as a text field. The default field name is `calllog.json`; override it with `body_field`, or send the JSON as a binary part with `file_field` plus `file_name`/`content_type`. The same generic HTTP scheme options as `[recording] type = "http"` are accepted (`method`, `headers`, `fields`, `response_url_path`, `response_success`, `connect_timeout_ms`, `request_timeout_ms`). Recording media is delivered separately by `[recording] type = "http"`.

```toml
[callrecord]
type = "http"
url = "http://my-crm/cdr-hook"
body_field = "calllog.json"   # default
# method = "POST"
# headers = { Authorization = "Bearer token" }
# response_success = { path = "code", equals = 0 }
```


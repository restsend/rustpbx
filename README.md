# RustPBX

![Crates.io License](https://img.shields.io/crates/l/rustpbx)
![GitHub commit activity](https://img.shields.io/github/commit-activity/m/restsend/rustpbx) ![Crates.io Total Downloads](https://img.shields.io/crates/d/rustpbx) ![GitHub Repo stars](https://img.shields.io/github/stars/restsend/rustpbx) [![AtomGitStars](https://atomgit.com/restsend/rustpbx/star/badge.svg)](RustPBX)

**A high-performance, software-defined PBX built in Rust.**

All call control is externalized via HTTP/WebSocket/Webhook — routing, media control, and events are programmable in any language. No C modules, no recompilation.

**[GitHub](https://github.com/restsend/rustpbx)** | **[Website](https://miuda.ai)**

> 中文用户请访问AtomGIT平台  https://atomgit.com/restsend/rustpbx  

---

## Quick Start

### Option 1: Docker (recommended)

```bash
mkdir -p rustpbx && cd rustpbx
curl -O https://raw.githubusercontent.com/restsend/rustpbx/main/config.toml.example

docker run -d --name rustpbx --net host \
  -v $(pwd)/config.toml.example:/app/config.toml \
  docker.cnb.cool/miuda.ai/rustpbx:commerce --conf /app/config.toml

# Create the admin account (first time only)
docker exec rustpbx /app/app --conf /app/config.toml \
  --super-username admin --super-password changeme
```

#### Editions

RustPBX ships as four Docker images — the same core, with more addons baked in:

| Edition | Image | Highlights |
|---|---|---|
| Community | `ghcr.io/restsend/rustpbx:latest` | Core PBX + queue / archive / transcript / acme addons |
| Commerce | `docker.cnb.cool/miuda.ai/rustpbx:commerce` | + license platform, branded outbound mail |
| Wholesale | `docker.cnb.cool/miuda.ai/rustpbx:wholesale` | + voice wholesale trading (rates, billing, trunks) |
| Contact Center | `docker.cnb.cool/miuda.ai/rustpbx:cc` | + agents, skill groups, ACD, wallboards |

```bash
# e.g. run the Contact Center edition (pin a release with the versioned tag)
docker run -d --name rustpbx --net host \
  -v $(pwd)/config.toml:/app/config.toml \
  docker.cnb.cool/miuda.ai/rustpbx:cc-0.5.2 --conf /app/config.toml
```

> Commercial editions run in trial mode out of the box; set `[licenses]` in
> your config to activate a key. See the [addon guide](src/addons/README.md).

### Option 2: Build from source

```bash
git clone --recurse-submodules https://github.com/restsend/rustpbx
cd rustpbx
cargo run --release -- --conf config.toml.example
```

Cross-compile for Windows 64-bit (from Linux/macOS):

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu
# output: target/x86_64-pc-windows-gnu/release/rustpbx.exe
```

That's it — the example config boots a full PBX out of the box:

| Access | Value |
|---|---|
| Web Console | http://localhost:8080/console/ |
| SIP Proxy | `udp://localhost:15060` |
| Test extensions | `bob` / `alice`, password `123456` |

> No config at all? `cargo run --release` also works — built-in defaults: HTTP `0.0.0.0:8080`, SQLite, SIP UDP `5060`.

### Verify your install

Dial our live probe from any registered extension (e.g. `bob`) or point an outbound trunk at it — no signup:

| Dial | You get |
|---|---|
| `sip:echo@probe.rustpbx.com` | Answers and echoes your audio back |
| `sip:ivr@probe.rustpbx.com` | IVR menu — press 1 / 2 / * |
| `sip:voicemail@probe.rustpbx.com` | Rings 5s, then records a voicemail |
| `sip:reject` / `busy` / `offline` | 486 / 486 / 480 |

Full SIP + bidirectional RTP, end to end. Interactive tester: **[probe.rustpbx.com](https://probe.rustpbx.com)**

### Minimal config

Want your own `config.toml`? This is all you need:

```toml
http_addr = "0.0.0.0:8080"
database_url = "sqlite://rustpbx.sqlite3"

[proxy]
addr = "0.0.0.0"
udp_port = 5060
modules = ["auth", "registrar", "call"]

[[proxy.user_backends]]
type = "memory"
users = [{ username = "1001", password = "password" }]

[console]
base_path = "/console"
```

---

## Features

| | |
|---|---|
| **SIP & Media** | Full SIP stack (UDP/TCP/WS/TLS/WebRTC), 100rel/PRACK, RTP relay & transcoding, NAT traversal, TLS/SRTP with auto ACME certs |
| **Routing & Control** | HTTP Router (webhook routing decisions), RWI WebSocket (real-time call control), Queue/ACD |
| **AI-Native** | AI agents as native call participants — listen, speak, barge, transfer via WebSocket |
| **Encryption at rest** | Field-level encryption for CDR rows and sensitive config values (pluggable cipher backends, zero migration), read-path masking |
| **Zero-downtime upgrades** | Built-in rolling handover — sub-second port handover, in-dialog relaying, registration handoff, ACD-aware eviction |
| **Multi-node** | Cross-node attended transfers & session-id correlation, cluster CDR single-writer, DB-backed locator with serialized registration recovery |
| **Recording & Analytics** | SipFlow unified SIP+RTP capture, offline transcription (SenseVoice), CDR webhooks |
| **Operations** | Built-in Web Console & WebRTC phone, RBAC, Prometheus metrics, OpenTelemetry |

Performance: 5000 concurrent calls with RTP relay on ~3.8 cores, 0% packet loss — linear scaling. See [benchmark details](tests/bench/bench.md).

---

## Programmable Interfaces

### HTTP Router

Every incoming INVITE calls your webhook. Return JSON to decide routing:

```json
// POST to your webhook: { "call_id": "abc-123", "from": "sip:+861390000@trunk", "to": "sip:400800" }
// Your response:       { "action": "forward", "targets": ["sip:1001@internal"], "record": true }
```

Actions: `forward` · `reject` · `abort` · `spam`

### RWI (Real-time WebSocket Interface)

JSON-over-WebSocket for in-call control: `originate`, `answer`, `hangup`, `bridge`, `transfer`, `play`, `record.start`, queue/ACD commands, supervisor `listen`/`whisper`/`barge`, conference commands, and more.

---

## Documentation

| Guide | Description |
|---|---|
| [Configuration Guide](docs/configuration.md) | All config options |
| [API Integration Guide](docs/api_integration_guide.md) | HTTP Router, Webhooks, Call Control |
| [RWI Protocol](docs/rwi.md) | WebSocket Interface |
| [Outbound Dial SSE API](docs/api_integration_guide.md#outbound-dial-sse) | Predictive outbound dialing |
| [Live Transcript SSE API](docs/api_integration_guide.md#211-live-call-transcription-sse) | Real-time transcription |
| [Engineering Guidelines](docs/engineering_guidelines.md) | Coding standards, collaboration & quality gates ([中文](docs/engineering_guidelines_zh.md)) |

## Contributing

Major features start with an issue — agree the design with the maintainers
before opening a PR. Keep PRs small and focused; mass PRs mixing features
with bulk mechanical changes are not accepted. Commit messages, comments
and logs are English-only; docs ship as English/Chinese pairs. Console UI
is server-rendered templates + Alpine.js + Tailwind — no SPA frameworks.
See the [Engineering Guidelines](docs/engineering_guidelines.md)
([中文版](docs/engineering_guidelines_zh.md)) for the full rulebook.

## Troubleshooting

SIP 401 behind NAT/Docker — set the realm explicitly:

```toml
[proxy]
realms = ["your-public-ip:5060"]
```

Not sure your outbound path works? Dial `sip:echo@probe.rustpbx.com` — if you hear yourself, signaling and RTP are fine.

## Contributors

[@shenjinti](https://github.com/shenjinti) · [@yeoleobun](https://github.com/yeoleobun) · [@dengxiayehu](https://github.com/dengxiayehu) · [@zen2do](https://github.com/zen2do) · [@autopeasant](https://github.com/autopeasant) · [@rgon](https://github.com/rgon) · [@themooer1](https://github.com/themooer1) · [@v0l](https://github.com/v0l) · [@tgeorge06](https://github.com/tgeorge06) · [@umran](https://github.com/umran) · [@davidcforbes](https://github.com/davidcforbes) · [@deweydb](https://github.com/deweydb) · [@zhouhailin](https://github.com/zhouhailin)

## License

Community: MIT · Commercial: [hi@miuda.ai](mailto:hi@miuda.ai) · **https://miuda.ai**

# Addons, Console & Admin

## Admin Console
Built-in web management interface. 

The console allows administrators to monitor system health and manage core platform settings without editing TOML files manually. Key management features include:
- **Platform**: Logging, External IP, and RTP port ranges.
- **Proxy Settings**: Realms, User Authentication Backends, Locator Webhooks, and HTTP Routers with built-in testing tools.
- **Storage**: Media recording paths and S3 bucket integrations.
- **Security**: ACL rule management.

```toml
[console]
base_path = "/console"
# API prefix for REST endpoints (default: "/api")
api_prefix = "/api"
# Static files HTTP path prefix (default: "/static")
static_path = "/static"
session_secret = "change-me-random-string-must-be-long"

# Allow first user to create account?
allow_registration = false

# Cookie security
secure_cookie = false # Set true behind HTTPS proxy

# Default locale and available locales (i18n)
# locale_default = "en"
# [console.locales]
# en = { name = "English", native_name = "English" }
# zh = { name = "Chinese", native_name = "中文" }

# API tokens for programmatic access to console REST APIs
# [[console.api_tokens]]
# token = "api-token-here"
# scopes = ["read", "write"]
# description = "Monitoring script token"

# Optional: override CDN URLs for frontend JS libraries.
# Configuring these to local paths or a nearby CDN mirror can significantly
# speed up page load / first-render time in restricted-network environments.
#
# Default values (loaded from public CDNs when not set):
#   alpine_js   = "https://cdnjs.cloudflare.com/ajax/libs/alpinejs/3.15.0/cdn.min.js"
#   tailwind_js = "https://cdnjs.cloudflare.com/ajax/libs/tailwindcss-browser/4.1.13/index.global.min.js"
#   chart_js    = "https://cdnjs.cloudflare.com/ajax/libs/Chart.js/4.5.0/chart.umd.min.js"
#   jssip_js    = "//jssip.net/download/releases/jssip-3.10.0.js"
#
# alpine_js   = "/static/js/alpine.min.js"
# tailwind_js = "/static/js/tailwind.min.js"
# chart_js    = "/static/js/chart.umd.min.js"
# jssip_js    = "/static/js/jssip.min.js"
```

## AMI (Asterisk Manager Interface)
TCP event stream for legacy integrations.

```toml
[ami]
# IP whitelist
allows = ["127.0.0.1", "10.0.1.10"]
```

## Generic Storage (`[storage]`)
Used by various addons (transcripts, wholesale exports, etc) to store blobs. Distinguishable from Call Recording storage.

```toml
# Local Storage
[storage]
type = "local"
path = "storage/blobs"

# S3 Storage
# [storage]
# type = "s3"
# vendor = "aws"
# bucket = "app-assets"
# region = "us-west-2"
# access_key = "..."
# secret_key = "..."
```

## Archive Addon
Auto-archives old data.

```toml
[archive]
enabled = true
archive_time = "03:00" # HH:MM
retention_days = 90
```

## Phonebook Addon
Serves the extension directory to desk phones as a remote phonebook, so users
can search colleagues by name on the phone and see names for internal calls.
Entries are the extensions (display name, or the number when no name is set)
plus optional static contacts, sorted by name.

| URL | Phones |
|-----|--------|
| `/phonebook/yealink.xml` (alias `fanvil.xml`) | Yealink, Fanvil |
| `/phonebook/snom.xml` | Snom |
| `/phonebook/grandstream/phonebook.xml` | Grandstream (server path `…/phonebook/grandstream`) |
| `/phonebook/phonebook.csv` | CSV import |

```toml
[proxy]
addons = ["phonebook"]

[addons.phonebook]
# path = "/phonebook"          # base path
# sip_auth = true              # HTTP Basic auth with an extension's SIP username/password
# allowed_ips = ["192.168.10.0/24"]  # only these clients may fetch at all
# tokens = ["at-least-16-chars-random"]  # ?token=… or /phonebook/t/<token>/…; needs allowed_ips
# require_tls = false          # refuse plain HTTP
# include_disabled = false     # also list extensions whose login is disabled
# title = "Phonebook"          # shown by Snom

# [[addons.phonebook.contacts]]
# name = "Reception"
# number = "03023125000"
```

Every request must authenticate; the directory is never public:

- **SIP credentials (default):** enter the URL in the phone's remote phonebook
  settings together with its own SIP username and password (HTTP Basic). The
  user must exist in the configured user backends and be enabled.
- **Token:** for provisioning templates without per-phone credentials. A token
  is accepted only from clients inside `allowed_ips` and must be at least 16
  characters; otherwise it is ignored. Tokens in URLs can end up in logs, so
  prefer SIP credentials where the phone supports them.
- `allowed_ips` restricts every request, also those with SIP credentials.
- Failed attempts count towards the `[security.bans]` threshold like SIP
  authentication failures, and banned addresses get `403`.
- Basic auth sends the password in clear text over HTTP; use HTTPS (and
  `require_tls = true`) when phones fetch the directory across untrusted networks.
  Behind a reverse proxy set `trust_forward_headers = true` so the client
  address and scheme are taken from the proxy headers.

## Wholesale Addon
Enable the addon in the proxy configuration.

```toml
[proxy]
addons = ["wholesale"]
```

## Cluster Configuration

Multi-node clustering for high availability. Each node lists **every**
node (including itself — self-resolution matches the local listener
against this list).

```toml
[cluster]
session_registry_backend = "db"   # "db" (default; shared PostgreSQL/MySQL),
                                   # "memory", or "noop"/"disabled"
session_registry_ttl_secs = 3600      # crashed-node reclaim window
session_registry_heartbeat_secs = 30  # per-node batch refresh interval

[[cluster.peers]]
addr = "10.0.0.1"
sip_port = 5060
ami_port = 8080

[[cluster.peers]]
addr = "10.0.0.2"
sip_port = 5060
ami_port = 8080
```

The session registry answers "which node owns call X". Every session
registers its owning node at birth (RAII unregister on hangup); console
and cc REST call commands consult it to forward control requests to the
node hosting the session, with a fan-out to all peers as the fallback.
`GET {ami_path}/cluster/session_owner/{call_id}` resolves a call's owner
(commerce builds).

## Commercial Licenses

Map commercial addons to named license keys.

```toml
[licenses]
[licenses.addons]
wholesale         = "enterprise"
voicemail         = "basic"
ivr_editor        = "enterprise"

[licenses.keys]
enterprise = "LICENSE-KEY-XXXX-XXXX-XXXX"
basic      = "LICENSE-KEY-YYYY-YYYY-YYYY"
```

## RWI (Real-time WebSocket Interface)

Configuration for the RWI subsystem, which provides JSON-over-WebSocket call
control. RWI is enabled whenever a `[rwi]` section is present. See
[RWI Protocol](../rwi.md) for the full protocol reference.

```toml
[rwi]
max_connections = 2000
max_calls_per_connection = 200
orphan_hold_secs = 30
originate_rate_limit = 10

# API tokens for RWI access
[[rwi.tokens]]
token = "my-static-token"
scopes = ["call", "session", "media", "record", "conference", "queue"]
```

## RWI Webhook (`[rwi_webhook]`)

Top-level webhook for RWI real-time events (call started, call ended, media recorded, etc.). Uses the same structure as `[proxy.locator_webhook]`.

```toml
[rwi_webhook]
url = "https://events.example.com/rwi"
events = ["call.started", "call.ended", "media.recorded"]
headers = { "Authorization" = "Bearer token123" }
timeout_ms = 5000
```

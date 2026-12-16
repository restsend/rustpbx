# Field Encryption (rustpbx-crypto, application-layer encryption for persisted sensitive data)

## Overview

rustpbx can encrypt persisted sensitive data at the field level:

| Data | Covered fields | Deliberately not covered |
|---|---|---|
| CDR database rows (`rustpbx_call_records`) | `from_number` / `to_number` / `caller_uri` / `callee_uri` / `rewrite_original_from` / `rewrite_original_to` / `metadata.user_data` / `metadata.trace` / `metadata.connected_callee` / `leg_timeline` | `metadata.sipflow_fragments` (see the signaling boundary note below) |
| CDR database rows — nested bags | `metadata.user_data` (whole subtree as one envelope) and the whole `leg_timeline` column (one envelope): both carried the customer number in plaintext next to the encrypted columns (review 2026-12-16 #2) | `metadata.call_notes` / `acw_*` / `route_name` / media quality (no number-bearing structure; sibling keys must stay plaintext for the SQL fragment merge) |
| CDR JSON files (local / S3 / HTTP storage) | `caller` / `callee` / `fromNumber` / `toNumber` / `rewrite.*` / `metadata` (one envelope blob) | `callerPeer` / `calleePeer` (IP metadata) |
| CC call rows (`cc_calls`) | `customer_phone` — encrypted in its **bare-number form** (the SIP URI userpart when numeric), so deterministic query candidates match number searches; the column is VARCHAR(255), and URI-sized inputs expand past narrow guards. `get_agent_call_history`, `list_csat_calls`, and `get_call_detail` batch-decrypt + display-mask. `disposition` stores the raw hangup reason in plaintext — it is a SQL filter key (the agent history judges it with the same `record_outcome` formula), never a display number | — (`voicemail_box.pin` already stores a one-way password hash) |
| Static credentials (`sip_trunks`, `rustpbx_extensions`, `rustpbx_users`) | `sip_trunks.auth_username` / `auth_password` (DB and generated `trunks.generated.toml`), `rustpbx_extensions.sip_password` (create, update, CSV import), `rustpbx_users.mfa_secret` (raw 20-byte key encoded as `raw:<base64>` before encryption so ciphertext fits `char(64)`, dual-read with legacy Base32) | `extensions.email`, `call_forwarding_destination` |
| Config documents (`config.toml`, `cc.toml`, `observability.toml`, `config_entries` table, FS-generated docs) | string values matching the sensitive-key list, configured `value_markers`, or `cipher.is_encoded(value)` (covers non-sensitive keys such as `database_url`) | structural fields: hosts, names, routing, DTMF keys (`menu_key`, `replay_key`) |

**Contract boundary (2026-12-16, refined after the final review)**: raw SIP
signaling text under `metadata.sipflow_fragments` stays **out of the
encryption/masking scope** — rewriting raw SIP is unreliable and destroys its
troubleshooting value; the numbers inside signaling are gated by the
`call_records/reveal_phone` permission on the sip-flow download instead. The
in-call `metadata.trace` array and `metadata.connected_callee` ARE protected
(whole-value envelopes, see the nested-bags row above), and their numbers are
masked again on the detail-page trace-tab display. The `cdr-json` download is
the authorized raw-data exit: it requires the same
`call_records/reveal_phone` permission as reveal-phone and writes an
`audit::reveal_phone` line (`field = "cdr_json"`).

Out of scope in this release (follow-up work):
`wholesale_cdr`, `voicemail.toml` (sync ad-hoc loaders), archive export, and an
automatic `[cipher.custom]` config factory (embedders inject custom ciphers via
`Config::load_async_with_cipher` and `AppStateBuilder::with_cipher`).

**Keys live entirely outside rustpbx core** — either behind the built-in remote
HTTP backend or inside an embedder-supplied in-process `FieldCipher`
implementation. Algorithms, nonces, and ciphertext formats are defined by the
cipher implementation; rustpbx never hardcodes a single prefix in business logic.

## Configuration

```toml
[cipher]
# Optional literal substrings (e.g. external secret placeholders) that cause
# the config walker to pass the whole string value to the config cipher, even
# under non-sensitive keys such as `database_url`.
value_markers = ["KMS_SECRET["]

# Failure and column-overflow policy for CDR / cc_calls writes:
# "plaintext" (default) | "mask" | "fail_closed"
on_encode_error = "plaintext"

[cipher.http]
endpoint = "https://kms.internal/rustpbx-cipher"   # section absent = HTTP backend off
token = "..."        # or environment variable RUSTPBX_CIPHER_TOKEN
timeout_ms = 2000    # default 2000

[cipher.masking]
enabled = false                    # console settings toggle writes this key
reveal_rate_limit_per_min = 30     # per-operator reveal budget
```

The `[cipher]` section itself is never encrypted (bootstrap problem) — prefer
the environment variable for the token in production.

## Remote service wire contract (built-in HTTP backend)

One logical operation (a batch of CDR rows / one document / one result page)
is **exactly one POST** — it does not scale with the number of fields:

```
POST {endpoint}
Authorization: Bearer {token}
{"op":"enc","scope":"cdr","items":["1001","+8613800138000","sip:a@b"]}
→ 200 {"items":["e1.cdr.<opaque>","e1.cdr.<opaque>","e1.cdr.<opaque>"]}

{"op":"dec","scope":"cdr","items":["e1.cdr.<opaque>"]}
→ 200 {"items":["1001","+8613800138000","sip:a@b"]}
```

Scope values: `cdr` (call records and `cc_calls`), `cfg` (config documents),
`cred` (static credentials: SIP passwords, trunk auth, MFA secrets).

Service-side requirements for `HttpFieldCipher`:

1. `op` is `enc` / `dec`; `scope` selects an **independent key domain**
   (isolated blast radius; cross-scope ciphertext must not decrypt). The
   `cred` domain MUST provision keys before trunk/extension/MFA credential
   encryption is enabled.
2. Response `items[i]` must correspond to request `items[i]`, order
   preserved; empty strings must be returned as-is (rustpbx uses `""` for an
   absent column).
3. Every `enc` response item must have the shape
   `e1.<scope tag>.<non-empty payload>`; `HttpFieldCipher` validates this via
   `is_encoded` and rejects values without its own scope's envelope.
4. Return items that cannot be decrypted as-is (rustpbx warns); never let one
   bad item take down the batch.
5. The payload format is yours; include a version prefix so the service can
   rotate keys.

## Telling encrypted from unencrypted values

### Decryption lifecycle (invariant)

- **Static `config.toml` and CLI commands**: decrypted once inside
  `Config::from_document_async` / `Config::from_document_async_with` (and path
  wrappers `Config::load_async` / `Config::load_async_with_cipher`), used by
  boot, reload, `check-config`, `--super-username`, and `dump`. The in-memory
  `Config` is plaintext from then on: TURN credential minting, S3/sipflow
  uploads, console signing, and the settings UI read plaintext values and
  perform **zero** crypto.
- **Secondary addon TOML files (`observability.toml`, `cc.toml`)**: loaded
  through the shared async helper `config_store::read_addon_toml`, using the
  app's config cipher and `value_markers`.
- **Generated config documents**: every credential-bearing
  `GeneratedConfigStore` carries the config-scoped cipher and `value_markers`
  (threaded from `core.cipher`); reads decrypt, writes encrypt.
  `trunks.generated.toml` is encrypted on write and decrypted on read in both
  DB mode (`config_entries`) and filesystem mode, through the same
  credential-scoped code path: the trunk `username` and `password` are
  enveloped explicitly (the generic sensitive-key walk does not know
  `username` is a credential), and the filesystem export enciphers the
  document before anything on disk moves and then renames a temporary
  sibling into place — a failed encryption leaves the previous file as it
  was. A document an older node wrote in plaintext still loads. The
   reverse does not hold: a node still on the previous version reads an
   enveloped document as literal credentials. In filesystem mode each node
   writes its own file, so only that node is affected. In DB mode
   (`generated_db = true`) the document is shared through `config_entries`:
   the first upgraded node to export it breaks trunk authentication on
   every node not yet upgraded, so upgrade all nodes together, never one at
   a time. Categories
  without credentials today (queue / ivr / cc_transfer / forwarding / acd
  policies) stay passthrough.
- **CDR rows and files**: encrypted on every write, decrypted in one batch per
  page on console/CC reads. With encryption disabled the CDR JSON file is
  byte-identical to the pre-encryption format. A degraded write
  (`on_encode_error` = `plaintext` / `mask` during an outage) leaves the
  file's `metadata` an object, so it still parses as a `CallRecord`; under
  `mask` the number-shaped strings inside `metadata` are masked as well.

### Per-value gate (`FieldCipher::is_enabled` and `FieldCipher::is_encoded`)

Every read and write asks the active cipher instance directly — no schema flag,
no migration, and no hardcoded global prefix in business logic:

- When `cipher.is_enabled()` is `false` (`IdentityCipher`), write paths store
  values unchanged and skip envelope checks.
- When `cipher.is_enabled()` is `true`, `cipher.is_encoded(value)` decides
  whether a string is already ciphertext in that scope:
  - `HttpFieldCipher` recognizes `e1.<scope tag>.<non-empty payload>`.
  - Custom in-process implementations can recognize their own compact format
    (for example a 60-character native self-describing ciphertext with no `e1.`
    prefix, fitting directly into `VARCHAR(64)` / `CHAR(64)` columns with zero
    DDL).
- Values where `is_encoded(value)` is `false` are treated as plaintext (legacy
  / degraded / disabled) and pass through on read with zero crypto calls.
- **Mixed old/new data in the same table or document is by design**, judged
  value by value; rows never affect each other.

### Edge values

- Empty strings never reach the cipher and always pass through (preserving
  `Option<String>` column-absent semantics).
- Column capacity guard: when a ciphertext exceeds the target column width
  (e.g. `from_number` / `cc_calls.customer_phone` at `VARCHAR(64)`), the
  configured `on_encode_error` policy decides the stored value (`plaintext`,
  `mask`, or `fail_closed`), with a rate-limited warn.
- `rustpbx_users.mfa_secret` (`CHAR(64)`): before encryption the 32-character
  Base32 enrollment secret is decoded to its raw 20-byte key and wrapped as
  `raw:<unpadded-base64>` (31 chars) so compact ciphertexts stay within 64
  characters. Enrollment rejects any ciphertext wider than 64 characters before
  writing to the database. Verification supports dual-read of both encrypted
  `raw:...` values and legacy plaintext Base32 secrets.

### Operator audit (built-in `e1.` HTTP format)

```sql
-- Unencrypted CDR backlog by day
SELECT DATE(started_at) d, COUNT(*) FROM rustpbx_call_records
WHERE from_number IS NOT NULL AND from_number NOT LIKE 'e1.cdr.%'
GROUP BY d ORDER BY d;

-- Secret-bearing config docs not yet encrypted
SELECT category, entry_name FROM config_entries
WHERE content LIKE '%password%' AND content NOT LIKE '%e1.cfg.%';
```

CDR files: `grep -L 'e1.cdr.' *.json`.

**Existing data is never re-encrypted automatically**: rows written after
enabling are encrypted; historical rows stay plaintext and read fine (mixed
storage coexists). Backfilling requires an explicit batch job; none is provided
today.

## Failure policies (per domain)

| Domain | Policy | Rationale |
|---|---|---|
| CDR rows, CDR JSON files, `cc_calls.customer_phone` writes | Controlled by `[cipher] on_encode_error`:<br>- `"plaintext"` (default): store plaintext + warn (availability-first)<br>- `"mask"`: store display-masked value (`DefaultMasker`) + warn (row kept, original number never stored)<br>- `"fail_closed"`: refuse the write + warn (live call unaffected; persistence is async) | Lets deployments choose between availability and strict no-plaintext compliance |
| CDR / `cc_calls` reads | undecryptable values returned as-is + warn | reads never crash because of crypto |
| Static credential writes (`sip_trunks`, `extensions`, `mfa_secret`) & credential reads (`user_extension`, MFA login) | **always fail-closed** | never silently persist plaintext credentials or bypass auth during an outage |
| Config document writes (`config_entries`, generated files) | **always fail-closed** | operator action; never silently write plaintext secrets |

## Sensitive-key list and value markers for config documents

A config document walk (recursive over TOML/JSON) collects a string value when
**any** of the following holds:

1. Its key name (case-insensitive) equals or ends with a sensitive stem:
   `password` / `passwd` / `secret` / `secrete` / `access_key` / `secret_key` /
   `private_key` / `session_secret` / `api_key` / `token` (plus plural forms
   such as `tokens`; array elements inherit the naming key's sensitivity).
   Bare `key` is intentionally excluded so DTMF settings such as `menu_key` and
   `replay_key` are never treated as secrets.
2. The string contains any configured `[cipher] value_markers` substring
   (supports both whole-value placeholders and embedded placeholders inside
   connection URLs such as `database_url = "mysql://u:KMS_SECRET[...]@h/db"`).
3. `cipher.is_encoded(value)` is `true` (so encrypted values under non-sensitive
   keys such as `database_url` always decrypt on load).

Content that fails to parse (not TOML/JSON) passes through byte-faithful;
documents with no collected values are never re-serialized.

## Reload behavior

| Old → New | Behavior |
|---|---|
| off → on / endpoint or token change | adopted; the shared runtime swaps targets in place, long-lived consumers rebuild nothing |
| on → off (`Retain`) | **refused** for the HTTP endpoint: previous handles kept + ERROR log (identity decoding would orphan stored envelopes — restart to disable). Fresh `masking`, `value_markers`, and `on_encode_error` settings from the reloaded config are preserved. |
| embedder-injected handles | untouched by reload; the embedder drives them (`AppStateInner::update_cipher`) |

After an endpoint change, old envelopes are decrypted through the **new**
endpoint too — the service must keep serving the old domain keys.

## Cluster deployment and rollback

- Nodes sharing `config_entries` must move to the new image **and** cipher
  service / key version in the same window.
- Mixed-version window: encrypted docs written by new nodes surface as raw
  ciphertext on old nodes.
- Rolling back to an image without this feature makes encrypted docs unreadable
  (the keyed service must stay up; re-save affected docs manually, or accept
  re-entering the configuration after rollback).

## Third-party embedding (in-process custom cipher)

```rust
use std::sync::Arc;
use rustpbx::config::Config;
use rustpbx::app::AppStateBuilder;
use rustpbx::crypto::{CipherHandles, FieldCipher, OnEncodeError};

#[async_trait::async_trait]
impl FieldCipher for MyCompanyKms {
    fn is_enabled(&self) -> bool { true }

    fn is_encoded(&self, value: &str) -> bool {
        // Recognize your own ciphertext or placeholder format (no `e1.` required).
        value.starts_with("MYKMS:")
    }

    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        // One batched call / in-process operation.
        todo!()
    }

    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        // Values where `is_encoded` is false pass through unchanged;
        // undecryptable values pass through with a warn.
        todo!()
    }

    // Optional: return deterministic ciphertext candidates (current + rotated
    // key versions) so console/CC exact number search matches encrypted rows.
    async fn encode_for_query(&self, _plaintext: &str) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    // Optional: default is OnEncodeError::Plaintext (AppStateBuilder also wraps
    // the CDR handle with WritePolicyCipher according to `[cipher] on_encode_error`).
    fn on_encode_error(&self) -> OnEncodeError {
        OnEncodeError::Plaintext
    }
}

let cfg_cipher = Arc::new(MyCompanyKms::for_config());
let cfg = Config::load_async_with_cipher("config.toml", cfg_cipher.clone(), vec!["KMS_SECRET[".into()]).await?;

let app = AppStateBuilder::new()
    .with_config(cfg)
    .with_cipher(CipherHandles {
        cdr: Arc::new(MyCompanyKms::for_cdr()),
        config: cfg_cipher,
        credential: Arc::new(MyCompanyKms::for_credential()),
    })
    .build()
    .await?;
```

Injected handles are never replaced by reload. Trait details live in the
`rustpbx_crypto` crate documentation.

**Batch contract**: `encode_many` / `decode_many` must return exactly one
result per input value (`values[i]` maps to `results[i]`). A batch that
comes back short is refused by every consumer — the config walk, the CDR
file and row paths, the capacity guard and the credential writes — instead
of being zipped onto the values (which would store an unencoded tail or
blank a column).

## Display masking and the reveal-phone exit

Bulk and default console / CC reads (call-record list, CSV export, detail,
cdr-json download, file parse, CC `get_agent_call_history`, `list_csat_calls`,
`get_call_detail`) batch-decipher the page (one `decode_many` call per page)
and then apply display masking, so full numbers never leave the server in bulk.
Masking is independent of the storage cipher — plaintext deployments get the
same protection.

- Rules (`DefaultMasker`): SIP/tel URIs — mask only the digit runs inside the
  userinfo; 11-digit CN mobile — keep first 3 / last 4 (`138****8000`); other
  numbers of 7+ digits — keep first 3 / last 2; internal extensions (≤6 digits)
  stay readable.
- When `[cipher.masking] enabled = false` (default) values pass through
  unmasked; the console settings toggle persists this key into the on-disk raw
  document and triggers a reload (cipher values preserved byte-for-byte).
- Single-field plaintext exit:
  `POST /call-records/{id}/reveal-phone` with body
  `{"field": "from_number" | "to_number" | "caller_uri" | "callee_uri"}`
  — strictly one field, batch bodies rejected by the deserializer.
  Gates: dedicated RBAC permission (`call_records/reveal_phone`, decoupled from
  plain call-record view), per-operator sliding-window rate limit (429 on
  exceed), audit log line (target = `audit::reveal_phone`: operator id/username,
  record id, call id, field, `client_ip` — **never the revealed value**), and
  `Cache-Control: no-store, private` on the response.
- Raw SIP flow download (`GET /call-records/{id}/sip-flow`): raw SIP signaling
  contains unmasked numbers, so this endpoint enforces the same
  `call_records/reveal_phone` permission and writes an `audit::reveal_phone`
  log entry (`field = "sip_flow"`, with `client_ip`).

## Known limitations (deliberate trade-offs)

1. **Number search**: under randomized encryption, equality and `LIKE` search
   by number cannot match ciphertext (`call_id` / time-range search is
   unaffected). Deterministic cipher implementations can override
   `FieldCipher::encode_for_query` to return candidate ciphertexts; console
   call-record queries (`q` / `caller` / `callee`) and CC agent call history
   (`caller` / `callee`) then match those candidates with `IN (...)` (and
   `AND BINARY ... IN (...)` on MySQL so `utf8mb4_unicode_ci` keeps index
   usage while enforcing case-sensitive Base64 matching), alongside the legacy
   plaintext filter.
2. **Report metrics**: dashboard `COUNT(DISTINCT)` over from/to inflates to
   roughly the row count under randomized ciphertext — such metrics are
   unusable while randomized encryption is on.
3. **Column capacity guard**: values whose ciphertext exceeds `VARCHAR(64)`
   fall into `on_encode_error` (`plaintext`, `mask`, or `fail_closed`). Custom
   in-process ciphers without the `e1.<tag>.` prefix can store 60-char native
   ciphertexts directly inside `VARCHAR(64)` / `CHAR(64)` with zero DDL.
4. The `metadata` column stays structurally plaintext inside the DB row: the
   sibling keys (`sipflow_fragments`) are merged by a SQL-level expression,
   and the signaling raw text inside them is out of scope by contract. The
   number-bearing nested bags (`metadata.user_data`, `leg_timeline`) ARE
   enveloped (see the overview table); the post-call metadata updates
   (signaling fragment registration, trace appends, JSONL URL) compose under
   a row lock in Rust so they do not need any JSON functions on the
   database.

# Field Encryption (rustpbx-crypto, application-layer encryption for persisted sensitive data)

## Overview

rustpbx can encrypt persisted sensitive data at the field level:

| Data | Covered fields | Deliberately not covered |
|---|---|---|
| CC call rows (`cc_calls`) | `customer_phone` — encrypted at persist through the CDR scope; the CSAT list and call-detail endpoints decrypt + display-mask | — (voicemail_box.pin already stores an argon2/bcrypt hash, never plaintext — envelope-encrypting a one-way hash adds no protection) |
| CDR database rows (`rustpbx_call_records`) | `from_number` / `to_number` / `caller_uri` / `callee_uri` / `rewrite_original_from` / `rewrite_original_to` | `metadata` / `tags` / `leg_timeline` (SQL-level JSON merges depend on the plaintext structure) |
| CDR JSON files (local / S3 / HTTP storage) | `caller` / `callee` / `fromNumber` / `toNumber` / `rewrite.*` / `metadata` (one envelope blob) | `callerPeer` / `calleePeer` (IP metadata) |
| Config documents (`config_entries` table or FS-generated docs) | string values whose key names hit the sensitive-key list (below) | structural fields: hosts, names, routing |

Out of scope (not wired yet; pure follow-up work now that the trait exists):
`wholesale_cdr`, `cc_calls` and other first-party tables.

**Keys live entirely on the remote service** — rustpbx stores no key material
locally. Algorithms, nonces and the envelope payload format are defined by the
service; rustpbx only understands the outer envelope (below).

## Configuration

```toml
[cipher.http]
endpoint = "https://kms.internal/rustpbx-cipher"   # section absent = encryption globally off
token = "..."        # or environment variable RUSTPBX_CIPHER_TOKEN
timeout_ms = 2000    # default 2000
```

The `[cipher]` section itself is never encrypted (bootstrap problem) — prefer
the environment variable for the token in production.

## Remote service wire contract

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

Scope values: `cdr` (call records), `cfg` (config documents), `cred`
(static credentials: SIP passwords, trunk auth, MFA secrets).

Service-side requirements:

1. `op` is `enc` / `dec`; `scope` selects an **independent key domain**
   (isolated blast radius; cross-scope ciphertext must not decrypt). The
   `cred` domain MUST provision keys before trunk/extension/MFA
   credential encryption is enabled.
2. Response `items[i]` must correspond to request `items[i]`, order
   preserved; empty strings must be returned as-is (rustpbx uses "" for an
   absent column).
3. Every `enc` response item must have the shape
   `e1.<scope tag>.<non-empty payload>`; rustpbx refuses to persist any value
   without its own scope's envelope (whole batch fails into the failure
   policy).
4. Return items that cannot be decrypted as-is (rustpbx warns); never let one
   bad item take down the batch.
5. The payload format is yours; include a version prefix so the service can
   rotate keys.

## Telling encrypted from unencrypted values

### Decryption lifecycle (invariant)

- **Static `config.toml`**: decrypted exactly once — inside
  `Config::from_document_async`, which only the boot / reload path calls.
  The in-memory `Config` is plaintext from then on: TURN credential minting,
  S3/sipflow uploads, console signing and the settings UI read plaintext
  values and perform **zero** crypto. The next decryption happens only when
  a reload re-runs the load path.
- **Generated config documents**: every `GeneratedConfigStore` carries an
  explicit config-scoped cipher (`with_cipher`, threaded from the app's
  `core.cipher`); reads decrypt, writes encrypt. Categories without
  credentials today (queue / ivr / cc_transfer / forwarding / acd policies)
  are deliberately attached passthrough — see `GeneratedConfigStore::with_cipher`.
  Known v1 follow-up: `trunks.generated.toml` (auth_password) stays
  plaintext because the proxy trunk loader has no AppState access yet; the
  credential also lives in the `sip_trunks` DB column, so the exposure is
  unchanged.
- **CDR rows and files**: encrypted on every write, decrypted on every read.

### Per value (the only rule the system uses)

Every read and write goes through the envelope-prefix gate
(`is_envelope_for`). No schema flag, no migration:

| Shape | Verdict | Handling |
|---|---|---|
| `e1.cdr.xxx` / `e1.cfg.xxx` | ciphertext of this domain | skipped on write (idempotent); sent for decryption on read |
| no prefix | plaintext (legacy / degraded / disabled) | passthrough, zero cost |
| `e1.<other tag>.` prefix | foreign-domain value | passthrough + warn |
| right prefix, bad payload | undecryptable | passthrough + warn |

**Mixed old/new data in the same table or document is by design**, judged
value by value; rows never affect each other. Misjudgment is safe: a real
plaintext value that happens to match the prefix (very unlikely) is sent to
the service, fails to decrypt, and comes back unchanged — one wasted
round-trip.

### Edge values

- Empty strings never reach the service and always pass through (exact
  round-trip for the `Option<String>` column-absent semantics).
- Column capacity guard: when the ciphertext exceeds the column width
  (`from_number` is VARCHAR(64) — with the `e1.cdr.` prefix that means
  numbers longer than 15 characters, plus some long URIs) the **plaintext is
  stored instead**, with a rate-limited warn. A CDR row is never lost to
  encryption.

### Operator audit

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
storage coexists). Backfilling would need an explicit batch job (the upsert
channel already exists — note it refreshes `updated_at`); none is provided
today.

## Failure policies (per domain)

| Domain | When the service is down | Rationale |
|---|---|---|
| CDR writes | **store plaintext** + rate-limited warn (whole batch, no row lost) | call-path availability first |
| CDR reads | undecryptable values returned as-is | reads never break because of crypto |
| config document writes | **the save fails outright** | operator action; never silently store plaintext secrets |

## Sensitive-key list for config documents

A value's key name (recursive over TOML/JSON, case-insensitive) is sensitive
when it equals or ends with: `password` / `passwd` / `secret` / `secrete` /
`key` / `access_key` / `private_key` / `session_secret` / `api_key` /
`token`. Plural key names (`tokens`) match through the singular stem; array
elements inherit the naming key's sensitivity (`tokens = ["a"]` encrypts
each element). Content that fails to parse (not TOML/JSON) passes through
byte-faithful; documents with no sensitive hit are never re-serialized.

## Reload behavior

| Old → New | Behavior |
|---|---|
| off → on / endpoint or token change | adopted; the shared runtime swaps targets in place, long-lived consumers rebuilt nothing |
| on → off | **refused**: previous handles kept + ERROR log (identity decoding would orphan every stored envelope — one-way door; restart to disable) |
| embedder-injected handles | untouched by reload; the embedder drives them (`AppStateInner::update_cipher`) |

After an endpoint change, old envelopes are decrypted through the **new**
endpoint too — the service must keep serving the old domain keys.

## Cluster deployment and rollback

- Nodes sharing `config_entries` must move to the new image **and** endpoint
  in the same window.
- Mixed-version window: encrypted docs written by new nodes surface as
  envelope strings on old nodes.
- Rolling back to an image without this feature makes encrypted docs
  unreadable (the keyed service must stay up; re-save affected docs manually,
  or accept re-entering the configuration after rollback).

## Third-party embedding

```rust
use rustpbx::crypto::{FieldCipher, CipherHandles};

#[async_trait::async_trait]
impl FieldCipher for MyCompanyKms {
    async fn encode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> { /* one RTT for the whole batch */ }
    async fn decode_many(&self, values: &[&str]) -> anyhow::Result<Vec<String>> {
        // Contract: values without your envelope format pass through
        // unchanged (legacy plaintext, zero RTT); undecryptable values pass
        // through with a warn; this method must not return Err.
    }
}

let app = AppStateBuilder::new()
    .with_config(cfg)
    .with_cipher(CipherHandles {
        cdr: Arc::new(MyCompanyKms::new()),
        config: Arc::new(MyCompanyKms::new()),
    })
    .build()
    .await?;
```

Injected handles are never replaced by reload. Trait details live in the
`rustpbx_crypto` crate documentation (including a `no_run` example).

## Display masking and the reveal-phone exit (P0-5)

Bulk and default console reads (list, CSV export, detail, cdr-json
download, file parse) decipher values and then apply display masking, so
full numbers never leave the server in bulk. Masking is independent of
the storage cipher — plaintext deployments get the same protection.

```toml
[cipher.masking]
enabled = false                    # console settings toggle writes this key
reveal_rate_limit_per_min = 30     # per-operator reveal budget
```

- Rules (DefaultMasker): SIP/tel URIs — mask only the digit runs inside
  the userinfo; 11-digit CN mobile — keep first 3 / last 4
  (`138****8000`); other numbers of 7+ digits — keep first 3 / last 2;
  internal extensions (≤6 digits) stay readable.
- When `enabled = false` (default) values pass through unmasked; the
  console settings toggle persists this key into the on-disk raw document
  and triggers a reload (cipher envelopes preserved byte-for-byte).
- The single plaintext exit is
  `POST /call-records/{id}/reveal-phone` with body
  `{"field": "from_number" | "to_number" | "caller_uri" | "callee_uri"}`
  — strictly one field, batch bodies rejected by the deserializer.
  Gates: dedicated RBAC permission (`call_records/reveal_phone`,
  decoupled from plain call-record view), per-operator sliding-window
  rate limit (429 on exceed), audit log line
  (target = `audit::reveal_phone`: operator id/username, record id,
  call id, field, client ip — **never the revealed value**), and
  `Cache-Control: no-store, private` on the response.
- Third parties can replace the rules by injecting a masker
  (`CoreContext.masking`); the default rules live in
  `rustpbx_crypto::masking::DefaultMasker`.

## Known limitations (deliberate trade-offs)

1. **Number search is gone**: console/AMI equality and LIKE search by number
   no longer matches ciphertext (accepted; call_id / time-range search is
   unaffected).
2. **Report metrics**: dashboard `COUNT(DISTINCT)` over from/to inflates to
   roughly the row count under randomized ciphertext — such metrics are
   unusable while encryption is on.
3. **Numbers longer than 15 characters** (and some long URIs) hit the
   capacity guard and stay plaintext.
4. The `metadata` column stays plaintext inside the DB row (SQL JSON merge
   constraint); its sensitive content is covered by the CDR JSON file.

# RustPBX Engineering Guidelines

Normative for all RustPBX repos: `rustpbx` (core), `rustpbx-cc`,
`rustpbx-wholesale`, `rustpbx-commerce`. 中文版:
[engineering_guidelines_zh.md](engineering_guidelines_zh.md).
Cite rules by number in review (e.g. "violates §10.2"). Rules override
personal style; conflict with an upstream dependency -> open an issue.

## 1. Collaboration (issue first)

- 1.1 Major feature = issue BEFORE PR: new protocol surface (SIP/SIMPLE/media), new config domain, new addon, schema change, call/session control-flow change, wire or report-semantics change. Issue states: motivation, design sketch, RFC basis (§10.1), acceptance gates (§12.2).
- 1.2 Agree the design with maintainers in the issue before opening the PR. Un-agreed major PRs are closed.
- 1.3 No mass PRs. One topic per PR. Don't mix a feature with bulk mechanical changes (renames, formatting, dep bumps); bulk changes need an issue first.
- 1.4 PR description links the issue and lists gates run.
- 1.5 Push to shared branches and release cadence are maintainer decisions. Never force-push a shared branch.

## 2. Commits

- 2.1 Conventional Commits: `type(scope): summary`. Types: feat, fix, refactor, perf, test, docs, build, revert, chore. Scope = domain/module (`fix(rwi):`).
- 2.2 English only: commit messages, comments, doc comments, identifiers, log and error strings. Chinese belongs in `_zh` docs (§14.1) only.
- 2.3 One logical change per commit. No per-file commits, no `wip` / debug snapshots — squash fixups before landing.
- 2.4 No task codes, ticket ids, campaign names, or personal names.
- 2.5 Dependency upgrades are separate commits with their own gates.

## 3. Rust code

- 3.1 No enterprise layering. No Controller/Service/Repository/DTO tiers, no single-impl traits "for later", no builder-of-builders. Module = domain; helpers next to their caller; extract on the second real caller.
- 3.2 Inject state. Business/app state lives in `AppState` or constructor params; never globals (§4.1). Parse config once into typed structs, pass down.
- 3.3 Fail closed at security/auth/persistence edges. Never fail silently when parsing external data — at least one `warn!` with the raw input. `thiserror` at typed boundaries, `anyhow` at edges.
- 3.4 `cargo check --all-targets`: no new warnings. `--no-default-features`: must compile. Addon features depend on `console` — keep every feature combo compiling.
- 3.5 No speculative generality: no knob without a consumer, no event without a subscriber, no wrapper with one call site.
- 3.6 No proprietary strings: no company/customer/codename/patent identifiers in code, protocol, config defaults, or fixtures. Fixtures: `alice`/`bob`/`Vendor-*`.

## 4. Global state, blocking, data loss

- 4.1 No new `static` state — including `OnceLock`, `once_cell::Lazy`, `LazyLock`, `lazy_static!` — for business OR infrastructure. Only allowed new static: test-local `static LOCK: Mutex<()>`. Legacy inventory (Appendix A) is closed; migrate a row when you touch that file.
- 4.2 No new `spawn_blocking` / `block_in_place`. Blocking work -> `tokio::fs`, dedicated task + bounded channel, or media runtime. Legacy sites (Appendix B) migrate on touch.
- 4.3 Bounded queues never drop silently. State the overflow policy in code (shed-to-newest / drop-oldest+counter / reject / block) and account for drops (counter and/or log sufficient to reconstruct the loss). Never pace a producer by downstream backpressure alone — pace by wall clock.
- 4.4 Spawned tasks: use repo task accounting (`utils`), hold a `CancellationToken`, guarantee exit. Suites assert task-count drift returns to baseline.
- 4.5 Changing a `DashMap`/registry table adds or updates a test asserting the cleanup path empties it.

## 5. Logs

- 5.1 Call-path logs carry session/call id — enter the per-session tracing span (`traceid`/`spanid`), don't print ids ad hoc.
- 5.2 `error` = operator must act; `warn` = degraded (throttle repeats); `debug`/`info` = forensics. Structured fields where consumed downstream.
- 5.3 Nothing disappears silently: file-log drops reported via metrics/sampling; shutdown drains and reports what it abandoned.

## 6. Metrics & time

- 6.1 [`reporting.md`](reporting.md) is the single source of truth for every user-visible metric (definitions, tables, buckets, tz, delta vs cumulative, cluster SUM/MAX/AVG). Handlers must not define private formulas.
- 6.2 A metric change = implementation + `reporting.md` entry + contract test in the same commit (anchor-scan tests exist — follow the nearest).
- 6.3 Interval charts aggregate delta columns. Read `reporting.md` before touching any counting path (wait/talk relations, duplicate-row direction precedence live there).

## 7. Config & reload

- 7.1 Register every new config section in [`config-reload-matrix.md`](config-reload-matrix.md) with class Hot / NewSession / RestartRequired.
- 7.2 Reload validates before swap: invalid config -> 4xx, live state untouched.
- 7.3 Hot paths never query the DB per request. Read in-memory snapshots refreshed by events/reload; DB is for durability + cross-node facts.
- 7.4 Zero-config boot is a contract (`config.toml.example` boots a full PBX). Changing a default is a behavior change (§1.1).

## 8. Storage

- 8.1 No DDL on existing tables (no alter/drop/rename, no behavior-changing index rewrites). Additive only: new tables, or nullable columns via migration (models + migration in one commit).
- 8.2 Create indexes with separate statements (SQLite renders inline table constraints illegally — real incident). Idempotent migrations (`has_index` guards); rollback reachable.
- 8.3 Row ownership follows §13.3 (single writer).

## 9. Dependencies & portability

- 9.1 Pure Rust by default. Only sanctioned C build: bundled SQLite (`libsqlite3-sys` via sqlx). Crypto is pinned to `ring` in rustls/tokio-rustls/ rcgen — do not switch provider. (`aws-lc-sys` may appear in the lockfile from optional resolution paths — keep it unselected.)
- 9.2 A dep whose build runs `cc`/`cmake`/`pkg-config` or links C must: justify in the PR, be behind a NON-DEFAULT feature, state Linux/macOS/Windows impact. Prefer pure Rust even at some perf cost.
- 9.3 No FFI: no new `-sys` crate, no `dlopen`, no C/C++ shim.
- 9.4 Linux, macOS, Windows must build (`windows-gnu` cross-compile documented in README). Platform code is `cfg`-gated with a fallback.
- 9.5 No RPC framework, Redis, or message broker. Interface tier = HTTP (axum) + WebSocket + webhook; cross-node coordination = HTTP endpoints + shared DB facts.

## 10. Protocol (SIP / SIMPLE / HTTP)

- 10.1 RFC first. Before conference, broadcast, presence (SIMPLE), dialog, MWI, REFER, or session-timer work, read the RFCs and record the choice in the issue. Set: 3261, 3264, 3265/6665, 3515/3891, 3842, 4235, 3326, 4028, 7433, 8445. Deviation must list RFCs checked and why they don't fit.
- 10.2 No new `X-*` headers as a protocol mechanism. Carrier priority: standard header > RFC 7433 UUI params > console WS/HTTP (private plane) > ~~X-*~~. Only exemption: operator-configurable header NAME knob (e.g. `[proxy.jwt_auth].sip_header_name`).
- 10.3 Enforcement: `scripts/check_no_custom_headers.sh` baseline in CI (copies in sibling repos) + runtime wire-lint e2e on the live call path. Test fixtures use `Vendor-*` names.

## 11. UI

- 11.1 Server-rendered minijinja templates + Alpine.js + Tailwind (`frontend/console.input.css`). No Vue, no React, no SPA framework, no bundler in shipped artifacts.
- 11.2 `node` only for local dev checks (`scripts/check_console_js.mjs`); not a CI gate, never a runtime dep.
- 11.3 All UI copy via i18n keys (`locales/{en,zh,de,ar,ja}.toml`). Guard tests construct each locale in isolation (no default-language fallback).
- 11.4 New pages get a real-browser smoke pass before merge (template tests don't catch lifecycle/interaction bugs).

## 12. Tests & gates

- 12.1 Code/tests separated: unit tests may be `#[cfg(test)]` in `src`; integration/e2e live in `tests/` and MUST be registered in `Cargo.toml` `[[test]]` (unregistered file never compiles — recurring trap). CC-domain tests go to `rustpbx-cc`, wholesale to `rustpbx-wholesale`.
- 12.2 Gates (CI enforces most; run all locally for a major PR):

| Gate | Command |
|---|---|
| lib tests | `RUST_MIN_STACK=33554432 cargo test --workspace --lib` |
| e2e | `cargo test --test e2e_core` (+ `step_ivr_trace_e2e`, `rolling_handover`) |
| sleep lint | `bash scripts/check_test_sleeps.sh` |
| header lint | `bash scripts/check_no_custom_headers.sh` |
| assertion lint | `python3 regression/scripts/check_assertion_quality.py` |
| feature hygiene | `cargo check --no-default-features` |
| sibling repos | `cargo check --all-targets` in rustpbx-cc / rustpbx-wholesale after a core seam change |

- 12.3 Test-quality rules:
  - Regression test must fail without the fix (revert once to verify).
  - Poll on conditions, never fixed sleeps (sleep lint baselines exceptions).
  - Consume events accumulatively — "find next match" drains and drops siblings.
  - Parsing someone else's serialized data: closed-loop from the real producer object, never hand-written wire strings.
  - Adding a required config field: sweep ALL literal constructors, including sibling-repo tests (`cargo check --lib` skips `cfg(test)`).

## 13. Architecture & multi-node

- 13.1 Domain ownership: core has no CC/wholesale vocabulary (no agent/skill/SLA names). Cross-domain via trait seams (`AgentRegistry`, `QueueLocationEnricher`, addon hooks). Addon crates own their tests + console pages.
- 13.2 Every shared state documents: which node owns it (`instance_id`/home node), how it is rebuilt (DB row / event replay), behavior during mixed-version rollout.
- 13.3 Single writer per logical record (cluster CDR single-writer precedent).
- 13.4 Mixed-version changes in 3 steps: stop emitting old form -> dual-read one window -> delete. Never assume atomic cluster upgrades.
- 13.5 Long-lived tasks/connections define drain/rolling behavior (SIGTERM path, eviction, in-dialog relay). Reference: `rolling-handover.md`.

## 14. Docs

- 14.1 Feature/config docs ship bilingual: `<topic>.md` + `<topic>_zh.md`. Existing Chinese-first docs (e.g. `reporting.md`) keep form but stay in sync with the English counterpart. Update both in the same change.
- 14.2 Behavior changes update the matching contract doc in the same PR: `reporting.md`, `config-reload-matrix.md`, `rwi_events_reference*.md`, `session_id_correlation.md`, `docs/config/`. Enforced by anchor-scan tests.
- 14.3 New `.md` files need `git add -f` (repo gitignores `*.md`).

## Appendix A — legacy `static` inventory (closed, audit 2026-12-22)

| Location | Holds | Migration direction |
|---|---|---|
| `src/call_errors.rs:175` | `REGISTRY: OnceLock<CallErrRegistry>` | inject registry handle at boot |
| `src/log_reload.rs:256,258` | `LOG_FILTER_HANDLE`, `LOG_LEVEL_STATE` | one `LogReloadHandle` handed to builder |
| `src/db_report.rs:47` | `THROTTLE` | throttle state on reporter handle |
| `src/call/session_id.rs:475,490` | `SETTINGS`, `SETTINGS_TEST_LOCK` | server `ArcSwap` slot (like `recording_policy_slot`) |
| `src/call/app/ivr/provider.rs:346` | `RESUME_DOWNGRADED_ENDPOINTS` | app-scoped provider state |
| `src/untracked_tasks.rs:11` | `UNTRACKED_SPAWN_COUNTS` | merge into `utils` task accounting |
| `src/log_search.rs:38` | `SEARCH_SLOT` | `AppState` |
| `src/license.rs:70,73` | `LICENSE_CACHE`, `STARTUP_LICENSE_RESULTS` | addon/license-manager state |
| `src/rwi/mod.rs:28` | `GLOBAL_GATEWAY` | builder-injected gateway ref |
| `src/handler/middleware/clientaddr.rs:20` | `TRUST_FORWARDED_HEADERS` | read via server slot |
| `src/metrics.rs:198` | `START_TIME` | registry construction |
| `src/proxy/call.rs:2722,3121` | cached `reqwest::Client` ×2 | build in server context, pass down |
| `src/proxy/routing/matcher.rs:1078` | `REGEX_CACHE` | routing-snapshot-owned cache |
| `src/proxy/sip_contact.rs:14` | `LOCAL_INTERFACE_IP` | computed at server build, on config |
| `src/proxy/number_pool.rs:16` | `USAGE` LRU | `AppState` |
| `src/sip_telemetry.rs:45` | `GLOBAL` telemetry sink | builder injection |
| `src/addons/observability/mod.rs:42` | `PROMETHEUS_HANDLE` | addon state |
| `src/shutdown.rs:33` | `DRAINING` | shutdown-manager handle |
| `src/utils.rs:19` | `INSTANCE_ID` | boot-pinned; migrate when injector seam exists |
| `src/utils.rs:301,325` | `GLOBAL_TASK_COUNT`, `TASK_LOCATIONS` | injected task-accounting registry |
| `src/utils.rs:451` | `RWI_WEBHOOK_RUNTIME` | runtime handle seam |
Test-local `static LOCK` guards are permitted, not in inventory.
## Appendix B — legacy `spawn_blocking` (closed)

| Location | Does | Migration |
|---|---|---|
| `src/console/handlers/setting.rs:4929` | config file write | `tokio::fs` |
| `src/log_viewer.rs:437` | positioned log read | task + bounded channel, or `tokio::fs` |
| `src/log_search.rs:783` | log search scan | task with bounded output |
## Appendix C — gate scripts

| Script | Enforces | Where |
|---|---|---|
| `scripts/check_test_sleeps.sh` | new fixed sleeps in tests (baselined) | CI |
| `scripts/check_no_custom_headers.sh` | `X-*` name/count baseline | CI + sibling copies |
| `regression/scripts/check_assertion_quality.py` | assertion quality | CI |
| `scripts/check_console_js.mjs` | console inline JS | local only (node) |

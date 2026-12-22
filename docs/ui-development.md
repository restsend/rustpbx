# RustPBX Console — Vue SPA Development Guide

> **Status note (2026-12-22):** the Vue SPA described here is **not part of
> this tree** — this document survives from an upstream design branch. The
> console in this repository is server-rendered minijinja templates +
> Alpine.js + Tailwind, and per the
> [Engineering Guidelines](engineering_guidelines.md#11-ui) (§11.1)
> no SPA framework may be introduced. Treat this file as historical design
> reference only.

This document describes the **next-generation console** based on a Vue 3 SPA
that runs side-by-side with the legacy minijinja templates under `/console/*`.

The new SPA is mounted at `/app/*`, talks to a versioned JSON API at
`/api/auth/*`, `/api/i18n/*`, `/api/addons/manifest`, and embeds into the
Rust binary via `rust-embed` for single-file deployment.

## Layout

```
rustpbx/
├── ui/                           # Vue 3 SPA (the core)
│   ├── src/
│   │   ├── pages/                # Route components (Login, Dashboard, ...)
│   │   ├── layouts/              # ConsoleLayout (sidebar + topbar + content)
│   │   ├── stores/               # Pinia stores: auth, i18n
│   │   ├── api/                  # axios client + typed resource modules
│   │   ├── router/               # Vue Router (history base = /app/)
│   │   ├── locales/              # en.ts / zh.ts (bundled at build time)
│   │   └── i18n.ts               # vue-i18n bootstrap
│   └── packages/addon-sdk/       # TypeScript contract for addon UIs
├── e2e/                          # Playwright tests (DOM accuracy + JSON API)
│   ├── tests/
│   │   ├── auth-api.spec.ts      # Direct API tests (curl-style)
│   │   └── login-spa.spec.ts     # Browser DOM tests via data-testid
│   └── fixtures/index.ts         # Shared helpers (jsonLogin, jsonMe, ...)
├── src/api/v1.rs                 # JSON API v1 entry (router + handlers)
├── src/api/v1/
│   ├── envelope.rs               # ApiOk<T> / ApiErr envelope types
│   ├── session.rs                # RequireSession extractor + login/logout/me
│   ├── locales.rs                # GET /api/i18n/{lang}
│   └── addons_manifest.rs        # GET /api/addons/manifest
└── src/console/spa.rs            # rust-embed static serving at /app/*
```

## Unified API envelope

All `/api/v1` JSON endpoints follow the same shape so the SPA's axios
interceptor can unwrap automatically:

```jsonc
// Success
{ "data": <T>, "meta": { "page": 1, "page_size": 20, "total": 100 } }

// Failure
{ "error": { "code": "invalid_credentials", "message": "...", "details": ... } }
```

The frontend `api` helper (see `ui/src/api/client.ts`) unwraps `data` for
you. Failures throw `ApiCallError` with `.status`, `.code`, and `.message`.

## Quick start

### First-time setup

```bash
# From the repo root
pnpm install
pnpm --filter @rustpbx/e2e exec playwright install chromium
```

### Day-to-day development

The SPA runs in Vite dev server with HMR, proxying API calls to a running
RustPBX instance:

```bash
# Terminal 1 — start the RustPBX server
cargo run --features "console spa" -- --conf config.toml.dev

# Terminal 2 — start the Vue dev server
pnpm dev:ui
# → http://localhost:5173/app/login  (proxies /api to 127.0.0.1:8082)
```

For pure frontend iteration without touching Rust, you can skip the server
rebuild cycle. The dev server proxies `/api` to whatever
`RUSTPBX_DEV_PROXY` points at (default `http://127.0.0.1:8082`).

### Production build (single-file deploy)

```bash
pnpm build:ui           # produces ui/dist/{index.html,assets/*}
cargo build --release --features "console spa"
```

The compiled binary serves the SPA at `/app/*` via `rust-embed`. No
external static directory needed.

### Run the Playwright E2E tests

```bash
# 1. Ensure a server is running on http://127.0.0.1:8082
cargo run --features "console spa" -- --conf config.toml.dev &

# 2. Run all tests
pnpm test:e2e

# 3. View the HTML report
pnpm --filter @rustpbx/e2e exec playwright show-report
```

To target a different server, set `RUSTPBX_E2E_BASE_URL`:

```bash
RUSTPBX_E2E_BASE_URL=https://staging.rustpbx.example pnpm test:e2e
```

### Test credentials

The dev config seeds an in-memory SIP backend with `alice`/`bob` but those
are SIP-only; console auth requires a database user. To provision one for
testing:

```bash
# After the first server start (0 console users exist), the registration
# policy allows creating a superuser via the legacy form:
curl -X POST http://127.0.0.1:8082/console/register \
  -d 'email=you@example.com&username=you&password=yourpassword&confirm_password=yourpassword'

# Or update the existing dev user's password hash directly:
sqlite3 rustpbx.sqlite3 "UPDATE rustpbx_users SET password_hash='<argon2id hash>' WHERE id=1;"
```

The default E2E fixtures assume user `jinti` / password `12345678`. Override
in `e2e/fixtures/index.ts` if your environment differs.

## DOM accuracy contract

Tests use `data-testid` attributes as the stable contract between the UI
and the tests. **Renaming a `data-testid` is a breaking change** on par
with renaming an API endpoint. The current contract for the login page:

| TestID                   | Element                                            |
|--------------------------|----------------------------------------------------|
| `login-page`             | root container of the login view                   |
| `login-title`            | brand title (`RustPBX`)                            |
| `login-form`             | the `<form>` element                               |
| `login-identifier`       | identifier text input                              |
| `login-password`         | password input                                     |
| `login-password-reveal`  | show/hide toggle button                            |
| `login-submit`           | submit button                                      |
| `login-error`            | inline error banner (only present on error)        |
| `demo-banner`            | demo credentials banner (only when demo_mode=true) |
| `forgot-link`            | forgot-password link                               |
| `register-link`          | register link (when registration allowed)          |
| `register-disabled`      | disabled-register label (when not allowed)         |
| `locale-en`, `locale-zh` | locale switcher buttons                            |

For the authenticated shell:

| TestID                  | Element                              |
|-------------------------|--------------------------------------|
| `console-layout`        | root of the authed layout            |
| `sidebar`               | left navigation                     |
| `topbar`                | top bar                             |
| `nav-dashboard`         | dashboard nav link                  |
| `nav-extensions`        | extensions nav link                 |
| `nav-settings`          | settings nav link                   |
| `user-email`            | current user's email in the topbar  |
| `logout-btn`            | logout button                       |
| `main-content`          | the router-view outlet              |
| `dashboard-page`        | root container of the dashboard view|

## Coexistence with legacy templates

The legacy minijinja console stays fully functional during the migration.
Both share the same cookie session (`rustpbx_session`), so a user can log
in via `/app/login` and then navigate to `/console/extensions` and back
without re-authenticating.

The migration plan (see `docs/console-frontend-separation.md` if present)
calls out each wave of pages moving from templates to Vue. When all pages
are migrated, `minijinja` and `templates/console/` will be removed.

## Addon UI extension (Wave 9+)

Addons opt in to the SPA by implementing `Addon::ui_manifest()` (returns
`None` by default). The frontend fetches `GET /api/addons/manifest`, then
dynamically `import()`s each addon's ESM bundle (e.g.
`/addons/queue/assets/ui.js`) and registers its components into declared
slots (`sidebar.item`, `dashboard.widget`, etc.) — see
`ui/packages/addon-sdk/src/index.ts` for the type contract.

For now, the manifest endpoint returns an empty `addons` list so the SPA
boots without any addon UIs. Wave 9 will wire the registry walk.

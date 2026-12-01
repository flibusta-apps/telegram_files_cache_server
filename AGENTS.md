# AGENTS.md

## Project Overview

Rust async server that caches Telegram files (books) for fast retrieval. Single binary: `telegram_files_cache_server`.

**Stack**: Axum 0.8, Tokio, sqlx (PostgreSQL), teloxide (Telegram bot SDK), moka (in-memory cache), Sentry.

## Commands

```
cargo build --release --bin telegram_files_cache_server   # build
cargo run                                                 # run dev
cargo fmt                                                 # format
cargo clippy --all-features                               # lint
cargo check                                               # fast compile check
```

Tests exist under `tests/` (router-level and query-parsing tests) and as `#[cfg(test)]` unit tests inside `src/` (e.g. `services::retry`, `services::book_library::types`, `services::download_utils`). Run them with `cargo test`. Router-level tests build the real router with a lazy (no I/O) `PgPool` and never touch a live database or network, except for one fast local connect-refused check in the retry-classification test.

Lefthook runs: `fmt` → `cargo-check` → `clippy`.

## Architecture

- **Entry point**: `src/main.rs` — loads `.env`, inits Sentry, runs migrations, starts Axum on `0.0.0.0:8080`.
- **Routes** (under `/api/v1/`, all require `Authorization: <API_KEY>`):
  - `GET /{object_id}/{object_type}/` — requires a boolean `copy` query parameter (`?copy=true` or `?copy=false`); `copy=true` returns a temp Telegram copy (the creating bot schedules deletion after 5 minutes; timers do not survive restart), `copy=false` returns cached file metadata (may be stale; see code doc comment)
  - `GET /download/{object_id}/{object_type}/` — stream file content with the actual filename in `x-filename-b64` and `Content-Disposition`. Legacy HTML rows use the file's ZIP signature to distinguish raw HTML from archives without re-caching.
  - `DELETE /{object_id}/{object_type}/` — delete cache entry (also best-effort deletes the underlying Telegram message)
  - `POST /update_cache` — async cache warmup (fetches books from last 3 days); returns 200 with status JSON if started, 409 with last-run status JSON if a scan is already in progress (concurrent calls coalesce onto one scan)
  - `GET /metrics` — Prometheus metrics (requires `Authorization: <API_KEY>`)
  - `GET /health` — health check (no auth)
- Cache misses for new keys return `503` with `Retry-After: 10` when the fill admission limit is reached; misses for keys already in flight can still join.
- **Services**: `book_library` (external API), `downloader` (file download), `telegram_files` (upload/download via Telegram bots, round-robin).
- **Config**: `src/config.rs` — global `CONFIG` static loaded from env vars at startup via `dotenvy`.

## Required Environment Variables

`API_KEY`, `POSTGRES_USER`, `POSTGRES_PASSWORD`, `POSTGRES_HOST`, `POSTGRES_PORT`, `POSTGRES_DB`,
`DOWNLOADER_API_KEY`, `DOWNLOADER_URL`, `LIBRARY_API_KEY`, `LIBRARY_URL`,
`FILES_SERVER_API_KEY`, `FILES_SERVER_URL`, `BOT_TOKENS` (JSON array), `TEMP_CHANNEL_ID`.

`.env` is gitignored. `DATABASE_URL` in `.env` is used by sqlx CLI only; the app builds its connection options from individual `POSTGRES_*` vars.

**OPTIONAL** (not required, sensible defaults used if unset):
- `DB_MAX_CONNECTIONS` — max Postgres pool connections (default: `10`).
- `DB_ACQUIRE_TIMEOUT_SECS` — pool connection acquire timeout in seconds (default: `5`).
- `POSTGRES_SSLMODE` — PostgreSQL SSL mode, default `prefer` (allows plaintext fallback). Use `verify-full` for certificate and hostname verification.
- `POSTGRES_SSLROOTCERT` — optional path to a PostgreSQL TLS root CA certificate.
- `CACHE_WARMUP_CONCURRENCY` — max concurrent `(book, type)` pairs processed per page during `POST /update_cache` warmup (default: `4`). Should stay below the number of `BOT_TOKENS` (round-robin bot pool size) to avoid saturating any single bot.
- `MAX_INFLIGHT_FILLS` — max distinct cache fill keys (active and waiting, across HTTP and warmup; default: `8`).
- `MAX_CONCURRENT_FILLS` — max active cache fills, excluding queued fills (default: `4`).
- `CROSS_NORMALIZED_REUSE` — bool, default `true`. Kill switch for the cross-normalized reuse optimization: on a cache miss for `fb2`/`epub`/`mobi`/`fb2zip`, reuse the already-cached Telegram bytes of the *opposite* `is_normalized` variant (re-fetched fast from the internal `files_server`, and for `fb2zip` unzipped/re-zipped under the target filename) instead of re-fetching from the slower external source mirror; additionally, a `fb2zip` miss with no cached `fb2zip` variant is satisfied by wrapping an already-cached `fb2` row (same `is_normalized` preferred) into a single-entry zip. Set to `false` to always cold-rebuild.
- `UPLOAD_TIMEOUT_SECS` — total timeout for the upload POST to the files server (default: `720`), allowing queue/multipart overhead beyond the server's internal 600-second upload deadline.
- `FILES_DOWNLOAD_HEADER_TIMEOUT_SECS` — timeout per files server GET for response headers (default: `660`, allowing for the server's internal 600-second getFile deadline).
- `FILES_DOWNLOAD_BODY_IDLE_TIMEOUT_SECS` — max time waiting for body progress after headers (default: `30`); not a total transfer deadline.
- `TELEGRAM_API_URL` — optional Bot API base URL (for example `http://telegram-bot-api:8081`); used for copy/delete operations. Unset uses Telegram's cloud endpoint. Configure the same endpoint as the files server.
- `SENTRY_DSN` — Sentry error reporting DSN; Sentry is disabled (no-op) when unset.

## SQLx

Uses **offline mode**. Compiled query metadata lives in `.sqlx/`. If you add/modify a `sqlx::query!` or `sqlx::query_as!`, run:

```
cargo sqlx prepare
```

Requires `DATABASE_URL` set and a live Postgres connection. Without this, compilation will fail.

## Migrations

Run automatically on startup via `sqlx::migrate!("./migrations")`. Migrations live in `migrations/`.

## Production

- Dockerfile: `docker/production.dockerfile` (multi-stage, builds release binary).
- CI pushes to `ghcr.io` on main push, then triggers deploy via webhook.
- Production env vars are injected directly (Docker env, docker-compose, CI secrets).

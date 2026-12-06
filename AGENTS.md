# AI Agent Instructions

Strict no backward compatibility or legacy code path no matter what.

Delete all unused public functions and methods: the code is internal only.

## Project layout

- Backend: Rust (axum + sqlx/SQLite + aws-sdk-s3) at the repo root (`src/`), one binary `mdviewer` with `server`, `job-runner` and `gen-auth` subcommands. Every build, debug included, embeds the frontend (`build.rs` runs `bun run build` → `src/assets.rs`).
- `server` only reads the search index; `job-runner` is the only process that touches S3 or writes documents. They share one SQLite file and talk only through its `job_state` table (`src/jobs.rs`); never add network calls between them.
- Frontend: Vite + React + TypeScript + Tailwind in `frontend/`. Package manager: `bun` (never npm).
- Schema, job flow, sync, metadata format and API are documented in `docs/technical-reference.md`; keep it in step with changes.

## Validation commands

Run these before reporting a task complete. All must exit clean.

### Backend (run from repo root)

```
cargo clippy --all-targets -- -D warnings
cargo test
```

Rust is kept as `cargo fmt` formats it under `rustfmt.toml`, and CI checks it. A `cargo fmt` reformat alone runs
neither of the above.

When a change touches the indexer, SQL, S3 access, the job queue, or HTTP behaviour, also run
the end-to-end suite (real binary against a Silo S3 server, downloaded into
`tmp/tools` on first run):

```
./scripts/e2e.sh
```

### Frontend (run from `frontend/`)

```
bun run lint --reporter=rdjson   # biome lint
bun run typecheck                # tsc
```

## Running locally

Don't run by default, but if you do need to run, use these commands from the repo root:

```
cargo run -- server --bind 127.0.0.1:3000   # whole app at http://127.0.0.1:3000
cargo run -- job-runner                     # S3 sync and the jobs the UI queues
```

After a frontend change, rerun `cargo run` (or `cargo build`) before checking it in the browser: the bundle is compiled into the binary.

## Conventions

- The package version lives only in `Cargo.toml`; `frontend/package.json` has no version field. Bump it before running the release workflow, which refuses an existing tag.
- Error handling: `anyhow` for application errors (main, indexer, S3 helpers), `thiserror` for the typed API error (`AppError` in `src/error.rs`), which always renders `{"error": "..."}`; internal errors return a generic message to clients and log the chain.
- The API contract (routes, JSON shapes, the `mdviewer_session` cookie) is what `frontend/src/hooks/` and `frontend/src/DocumentViewer.tsx` expect; change both sides together.
- A change to the documents schema or to how documents are indexed bumps `SCHEMA_VERSION` in `src/db.rs`; the app then asks for a full reindex.
- Dates use `jiff`, not `chrono`.
- Use the async Rust APIs by default.
- Use `tmp/` for temporary files (gitignored).

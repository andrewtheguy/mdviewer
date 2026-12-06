# Markdown Viewer

A web-based viewer for markdown and text files stored in S3, with full-text search powered by SQLite FTS5. Rust (axum + sqlx) backend with an embedded React frontend, in one binary.

> [!IMPORTANT]
> This is a personal work-in-progress project.
> Backward compatibility is not guaranteed between versions.
>
> This application is designed for self-hosted S3-compatible storage like [Garage](https://garagehq.deuxfleurs.fr/) or [Ceph](https://ceph.io/). It makes frequent API calls to list and fetch files, which may incur significant costs on commercial cloud providers like AWS S3.

## Features

- Browse and view markdown or text files stored in S3, grouped into collections and titles
- Rendered markdown preview with styling
- Full-text search across `.txt` and `.md` files using SQLite FTS5 (trigram, CJK included)
- Highlighted search results with content preview
- Folder navigation
- One-click full reindex from the UI, with progress
- Incremental sync for updated files via a timestamp manifest

## How it runs

The `mdviewer` binary has two long-running commands that share one SQLite database:

- **`mdviewer server`**: the web UI and API. It only reads the index.
- **`mdviewer job-runner`**: the only process that talks to S3 and writes the index. It runs the periodic sync, and the reindex and sync jobs queued by the UI's buttons.

The UI's Reindex and Sync buttons queue a job in the database, and the runner picks it up within about a second. Run both, pointed at the same `SQLITE_DB_PATH`. See [docs/technical-reference.md](docs/technical-reference.md) for the details.

## Building

Prerequisites:

- [Rust](https://rustup.rs/) (stable), with `clang` and [mold](https://github.com/rui314/mold) for linking (`sudo apt install clang mold`)
- [Bun](https://bun.sh/), which builds the frontend

```bash
cargo build --release
```

Every build, debug included, builds the frontend with Bun and embeds it in the binary (`build.rs`), so there is no separate frontend to deploy.

## Configuration

Settings are flags that also read environment variables; a `.env` in the working directory is loaded first. Copy `.env.example` to `.env` and fill it in:

```bash
cp .env.example .env
```

`mdviewer server --help` and `mdviewer job-runner --help` list every setting.

## Authentication

Authentication is enabled by default and uses username/password login with a bcrypt password hash.

1. Generate a packed credential value:

```bash
mdviewer gen-auth <username>
```

2. Set `AUTH_CREDENTIAL_B64` in `.env` to the printed value.

Set `AUTH_DISABLED=true` to disable authentication entirely.

## Running

```bash
mdviewer job-runner &
mdviewer server
```

The app will be available at http://localhost:3000. On a new database the UI asks for a full reindex first; click **Reindex**.

The job runner checks `{S3_INDEX_PREFIX}timestamp_v1.json` every 15 minutes (`SYNC_EVERY`) and re-crawls only the folders it lists as updated.

From a checkout, use `cargo run -- server` and `cargo run -- job-runner`.

### Frontend development

For hot reload, run `cargo run -- server` and the Vite dev server, which proxies `/api` to port 3000:

```bash
cd frontend
bun install
bun run dev
```

## Docker

```bash
docker build -t mdviewer .
docker compose up
```

`docker-compose.yml` runs the server and the job runner from one image, sharing a volume for the search index.

## Search

Only `.txt` and `.md` files in folders with a valid `metadata.json` are indexed. Search matches substrings, case-insensitively, in:

- File names
- File content
- Collection and title names

Search results show highlighted matches and let you:
- Preview the file
- Download the file
- Navigate to the file's folder

## Development

```bash
cargo clippy --all-targets -- -D warnings
cargo test
./scripts/e2e.sh                 # the real binary against a Silo S3 server
cd frontend && bun run lint && bun run typecheck
```

## Tech Stack

- **Backend**: Rust, [axum](https://github.com/tokio-rs/axum), [sqlx](https://github.com/launchbadge/sqlx) (SQLite FTS5), [aws-sdk-s3](https://github.com/awslabs/aws-sdk-rust)
- **Frontend**: React 19, Tailwind CSS, shadcn/ui, built with Vite and [Bun](https://bun.sh/)
- **Markdown**: react-markdown with remark-gfm and remark-cjk-friendly, styled by @tailwindcss/typography
- **End-to-end tests**: [Silo](https://github.com/pgsty/silo) S3 server

## Documentation

See [docs/technical-reference.md](docs/technical-reference.md) for:
- The server/job-runner split and the job queue
- Database schema
- Reindex and sync flows
- Metadata JSON format
- Configuration and API endpoints

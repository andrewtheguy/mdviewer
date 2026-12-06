# Technical Reference

How the Markdown Viewer is put together: its two processes, the database they share, the reindex and sync jobs, the metadata format, and the HTTP API.

## Architecture

One binary, `mdviewer`, with two long-running commands that share one SQLite file (`SQLITE_DB_PATH`, default `./data/search.sqlite`):

| Command | Role | Talks to S3 | Writes documents |
|---------|------|-------------|------------------|
| `mdviewer server` | Web UI (embedded in the binary) and the HTTP API | No | No |
| `mdviewer job-runner` | Periodic sync, and the reindex/sync jobs the UI requests | Yes | Yes |

The two never talk over the network. The UI's **Reindex** and **Sync** buttons make the server queue a job in the `job_state` table; the runner picks it up within about a second, writes its progress back to the same row, and the UI's status poll reads it from there. The runner refreshes a heartbeat in that row every 2 seconds; when there has been none for 10 seconds the server refuses to queue jobs (503) instead of letting the UI wait on a runner that isn't there.

Only one job runs at a time, and only one runner may use a database: it holds an exclusive lock on `{SQLITE_DB_PATH}.runner.lock`, so a second one exits at start-up.

`mdviewer gen-auth <username>` is a third, one-shot command that prints an `AUTH_CREDENTIAL_B64` value (see [Authentication](#authentication-operations)).

## Database Schema

SQLite in WAL mode, with FTS5 for full-text search.

### Tables

#### `documents`

| Column | Type | Description |
|--------|------|-------------|
| `rowid` | INTEGER PRIMARY KEY | Auto-incrementing row ID |
| `id` | TEXT UNIQUE | Base64url-encoded S3 key |
| `key` | TEXT UNIQUE | Full S3 object key |
| `name` | TEXT | File basename; within one (collection, title) group duplicates get an `_<md5(key)[..8]>` suffix |
| `name_sort` | TEXT | Natural sort key of `name` |
| `extension` | TEXT | Lowercased extension (`txt` or `md`) |
| `size` | INTEGER | Size in bytes |
| `last_modified` | INTEGER | Unix milliseconds; never earlier than `creation_date` |
| `last_modified_iso` | TEXT | ISO 8601 form of `last_modified` |
| `content` | TEXT | Full file content |
| `content_preview` | TEXT | First 500 characters |
| `collection` | TEXT | From `metadata.json` |
| `collection_sort` | TEXT | Natural sort key of `collection` |
| `title` | TEXT | From `metadata.json` |
| `title_sort` | TEXT | Natural sort key of `title` (or of the untitled placeholder) |
| `creation_date` | INTEGER | Unix milliseconds, from `metadata.json` or else S3's last modified |
| `creation_date_iso` | TEXT | `creation_date` as written in `metadata.json`, or the ISO form of the fallback |

A natural sort key pads every run of digits to 10 digits and lowercases the text, so `Episode 2` sorts before `Episode 10`. They are computed when a document is written, so name sorting is a plain `ORDER BY`.

#### `documents_fts`

FTS5 table over `content` (external content `documents`), `trigram` tokenizer, which makes substring `LIKE` matches fast, CJK included. Triggers on `documents` keep it in step on insert, update and delete. Documents are written with `INSERT … ON CONFLICT(key) DO UPDATE`, so a re-crawled file is updated in place and its FTS entry with it.

#### `schema_version`

One row (`id = 1`) holding the schema version the index was built with. Kept across reindexes; a full reindex writes the current version when it completes.

#### `sync_status`

| Column | Type | Description |
|--------|------|-------------|
| `id` | INTEGER PRIMARY KEY | Always 1 |
| `last_source_timestamp` | INTEGER | Newest manifest `chapter_updated_date` the index has caught up to, Unix seconds |
| `last_synced_at` | INTEGER | When that was recorded, Unix milliseconds |
| `needs_full_reindex` | INTEGER | 1 when a sync found the index too far behind |

Dropped and recreated (empty) at the start of every full reindex.

#### `job_state`

The job queue between the two processes; one row (`id = 1`), kept across reindexes.

| Column | Type | Description |
|--------|------|-------------|
| `requested` | TEXT | `reindex` or `sync` queued by the server, or NULL |
| `running` | TEXT | The job the runner is running, or NULL |
| `progress_current` / `progress_total` | INTEGER | Reindex progress, in files |
| `last_result` | TEXT | JSON outcome of the last full reindex |
| `runner_heartbeat_ms` | INTEGER | Last runner heartbeat, Unix milliseconds |

The server only sets `requested`, and only while nothing is requested or running and the heartbeat is fresh; the runner moves it to `running`, and clears `running` when the job ends (and on its own start-up and exit).

### When the index must be rebuilt

Every `/api/app` route except the reindex ones answers `503 {"error": "Reindex required", "needsReindex": true}` while any of these holds:

- `schema_version` is missing or not the version this build expects (a fresh database, or an upgrade that changed the schema; bump `SCHEMA_VERSION` in `src/db.rs` for that);
- `sync_status` has no row, as during a full reindex, or after one that did not finish;
- `needs_full_reindex` is set.

## Reindex Flow

A full reindex starts from the UI (`POST /api/app/search/reindex`), runs in the job runner, and takes these steps:

1. **Clear**: drop and recreate `documents`, `documents_fts`, their triggers and `sync_status` in one transaction. From here the API answers 503 until step 8.
2. **List** every object under `S3_INDEX_PREFIX`.
3. **Filter** to `.txt` and `.md` keys.
4. **Group by folder** and fetch each folder's `metadata.json`, 10 at a time. Folders without a valid one are skipped (counted in `skipped`).
5. **Fetch** each remaining file (30-second timeout per object; invalid UTF-8 is replaced) and build its row, with collection, title and dates from the metadata.
6. **Write** in transactions of 100 documents, updating progress every 10 files.
7. **Deduplicate** names within each (collection, title) group.
8. **Finish**: write the schema version, clear `needs_full_reindex`, and set `last_source_timestamp` to the newest entry of the timestamp manifest, if there is one.

### Status Tracking

`GET /api/app/search/reindex/status`:

```json
{
  "running": true,
  "syncing": false,
  "progress": { "current": 150, "total": 500 },
  "lastResult": {
    "success": true,
    "total": 500,
    "indexed": 480,
    "skipped": 20,
    "errors": 0,
    "completedAt": "2024-01-15T10:30:00.000Z"
  },
  "runnerAlive": true
}
```

`running` and `syncing` are true from the moment a job is queued, so the UI's overlay appears straight away. `runnerAlive` is false once the runner's heartbeat is over 10 seconds old; a job still marked active then belongs to a runner that stopped, so the UI drops the overlay, says the runner stopped, and keeps polling until a runner comes back. `total` counts indexable files, `skipped` those in folders without valid metadata, `errors` files that could not be fetched or stored.

## Incremental Sync

The job runner checks for updated entries every `SYNC_EVERY` (default 15 minutes, the first check 5 seconds after start-up; `off` disables it), and whenever the UI's **Sync** button is clicked.

### How It Works

1. **Skip** if the index needs a full reindex.
2. **Fetch** `{S3_INDEX_PREFIX}timestamp_v1.json` (a `/` is inserted if the prefix lacks one). No manifest: nothing to do.
3. **Filter** entries to those whose `storage_prefix` starts with `S3_INDEX_PREFIX`.
4. **Compare**: if `last_source_timestamp` is unset or older than the earliest entry, the index can't catch up incrementally; set `needs_full_reindex`.
5. **Re-crawl** every entry updated at or after `last_source_timestamp` (equal ones again, in case several share that second), the same way a reindex does but without clearing anything.
6. **Advance** `last_source_timestamp` to the newest re-crawled entry, only if there were no errors, so failures are retried next time.

Sync does not delete documents whose files were removed from S3; a full reindex does.

### Timestamp Manifest Format

The manifest file `{S3_INDEX_PREFIX}/timestamp_v1.json` is a JSON array of entries:

```json
[
  {
    "storage_prefix": "transcripts/folder1/",
    "chapter_updated_date": "2024-01-15T10:30:00.000Z"
  },
  {
    "storage_prefix": "transcripts/folder2/",
    "chapter_updated_date": "2024-01-16T14:00:00.000Z"
  }
]
```

| Field | Type | Description |
|-------|------|-------------|
| `storage_prefix` | string | S3 path prefix to reindex |
| `chapter_updated_date` | string | ISO 8601 datetime of last update |


### Sync Behavior

| Scenario | Behavior |
|----------|----------|
| Manifest missing | Logged; nothing to do |
| Invalid JSON or an unparseable date | Logged as a sync failure; nothing changes |
| Index timestamp unset or older than the earliest entry | `needs_full_reindex` set; the API answers 503 until a reindex |
| Errors while re-crawling | Timestamp not advanced; retried next sync |
| A job already queued or running | The periodic check is skipped; a click gets `409` |

## Metadata JSON Format

Each folder in S3 can contain a `metadata.json` file that provides metadata for all files in that folder.

### File Location

```
{folder}/metadata.json
```

### Format

```json
{
  "type": "transcribefoldermetadata",
  "version": 1,
  "creation_date": "2024-01-15T10:30:00.000Z",
  "collection": "Meeting Notes",
  "title": "January 2024 Meetings"
}
```

### Fields

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `type` | string | Yes | Must be `"transcribefoldermetadata"` |
| `version` | number | Yes | Must be the number `1` (`1.0` too, not `"1"`) |
| `collection` | string | Yes | Collection/category name |
| `title` | string | Yes | Title for the folder's contents |
| `creation_date` | string | No | ISO 8601 datetime, overrides S3 lastModified |

**Important:** The `metadata.json` file is **required** for a folder's files to be indexed. Files in folders without valid `metadata.json` are skipped during reindex.

### Behavior

- All files in a folder inherit metadata from that folder's `metadata.json`
- **Files in folders without `metadata.json` are skipped during indexing**
- If `creation_date` is valid, it overrides S3's lastModified timestamp
- If `creation_date` is invalid or missing, falls back to S3's lastModified

### Error Handling

- Missing metadata files cause the folder's files to be skipped
- JSON parse errors are logged as warnings (folder skipped)
- Invalid dates are logged as warnings with fallback to S3 timestamp
- Fetch timeouts (30 seconds) are logged as warnings


## Configuration

Every setting is a command-line flag that also reads an environment variable; a `.env` in the working directory is loaded first. `mdviewer <command> --help` lists them.

### Both commands

| Variable | Flag | Default | Description |
|----------|------|---------|-------------|
| `SQLITE_DB_PATH` | `--db` | `./data/search.sqlite` | The shared search index; its folder is created if missing |
| `RUST_LOG` | | `info` | Log filter |

### `mdviewer server`

| Variable | Flag | Default | Description |
|----------|------|---------|-------------|
| `BIND` | `--bind` | `:3000` | `HOST:PORT`, `:PORT` or `[IPV6]:PORT`. `:PORT` listens on every interface, IPv4 and IPv6 (`[::]` dual-stack, falling back to `0.0.0.0` where IPv6 is unavailable); `0.0.0.0:PORT` is IPv4 only, `[::]:PORT` follows the OS's `IPV6_V6ONLY` default |
| `AUTH_DISABLED` | `--auth-disabled` | off | `true` disables authentication; any value other than `y`/`yes`/`t`/`true`/`on`/`1` or `n`/`no`/`f`/`false`/`off`/`0` (case-insensitive; an empty one included) fails start-up |
| `AUTH_CREDENTIAL_B64` | `--auth-credential-b64` | | Required unless auth is disabled: base64 of `username:bcryptHash` (`$2a$`, `$2b$` or `$2y$`) |

### `mdviewer job-runner`

| Variable | Flag | Default | Description |
|----------|------|---------|-------------|
| `S3_ENDPOINT` | `--s3-endpoint` | | S3-compatible endpoint URL (`https://` assumed without a scheme); path-style addressing |
| `S3_BUCKET` | `--s3-bucket` | | Bucket holding the documents |
| `S3_REGION` | `--s3-region` | `us-east-1` | |
| `S3_ACCESS_KEY_ID` | `--s3-access-key-id` | | |
| `S3_SECRET_ACCESS_KEY` | `--s3-secret-access-key` | | |
| `S3_INDEX_PREFIX` | `--s3-index-prefix` | empty | Only index keys under this prefix |
| `SYNC_EVERY` | `--sync-every` | `15m` | Periodic sync interval (`1h30m`, `15m`, `90s`), or `off` |

## API Endpoints

Errors are JSON: `{"error": "..."}`. Unknown `/api` paths are JSON 404s; every other path serves the web UI.

### Document Operations

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/app/documents/list?limit&offset` | All documents by key |
| GET | `/api/app/documents/browse?path&limit&offset` | Subfolders and files directly in a folder |
| GET | `/api/app/documents/recent?type=all\|txt\|md&limit&offset` | Documents by last modified, newest first |
| GET | `/api/app/documents/download?key=<base64url>` | Download a file |
| GET | `/api/app/documents/preview?key=<base64url>` | Content and metadata of a `.txt` or `.md` file |

### Collection Operations

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/app/collections?sortBy=name\|date&sortOrder=asc\|desc&limit&offset` | Collections |
| GET | `/api/app/collections/:collection` | Titles in a collection; untitled documents group under `__NO_TITLE_e4f7b2c9__` |
| GET | `/api/app/collections/:collection/documents/:title` | Documents with that title (`__NO_TITLE_e4f7b2c9__` for untitled) |

### Search and Job Operations

| Method | Endpoint | Description |
|--------|----------|-------------|
| GET | `/api/app/search?q=<query>&limit&offset` | Case-insensitive substring search over content, names, titles and collections; `_formatted` holds HTML-escaped text with `<mark>` around matches |
| POST | `/api/app/search/reindex` | Queue a full reindex: `200`, `409` when a job is queued or running, `503` when no job runner is alive |
| GET | `/api/app/search/reindex/status` | Job status (see [Status Tracking](#status-tracking)) |
| POST | `/api/app/search/sync` | Queue a sync; same answers as reindex |
| GET | `/api/app/search/stats` | `{"numberOfDocuments": n, "isIndexing": bool}` |
| GET | `/api/health` | `{"status": "ok"}`, without authentication |

`limit` defaults to 20 for search, 100 for the document list and 50 elsewhere, and is capped at 100; `offset` is capped at 10,000.

### Authentication Operations

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/auth/login` | Authenticate with username/password and set session cookie |
| POST | `/api/auth/logout` | Clear active auth session |
| GET | `/api/auth/check` | Check whether current request is authenticated |

#### POST `/api/auth/login`

Authenticate user credentials and start a session.

Request body (JSON):

```json
{
  "username": "string",
  "password": "string"
}
```

Responses:

- `200 OK` (auth enabled, valid credentials): sets session cookie and returns:

```json
{
  "ok": true
}
```

- `200 OK` (when `AUTH_DISABLED=true`):

```json
{
  "ok": true,
  "authDisabled": true
}
```

- `400 Bad Request` (missing/invalid body fields):

```json
{
  "error": "Missing username or password"
}
```

- `401 Unauthorized` (invalid credentials):

```json
{
  "error": "Invalid credentials"
}
```

- `429 Too Many Requests` (login rate limit):

```json
{
  "error": "Too many attempts, try again later"
}
```

Example request:

```http
POST /api/auth/login
Content-Type: application/json

{"username":"admin","password":"secret"}
```

Example success response (auth enabled):

```http
HTTP/1.1 200 OK
Set-Cookie: mdviewer_session=<token>; HttpOnly; SameSite=Strict; Path=/[; Secure]
Content-Type: application/json

{"ok":true}
```

#### POST `/api/auth/logout`

Invalidate current session token (if present) and clear auth cookie.

Request body: none.

Responses:

- `200 OK`:

```json
{
  "ok": true
}
```

Notes:

- Response includes cookie clearing header:
  - `Set-Cookie: mdviewer_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0`
- This endpoint returns `200` even when no session is present, as part of the API contract.

Example request/response:

```http
POST /api/auth/logout
```

```http
HTTP/1.1 200 OK
Set-Cookie: mdviewer_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0
Content-Type: application/json

{"ok":true}
```

#### GET `/api/auth/check`

Check whether the current request is authenticated.

Responses:

- `200 OK`:

```json
{
  "authenticated": true
}
```

- `401 Unauthorized`:

```json
{
  "authenticated": false
}
```

Notes:

- When `AUTH_DISABLED=true`, this endpoint returns `200` with `{"authenticated": true}`.

Example request/response:

```http
GET /api/auth/check
```

```http
HTTP/1.1 200 OK
Content-Type: application/json

{"authenticated":true}
```

### Cookie and Session Spec

Authentication uses an opaque session token stored in an HTTP cookie.

#### Session Cookie

| Field | Value |
|-------|-------|
| Cookie name | `mdviewer_session` |
| Value format | Opaque random token (64 hex characters) |
| `HttpOnly` | `true` |
| `SameSite` | `Strict` |
| `Path` | `/` |
| `Secure` | Added only when a proxy reports HTTPS (`x-forwarded-proto: https`) |

#### Session Lifetime

| Property | Value |
|----------|-------|
| Session TTL | 24 hours |
| Expiration model | Sliding expiration (TTL refreshes on each authenticated request) |
| Expired-session purge | Whenever a session is created |
| Persistence | In-memory only (server restart invalidates all sessions) |

#### Logout and Invalidation

- `POST /api/auth/logout` invalidates the current server-side token and returns a clearing cookie:
  - `mdviewer_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0`
- If an unknown/expired token is presented, the request is treated as unauthenticated.

#### Auth Scope

- `/api/auth/*` endpoints are public.
- All non-auth main-server endpoints are under `/api/app/*` and require authentication.
- Unauthenticated requests to `/api/app/*` return `401 Unauthorized` with:

```json
{
  "error": "Unauthorized"
}
```

- The job runner has no network endpoints; it only reads and writes the shared database.

#### Login Rate Limiting

- Login attempts are rate-limited by client IP:
  - Maximum attempts: 5
  - Window: 60 seconds
- Exceeding the limit returns `429 Too Many Requests`.

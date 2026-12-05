//! End-to-end tests: the real `mdviewer` binary (`server`, `job-runner`)
//! against a live S3 (Silo). Ignored by default; `scripts/e2e.sh` starts Silo
//! and runs them with the `MDVIEWER_E2E_*` environment set.
//!
//! Every test gets its own bucket and search database, so tests run in
//! parallel.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use aws_sdk_s3::primitives::ByteStream;
use base64::Engine;
use rand::Rng;
use reqwest::StatusCode;
use reqwest::header;
use serde_json::{Value, json};
use tempfile::TempDir;

const USERNAME: &str = "admin";
const PASSWORD: &str = "e2e-password";
/// Every test indexes only this prefix; keys outside it must stay out.
const PREFIX: &str = "docs/";
const WAIT: Duration = Duration::from_secs(60);

fn env(name: &str) -> String {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set; run the e2e suite via scripts/e2e.sh"))
}

struct S3Env {
    endpoint: String,
    access_key_id: String,
    secret_access_key: String,
    region: String,
}

impl S3Env {
    fn from_env() -> Self {
        Self {
            endpoint: env("MDVIEWER_E2E_S3_ENDPOINT"),
            access_key_id: env("MDVIEWER_E2E_S3_ACCESS_KEY_ID"),
            secret_access_key: env("MDVIEWER_E2E_S3_SECRET_ACCESS_KEY"),
            region: env("MDVIEWER_E2E_S3_REGION"),
        }
    }
}

/// A fresh bucket and database directory plus an S3 client for seeding.
struct Fixture {
    s3_env: S3Env,
    bucket: String,
    dir: TempDir,
    s3: aws_sdk_s3::Client,
}

impl Fixture {
    async fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let s3_env = S3Env::from_env();
        let bucket = format!(
            "mdviewer-e2e-{}-{}-{:06x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            rand::rng().random_range(0..0xFF_FFFF)
        );
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(aws_sdk_s3::config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new(s3_env.region.clone()))
            .endpoint_url(&s3_env.endpoint)
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                &s3_env.access_key_id,
                &s3_env.secret_access_key,
                None,
                None,
                "e2e",
            ))
            .force_path_style(true)
            .build();
        let s3 = aws_sdk_s3::Client::from_conf(config);
        s3.create_bucket()
            .bucket(&bucket)
            .send()
            .await
            .expect("create bucket");
        Self {
            s3_env,
            bucket,
            dir: TempDir::new().expect("temp dir"),
            s3,
        }
    }

    /// Empty and delete the bucket. Not a `Drop`: a failed test keeps its
    /// bucket for inspection.
    async fn cleanup(self) {
        let listing = self
            .s3
            .list_objects_v2()
            .bucket(&self.bucket)
            .send()
            .await
            .expect("list objects");
        assert_ne!(listing.is_truncated(), Some(true));
        for object in listing.contents() {
            self.s3
                .delete_object()
                .bucket(&self.bucket)
                .key(object.key().unwrap())
                .send()
                .await
                .expect("delete object");
        }
        self.s3
            .delete_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .expect("delete bucket");
    }

    async fn put(&self, key: &str, body: impl Into<Vec<u8>>) {
        self.s3
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(body.into()))
            .send()
            .await
            .unwrap_or_else(|e| panic!("put {key}: {e:?}"));
    }

    async fn put_metadata(&self, folder: &str, collection: &str, title: &str, created: &str) {
        let metadata = json!({
            "type": "transcribefoldermetadata",
            "version": 1,
            "collection": collection,
            "title": title,
            "creation_date": created,
        });
        self.put(&format!("{folder}/metadata.json"), metadata.to_string())
            .await;
    }

    async fn put_manifest(&self, entries: &[(&str, &str)]) {
        let entries: Vec<Value> = entries
            .iter()
            .map(|(prefix, date)| json!({ "storage_prefix": prefix, "chapter_updated_date": date }))
            .collect();
        self.put(
            &format!("{PREFIX}timestamp_v1.json"),
            Value::Array(entries).to_string(),
        )
        .await;
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("data/search.sqlite")
    }

    /// `mdviewer` run outside the repo with a clean environment, so a
    /// developer's `.env` is not picked up.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mdviewer"));
        command
            .args(args)
            .current_dir(env!("CARGO_TARGET_TMPDIR"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("RUST_LOG", "warn")
            .env("SQLITE_DB_PATH", self.db_path());
        command
    }

    fn runner_command(&self, sync_every: &str) -> Command {
        let mut command = self.command(&["job-runner", "--sync-every", sync_every]);
        command
            .env("S3_ENDPOINT", &self.s3_env.endpoint)
            .env("S3_BUCKET", &self.bucket)
            .env("S3_REGION", &self.s3_env.region)
            .env("S3_ACCESS_KEY_ID", &self.s3_env.access_key_id)
            .env("S3_SECRET_ACCESS_KEY", &self.s3_env.secret_access_key)
            .env("S3_INDEX_PREFIX", PREFIX);
        command
    }

    /// A job runner that only runs what the UI requests.
    fn runner(&self) -> Process {
        self.runner_with_sync("off")
    }

    fn runner_with_sync(&self, sync_every: &str) -> Process {
        Process(
            self.runner_command(sync_every)
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("spawn job runner"),
        )
    }

    /// A logged-in server.
    async fn server(&self) -> Server {
        let hash = bcrypt::hash(PASSWORD, 4).unwrap();
        let credential =
            base64::engine::general_purpose::STANDARD.encode(format!("{USERNAME}:{hash}"));
        let mut command = self.command(&[]);
        command.env("AUTH_CREDENTIAL_B64", credential);
        let server = Server::start(command).await;
        let (status, body) = server
            .post(
                "/api/auth/login",
                json!({ "username": USERNAME, "password": PASSWORD }),
            )
            .await;
        assert_eq!((status, body), (StatusCode::OK, json!({ "ok": true })));
        server
    }

    /// Two titled episodes of one show plus folders that must be skipped:
    /// no metadata, invalid metadata, a non-text file, and a document
    /// outside the index prefix.
    async fn seed(&self) {
        self.put_metadata(
            "docs/show/ep1",
            "The Show",
            "Episode 1",
            "2024-01-10T00:00:00Z",
        )
        .await;
        self.put(
            "docs/show/ep1/transcript.md",
            "# Pilot\nThe quick brown fox jumps.",
        )
        .await;
        self.put("docs/show/ep1/notes.txt", "Notes about 中文 text.")
            .await;
        self.put("docs/show/ep1/cover.png", vec![0x89, b'P', b'N', b'G'])
            .await;
        self.put_metadata(
            "docs/show/ep2",
            "The Show",
            "Episode 2",
            "2024-02-10T00:00:00Z",
        )
        .await;
        self.put(
            "docs/show/ep2/transcript.md",
            "# Second\nA lazy dog sleeps.",
        )
        .await;
        self.put("docs/loose/readme.md", "no metadata here").await;
        self.put("docs/bad/metadata.json", r#"{"type":"other","version":1}"#)
            .await;
        self.put("docs/bad/doc.md", "invalid metadata").await;
        self.put_metadata("other/x", "Outside", "Outside", "2024-01-01T00:00:00Z")
            .await;
        self.put("other/x/outside.md", "outside the prefix").await;
        self.put_manifest(&[
            ("docs/show/ep1/", "2024-01-10T00:00:00Z"),
            ("docs/show/ep2/", "2024-02-10T00:00:00Z"),
        ])
        .await;
    }
}

/// A child process killed on drop.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A running `mdviewer server`, killed on drop. The client keeps the
/// session cookie.
struct Server {
    process: Process,
    base: String,
    http: reqwest::Client,
}

impl Server {
    async fn start(mut command: Command) -> Self {
        let port = free_port();
        let child = command
            .args(["server", "--bind", &format!("127.0.0.1:{port}")])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn server");
        let mut server = Self {
            process: Process(child),
            base: format!("http://127.0.0.1:{port}"),
            http: reqwest::Client::builder()
                .cookie_store(true)
                .build()
                .unwrap(),
        };
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = server.process.0.try_wait().unwrap() {
                panic!("server exited early: {status}");
            }
            if server
                .http
                .get(server.url("/api/health"))
                .send()
                .await
                .is_ok()
            {
                return server;
            }
            assert!(Instant::now() < deadline, "server did not start listening");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        send_json(self.http.get(self.url(path))).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        send_json(self.http.post(self.url(path)).json(&body)).await
    }

    async fn status(&self) -> Value {
        let (status, body) = self.get("/api/app/search/reindex/status").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn wait_for(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let status = self.status().await;
            if done(&status) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {status}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn wait_for_runner(&self) {
        self.wait_for("the job runner", |s| s["runnerAlive"] == true)
            .await;
    }

    /// Click Reindex and wait for the result, as the UI does.
    async fn reindex(&self) -> Value {
        let (status, body) = self.post("/api/app/search/reindex", json!({})).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::OK,
                json!({ "success": true, "message": "Reindex started" })
            )
        );
        let status = self
            .wait_for("the reindex", |s| s["running"] == false)
            .await;
        status["lastResult"].clone()
    }

    /// Click Sync and wait for it to finish.
    async fn sync(&self) {
        let (status, body) = self.post("/api/app/search/sync", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        self.wait_for("the sync", |s| s["syncing"] == false).await;
    }

    async fn search_keys(&self, query: &str) -> Vec<String> {
        let (status, body) = self
            .get(&format!("/api/app/search?q={}", urlencoding::encode(query)))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut keys: Vec<String> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["key"].as_str().unwrap().to_string())
            .collect();
        keys.sort();
        keys
    }
}

async fn send_json(request: reqwest::RequestBuilder) -> (StatusCode, Value) {
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    let value =
        serde_json::from_str(&body).unwrap_or_else(|_| panic!("non-JSON body ({status}): {body}"));
    (status, value)
}

fn key_param(key: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key)
}

fn needs_reindex() -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({ "error": "Reindex required", "needsReindex": true }),
    )
}

#[tokio::test]
#[ignore = "needs Silo; run scripts/e2e.sh"]
async fn reindex_from_the_ui_then_browse_search_and_read() {
    let fixture = Fixture::new().await;
    fixture.seed().await;
    let server = fixture.server().await;
    assert_eq!(server.get("/api/app/collections").await, needs_reindex());
    let _runner = fixture.runner();
    server.wait_for_runner().await;

    let result = server.reindex().await;
    assert_eq!(result["success"], true, "{result}");
    // ep1 (2) + ep2 (1) indexed; loose/ and bad/ skipped.
    assert_eq!(
        (
            &result["total"],
            &result["indexed"],
            &result["skipped"],
            &result["errors"]
        ),
        (&json!(5), &json!(3), &json!(2), &json!(0)),
        "{result}"
    );

    let (status, body) = server.get("/api/app/collections").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "collections": [{ "name": "The Show", "latestCreationDate": "2024-02-10T00:00:00Z" }],
            "total": 1,
        })
    );
    let (_, body) = server
        .get("/api/app/collections/The%20Show?sortBy=name&sortOrder=asc")
        .await;
    let titles: Vec<&str> = body["titles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Episode 1", "Episode 2"]);
    let (_, body) = server
        .get("/api/app/collections/The%20Show/documents/Episode%201?sortBy=name&sortOrder=asc")
        .await;
    let names: Vec<&str> = body["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["notes.txt", "transcript.md"]);

    // Content (through the trigram index, CJK included), names and titles.
    assert_eq!(
        server.search_keys("quick brown").await,
        ["docs/show/ep1/transcript.md"]
    );
    assert_eq!(
        server.search_keys("中文").await,
        ["docs/show/ep1/notes.txt"]
    );
    assert_eq!(
        server.search_keys("episode 2").await,
        ["docs/show/ep2/transcript.md"]
    );
    assert!(server.search_keys("outside").await.is_empty());
    assert!(server.search_keys("no metadata").await.is_empty());
    let (_, body) = server.get("/api/app/search?q=QUICK").await;
    assert_eq!(
        body["hits"][0]["_formatted"]["content"],
        "# Pilot\nThe <mark>quick</mark> brown fox jumps."
    );

    let key = key_param("docs/show/ep1/transcript.md");
    let (status, body) = server
        .get(&format!("/api/app/documents/preview?key={key}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "content": "# Pilot\nThe quick brown fox jumps.",
            "collection": "The Show",
            "title": "Episode 1",
            "creationDate": 1_704_844_800_000_i64,
            "creationDateISO": "2024-01-10T00:00:00Z",
        })
    );
    let response = server
        .http
        .get(server.url(&format!("/api/app/documents/download?key={key}")))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename*=UTF-8''transcript.md"
    );
    assert_eq!(
        response.text().await.unwrap(),
        "# Pilot\nThe quick brown fox jumps."
    );

    let (_, body) = server.get("/api/app/documents/browse?path=docs/show").await;
    assert_eq!(body["folders"], json!(["ep1", "ep2"]));
    let (_, body) = server.get("/api/app/documents/recent?type=md").await;
    assert_eq!(body["totalFiles"], 2);
    assert_eq!(body["files"][0]["key"], "docs/show/ep2/transcript.md");
    let (_, body) = server.get("/api/app/search/stats").await;
    assert_eq!(body, json!({ "numberOfDocuments": 3, "isIndexing": false }));

    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "needs Silo; run scripts/e2e.sh"]
async fn sync_follows_the_manifest_and_flags_a_stale_index() {
    let fixture = Fixture::new().await;
    fixture.seed().await;
    let server = fixture.server().await;
    let _runner = fixture.runner();
    server.wait_for_runner().await;
    assert_eq!(server.reindex().await["success"], true);

    // ep1 is edited and ep3 appears, both newer than the index.
    fixture
        .put(
            "docs/show/ep1/transcript.md",
            "# Pilot\nA rewritten opening.",
        )
        .await;
    fixture
        .put_metadata(
            "docs/show/ep3",
            "The Show",
            "Episode 3",
            "2024-03-10T00:00:00Z",
        )
        .await;
    fixture
        .put("docs/show/ep3/transcript.md", "# Third\nA brand new zebra.")
        .await;
    fixture
        .put_manifest(&[
            ("docs/show/ep1/", "2024-03-10T00:00:00Z"),
            ("docs/show/ep2/", "2024-02-10T00:00:00Z"),
            ("docs/show/ep3/", "2024-03-10T00:00:00Z"),
        ])
        .await;
    server.sync().await;
    assert_eq!(
        server.search_keys("zebra").await,
        ["docs/show/ep3/transcript.md"]
    );
    assert_eq!(
        server.search_keys("rewritten").await,
        ["docs/show/ep1/transcript.md"]
    );
    assert!(server.search_keys("quick brown").await.is_empty());
    let (_, body) = server.get("/api/app/search/stats").await;
    assert_eq!(body["numberOfDocuments"], 4);

    // A manifest whose oldest entry is newer than the index: the index can't
    // catch up incrementally, so the app waits for a full reindex.
    fixture
        .put_manifest(&[("docs/show/ep1/", "2025-01-01T00:00:00Z")])
        .await;
    server.sync().await;
    assert_eq!(server.get("/api/app/collections").await, needs_reindex());
    assert_eq!(server.reindex().await["success"], true);
    assert_eq!(server.get("/api/app/collections").await.0, StatusCode::OK);

    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "needs Silo; run scripts/e2e.sh"]
async fn periodic_sync_runs_without_a_click() {
    let fixture = Fixture::new().await;
    fixture.seed().await;
    let server = fixture.server().await;
    {
        let _runner = fixture.runner();
        server.wait_for_runner().await;
        assert_eq!(server.reindex().await["success"], true);
    }
    fixture
        .put_metadata(
            "docs/show/ep3",
            "The Show",
            "Episode 3",
            "2024-03-10T00:00:00Z",
        )
        .await;
    fixture
        .put("docs/show/ep3/transcript.md", "periodic platypus")
        .await;
    fixture
        .put_manifest(&[
            ("docs/show/ep2/", "2024-02-10T00:00:00Z"),
            ("docs/show/ep3/", "2024-03-10T00:00:00Z"),
        ])
        .await;
    let _runner = fixture.runner_with_sync("1s");
    let deadline = Instant::now() + WAIT;
    while server.search_keys("platypus").await.is_empty() {
        assert!(Instant::now() < deadline, "periodic sync never indexed ep3");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "needs Silo; run scripts/e2e.sh"]
async fn clicks_fail_clearly_without_a_runner_and_auth_is_enforced() {
    let fixture = Fixture::new().await;
    let server = fixture.server().await;
    let (status, body) = server.post("/api/app/search/reindex", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("job-runner"),
        "{body}"
    );
    assert_eq!(server.status().await["running"], false);

    let anonymous = reqwest::Client::new();
    let (status, _) = send_json(anonymous.get(server.url("/api/app/search/reindex/status"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send_json(
        anonymous
            .post(server.url("/api/auth/login"))
            .json(&json!({ "username": USERNAME, "password": "wrong" })),
    )
    .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid credentials" })
        )
    );

    let (status, _) = server.post("/api/auth/logout", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        server.get("/api/auth/check").await.0,
        StatusCode::UNAUTHORIZED
    );

    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "needs Silo; run scripts/e2e.sh"]
async fn a_second_runner_on_the_same_database_refuses_to_start() {
    let fixture = Fixture::new().await;
    let server = fixture.server().await;
    let _runner = fixture.runner();
    server.wait_for_runner().await;
    let output = fixture.runner_command("off").output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already running"), "{stderr}");
    // The first runner is untouched.
    assert_eq!(server.status().await["runnerAlive"], true);
    fixture.cleanup().await;
}

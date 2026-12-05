//! `/api/app`: the document, search, collection and job routes. Every route
//! needs a session, and all but the reindex ones answer 503 while the index
//! needs a full reindex.

use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth;
use crate::db::{NO_TITLE, Page, Sort, SortField, SortOrder, TitleFilter};
use crate::error::AppError;
use crate::jobs::{JobKind, RequestError};
use crate::server::{ApiPath, ApiQuery, AppState};
use crate::text::{basename, decode_key, extension};

const MAX_LIMIT: i64 = 100;

type ApiResult = Result<Json<Value>, AppError>;

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/documents/list", get(list_documents))
        .route("/documents/browse", get(browse))
        .route("/documents/download", get(download))
        .route("/documents/preview", get(preview))
        .route("/documents/recent", get(recent))
        .route("/search", get(search))
        .route("/search/reindex", post(request_reindex))
        .route("/search/reindex/status", get(job_status))
        .route("/search/sync", post(request_sync))
        .route("/search/stats", get(stats))
        .route("/collections", get(collections))
        .route("/collections/{collection}", get(collection_titles))
        .route(
            "/collections/{collection}/documents/{title}",
            get(collection_documents),
        )
        .fallback(|| async { AppError::not_found("Not Found") })
        .route_layer(middleware::from_fn_with_state(state.clone(), reindex_guard))
        .route_layer(middleware::from_fn_with_state(state, auth::require_session))
}

/// 503 `{needsReindex: true}` while the index must be rebuilt, except for the
/// routes that start and watch the rebuild.
async fn reindex_guard(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Result<Response, AppError> {
    let path = request.uri().path();
    let path = path.strip_prefix("/api/app").unwrap_or(path);
    let reindex_route = path == "/search/reindex" || path.starts_with("/search/reindex/");
    if !reindex_route && state.db.needs_full_reindex().await? {
        return Err(AppError::Body(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "Reindex required", "needsReindex": true }),
        ));
    }
    Ok(next.run(request).await)
}

/// Query parameters, all optional and validated per route.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Params {
    limit: Option<String>,
    offset: Option<String>,
    sort_by: Option<String>,
    sort_order: Option<String>,
    path: Option<String>,
    key: Option<String>,
    q: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl Params {
    /// A malformed or negative limit means the default; above the maximum is
    /// capped. A malformed or negative offset means 0.
    fn page(&self, default_limit: i64) -> Page {
        let limit = match self.limit.as_deref().map(str::parse::<i64>) {
            Some(Ok(limit)) if limit >= 0 => limit.min(MAX_LIMIT),
            _ => default_limit,
        };
        let offset = match self.offset.as_deref().map(str::parse::<i64>) {
            Some(Ok(offset)) if offset >= 0 => offset,
            _ => 0,
        };
        Page { limit, offset }
    }

    fn sort(&self) -> Sort {
        Sort {
            by: match self.sort_by.as_deref() {
                Some("name") => SortField::Name,
                _ => SortField::Date,
            },
            order: match self.sort_order.as_deref() {
                Some("asc") => SortOrder::Asc,
                _ => SortOrder::Desc,
            },
        }
    }

    /// The `key` parameter, base64url-decoded.
    fn key(&self) -> Result<String, AppError> {
        let encoded = self
            .key
            .as_deref()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| AppError::bad_request("Missing key parameter"))?;
        decode_key(encoded).ok_or_else(|| AppError::bad_request("Invalid key parameter"))
    }
}

async fn list_documents(
    State(state): State<AppState>,
    ApiQuery(params): ApiQuery<Params>,
) -> ApiResult {
    let (objects, total) = state.db.list_documents(params.page(100)).await?;
    Ok(Json(json!({ "objects": objects, "total": total })))
}

async fn browse(State(state): State<AppState>, ApiQuery(params): ApiQuery<Params>) -> ApiResult {
    let path = params.path.as_deref().unwrap_or_default();
    let result = state.db.browse_folder(path, params.page(50)).await?;
    Ok(Json(json!(result)))
}

async fn download(
    State(state): State<AppState>,
    ApiQuery(params): ApiQuery<Params>,
) -> Result<Response, AppError> {
    let key = params.key()?;
    let doc = state
        .db
        .document(&key)
        .await?
        .ok_or_else(|| AppError::not_found("File not found"))?;
    let content_type = if doc.extension == "md" {
        "text/markdown; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    let disposition = format!(
        "attachment; filename*=UTF-8''{}",
        urlencoding::encode(basename(&key))
    );
    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&disposition).expect("percent-encoded is ASCII"),
            ),
        ],
        doc.content,
    )
        .into_response())
}

async fn preview(State(state): State<AppState>, ApiQuery(params): ApiQuery<Params>) -> ApiResult {
    let key = params.key()?;
    if !matches!(extension(&key).as_str(), "txt" | "md") {
        return Err(AppError::bad_request(
            "Preview is only supported for .txt and .md files",
        ));
    }
    let doc = state
        .db
        .document(&key)
        .await?
        .ok_or_else(|| AppError::not_found("File not found"))?;
    Ok(Json(json!({
        "content": doc.content,
        "collection": doc.collection,
        "title": doc.title,
        "creationDate": doc.creation_date,
        "creationDateISO": doc.creation_date_iso,
    })))
}

async fn recent(State(state): State<AppState>, ApiQuery(params): ApiQuery<Params>) -> ApiResult {
    let extension = match params.kind.as_deref() {
        Some(kind @ ("txt" | "md")) => Some(kind),
        _ => None,
    };
    let (files, total) = state
        .db
        .recent_documents(extension, params.page(50))
        .await?;
    Ok(Json(json!({ "files": files, "totalFiles": total })))
}

async fn search(State(state): State<AppState>, ApiQuery(params): ApiQuery<Params>) -> ApiResult {
    let started = Instant::now();
    let query = params.q.as_deref().unwrap_or_default();
    if query.trim().is_empty() {
        return Ok(Json(
            json!({ "hits": [], "query": "", "totalHits": 0, "processingTimeMs": 0 }),
        ));
    }
    let (hits, total) = state.db.search(query.trim(), params.page(20)).await?;
    Ok(Json(json!({
        "hits": hits,
        "query": query,
        "totalHits": total,
        "processingTimeMs": started.elapsed().as_millis(),
    })))
}

fn queued(kind: JobKind, result: Result<(), RequestError>) -> ApiResult {
    match result {
        Ok(()) => Ok(Json(json!({
            "success": true,
            "message": match kind {
                JobKind::Reindex => "Reindex started",
                JobKind::Sync => "Sync started",
            },
        }))),
        Err(RequestError::Busy) => Err(AppError::conflict(match kind {
            JobKind::Reindex => "Reindex or sync already in progress",
            JobKind::Sync => "Sync or reindex already in progress",
        })),
        Err(RequestError::RunnerDown) => Err(AppError::status(
            StatusCode::SERVICE_UNAVAILABLE,
            "The job runner is not running; start `mdviewer job-runner`",
        )),
    }
}

async fn request_reindex(State(state): State<AppState>) -> ApiResult {
    queued(
        JobKind::Reindex,
        state.db.request_job(JobKind::Reindex).await?,
    )
}

async fn request_sync(State(state): State<AppState>) -> ApiResult {
    queued(JobKind::Sync, state.db.request_job(JobKind::Sync).await?)
}

async fn job_status(State(state): State<AppState>) -> ApiResult {
    Ok(Json(json!(state.db.job_status().await?)))
}

async fn stats(State(state): State<AppState>) -> ApiResult {
    let count = state.db.document_count().await?;
    let status = state.db.job_status().await?;
    Ok(Json(
        json!({ "numberOfDocuments": count, "isIndexing": status.running }),
    ))
}

async fn collections(
    State(state): State<AppState>,
    ApiQuery(params): ApiQuery<Params>,
) -> ApiResult {
    let (collections, total) = state.db.collections(params.sort(), params.page(50)).await?;
    Ok(Json(json!({ "collections": collections, "total": total })))
}

async fn collection_titles(
    State(state): State<AppState>,
    ApiPath(collection): ApiPath<String>,
    ApiQuery(params): ApiQuery<Params>,
) -> ApiResult {
    let (titles, total) = state
        .db
        .collection_titles(&collection, params.sort(), params.page(50))
        .await?;
    Ok(Json(
        json!({ "titles": titles, "collection": collection, "total": total }),
    ))
}

async fn collection_documents(
    State(state): State<AppState>,
    ApiPath((collection, title)): ApiPath<(String, String)>,
    ApiQuery(params): ApiQuery<Params>,
) -> ApiResult {
    let filter = if title == NO_TITLE {
        TitleFilter::Untitled
    } else {
        TitleFilter::Title(&title)
    };
    let (documents, total) = state
        .db
        .collection_documents(&collection, filter, params.sort(), params.page(50))
        .await?;
    Ok(Json(
        json!({ "documents": documents, "collection": collection, "total": total }),
    ))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::Auth;
    use crate::auth::tests::test_credential;
    use crate::db::tests::{doc, open_ready, open_temp};
    use crate::server::router;
    use crate::text::key_to_id;

    struct App {
        router: Router,
        state: AppState,
        _dir: tempfile::TempDir,
    }

    async fn app(ready: bool, auth: Auth) -> App {
        let (dir, db) = if ready {
            open_ready().await
        } else {
            open_temp().await
        };
        let state = AppState {
            db,
            auth: Arc::new(auth),
        };
        App {
            router: router(state.clone()),
            state,
            _dir: dir,
        }
    }

    impl App {
        async fn send(&self, mut request: Request<Body>) -> (StatusCode, Response) {
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
            let response = self.router.clone().oneshot(request).await.unwrap();
            (response.status(), response)
        }

        async fn json(&self, request: Request<Body>) -> (StatusCode, Value) {
            let (status, response) = self.send(request).await;
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        async fn get(&self, uri: &str) -> (StatusCode, Value) {
            self.json(Request::get(uri).body(Body::empty()).unwrap())
                .await
        }

        async fn post(&self, uri: &str) -> (StatusCode, Value) {
            self.json(Request::post(uri).body(Body::empty()).unwrap())
                .await
        }
    }

    fn login_request(username: &str, password: &str) -> Request<Body> {
        Request::post("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "username": username, "password": password }).to_string(),
            ))
            .unwrap()
    }

    #[test]
    fn pagination_and_sort_parameters() {
        let params = |limit: &str, offset: &str| Params {
            limit: Some(limit.into()),
            offset: Some(offset.into()),
            ..Params::default()
        };
        assert_eq!(
            params("10", "5").page(50),
            Page {
                limit: 10,
                offset: 5
            }
        );
        assert_eq!(
            params("500", "-1").page(50),
            Page {
                limit: 100,
                offset: 0
            }
        );
        assert_eq!(
            params("x", "y").page(20),
            Page {
                limit: 20,
                offset: 0
            }
        );
        assert_eq!(Params::default().sort(), Sort::default());
        let sort = Params {
            sort_by: Some("name".into()),
            sort_order: Some("asc".into()),
            ..Params::default()
        }
        .sort();
        assert_eq!((sort.by, sort.order), (SortField::Name, SortOrder::Asc));
    }

    #[tokio::test]
    async fn login_session_and_logout() {
        let app = app(true, Auth::new(Some(test_credential()))).await;
        assert_eq!(app.get("/api/auth/check").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            app.get("/api/app/collections").await,
            (StatusCode::UNAUTHORIZED, json!({ "error": "Unauthorized" }))
        );
        assert_eq!(
            app.json(login_request("admin", "wrong")).await,
            (
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Invalid credentials" })
            )
        );
        let (status, response) = app.send(login_request("admin", "secret")).await;
        assert_eq!(status, StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cookie.ends_with("; HttpOnly; SameSite=Strict; Path=/"),
            "{cookie}"
        );
        let session = cookie.split(';').next().unwrap().to_string();

        let with_cookie = |method: &str, uri: &str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, &session)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.json(with_cookie("GET", "/api/auth/check")).await,
            (StatusCode::OK, json!({ "authenticated": true }))
        );
        assert_eq!(
            app.json(with_cookie("GET", "/api/app/collections")).await.0,
            StatusCode::OK
        );
        let (status, response) = app.send(with_cookie("POST", "/api/auth/logout")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .contains("Max-Age=0")
        );
        assert_eq!(
            app.json(with_cookie("GET", "/api/auth/check")).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn secure_cookie_behind_https_proxy() {
        let app = app(true, Auth::new(Some(test_credential()))).await;
        let mut request = login_request("admin", "secret");
        request
            .headers_mut()
            .insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let (_, response) = app.send(request).await;
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .ends_with("; Secure")
        );
    }

    #[tokio::test]
    async fn login_is_rate_limited() {
        let app = app(true, Auth::new(Some(test_credential()))).await;
        for _ in 0..5 {
            assert_eq!(
                app.json(login_request("admin", "wrong")).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            app.json(login_request("admin", "secret")).await.0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn disabled_auth_lets_everything_through() {
        let app = app(true, Auth::new(None)).await;
        assert_eq!(
            app.json(login_request("x", "y")).await,
            (StatusCode::OK, json!({ "ok": true, "authDisabled": true }))
        );
        assert_eq!(app.get("/api/auth/check").await.0, StatusCode::OK);
        assert_eq!(app.get("/api/app/collections").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn unbuilt_index_blocks_all_but_reindex_routes() {
        let app = app(false, Auth::new(None)).await;
        let blocked = (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "Reindex required", "needsReindex": true }),
        );
        assert_eq!(app.get("/api/app/collections").await, blocked);
        assert_eq!(app.post("/api/app/search/sync").await, blocked);
        let (status, body) = app.get("/api/app/search/reindex/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["running"], false);
        assert_eq!(body["runnerAlive"], false);
        // No job runner has ever beaten.
        assert_eq!(
            app.post("/api/app/search/reindex").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        app.state.db.heartbeat().await.unwrap();
        assert_eq!(
            app.post("/api/app/search/reindex").await,
            (
                StatusCode::OK,
                json!({ "success": true, "message": "Reindex started" })
            )
        );
        assert_eq!(
            app.post("/api/app/search/reindex").await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.get("/api/app/search/reindex/status").await.1["running"],
            true
        );
    }

    #[tokio::test]
    async fn documents_routes() {
        let app = app(true, Auth::new(None)).await;
        let mut d = doc("show/ep1/Notes One.md", "Show", Some("Ep 1"), 1_000);
        d.content = "# Hello <world>".into();
        app.state
            .db
            .upsert_documents(&[d, doc("show/ep1/b.txt", "Show", None, 2_000)])
            .await
            .unwrap();
        let key = key_to_id("show/ep1/Notes One.md");

        let (status, body) = app
            .get(&format!("/api/app/documents/preview?key={key}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["content"], "# Hello <world>");
        assert_eq!(body["collection"], "Show");
        assert_eq!(body["creationDateISO"], "iso-1000");

        let (status, response) = app
            .send(
                Request::get(format!("/api/app/documents/download?key={key}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/markdown; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename*=UTF-8''Notes%20One.md"
        );

        assert_eq!(
            app.get("/api/app/documents/preview").await,
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "Missing key parameter" })
            )
        );
        assert_eq!(
            app.get("/api/app/documents/preview?key=a+b").await.0,
            StatusCode::BAD_REQUEST
        );
        let json_key = key_to_id("a/metadata.json");
        assert_eq!(
            app.get(&format!("/api/app/documents/preview?key={json_key}"))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        let missing = key_to_id("missing.md");
        assert_eq!(
            app.get(&format!("/api/app/documents/download?key={missing}"))
                .await,
            (StatusCode::NOT_FOUND, json!({ "error": "File not found" }))
        );

        let (_, body) = app.get("/api/app/documents/recent?type=txt").await;
        assert_eq!(body["totalFiles"], 1);
        assert_eq!(body["files"][0]["lastModified"], 2_000);
        let (_, body) = app.get("/api/app/documents/browse?path=show").await;
        assert_eq!(body["folders"], json!(["ep1"]));
        let (_, body) = app.get("/api/app/documents/list?limit=1").await;
        assert_eq!(body["total"], 2);
        assert_eq!(body["objects"].as_array().unwrap().len(), 1);

        let (_, body) = app.get("/api/app/search?q=%3Cworld").await;
        assert_eq!(body["totalHits"], 1);
        assert_eq!(body["query"], "<world");
        assert_eq!(
            body["hits"][0]["_formatted"]["content"],
            "# Hello <mark>&lt;world</mark>&gt;"
        );
        assert_eq!(body["hits"][0]["lastModifiedISO"], "iso-1000");
        let (_, body) = app.get("/api/app/search?q=%20").await;
        assert_eq!(body["totalHits"], 0);

        let (_, body) = app.get("/api/app/collections").await;
        assert_eq!(body["collections"][0]["name"], "Show");
        let (_, body) = app
            .get("/api/app/collections/Show?sortBy=name&sortOrder=asc")
            .await;
        assert_eq!(
            body["titles"],
            json!([
                // The placeholder's leading `_` sorts before letters.
                { "title": NO_TITLE, "latestCreationDate": "iso-2000" },
                { "title": "Ep 1", "latestCreationDate": "iso-1000" },
            ])
        );
        let (_, body) = app
            .get(&format!("/api/app/collections/Show/documents/{NO_TITLE}"))
            .await;
        assert_eq!(body["total"], 1);
        assert_eq!(body["documents"][0]["key"], "show/ep1/b.txt");
        let (_, body) = app.get("/api/app/collections/Show/documents/Ep%201").await;
        assert_eq!(body["documents"][0]["name"], "Notes One.md");

        let (_, body) = app.get("/api/app/search/stats").await;
        assert_eq!(body, json!({ "numberOfDocuments": 2, "isIndexing": false }));
    }

    #[tokio::test]
    async fn unknown_api_paths_are_json_404s_and_others_the_spa() {
        let app = app(true, Auth::new(None)).await;
        assert_eq!(app.get("/api/nope").await.0, StatusCode::NOT_FOUND);
        assert_eq!(app.get("/api/app/nope").await.0, StatusCode::NOT_FOUND);
        let (status, response) = app
            .send(Request::get("/recent").body(Body::empty()).unwrap())
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
    }
}

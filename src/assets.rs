//! The web UI, compiled into the binary: `build.rs` stages the frontend
//! bundle in `OUT_DIR` for every build.

use axum::http::{StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use rust_embed::Embed;

#[derive(Embed)]
#[folder = "$OUT_DIR/frontend-dist"]
struct StaticAssets;

/// Whether a missing path is a static file (404) rather than an SPA route
/// (index.html). Bundled assets live under `assets/`; root-level names with
/// an extension (`logo.svg`, `favicon.ico`) are files. Deeper paths with dots
/// are SPA routes that embed collection or title names, like
/// `collections/Show/Episode 1.5`.
fn is_static_asset_path(path: &str) -> bool {
    path.starts_with("assets/")
        || (!path.contains('/') && std::path::Path::new(path).extension().is_some())
}

pub async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if let Some(file) = StaticAssets::get(path) {
        let mime = new_mime_guess::from_path(path).first_or_octet_stream();
        ([(header::CONTENT_TYPE, mime.as_ref())], file.data).into_response()
    } else if is_static_asset_path(path) {
        StatusCode::NOT_FOUND.into_response()
    } else if let Some(index) = StaticAssets::get("index.html") {
        Html(index.data).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_level_files_and_assets_are_static() {
        for path in ["assets/index-abc123.js", "assets/main.css", "logo.svg"] {
            assert!(is_static_asset_path(path), "{path}");
        }
    }

    #[test]
    fn spa_routes_are_not_static() {
        for path in [
            "",
            "recent",
            "collections",
            "collections/Some%20Show",
            "collections/Some%20Show/Episode%201.5",
        ] {
            assert!(!is_static_asset_path(path), "{path}");
        }
    }

    #[tokio::test]
    async fn serves_the_embedded_bundle() {
        let index = static_handler(Uri::from_static("/collections/Some%20Show")).await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(
            index.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let logo = static_handler(Uri::from_static("/logo.svg")).await;
        assert_eq!(logo.status(), StatusCode::OK);
        let missing = static_handler(Uri::from_static("/assets/missing.js")).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}

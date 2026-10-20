use axum::body::Body;
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;

#[derive(Embed)]
#[folder = "static/"]
#[prefix = ""]
pub struct Assets;

pub async fn static_handler(uri: Uri) -> impl IntoResponse {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return StatusCode::NOT_FOUND.into_response();
    }

    if path.is_empty() || path == "index.html" {
        return serve("index.html");
    }

    if Assets::get(path).is_some() {
        return serve(path);
    }

    // A missing hashed chunk must not come back as index.html. The browser
    // then refuses it ("Expected a JavaScript module but got text/html").
    if !spa_fallback(path) {
        return StatusCode::NOT_FOUND.into_response();
    }

    serve("index.html")
}

/// App routes are hash URLs. Only extensionless paths fall back to the shell.
fn spa_fallback(path: &str) -> bool {
    if path.starts_with("assets/") || path.starts_with("api/") {
        return false;
    }
    !path.rsplit('/').next().unwrap_or(path).contains('.')
}

fn serve(path: &str) -> Response {
    match Assets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path)
                .first_or_octet_stream()
                .to_string();
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CACHE_CONTROL, cache_control(path))
                .body(Body::from(content.data.to_vec()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        None => {
            // Placeholder when UI not built yet
            let html = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"/><title>Pertisk KOS Management</title>
<style>body{font-family:system-ui;background:#0c0d18;color:#e6e7f0;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0}
.card{max-width:32rem;padding:2rem;border:1px solid #23253c;border-radius:12px;background:#131421}
code{background:#0c0d18;padding:0.2em 0.4em;border-radius:4px}</style></head>
<body><div class="card"><h1>Pertisk KOS Management</h1>
<p>API is up. Build the UI with <code>make mgmt-ui</code> then <code>make mgmt</code>.</p>
<p><a href="/api/health" style="color:#9a7bf7">/api/health</a></p></div></body></html>"#;
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache")
                .body(Body::from(html))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn cache_control(path: &str) -> &'static str {
    if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    }
}

#[cfg(test)]
mod tests {
    use super::spa_fallback;

    #[test]
    fn hashed_assets_are_not_html() {
        assert!(!spa_fallback("assets/YamlEditor-BDF6muir.js"));
        assert!(!spa_fallback("assets/index-E6ECWGBT.js"));
        assert!(!spa_fallback("favicon.svg"));
        assert!(spa_fallback("clusters/1"));
    }
}

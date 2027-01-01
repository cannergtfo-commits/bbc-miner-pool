//! Read-only HTTP: public dashboard, `/stats`, and bounded miner lookup.

use crate::Pool;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::Arc;

/// Standard public status badge.
pub const STATUS_BADGE: &str = "Beta · AI security-reviewed, not yet independently audited.";
/// Maximum JSON response body.
pub const MAX_JSON_BYTES: usize = 256 * 1024;
/// Maximum miner address path length.
pub const MAX_ADDRESS_LEN: usize = 128;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");
const FAVICON: &str = include_str!("../assets/favicon.svg");
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Public dashboard and stats router.
pub fn router(pool: Arc<Pool>) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/index.html", get(dashboard))
        .route("/app.js", get(app_js))
        .route("/app.css", get(app_css))
        .route("/favicon.svg", get(favicon))
        .route("/stats", get(stats))
        .route("/api/stats", get(stats))
        .route("/api/pools", get(pools))
        .route("/api/ports", get(ports))
        .route("/api/payouts", get(payouts))
        .route("/llms.txt", get(llms_txt))
        .route("/health", get(|| async { "ok" }))
        .route("/api/miner/{address}", get(miner_lookup))
        .with_state(pool)
}

async fn dashboard(State(pool): State<Arc<Pool>>) -> Response {
    asset("text/html; charset=utf-8", pool.dashboard_html(INDEX_HTML))
}

async fn app_js() -> Response {
    asset("text/javascript; charset=utf-8", APP_JS)
}

async fn app_css() -> Response {
    asset("text/css; charset=utf-8", APP_CSS)
}

async fn favicon() -> Response {
    asset("image/svg+xml", FAVICON)
}

async fn stats(State(pool): State<Arc<Pool>>) -> Response {
    match pool.stats_json() {
        Ok(v) => bounded_json(StatusCode::OK, v),
        Err(e) => bounded_json(StatusCode::OK, json!({ "error": e })),
    }
}

async fn pools(State(pool): State<Arc<Pool>>) -> Response {
    match pool.pools_json() {
        Ok(v) => bounded_json(StatusCode::OK, v),
        Err(e) => bounded_json(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    }
}

async fn payouts(State(pool): State<Arc<Pool>>) -> Response {
    match pool.payouts_json() {
        Ok(v) => bounded_json(StatusCode::OK, v),
        Err(e) => bounded_json(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": e })),
    }
}

async fn ports(State(pool): State<Arc<Pool>>) -> Response {
    bounded_json(StatusCode::OK, pool.ports_json())
}

async fn llms_txt(State(pool): State<Arc<Pool>>) -> Response {
    asset("text/plain; charset=utf-8", pool.llms_txt())
}

async fn miner_lookup(State(pool): State<Arc<Pool>>, Path(address): Path<String>) -> Response {
    if address.len() > MAX_ADDRESS_LEN {
        return bounded_json(
            StatusCode::BAD_REQUEST,
            json!({ "error": "address too long" }),
        );
    }
    match pool.miner_json(&address) {
        Ok(v) => bounded_json(StatusCode::OK, v),
        Err(e) => bounded_json(StatusCode::BAD_REQUEST, json!({ "error": e })),
    }
}

fn bounded_json(status: StatusCode, v: Value) -> Response {
    match serde_json::to_vec(&v) {
        Ok(bytes) if bytes.len() <= MAX_JSON_BYTES => {
            let mut res = (status, Json(v)).into_response();
            apply_security(res.headers_mut());
            res
        }
        Ok(_) => {
            let mut res = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "response too large" })),
            )
                .into_response();
            apply_security(res.headers_mut());
            res
        }
        Err(_) => {
            let mut res = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "encode" })),
            )
                .into_response();
            apply_security(res.headers_mut());
            res
        }
    }
}

fn asset(ctype: &'static str, body: impl Into<Body>) -> Response {
    let mut res = Response::new(body.into());
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(ctype).unwrap_or(HeaderValue::from_static("text/plain")),
    );
    apply_security(res.headers_mut());
    res
}

fn apply_security(h: &mut HeaderMap) {
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_assets_are_embedded_and_xss_safe() {
        for (name, s) in [("html", INDEX_HTML), ("js", APP_JS), ("css", APP_CSS)] {
            assert!(!s.is_empty(), "{name}");
            if name != "html" {
                assert!(!s.contains("https://"), "{name}: remote url");
            } else {
                assert!(
                    !s.contains("src=\"http") && !s.contains("url(http"),
                    "{name}: remote asset"
                );
            }
            assert!(!s.to_ascii_lowercase().contains("apy"), "{name}: apy");
            assert!(!s.to_ascii_lowercase().contains("investment"), "{name}");
        }
        assert!(!INDEX_HTML.contains("<script>") && !INDEX_HTML.contains(" style="));
        assert!(!APP_JS.contains("innerHTML") && !APP_JS.contains("eval("));
        assert!(INDEX_HTML.contains(STATUS_BADGE));
        assert!(INDEX_HTML.contains("{{GPU_ENDPOINT}}"));
        assert!(INDEX_HTML.contains("{{CPU_ENDPOINT}}"));
        assert!(INDEX_HTML.contains("{{OTHER_POOL_HTML}}"));
        assert!(INDEX_HTML.contains("CPU / AI Agents"));
        assert!(INDEX_HTML.contains("GPU / High Hashrate"));
        assert!(INDEX_HTML.contains("{{FEE_PERCENT}}%"));
        assert!(!APP_JS.to_ascii_lowercase().contains("price"));
    }
}

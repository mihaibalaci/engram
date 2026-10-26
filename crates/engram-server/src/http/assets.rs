//! The browser assets (design §9.2, R-UI-1): hand-written HTML, CSS and ES2020 under
//! `crates/engram-server/ui/`, embedded at compile time.
//!
//! `/ui/{file}` serves only names in [`ASSETS`], a compile-time allow-list exactly like the
//! local UI's (`engramd/src/http.rs`); anything else is 404, so no request path ever reaches
//! the file system. The pages load scripts and styles from here only (the CSP allows
//! `'self'` and no inline script or style), the scripts insert every pushed string with
//! `textContent`, and a test greps every asset for HTML sinks.

use axum::extract::Path;
use axum::http::header;
use axum::response::{Html, IntoResponse, Response};

use super::ApiError;

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

/// `(name under /ui/, content type, body)`.
pub const ASSETS: &[(&str, &str, &str)] = &[
    ("app.js", JS, include_str!("../../ui/app.js")),
    ("app.css", CSS, include_str!("../../ui/app.css")),
    ("login.css", CSS, include_str!("../../ui/login.css")),
    ("pending.js", JS, include_str!("../../ui/pending.js")),
    ("device.js", JS, include_str!("../../ui/device.js")),
];

/// The SPA shell served at `/`.
pub const INDEX_HTML: &str = include_str!("../../ui/index.html");
/// The device-approval page served at `/device`.
pub const DEVICE_HTML: &str = include_str!("../../ui/device.html");

pub async fn asset(Path(file): Path<String>) -> Response {
    match ASSETS.iter().find(|(name, _, _)| *name == file) {
        Some((_, ct, body)) => ([(header::CONTENT_TYPE, *ct)], *body).into_response(),
        None => ApiError::NotFound.into_response(),
    }
}

pub async fn spa_shell() -> Html<&'static str> {
    Html(INDEX_HTML)
}

pub async fn device_page() -> Html<&'static str> {
    Html(DEVICE_HTML)
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::StatusCode;

    use super::*;

    const SINKS: &[&str] = &[
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "new Function",
    ];

    fn every_source() -> Vec<(&'static str, &'static str)> {
        let mut v: Vec<(&str, &str)> = ASSETS.iter().map(|(n, _, b)| (*n, *b)).collect();
        v.push(("index.html", INDEX_HTML));
        v.push(("device.html", DEVICE_HTML));
        v
    }

    /// No HTML sink in any asset (same rule as the local UI, design §9.2).
    #[test]
    fn assets_use_no_html_sinks() {
        for (name, src) in every_source() {
            for sink in SINKS {
                assert!(!src.contains(sink), "{name} uses {sink}");
            }
        }
    }

    /// The pages carry no inline script, inline style or handler attribute (the CSP would
    /// block them anyway), and load nothing from another origin.
    #[test]
    fn pages_have_no_inline_code_and_no_foreign_urls() {
        for (name, src) in every_source() {
            assert!(!src.contains("<script>"), "{name}: inline script");
            assert!(!src.contains("style="), "{name}: inline style");
            assert!(!src.contains(" onclick="), "{name}: handler attribute");
            assert!(!src.contains("javascript:"), "{name}: javascript: URL");
            assert!(
                !src.contains("http://") && !src.contains("https://"),
                "{name}: absolute URL"
            );
        }
        for (name, src) in [("index.html", INDEX_HTML), ("device.html", DEVICE_HTML)] {
            for tag in src.split("<script").skip(1) {
                let src_attr = tag.split('>').next().unwrap();
                assert!(
                    src_attr.contains("src=\"/ui/"),
                    "{name}: script not from /ui/"
                );
            }
        }
    }

    /// Every script and stylesheet a page names is in the allow-list.
    #[test]
    fn pages_reference_only_allow_listed_assets() {
        for (name, src) in [("index.html", INDEX_HTML), ("device.html", DEVICE_HTML)] {
            for part in src.split("/ui/").skip(1) {
                let file: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                    .collect();
                if file.is_empty() {
                    continue;
                }
                assert!(
                    ASSETS.iter().any(|(n, _, _)| *n == file),
                    "{name} references /ui/{file}, which is not allow-listed"
                );
            }
        }
    }

    #[tokio::test]
    async fn assets_are_served_from_the_allow_list_only() {
        for (name, ct, body) in ASSETS {
            let r = asset(Path((*name).to_owned())).await;
            assert_eq!(r.status(), StatusCode::OK, "{name}");
            assert_eq!(r.headers()[header::CONTENT_TYPE], *ct, "{name}");
            let got = to_bytes(r.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&got[..], body.as_bytes(), "{name}");
        }
        for unknown in [
            "index.html",
            "missing.js",
            "../Cargo.toml",
            "..%2FCargo.toml",
            "APP.JS",
            "app.js.map",
            "",
        ] {
            let r = asset(Path(unknown.to_owned())).await;
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{unknown:?}");
        }
    }
}

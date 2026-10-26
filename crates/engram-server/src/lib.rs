//! `engram-server`: the central tier of Engram (design §7–§9).
//!
//! It receives metadata pushed by laptops in `client` mode (never file contents, diffs or
//! git objects; the wire types in `engram-wire` have no field for them), stores it in
//! Postgres, signs people in through their company's OIDC provider or GitHub, issues
//! revocable per-device tokens through a device-login flow, and serves the team UI and the
//! management console. It never writes to a laptop: no route or response type carries an
//! instruction, and the laptop acts only on acks and retry hints.
//!
//! The library exists for the integration tests; the binary is `src/main.rs`.
//!
//! Dependencies are the server stack of design §1.2 (tokio, axum, hyper-util, rustls with
//! ring, tokio-postgres with deadpool, openidconnect/oauth2 over reqwest 0.12), plus
//! `engram-core` with default features (no rusqlite) and `engram-wire`.

#![forbid(unsafe_code)]

pub mod auth;
pub mod clock;
pub mod config;
pub mod db;
pub mod http;
pub mod install;
pub mod maintenance;
pub mod ratelimit;
pub mod secret;
pub mod serve;
#[cfg(feature = "testing")]
pub mod testing;

/// The enabled Cargo features, as `--version` prints them and `server_start` records them.
pub const FEATURES: &str = if cfg!(feature = "testing") {
    "testing"
} else {
    "none"
};

/// The two lines of `--version`.
#[must_use]
pub fn version_text() -> String {
    format!(
        "engram-server {}\nfeatures: {FEATURES}",
        env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_text_names_the_build_features() {
        let v = super::version_text();
        let mut lines = v.lines();
        assert_eq!(
            lines.next().unwrap(),
            concat!("engram-server ", env!("CARGO_PKG_VERSION"))
        );
        let expected = if cfg!(feature = "testing") {
            "features: testing"
        } else {
            "features: none"
        };
        assert_eq!(lines.next().unwrap(), expected);
        assert!(lines.next().is_none());
    }
}

//! A standalone mock OpenID provider for the browser checks (design §13.4).
//!
//!     cargo run -p engram-server --features testing --example mock_idp -- \
//!         [--port 9090] [--client-id engram]
//!
//! The client secret is read from `MOCK_IDP_CLIENT_SECRET` (default `mock-secret`). It prints
//! the discovery URL to put in `[[oidc]] discovery_url`. `POST /mock/next-user` with
//! `{"sub": "...", "email": "...", "email_verified": true, "name": "..."}` sets the identity
//! the next login gets. Test builds only; never deploy.

use std::sync::Arc;

use engram_server::clock::SystemClock;
use engram_server::testing::mock_idp::MockIdp;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut port: u16 = 9090;
    let mut client_id = "engram".to_owned();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match (a.as_str(), it.next()) {
            ("--port", Some(v)) => port = v.parse().expect("--port takes a number"),
            ("--client-id", Some(v)) => client_id.clone_from(v),
            _ => {
                eprintln!("usage: mock_idp [--port N] [--client-id ID]");
                std::process::exit(2);
            }
        }
    }
    let secret =
        std::env::var("MOCK_IDP_CLIENT_SECRET").unwrap_or_else(|_| "mock-secret".to_owned());
    let addr = format!("127.0.0.1:{port}").parse().expect("address");
    let idp = MockIdp::start_on(addr, &client_id, &secret, Arc::new(SystemClock)).await;
    println!(
        "mock IdP listening; discovery_url = {}",
        idp.discovery_url()
    );
    println!(
        "POST http://127.0.0.1:{}/mock/next-user to choose the next identity",
        idp.addr.port()
    );
    std::future::pending::<()>().await;
}

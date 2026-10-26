//! `engram install` against real binaries and a real daemon (design §10.2, §13.5), with the
//! std-only stub server standing in for `engram-server` in client mode. No service manager is
//! touched: every run is `--no-service`, with a scratch prefix and state directory.
mod harness;

use std::path::Path;

use harness::Harness;
use harness::stub_server::{IDENTITY, Stub};

fn install(h: &Harness, prefix: &Path, args: &[&str]) -> String {
    let prefix = prefix.display().to_string();
    let state = h.state().display().to_string();
    let mut a = vec!["install"];
    a.extend_from_slice(args);
    a.extend_from_slice(&["--prefix", &prefix, "--state-dir", &state, "--no-service"]);
    h.ok(&a)
}

#[test]
fn local_then_client_then_local_again_through_the_installer() {
    let stub = Stub::start();
    let h = Harness::new().with_env("ENGRAM_SYNC_FAST_TIMERS", "1");
    h.write("README.md", "hello\n");
    h.git(&["add", "-A"]);
    h.git(&["commit", "--quiet", "-m", "init"]);
    let bin = tempfile::tempdir().unwrap();
    let prefix = bin.path().join("bin");
    let repo = h.path().display().to_string();

    // Local: the binaries are copied; nothing asks a daemon anything on a fresh state directory.
    let out = install(&h, &prefix, &["--mode", "local", "--yes"]);
    assert!(out.contains("Installed: engram and engramd in"), "{out}");
    for name in ["engram", "engramd"] {
        assert_eq!(
            std::fs::read(prefix.join(name)).unwrap(),
            std::fs::read(harness::target_dir().join(name)).unwrap()
        );
    }
    assert!(!h.state().join("engram.db").exists(), "no daemon was started");
    let out = install(&h, &prefix, &["--mode", "local", "--yes"]);
    assert!(out.starts_with("Nothing to do"), "{out}");

    // Client, dry run: the plan names the login and the enrollment, and nothing is done.
    let url = stub.url();
    let client = [
        "--mode",
        "client",
        "--server-url",
        url.as_str(),
        "--enroll",
        repo.as_str(),
        "--no-prompts",
        "--no-browser",
        "--yes",
    ];
    let mut dry = client.to_vec();
    dry.push("--dry-run");
    let out = install(&h, &prefix, &dry);
    assert!(
        out.contains(&format!(
            "device login to {url} (the URL is validated by the daemon at login)"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "enroll {repo}: attach it and enable sync (prompt text excluded)"
        )),
        "{out}"
    );
    assert_eq!(stub.with(|s| s.requests), 0, "a dry run contacts nothing");

    // Client for real: signed in, the repository attached and opted in with prompts excluded.
    let out = install(&h, &prefix, &client);
    assert!(
        out.contains(&format!(
            "Signed in as {IDENTITY} on {url}. If that is not you, run 'engram logout' now."
        )),
        "{out}"
    );
    assert!(out.contains("Sync enabled for"), "{out}");
    let s = &h.json(&["sync", "status"])["sync_status"];
    assert_eq!(s["mode"], "client");
    assert_eq!(s["repos"][0]["root"], repo.as_str());
    assert_eq!(s["repos"][0]["enabled"], true);
    assert_eq!(s["repos"][0]["prompts"], "exclude");
    // The same command again finds everything done.
    let out = install(&h, &prefix, &client);
    assert!(out.starts_with("Nothing to do"), "{out}");

    // Local on a client machine signs out.
    let out = install(&h, &prefix, &["--mode", "local", "--yes"]);
    assert!(out.contains("Signed out."), "{out}");
    assert_eq!(h.json(&["sync", "status"])["sync_status"]["mode"], "local");
    assert!(!h.state().join("device.token").exists());
}

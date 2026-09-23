//! Wire types for the daemon socket.
//!
//! **Status: scaffold.** One schema, three consumers: CLI, IDE extension, MCP bridge.
//! Types are defined once here and exported to TypeScript at build time, so the
//! extension cannot drift from the daemon. `docs/DESIGN-PHASE1.md` §10.
//!
//! JSON-RPC 2.0, newline-delimited, over a Unix domain socket.

#![forbid(unsafe_code)]

/// Socket filename, under the platform state directory.
///
/// The full path **must stay under 104 bytes**: that is the size of `sun_path` in
/// `sockaddr_un` on macOS, and exceeding it fails at `bind(2)` with a truncation that
/// is tedious to diagnose. Any future relocation of the state directory has to be
/// checked against it.
pub const SOCKET_NAME: &str = "daemon.sock";

/// Hard ceiling for `sockaddr_un.sun_path` on macOS, including the NUL.
pub const MAX_SOCKET_PATH_LEN: usize = 104;

/// Whether a socket path will fit in `sockaddr_un`.
///
/// Strictly less than the limit, because `sun_path` must hold a terminating NUL.
#[must_use]
pub fn socket_path_fits(path: &str) -> bool {
    path.len() < MAX_SOCKET_PATH_LEN
}

/// Every method the daemon exposes. Mirrors the CLI one-to-one.
///
/// Listed as data rather than prose so the CLI, the extension and the MCP bridge can
/// be checked against one source.
pub const METHODS: &[&str] = &[
    "repo.attach",
    "repo.detach",
    "repo.status",
    "intent.list",
    "intent.get",
    "snapshot.list",
    "snapshot.diff",
    "restore.plan",
    "restore.apply",
    "restore.undo",
    "policy.explain",
    "gc.run",
    "doctor.run",
];

/// Methods that mutate the user's working tree. These require confirmation from a
/// human when the caller is an agent, and must never be auto-retried.
pub const MUTATING_METHODS: &[&str] = &["restore.apply", "restore.undo"];

#[must_use]
pub fn is_mutating(method: &str) -> bool {
    MUTATING_METHODS.contains(&method)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realistic_socket_paths_fit_in_sockaddr_un() {
        let macos =
            "/Users/somebody-with-a-long-name/Library/Application Support/engram/daemon.sock";
        assert!(
            socket_path_fits(macos),
            "len {} exceeds sun_path",
            macos.len()
        );
        assert!(!socket_path_fits(&"x".repeat(MAX_SOCKET_PATH_LEN)));
    }

    #[test]
    fn mutating_methods_are_a_subset_of_methods() {
        for m in MUTATING_METHODS {
            assert!(METHODS.contains(m), "{m} is not a declared method");
        }
    }

    #[test]
    fn reads_are_not_classified_as_mutating() {
        for m in ["intent.list", "snapshot.diff", "restore.plan", "doctor.run"] {
            assert!(!is_mutating(m), "{m} must not require approval");
        }
        // restore.plan is a read; restore.apply is not. Conflating them would gate the
        // safe operation and, worse, suggest the unsafe one is also gated.
        assert!(is_mutating("restore.apply"));
    }
}

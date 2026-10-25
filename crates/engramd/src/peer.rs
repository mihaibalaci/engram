//! Who is on the other end of the socket: the daemon serves its own user and nobody else.
//!
//! The `0700` state directory already keeps other accounts away from the socket, so this is the
//! second wall, for the day the first one is wrong: a state directory pointed somewhere shared, a
//! permission changed by hand, a container mapping uids differently. A connection the socket's
//! file mode should have stopped is refused here before a byte is read.
//!
//! Root is not special. A root CLI talking to a user's daemon is a different user, and a daemon
//! that would take restores from it has handed root a way to rewrite that user's files through a
//! path nobody audits.
//!
//! The kernel calls (`SO_PEERCRED` on Linux, `getpeereid` on macOS) go through `nix`, so this
//! crate keeps `#![forbid(unsafe_code)]` (R-FX-2.6, design §1.2).

use std::os::unix::net::UnixStream;

/// The peer's credentials, as the kernel recorded them when it connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    /// Linux gives the pid; `getpeereid` on macOS does not.
    pub pid: Option<i32>,
}

/// Serve the connection, or drop it unanswered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerDecision {
    Accept,
    Reject {
        uid: Option<u32>,
        pid: Option<i32>,
        reason: &'static str,
    },
}

/// The rule, as a pure function of what the kernel said.
///
/// Credentials that cannot be read are a refusal, not a pass: "could not check" must never mean
/// "allowed".
#[must_use]
pub fn decide(own_euid: u32, peer: Result<PeerCred, nix::Error>) -> PeerDecision {
    match peer {
        Ok(p) if p.uid == own_euid => PeerDecision::Accept,
        Ok(p) => PeerDecision::Reject {
            uid: Some(p.uid),
            pid: p.pid,
            reason: "different user",
        },
        Err(_) => PeerDecision::Reject {
            uid: None,
            pid: None,
            reason: "credentials unavailable",
        },
    }
}

/// This process's effective uid.
#[must_use]
pub fn own_euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// The connected peer's credentials.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_cred(stream: &UnixStream) -> Result<PeerCred, nix::Error> {
    let cred = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?;
    Ok(PeerCred {
        uid: cred.uid(),
        pid: Some(cred.pid()),
    })
}

/// The connected peer's credentials.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn peer_cred(stream: &UnixStream) -> Result<PeerCred, nix::Error> {
    let (uid, _gid) = nix::unistd::getpeereid(stream)?;
    Ok(PeerCred {
        uid: uid.as_raw(),
        pid: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 501;

    #[test]
    fn the_same_uid_is_served() {
        let peer = Ok(PeerCred {
            uid: ME,
            pid: Some(42),
        });
        assert_eq!(decide(ME, peer), PeerDecision::Accept);
    }

    #[test]
    fn another_uid_is_refused_and_named() {
        let peer = Ok(PeerCred {
            uid: 502,
            pid: Some(42),
        });
        assert_eq!(
            decide(ME, peer),
            PeerDecision::Reject {
                uid: Some(502),
                pid: Some(42),
                reason: "different user"
            }
        );
    }

    #[test]
    fn root_is_refused_by_a_non_root_daemon() {
        let peer = Ok(PeerCred { uid: 0, pid: None });
        assert!(matches!(
            decide(ME, peer),
            PeerDecision::Reject { uid: Some(0), .. }
        ));
    }

    #[test]
    fn unreadable_credentials_are_refused() {
        assert_eq!(
            decide(ME, Err(nix::Error::ENOTCONN)),
            PeerDecision::Reject {
                uid: None,
                pid: None,
                reason: "credentials unavailable"
            }
        );
    }

    #[test]
    fn a_real_same_user_connection_reports_our_own_uid() {
        // The platform call itself, not the rule: `getpeereid` on macOS, `SO_PEERCRED` on Linux,
        // over a real connected socket pair, both ends ours.
        let (a, _b) = UnixStream::pair().unwrap();
        let cred = peer_cred(&a).expect("credentials of a connected socket");
        assert_eq!(cred.uid, own_euid());
        assert_eq!(decide(own_euid(), Ok(cred)), PeerDecision::Accept);
        #[cfg(target_os = "linux")]
        assert_eq!(cred.pid, Some(i32::try_from(std::process::id()).unwrap()));
    }

    /// A real connection from another uid, refused. Needs root to switch the helper to `nobody`,
    /// so it runs on the Linux host (design §13.6) and fails rather than passes without root.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs root on Linux; run on the host"]
    fn linux_other_uid_is_rejected() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(own_euid(), 0, "this test must run as root");

        let dir = tempfile::tempdir().unwrap();
        // Traversable and connectable by `nobody`, so the only thing left to refuse it is the
        // peer check.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = dir.path().join("peer.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o777)).unwrap();

        let mut helper = std::process::Command::new("setpriv")
            .args([
                "--reuid",
                "65534",
                "--regid",
                "65534",
                "--clear-groups",
                "python3",
                "-c",
                "import socket,sys,time; s=socket.socket(socket.AF_UNIX); \
                 s.connect(sys.argv[1]); time.sleep(2)",
            ])
            .arg(&socket)
            .spawn()
            .expect("run setpriv");

        let (stream, _) = listener.accept().unwrap();
        let cred = peer_cred(&stream).expect("credentials");
        assert_eq!(cred.uid, 65534);
        assert!(matches!(
            decide(own_euid(), Ok(cred)),
            PeerDecision::Reject {
                uid: Some(65534),
                reason: "different user",
                ..
            }
        ));
        drop(stream);
        let status = helper.wait().unwrap();
        assert!(status.success(), "the helper could not connect: {status}");
    }
}

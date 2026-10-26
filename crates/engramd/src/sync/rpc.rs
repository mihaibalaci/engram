//! RPC handlers for login, logout and `engram sync …` (design §3, §5.4, §5.7, §5.7a).

/// The device token, 0600 in the state directory.
pub const TOKEN_FILE: &str = "device.token";

/// A device login between `SyncLoginStart` and an approval.
#[derive(Debug)]
pub struct PendingLogin {
    pub server_url: String,
}

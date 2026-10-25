//! The thread guard every public function of this crate calls first.
//!
//! Nothing sync-related may run on a burst-settling (`engram-watch-*`) thread. `engramd`
//! owns the assertion (`engramd::sync::assert_off_watch_thread`), and this crate cannot
//! depend on `engramd`, so `engramd` registers it here once at start. Unregistered (this
//! crate's own tests) the guard is a no-op.

use std::sync::OnceLock;

static GUARD: OnceLock<fn()> = OnceLock::new();

/// Register the guard. The first registration wins; later ones are ignored, so a test or a
/// second caller cannot swap it out.
pub fn set_thread_guard(guard: fn()) {
    let _ = GUARD.set(guard);
}

/// Run the registered guard, if any.
pub(crate) fn check() {
    if let Some(guard) = GUARD.get() {
        guard();
    }
}

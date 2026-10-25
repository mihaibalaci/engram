//! `engram install`: the laptop installer (design §10).
//!
//! Only the rendering of the daemon's service definitions exists so far. They land with the
//! fix-first work because the units are what turn the idle timeout off under a service manager
//! (R-FX-3.1); the installer that plans and writes them comes with the install modes.

pub mod units;

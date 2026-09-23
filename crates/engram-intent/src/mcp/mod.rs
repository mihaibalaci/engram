//! MCP server, revision 2026-07-28.
//!
//! MCP is the *guaranteed* intent path. Session-file adapters exist for coverage today, but
//! their formats are undocumented and will break; an agent that declares its intent over MCP
//! does not depend on anyone reverse-engineering a transcript.
//!
//! # What the revision changed, and what it cost
//!
//! | Change | Consequence here |
//! |---|---|
//! | No `initialize` handshake; protocol is stateless | No connection state to model. `initialize` gets an informative refusal naming our version, since a legacy client has no other diagnostic |
//! | Cross-call state is a server-minted handle passed as a tool argument | `engram_intent_begin` returns an `intent_id` the agent passes back. There is no "current intent" to infer |
//! | `server/discover` is mandatory | Answered *before* version checking: a client probing to learn what we speak must not be rejected for not already knowing |
//! | `tools/list` needs deterministic order and `ttlMs`/`cacheScope` | The catalogue is a slice, not a map |
//! | Server-initiated requests replaced by Multi Round-Trip Requests | This is what makes the restore gate possible without inventing an approval mechanism |
//!
//! # Recorded decision: the protocol layer is hand-written
//!
//! `docs/DESIGN-PHASE1.md` §12 nominated `rmcp`, the official Rust SDK. On reaching the
//! implementation the call went the other way, for four reasons:
//!
//! 1. Removing sessions and the handshake left very little protocol to implement — plain
//!    JSON-RPC with a `_meta` convention.
//! 2. MRTR with a bespoke authorization gate needs exact control over `requestState`
//!    handling, and the SDK surface for that pattern is new in every language.
//! 3. Dispatch becomes a pure function from request JSON to response JSON, so the protocol
//!    and the gate are tested without spawning a process or starting an async runtime.
//! 4. This is the one path where an agent can trigger a working-tree rewrite. A fast-moving
//!    dependency is worth avoiding there specifically.
//!
//! The SDK remains the right answer if Engram later wants the tasks or apps extensions, which
//! are genuinely large. Revisit then, not now.

pub mod approval;
pub mod protocol;
pub mod server;
pub mod stdio;
pub mod tools;

pub use approval::{Approvals, PlanDigest, Redemption};
pub use protocol::{PROTOCOL_VERSION, Request, ResultType, codes};
pub use server::{Backend, BackendError, RestorePreview, RestoreRequest, Server};
pub use stdio::serve;
pub use tools::{TOOLS, Tool};

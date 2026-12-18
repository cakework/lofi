//! Backends own the model loop. Tool execution stays session-scoped in Lofi,
//! so an HTTP provider and a CLI child run through the same interface.
mod binding;
mod claude;
mod claude_engine;
mod contract;
mod driver;
mod mcp;
mod native;
mod oneshot;
mod resolve;
mod rpc;
mod session;

pub use contract::{Backend, BackendRef, Completion, CompletionRequest, ModelSelection};
pub use native::NativeSource;
pub use resolve::{constrain_backend_query, BackendFactory, SessionBootstrap};
pub(crate) use resolve::{parse_query, ParsedQuery};
pub use session::configured_models;

pub(crate) use mcp::collect_abandoned_socket_dirs;
pub use mcp::run_stdio_proxy;

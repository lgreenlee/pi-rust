//! Native agent runtime, local provider, Pi transcript storage, and coding tools.
pub mod agent;
pub mod catalog;
mod codemode;
pub mod compaction;
pub mod context;
pub mod endpoint;
pub mod extensions;
mod http;
pub mod mcp;
mod mcp_http;
pub mod session;
pub mod tool;
mod tool_search;
pub mod wire;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

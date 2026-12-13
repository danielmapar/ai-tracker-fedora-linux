//! Gemini (Google Antigravity CLI) credentials, live quota windows, daemon status and drops.

mod credentials;
mod daemon;
mod quota;
mod windows;

use crate::system::is_offline;
use serde_json::{json, Value};

pub use credentials::{gemini_account, load_gemini_creds};
pub use daemon::{agy_interactive_session, gemini_daemon_from_entries, gemini_drops};
pub use quota::gemini_usage;

/// Live Gemini quota limits are on by default; turn off with `{"gemini_live_limits": false}`.
pub fn gemini_live_enabled(cfg: Option<&Value>) -> bool {
    cfg.and_then(|c| c["gemini_live_limits"].as_bool()) != Some(false)
}

pub fn gemini_unreachable() -> Value {
    json!({ "error": if is_offline() { "offline (AGENT_USAGE_OFFLINE)" } else { "Could not reach Google Cloud Code (offline?)" } })
}

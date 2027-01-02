pub mod app;
pub mod audit;
pub mod capabilities;
pub mod cmd;
pub mod consent;
mod consent_ledger;
mod consent_policy;
mod consent_prompt;
pub mod console;
pub mod dialog_owner;
pub mod dispatch;
pub mod picotool;
pub mod relay;
mod relay_bridge;
mod relay_conn;
mod relay_proto;
pub mod stayawake;
pub mod supportlog;
#[cfg(windows)]
pub mod ui_tokens;
pub mod update_dialog;
mod update_notes;
pub mod update_prompt;
pub mod update_state;
pub mod util;
pub mod zwire;

pub const VERSION: &str = env!("HANDOFF_VERSION_STAMP");

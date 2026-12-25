pub mod app;
mod approval;
mod board;
mod help;
mod input;
pub mod permission;
mod strips;
pub mod terminal;

pub use aivyx_line::palette::Theme;
pub use app::run;
pub use permission::{PermissionModalReceiver, TuiPrompter, permission_channel};
pub use terminal::TerminalGuard;

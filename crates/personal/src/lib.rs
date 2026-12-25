//! Personal-assistant jobs that run beside the chat agent: mail sync and triage;
//! reminders and the morning briefing come in later M2b slices.

pub mod mail_sync;
pub mod overview;
pub mod triage;

pub use mail_sync::{FolderReport, SyncReport, clean_body, run_sync_loop, sync_mail, sync_mail_at};
pub use overview::MailOverview;
pub use triage::{TriageConfig, TriageReport, WeekScore, apply_rules, last_days, run_triage, score_week, week_of};

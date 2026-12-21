//! Personal-assistant jobs that run beside the chat agent: the mail sync now;
//! triage, reminders and the morning briefing in later M2b slices.

pub mod mail_sync;

pub use mail_sync::{FolderReport, SyncReport, clean_body, run_sync_loop, sync_mail, sync_mail_at};

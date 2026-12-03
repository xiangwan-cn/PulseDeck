//! Shared wall-clock helpers using the existing GLib timezone database.
use glib::DateTime;
pub fn local_now() -> DateTime {
    DateTime::now_local()
        .or_else(|_| DateTime::now_utc())
        .unwrap_or_else(|_| DateTime::from_unix_utc(0).expect("Unix epoch is valid"))
}
#[cfg(feature = "codex-quota")]
pub fn unix_duration() -> std::time::Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}
#[cfg(feature = "codex-quota")]
pub fn format_local(seconds: i64, format: &str) -> Option<String> {
    DateTime::from_unix_local(seconds)
        .ok()?
        .format(format)
        .ok()
        .map(|v| v.to_string())
}

//! Minimal logging to standard error.
//!
//! Log events and error types only: never tokens, user IDs, usernames, or
//! message contents.

/// Something normal worth knowing, such as "connected to Discord".
pub fn info(message: &str) {
    eprintln!("[info] {message}");
}

/// Something went wrong, but the app keeps running.
pub fn warn(message: &str) {
    eprintln!("[warn] {message}");
}

/// The app cannot continue.
pub fn error(message: &str) {
    eprintln!("[error] {message}");
}

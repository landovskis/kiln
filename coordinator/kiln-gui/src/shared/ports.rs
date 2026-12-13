//! The browser facts the polling logic needs, behind small ports so tests can fake them.

/// Wall-clock time.
pub trait Clock {
    /// Seconds since the Unix epoch.
    fn now_secs(&self) -> i64;
}

/// Whether the page is on screen.
pub trait Visibility {
    /// True when `document.visibilityState` is "visible".
    fn is_visible(&self) -> bool;
}

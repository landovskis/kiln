//! The process-wide panic hook. It writes one line naming the thread and the place, and the payload's type: the
//! payload text never reaches a log, because it can carry whatever the failing code held (a token in a URL, say).

use std::any::Any;

/// The kind of a panic payload; its text is never read.
pub fn payload_type(payload: &(dyn Any + Send)) -> &'static str {
    if payload.is::<&str>() {
        "&str"
    } else if payload.is::<String>() {
        "String"
    } else {
        "other"
    }
}

/// The one log line for a panic.
pub fn describe(thread: Option<&str>, file: &str, line: u32, payload_type: &str) -> String {
    format!(
        "kiln daemon: panic in thread {} at {file}:{line} ({payload_type})",
        thread.unwrap_or("unnamed")
    )
}

/// Replaces the default hook, which prints the payload text, with one that prints [`describe`].
pub fn install() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let (file, line) = info
            .location()
            .map_or(("unknown", 0), |l| (l.file(), l.line()));
        eprintln!(
            "{}",
            describe(thread.name(), file, line, payload_type(info.payload()))
        );
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_type_classification() {
        assert_eq!(payload_type(&"literal"), "&str");
        assert_eq!(payload_type(&String::from("owned")), "String");
        assert_eq!(payload_type(&42_u32), "other");
    }

    #[test]
    fn the_panic_hook_line_never_contains_the_payload() {
        let secret = "hunter2-token";
        let payloads: [Box<dyn Any + Send>; 3] = [
            Box::new(secret),
            Box::new(secret.to_string()),
            Box::new(vec![secret]),
        ];
        for payload in &payloads {
            let line = describe(
                Some("worker-merge"),
                "src/x.rs",
                7,
                payload_type(payload.as_ref()),
            );
            assert!(!line.contains(secret), "{line}");
            assert!(
                line.starts_with("kiln daemon: panic in thread worker-merge at src/x.rs:7 ("),
                "{line}"
            );
            assert!(!line.contains('\n'));
        }
        assert_eq!(
            describe(None, "a.rs", 1, "other"),
            "kiln daemon: panic in thread unnamed at a.rs:1 (other)"
        );
    }
}

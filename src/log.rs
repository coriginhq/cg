use std::fmt::Display;
use std::io::{self, Write};

use serde_json::Value;

pub(crate) fn record(message: &'static str, mut fields: Value) {
    fields["message"] = message.into();
    fields["timestamp"] = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
        .into();
    fields["pid"] = std::process::id().into();
    let _ = writeln!(io::stderr().lock(), "{fields}");
}

pub(crate) fn caught(operation: &str, error: &dyn Display) {
    let error = error.to_string();
    let error = if error.starts_with("gh api graphql failed with ") {
        "gh api graphql failed"
    } else if error.starts_with("GitHub GraphQL request failed: ") {
        "GitHub GraphQL request failed"
    } else {
        &error
    };
    record(
        "error.caught",
        serde_json::json!({
            "operation": operation, "error": error,
        }),
    );
}

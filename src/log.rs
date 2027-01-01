//! Logs as JSON lines on the error output: `time`, `level`, `message`, and the fields of the line.

use serde_json::{Value, json};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn info(message: &str, fields: Value) {
    line("info", message, fields);
}

pub fn warn(message: &str, fields: Value) {
    line("warn", message, fields);
}

pub fn error(message: &str, fields: Value) {
    line("error", message, fields);
}

fn line(level: &str, message: &str, fields: Value) {
    let _ = writeln!(std::io::stderr(), "{}", text(level, message, fields));
}

/// The line's own names win over those of its fields.
fn text(level: &str, message: &str, mut fields: Value) -> Value {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    let own = json!({ "time": time, "level": level, "message": message });
    if let (Value::Object(fields), Value::Object(own)) = (&mut fields, own) {
        fields.extend(own);
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_does_not_hide_how_serious_the_line_is() {
        let line = text("error", "a level failed", json!({ "level": "disk", "tier": "disk" }));
        assert_eq!((&line["level"], &line["tier"], &line["message"]), (&"error".into(), &"disk".into(), &"a level failed".into()));
    }
}

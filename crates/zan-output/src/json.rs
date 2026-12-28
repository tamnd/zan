//! The `--json` event stream.
//!
//! Each event is one JSON object on one line. Each event has the fields
//! `zan` (the schema version), `type` and `t` (milliseconds since the
//! process started).

use serde_json::{Map, Value};
use std::io::{self, Write};
use zan_errors::Diagnostic;

/// The version of the event schema.
pub const SCHEMA_VERSION: u64 = 1;

/// One event in the `--json` stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    fields: Map<String, Value>,
}

impl Event {
    /// Make an event with a type and a time in milliseconds.
    pub fn new(kind: &str, t_ms: u64) -> Self {
        let mut fields = Map::new();
        fields.insert("zan".into(), Value::from(SCHEMA_VERSION));
        fields.insert("type".into(), Value::from(kind));
        fields.insert("t".into(), Value::from(t_ms));
        Self { fields }
    }

    /// Add a field. A field with the name of an envelope field is ignored.
    #[must_use]
    pub fn field(mut self, name: &str, value: impl Into<Value>) -> Self {
        if !is_envelope(name) {
            self.fields.insert(name.into(), value.into());
        }
        self
    }

    /// The type of the event.
    pub fn kind(&self) -> &str {
        self.fields["type"].as_str().unwrap_or_default()
    }

    /// The fields of the event without those of the envelope.
    pub fn data(&self) -> Map<String, Value> {
        let mut data = self.fields.clone();
        data.retain(|name, _| !is_envelope(name));
        data
    }

    /// Set the time of the event.
    #[must_use]
    pub fn at(mut self, t_ms: u64) -> Self {
        self.fields.insert("t".into(), Value::from(t_ms));
        self
    }

    /// Make an `error` or `warning` event from a diagnostic.
    pub fn diagnostic(diagnostic: &Diagnostic, t_ms: u64) -> Self {
        let event = Event::new(diagnostic.level().as_str(), t_ms)
            .field("code", diagnostic.code().as_str())
            .field("message", diagnostic.message())
            .field("details", diagnostic.details().to_vec())
            .field("causes", diagnostic.causes().to_vec())
            .field("hints", diagnostic.hints().to_vec())
            .field("url", diagnostic.code().url());
        if diagnostic.level() == zan_errors::Level::Error {
            event.field("exit_code", diagnostic.exit_status().code())
        } else {
            event
        }
    }

    /// The event as one line of JSON, with no newline.
    pub fn to_line(&self) -> String {
        Value::Object(self.fields.clone()).to_string()
    }

    /// Write the event and a newline, then flush.
    pub fn write_to(&self, mut w: impl Write) -> io::Result<()> {
        serde_json::to_writer(&mut w, &self.fields)?;
        w.write_all(b"\n")?;
        w.flush()
    }
}

/// Each event has the field `name`.
fn is_envelope(name: &str) -> bool {
    matches!(name, "zan" | "type" | "t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_errors::Code;

    #[test]
    fn envelope_comes_first() {
        let line = Event::new("phase", 2)
            .field("name", "plan")
            .field("state", "begin")
            .to_line();
        assert_eq!(
            line,
            r#"{"zan":1,"type":"phase","t":2,"name":"plan","state":"begin"}"#
        );
    }

    #[test]
    fn envelope_fields_cannot_be_replaced() {
        let line = Event::new("phase", 2).field("type", "other").to_line();
        assert_eq!(line, r#"{"zan":1,"type":"phase","t":2}"#);
    }

    #[test]
    fn data_has_no_envelope_and_a_new_time_keeps_the_fields() {
        let event = Event::new("cache.dir", 2).field("path", "/zan").at(7);
        assert_eq!(event.kind(), "cache.dir");
        assert_eq!(
            Value::Object(event.data()).to_string(),
            r#"{"path":"/zan"}"#
        );
        assert_eq!(
            event.to_line(),
            r#"{"zan":1,"type":"cache.dir","t":7,"path":"/zan"}"#
        );
    }

    #[test]
    fn error_event() {
        let d = Diagnostic::new(Code::NoProject, "No project found")
            .cause("no lakefile")
            .hint("Run `zan new`");
        let line = Event::diagnostic(&d, 5).to_line();
        assert_eq!(
            line,
            r#"{"zan":1,"type":"error","t":5,"code":"Z0304","message":"No project found","details":[],"causes":["no lakefile"],"hints":["Run `zan new`"],"url":"https://zan.tamnd.com/docs/errors/Z0304","exit_code":1}"#
        );
    }

    #[test]
    fn warning_event_has_no_exit_code() {
        let d = Diagnostic::new(Code::LinkFallback, "Using copies");
        let line = Event::diagnostic(&d, 0).to_line();
        assert!(line.contains(r#""type":"warning""#));
        assert!(!line.contains("exit_code"));
    }

    #[test]
    fn write_to_adds_a_newline() {
        let mut buf = Vec::new();
        Event::new("result", 9)
            .field("ok", true)
            .write_to(&mut buf)
            .unwrap();
        assert_eq!(
            buf,
            b"{\"zan\":1,\"type\":\"result\",\"t\":9,\"ok\":true}\n"
        );
    }
}

//! The URL, the headers and the answer envelope of the Reservoir API.
//!
//! `zan-cache-lake` uses these too, for the build outputs that Reservoir
//! serves.

use std::fmt::{self, Write as _};

use zan_http::header::{HeaderName, HeaderValue};
use zan_manifest::json::Value;

/// The Reservoir API that Lake uses when nothing else is set.
pub const DEFAULT_API: &str = "https://reservoir.lean-lang.org/api/v1";

/// The headers that Lake sends with each Reservoir API request.
pub const HEADERS: [(&str, &str); 2] = [
    ("x-reservoir-api-version", "1.0.0"),
    ("x-lake-registry-api-version", "0.1.0"),
];

/// The Reservoir API URL, as Lake finds it: `RESERVOIR_API_URL`, else
/// `RESERVOIR_API_BASE_URL` with `/v1`, else [`DEFAULT_API`]. One `/` at
/// the end of each value is removed.
///
/// `lookup` gives the value of an environment variable, for example
/// `|name| std::env::var(name).ok()`.
///
/// ```
/// let api = zan_reservoir::api_url(|name| {
///     (name == "RESERVOIR_API_BASE_URL").then(|| "http://localhost:3000/api/".into())
/// });
/// assert_eq!(api, "http://localhost:3000/api/v1");
/// assert_eq!(zan_reservoir::api_url(|_| None), zan_reservoir::DEFAULT_API);
/// ```
pub fn api_url(lookup: impl Fn(&str) -> Option<String>) -> String {
    let base = lookup("RESERVOIR_API_BASE_URL").map_or_else(
        || "https://reservoir.lean-lang.org/api".to_owned(),
        trim_slash,
    );
    lookup("RESERVOIR_API_URL").map_or_else(|| format!("{base}/v1"), trim_slash)
}

fn trim_slash(mut url: String) -> String {
    if url.ends_with('/') {
        url.pop();
    }
    url
}

/// Add the [`HEADERS`] to a request.
pub fn with_headers(mut request: zan_http::Get<'_>) -> zan_http::Get<'_> {
    for (name, value) in HEADERS {
        request = request.header(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    request
}

/// Lake's `uriEncode`: keep ASCII letters, digits and `-_.~`, and write
/// each other byte of the UTF-8 text as `%XX`.
///
/// ```
/// assert_eq!(zan_reservoir::uri_encode("a b/ü~"), "a%20b%2F%C3%BC~");
/// ```
pub fn uri_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The error object of a Reservoir answer: `{"error": {"status",
/// "message"}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    /// The status, as text. It is `unknown` if the answer has none.
    pub status: String,
    /// The message.
    pub message: String,
}

impl ApiError {
    /// Whether the status is 404, which Reservoir gives for an unknown
    /// package.
    pub fn is_not_found(&self) -> bool {
        self.status == "404"
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Reservoir error (status code: {}): {}",
            self.status, self.message
        )
    }
}

impl std::error::Error for ApiError {}

/// Lake's `ReservoirResp`: an object with `error` is an error, an object
/// with `data` gives that data, and any other value is the data itself.
///
/// ```
/// use zan_manifest::json;
///
/// let data = zan_reservoir::response_data(json::parse(r#"{"data": [1]}"#).unwrap());
/// assert_eq!(data.unwrap().render(), "[1]");
/// let e = zan_reservoir::response_data(
///     json::parse(r#"{"error": {"status": 404, "message": "Package not found in index"}}"#)
///         .unwrap(),
/// )
/// .unwrap_err();
/// assert!(e.is_not_found());
/// ```
pub fn response_data(value: Value) -> Result<Value, ApiError> {
    let Value::Object(mut object) = value else {
        return Ok(value);
    };
    if let Some(error) = object.get("error") {
        let field = |name: &str| match error {
            Value::Object(e) => e.get(name).map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.render(),
            }),
            _ => None,
        };
        return Err(ApiError {
            status: field("status").unwrap_or_else(|| "unknown".to_owned()),
            message: field("message").unwrap_or_else(|| error.render()),
        });
    }
    Ok(object.remove("data").unwrap_or(Value::Object(object)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zan_manifest::json;

    #[test]
    fn api_url_from_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            api_url(move |name| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            })
        };
        assert_eq!(env(&[]), DEFAULT_API);
        assert_eq!(env(&[("RESERVOIR_API_URL", "https://r/x/")]), "https://r/x");
        assert_eq!(
            env(&[
                ("RESERVOIR_API_URL", "https://r/x"),
                ("RESERVOIR_API_BASE_URL", "https://b")
            ]),
            "https://r/x"
        );
        assert_eq!(
            env(&[("RESERVOIR_API_BASE_URL", "https://b")]),
            "https://b/v1"
        );
    }

    #[test]
    fn response_shapes() {
        let data = |text: &str| response_data(json::parse(text).unwrap());
        assert_eq!(data(r#"["a"]"#).unwrap().render(), r#"["a"]"#);
        assert_eq!(data(r#"{"data": ["a"]}"#).unwrap().render(), r#"["a"]"#);
        assert_eq!(data(r#"{"x": 1}"#).unwrap().render(), r#"{"x": 1}"#);
        let err = data(r#"{"error": {"status": 500, "message": "down"}}"#).unwrap_err();
        assert_eq!(err.to_string(), "Reservoir error (status code: 500): down");
        assert!(!err.is_not_found());
        let err = data(r#"{"error": "odd"}"#).unwrap_err();
        assert_eq!(err.status, "unknown");
        assert_eq!(err.message, "\"odd\"");
    }
}

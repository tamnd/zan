//! AWS Signature Version 4, for uploads to an S3 bucket.
//!
//! Lake signs its uploads with `curl --aws-sigv4 aws:amz:auto:s3`, so the
//! region is `auto` and the service is `s3`. zan signs in the same way.
//! The HMAC is HMAC-SHA256 of RFC 2104 on the `sha2` crate.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Url;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest as _, Sha256};
use zan_errors::{Code, Diagnostic};

/// The region that Lake gives to `curl --aws-sigv4`.
pub const REGION: &str = "auto";
/// The service that Lake gives to `curl --aws-sigv4`.
pub const SERVICE: &str = "s3";

const X_AMZ_DATE: &str = "x-amz-date";
const X_AMZ_CONTENT_SHA256: &str = "x-amz-content-sha256";
/// The header of a session token.
pub(crate) const X_AMZ_SECURITY_TOKEN: &str = "x-amz-security-token";

/// The credentials of a signed request: a key ID, a secret and an optional
/// session token. `Debug` does not show them.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    id: String,
    secret: String,
    token: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("id", &"<hidden>")
            .field("secret", &"<hidden>")
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

impl Credentials {
    /// Read a key in the form of `curl --user`, `ID:SECRET`, as Lake gives
    /// `LAKE_CACHE_KEY` to curl. The key splits at the first `:`. A blank
    /// `token` counts as no token, as in Lake.
    ///
    /// ```
    /// use zan_http::{Credentials, CredentialsError};
    /// let c = Credentials::from_user(" id:se:cret ", Some(" ")).unwrap();
    /// assert_eq!(c.id(), "id");
    /// assert!(c.token().is_none());
    /// assert_eq!(Credentials::from_user("no-colon", None), Err(CredentialsError::Form));
    /// ```
    ///
    /// # Errors
    ///
    /// The key has no `:`, or the ID or the secret is empty. The ID or the
    /// token has a character that is not visible ASCII, such as a line
    /// break, a space or a typographic dash. Such a character cannot go in
    /// an HTTP header, so the request would go out without a signature.
    /// The secret has a control character. The secret never goes in a
    /// header, but a control character in it is always a mistake.
    pub fn from_user(user: &str, token: Option<&str>) -> Result<Self, CredentialsError> {
        let (id, secret) = user
            .trim_ascii()
            .split_once(':')
            .ok_or(CredentialsError::Form)?;
        if id.is_empty() || secret.is_empty() {
            return Err(CredentialsError::Form);
        }
        let header_safe = |text: &str| text.bytes().all(|b| b.is_ascii_graphic());
        if !header_safe(id) || secret.chars().any(char::is_control) {
            return Err(CredentialsError::KeyCharacter);
        }
        let token = token
            .map(str::trim_ascii)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        if token.as_deref().is_some_and(|t| !header_safe(t)) {
            return Err(CredentialsError::TokenCharacter);
        }
        Ok(Self {
            id: id.to_owned(),
            secret: secret.to_owned(),
            token,
        })
    }

    /// The key ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The session token, if there is one.
    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// The text with each part of the credentials replaced by `***`. Use
    /// it on each text from a server before zan shows it.
    ///
    /// ```
    /// use zan_http::Credentials;
    /// let c = Credentials::from_user("AKID:s3cr3t", Some("tok")).unwrap();
    /// assert_eq!(c.redact("<Key>AKID</Key> s3cr3t tok"), "<Key>***</Key> *** ***");
    /// ```
    pub fn redact(&self, text: &str) -> String {
        let mut parts = vec![self.secret.as_str(), self.id.as_str()];
        parts.extend(self.token.as_deref());
        // The longest part first, so that a part inside another one does
        // not leave the rest of the other one.
        parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
        let mut text = text.to_owned();
        for part in parts {
            if !part.is_empty() {
                text = text.replace(part, "***");
            }
        }
        text
    }
}

/// Why [`Credentials::from_user`] refused a key. The error never holds
/// the key or the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialsError {
    /// The key is not `ID:SECRET` with an ID and a secret that are not
    /// empty.
    Form,
    /// The key ID has a character that is not visible ASCII, or the
    /// secret has a control character.
    KeyCharacter,
    /// The session token has a character that is not visible ASCII.
    TokenCharacter,
}

impl CredentialsError {
    /// The error code.
    pub fn code(&self) -> Code {
        Code::SettingInvalid
    }

    /// The diagnostic to show. It does not show the key or the token.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::new(self.code(), self.to_string());
        match self {
            Self::Form => diagnostic
                .hint("Set `LAKE_CACHE_KEY` to the access key ID, a colon, and the secret key"),
            Self::KeyCharacter => diagnostic.hint(
                "Set `LAKE_CACHE_KEY` again. The key ID can have only visible ASCII \
                 characters. The secret cannot have a line break or another control \
                 character",
            ),
            Self::TokenCharacter => diagnostic
                .hint("Set `LAKE_CACHE_SESSION_TOKEN` again, with only visible ASCII characters"),
        }
    }
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Form => "`LAKE_CACHE_KEY` must have the form `ID:SECRET`",
            Self::KeyCharacter => {
                "`LAKE_CACHE_KEY` has a character that zan cannot send, such as a line break, \
                 or a space or a non-ASCII character in the key ID"
            }
            Self::TokenCharacter => {
                "`LAKE_CACHE_SESSION_TOKEN` has a character that is not visible ASCII, such as \
                 a line break, a space or a non-ASCII character"
            }
        })
    }
}

impl std::error::Error for CredentialsError {}

/// The SHA-256 of `bytes` in lower-case hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Sign a request. This sets `x-amz-date`, `x-amz-content-sha256`, the
/// session token and `Authorization` in `headers`. The signature covers
/// the host and every header in `headers`.
pub(crate) fn sign(
    credentials: &Credentials,
    method: &str,
    url: &Url,
    headers: &mut HeaderMap,
    payload_sha256: &str,
    now: SystemTime,
) {
    sign_in(
        credentials,
        (REGION, SERVICE),
        method,
        url,
        headers,
        payload_sha256,
        now,
    );
}

fn sign_in(
    credentials: &Credentials,
    (region, service): (&str, &str),
    method: &str,
    url: &Url,
    headers: &mut HeaderMap,
    payload_sha256: &str,
    now: SystemTime,
) {
    let stamp = amz_date(now);
    let day = &stamp[..8];
    let set = |headers: &mut HeaderMap, name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            headers.insert(HeaderName::from_static(name), value);
        }
    };
    set(headers, X_AMZ_DATE, &stamp);
    set(headers, X_AMZ_CONTENT_SHA256, payload_sha256);
    if let Some(token) = &credentials.token
        && let Ok(mut value) = HeaderValue::from_str(token)
    {
        value.set_sensitive(true);
        headers.insert(HeaderName::from_static(X_AMZ_SECURITY_TOKEN), value);
    }
    headers.remove(AUTHORIZATION);

    let (canonical_headers, signed) = canonical_headers(url, headers);
    let canonical = format!(
        "{method}\n{}\n{}\n{canonical_headers}\n{signed}\n{payload_sha256}",
        canonical_uri(url),
        canonical_query(url),
    );
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let mut key = hmac(
        format!("AWS4{}", credentials.secret).as_bytes(),
        day.as_bytes(),
    );
    for part in [region, service, "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
        credentials.id
    );
    if let Ok(mut value) = HeaderValue::from_str(&authorization) {
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
}

/// The canonical headers, each as `name:value\n`, and the list of their
/// names. The host comes from the URL, as the HTTP client sends it.
fn canonical_headers(url: &Url, headers: &HeaderMap) -> (String, String) {
    let mut host = url.host_str().unwrap_or_default().to_owned();
    if let Some(port) = url.port() {
        host = format!("{host}:{port}");
    }
    let mut entries: Vec<(String, String)> = vec![("host".to_owned(), host)];
    for name in headers.keys() {
        let values: Vec<String> = headers
            .get_all(name)
            .iter()
            .map(|v| collapse(&String::from_utf8_lossy(v.as_bytes())))
            .collect();
        entries.push((name.as_str().to_ascii_lowercase(), values.join(",")));
    }
    entries.sort();
    let mut text = String::new();
    for (name, value) in &entries {
        text.push_str(name);
        text.push(':');
        text.push_str(value);
        text.push('\n');
    }
    let signed: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    (text, signed.join(";"))
}

/// Trim a header value and make each run of spaces one space.
fn collapse(value: &str) -> String {
    value.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// The path with each segment decoded and encoded again, as S3 wants it.
fn canonical_uri(url: &Url) -> String {
    let path = url.path();
    if path.is_empty() {
        return "/".to_owned();
    }
    path.split('/')
        .map(|segment| encode(&decode(segment)))
        .collect::<Vec<_>>()
        .join("/")
}

/// The query pairs, encoded and sorted.
fn canonical_query(url: &Url) -> String {
    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| (encode(k.as_bytes()), encode(v.as_bytes())))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Decode `%XX` escapes. An escape that is not valid stays as it is.
fn decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Encode each byte that is not unreserved (`A-Z a-z 0-9 - _ . ~`) as
/// `%XX`, with upper-case hex.
fn encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(data);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The time as `YYYYMMDDTHHMMSSZ`, in UTC.
fn amz_date(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    let (year, month, day) = civil(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// The date of a day number since 1970-01-01, in the Gregorian calendar
/// (the `civil_from_days` algorithm of Howard Hinnant).
fn civil(days: i64) -> (i64, u32, u32) {
    // The days since 0000-03-01, so that the leap day is the last day of
    // a year.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn example() -> Credentials {
        Credentials::from_user(
            "AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            None,
        )
        .unwrap()
    }

    /// 2013-05-24T00:00:00Z, the time of the examples of the S3 docs.
    fn may_24() -> SystemTime {
        UNIX_EPOCH + Duration::from_hours(380_376)
    }

    fn signature(headers: &HeaderMap) -> String {
        let auth = headers[AUTHORIZATION].to_str().unwrap();
        auth.rsplit_once("Signature=").unwrap().1.to_owned()
    }

    #[test]
    fn hmac_rfc_4231_case_1() {
        assert_eq!(
            hex(&hmac(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn hmac_rfc_4231_case_2() {
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn hmac_long_key_rfc_4231_case_6() {
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn hmac_long_key_and_data_rfc_4231_case_7() {
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than \
                  block-size data. The key needs to be hashed before being used by the \
                  HMAC algorithm."
            )),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
    }

    #[test]
    fn dates() {
        assert_eq!(amz_date(may_24()), "20130524T000000Z");
        assert_eq!(amz_date(UNIX_EPOCH), "19700101T000000Z");
        // 2024-02-29T23:59:59Z.
        assert_eq!(
            amz_date(UNIX_EPOCH + Duration::from_secs(1_709_251_199)),
            "20240229T235959Z"
        );
    }

    /// The GET example of "Signature Calculations for the Authorization
    /// Header" in the Amazon S3 API reference.
    #[test]
    fn s3_get_example() {
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test.txt").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("range", HeaderValue::from_static("bytes=0-9"));
        sign_in(
            &example(),
            ("us-east-1", "s3"),
            "GET",
            &url,
            &mut headers,
            EMPTY_SHA256,
            may_24(),
        );
        let auth = headers[AUTHORIZATION].to_str().unwrap();
        assert!(
            auth.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, "
            ),
            "{auth}"
        );
        assert_eq!(
            signature(&headers),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert!(headers[AUTHORIZATION].is_sensitive());
    }

    /// The PUT example of the same page: a `$` in the path, and two more
    /// headers.
    #[test]
    fn s3_put_example() {
        let url = Url::parse("https://examplebucket.s3.amazonaws.com/test$file.text").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "date",
            HeaderValue::from_static("Fri, 24 May 2013 00:00:00 GMT"),
        );
        headers.insert(
            "x-amz-storage-class",
            HeaderValue::from_static("REDUCED_REDUNDANCY"),
        );
        assert_eq!(canonical_uri(&url), "/test%24file.text");
        let payload = sha256_hex(b"Welcome to Amazon S3.");
        assert_eq!(
            payload,
            "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
        );
        sign_in(
            &example(),
            ("us-east-1", "s3"),
            "PUT",
            &url,
            &mut headers,
            &payload,
            may_24(),
        );
        assert_eq!(
            signature(&headers),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn token_is_signed_and_hidden() {
        let creds = Credentials::from_user("id:secret", Some("tok+en/=")).unwrap();
        let url = Url::parse("https://b.example:8443/a%2Fb/c").unwrap();
        let mut headers = HeaderMap::new();
        sign(&creds, "PUT", &url, &mut headers, EMPTY_SHA256, may_24());
        assert_eq!(headers[X_AMZ_SECURITY_TOKEN], "tok+en/=");
        assert!(headers[X_AMZ_SECURITY_TOKEN].is_sensitive());
        let auth = headers[AUTHORIZATION].to_str().unwrap();
        assert!(auth.contains("/20130524/auto/s3/aws4_request"), "{auth}");
        assert!(auth.contains("x-amz-security-token"), "{auth}");
        assert_eq!(canonical_uri(&url), "/a%2Fb/c");
        // The signature does not sign its own header.
        headers.remove(AUTHORIZATION);
        let (text, _) = canonical_headers(&url, &headers);
        assert!(text.starts_with("host:b.example:8443\n"), "{text}");
    }

    #[test]
    fn debug_hides_the_credentials() {
        let creds = Credentials::from_user("AKIDX:s3cr3tX", Some("t0kX")).unwrap();
        let shown = format!("{creds:?}");
        for part in ["AKIDX", "s3cr3tX", "t0kX"] {
            assert!(!shown.contains(part), "{shown}");
        }
    }

    #[test]
    fn characters_that_cannot_go_in_a_header_are_refused() {
        use CredentialsError::{Form, KeyCharacter, TokenCharacter};
        for (user, token, error) in [
            ("AKIDX", None, Form),
            (":s3cr3tX", None, Form),
            ("AKIDX:", None, Form),
            ("AKI\nDX:s3cr3tX", None, KeyCharacter),
            ("AKIDX:s3cr\r3tX", None, KeyCharacter),
            // A typographic dash, as from a pasted text.
            ("AKI\u{2013}DX:s3cr3tX", None, KeyCharacter),
            ("AKIDX:s3cr3tX", Some("t0k\nX"), TokenCharacter),
            ("AKIDX:s3cr3tX", Some("t0k\u{7f}X"), TokenCharacter),
            // A no-break space.
            ("AKIDX:s3cr3tX", Some("t0k\u{a0}X"), TokenCharacter),
        ] {
            assert_eq!(
                Credentials::from_user(user, token),
                Err(error.clone()),
                "{user:?}"
            );
            // The error does not show the key or the token.
            let shown = format!("{}", error.to_diagnostic());
            for part in ["AKI", "s3cr", "t0k"] {
                assert!(!shown.contains(part), "{shown}");
            }
        }
        // A line break at the ends is blank space, as in Lake.
        let creds = Credentials::from_user("AKIDX:s3cr3tX\n", Some("t0kX\n")).unwrap();
        assert_eq!(creds.token(), Some("t0kX"));
        // The secret never goes in a header, so it can have a space or a
        // character that is not ASCII.
        assert!(Credentials::from_user("AKIDX:s3 cr\u{e9}tX", None).is_ok());
    }

    #[test]
    fn query_is_sorted_and_encoded() {
        let url = Url::parse("https://h/p?b=2&a=x%20y&a=1").unwrap();
        assert_eq!(canonical_query(&url), "a=1&a=x%20y&b=2");
    }
}

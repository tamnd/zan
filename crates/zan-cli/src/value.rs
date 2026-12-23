//! Typed values for options.

use std::ffi::OsStr;
use std::fmt;
use std::str::FromStr;

use clap::builder::TypedValueParser;

/// The value of `--mem`: a size in bytes or a percentage of the available memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemLimit {
    /// A size in bytes.
    Bytes(u64),
    /// A percentage of the available memory, from 1 to 100.
    Percent(u8),
}

/// An option value that is not valid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidValue(String);

impl fmt::Display for InvalidValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidValue {}

impl FromStr for MemLimit {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if let Some(n) = s.strip_suffix('%') {
            return match n.trim().parse::<u8>() {
                Ok(p @ 1..=100) => Ok(Self::Percent(p)),
                _ => Err(InvalidValue(format!(
                    "`{s}` is not a percentage from 1% to 100%"
                ))),
            };
        }
        let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let (digits, unit) = s.split_at(split);
        let bad = || {
            InvalidValue(format!(
                "`{s}` is not a size (use a number with a unit, for example 512MiB, 16GiB or 16G)"
            ))
        };
        let n: u64 = digits.parse().map_err(|_| bad())?;
        let shift = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "b" => 0,
            "k" | "kb" | "kib" => 10,
            "m" | "mb" | "mib" => 20,
            "g" | "gb" | "gib" => 30,
            "t" | "tb" | "tib" => 40,
            _ => return Err(bad()),
        };
        n.checked_mul(1 << shift)
            .map(Self::Bytes)
            .ok_or_else(|| InvalidValue(format!("`{s}` is too large")))
    }
}

/// One mirror of `--mirror`: what it stands in for and its URL.
#[derive(Clone, PartialEq, Eq)]
pub struct Mirror {
    /// What the mirror serves: a known name, for example `toolchains`, or
    /// an upstream URL, for example `https://github.com`.
    pub name: String,
    /// The base URL. It can hold a password.
    pub url: String,
}

/// Only the name, because the URL can hold a password.
impl fmt::Debug for Mirror {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mirror")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl FromStr for Mirror {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (name, url) = s.split_once('=').unwrap_or((s, ""));
        let (name, url) = (name.trim(), url.trim());
        if name.is_empty() || url.is_empty() {
            return Err(InvalidValue(format!(
                "`{s}` is not a mirror (use NAME=URL, for example toolchains=https://mirror.example/lean)"
            )));
        }
        Ok(Self {
            name: name.to_owned(),
            url: url.to_owned(),
        })
    }
}

/// The value of `--mirror` and `ZAN_MIRROR`: mirrors with `;` between
/// them. Empty parts do not count, so the empty value is no mirror.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorList(pub Vec<Mirror>);

impl FromStr for MirrorList {
    type Err = InvalidValue;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parts(s).map(str::parse).collect::<Result<_, _>>().map(Self)
    }
}

impl MirrorList {
    /// The value of `ZAN_MIRROR` for the proxies, which report no usage
    /// errors. A part that is not a mirror is a mirror with no URL, so that
    /// the first download gives an error and does not go to the upstream
    /// server.
    pub fn from_env_text(s: &str) -> Self {
        let mirror = |part: &str| {
            part.parse().unwrap_or_else(|_| Mirror {
                name: part.to_owned(),
                url: String::new(),
            })
        };
        Self(parts(s).map(mirror).collect())
    }
}

fn parts(s: &str) -> impl Iterator<Item = &str> {
    s.split(';').map(str::trim).filter(|part| !part.is_empty())
}

/// `true` if the value of an environment variable turns a flag on.
///
/// The empty value and `0`, `false`, `no` and `off` in any case turn the
/// flag off. All other values turn it on, so `ZAN_OFFLINE=1`,
/// `ZAN_OFFLINE=true` and `ZAN_OFFLINE=yes` are the same. The commands and
/// the proxies use this one rule.
pub fn is_on(value: &OsStr) -> bool {
    !value.is_empty()
        && !["0", "false", "no", "off"]
            .iter()
            .any(|off| value.eq_ignore_ascii_case(off))
}

/// `true` if the environment variable `name` is set to a value that
/// [`is_on`] accepts.
pub fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| is_on(&value))
}

/// The clap value parser of the flags that an environment variable can set,
/// for example `--offline` and `ZAN_OFFLINE`. It uses [`is_on`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FlagParser;

impl TypedValueParser for FlagParser {
    type Value = bool;

    fn parse_ref(
        &self,
        _cmd: &clap::Command,
        _arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<bool, clap::Error> {
        Ok(is_on(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_values() {
        for on in ["1", "true", "TRUE", "yes", "on", "On", "2", "y", "anything"] {
            assert!(is_on(OsStr::new(on)), "{on}");
        }
        for off in ["", "0", "false", "False", "no", "NO", "off", "OFF"] {
            assert!(!is_on(OsStr::new(off)), "{off}");
        }
    }

    #[test]
    fn mem_sizes() {
        assert_eq!("512MiB".parse(), Ok(MemLimit::Bytes(512 << 20)));
        assert_eq!("16G".parse(), Ok(MemLimit::Bytes(16 << 30)));
        assert_eq!("16 GiB".parse(), Ok(MemLimit::Bytes(16 << 30)));
        assert_eq!("1024".parse(), Ok(MemLimit::Bytes(1024)));
        assert_eq!("80%".parse(), Ok(MemLimit::Percent(80)));
        assert!("0%".parse::<MemLimit>().is_err());
        assert!("101%".parse::<MemLimit>().is_err());
        assert!("16X".parse::<MemLimit>().is_err());
        assert!("GiB".parse::<MemLimit>().is_err());
        assert!("99999999999T".parse::<MemLimit>().is_err());
    }

    #[test]
    fn mirrors() {
        let m: Mirror = "toolchains=https://m.example/lean".parse().unwrap();
        assert_eq!(m.name, "toolchains");
        assert_eq!(m.url, "https://m.example/lean");
        assert!("toolchains".parse::<Mirror>().is_err());
        assert!("=https://x".parse::<Mirror>().is_err());
        // The debug text of the options has no password.
        let m: Mirror = "https://h.example=https://me:pw@m.example".parse().unwrap();
        assert_eq!(m.url, "https://me:pw@m.example");
        assert!(!format!("{m:?}").contains("pw"));
    }

    #[test]
    fn mirror_lists() {
        let urls = |s: &str| {
            let list: MirrorList = s.parse().unwrap();
            assert_eq!(MirrorList::from_env_text(s), list);
            list.0.into_iter().map(|m| m.url).collect::<Vec<_>>()
        };
        assert_eq!(
            urls("toolchains=https://m.example/a,b?c=d ; https://github.com = https://g.example;"),
            ["https://m.example/a,b?c=d", "https://g.example"]
        );
        for empty in ["", " ", ";", " ; "] {
            assert!(urls(empty).is_empty(), "{empty:?}");
        }
        assert!("a=https://x;b".parse::<MirrorList>().is_err());
        let list = MirrorList::from_env_text("a=https://x;b");
        assert_eq!(list.0[1].name, "b");
        assert_eq!(list.0[1].url, "");
    }
}

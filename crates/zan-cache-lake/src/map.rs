//! Mappings files: the input hash of each build step, with its outputs.
//!
//! A mappings file is JSON Lines. Line 1 is the schema date, for example
//! `"2026-03-17"`. Each later line is `[inputHash, outputs]`:
//!
//! ```text
//! "2026-03-17"
//! ["8afce0754b09a180","f1f716bdaba9f17a.ltar"]
//! ["2b0c8bd52a0b9f17",{"o":["267c41449060bef5.olean"],"i":"5aee8a6f7ee06170.ilean"}]
//! ```

use std::collections::{BTreeMap, BTreeSet};

use zan_hash::Hash;
use zan_manifest::json::{self, Value};

use crate::descr::ArtifactDescr;
use crate::error::Error;

/// The input-to-outputs mappings of a package, as Lake's `CacheMap`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheMap {
    entries: BTreeMap<Hash, Value>,
}

/// A mappings file that [`CacheMap::parse`] read.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The mappings.
    pub map: CacheMap,
    /// Lake's warnings for the lines that it skips, in file order.
    pub warnings: Vec<String>,
}

/// The schema date of a mappings file, as `(year, month, day)`.
type Date = (u32, u32, u32);

impl CacheMap {
    /// Read a mappings file as Lake's `CacheMap.load` does. `name` is the
    /// file name for the messages, and `schema` is the date that the
    /// toolchain writes (see [`crate::LakeCacheProfile`]).
    ///
    /// Lake skips a line that it cannot read and gives a warning, so zan
    /// does the same. The last line for an input hash wins. A header with
    /// an older date than `schema` also gives a warning.
    ///
    /// ```
    /// let text = "\"2026-03-17\"\n[\"8afce0754b09a180\",\"f1f716bdaba9f17a.ltar\"]\n[1]";
    /// let loaded = zan_cache_lake::CacheMap::parse("m.jsonl", text, "2026-03-17").unwrap();
    /// assert_eq!(loaded.map.len(), 1);
    /// assert_eq!(
    ///     loaded.warnings,
    ///     ["m.jsonl: invalid JSON on line 3: expected array of size > 1"]
    /// );
    /// ```
    ///
    /// # Errors
    ///
    /// The text is empty, so it has no schema line.
    pub fn parse(name: &str, text: &str, schema: &str) -> Result<Loaded, Error> {
        let mut lines = text.split_inclusive('\n');
        let Some(header) = lines.next() else {
            return Err(Error::bad_data(name, "expected schema version on line 1"));
        };
        let mut warnings = Vec::new();
        match json::parse(header)
            .map_err(|e| e.to_string())
            .and_then(|v| parse_date(&v))
        {
            Ok(date) => {
                if parse_date(&Value::String(schema.to_owned())).is_ok_and(|want| date < want) {
                    let (y, m, d) = date;
                    warnings.push(format!(
                        "{name}: unknown schema version '{y:04}-{m:02}-{d:02}'; may not parse correctly"
                    ));
                }
            }
            Err(e) => warnings.push(format!("{name}: invalid header on line 1: {e}")),
        }
        let mut entries = BTreeMap::new();
        for (index, line) in lines.enumerate() {
            match parse_entry(line) {
                Ok((hash, outputs)) => {
                    entries.insert(hash, outputs);
                }
                Err(e) => warnings.push(format!("{name}: invalid JSON on line {}: {e}", index + 2)),
            }
        }
        Ok(Loaded {
            map: CacheMap { entries },
            warnings,
        })
    }

    /// The number of mappings.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no mappings.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The outputs of an input hash.
    pub fn get(&self, input: Hash) -> Option<&Value> {
        self.entries.get(&input)
    }

    /// Add or replace the outputs of an input hash.
    pub fn insert(&mut self, input: Hash, outputs: Value) {
        self.entries.insert(input, outputs);
    }

    /// The mappings in the order of the input hashes.
    pub fn iter(&self) -> impl Iterator<Item = (Hash, &Value)> {
        self.entries.iter().map(|(k, v)| (*k, v))
    }

    /// The artifacts that the outputs name, as Lake's
    /// `collectOutputDescrs` finds them. Each artifact is in the list once.
    ///
    /// A string is an artifact name such as `267c41449060bef5.olean`. A
    /// number is a hash with the extension `art`. zan looks inside arrays
    /// and objects, and skips `null` and booleans.
    ///
    /// # Errors
    ///
    /// An output is a name or a number that Lake does not accept. Lake
    /// refuses the whole map in that case, so zan does the same.
    pub fn descriptors(&self) -> Result<Vec<ArtifactDescr>, Vec<String>> {
        let mut found = BTreeSet::new();
        let mut errors = Vec::new();
        for outputs in self.entries.values() {
            collect(outputs, &mut found, &mut errors);
        }
        if errors.is_empty() {
            Ok(found.into_iter().collect())
        } else {
            Err(errors)
        }
    }
}

fn collect(value: &Value, found: &mut BTreeSet<ArtifactDescr>, errors: &mut Vec<String>) {
    match value {
        Value::Null | Value::Bool(_) => {}
        Value::Number(n) => {
            if let Some(hash) = n.as_u64() {
                found.insert(ArtifactDescr::art(Hash(hash)));
            } else {
                let reason = if n.is_nat() {
                    "number too big"
                } else {
                    "number is not a natural"
                };
                errors.push(format!("unsupported output; {reason}: {n}"));
            }
        }
        Value::String(name) => match ArtifactDescr::parse(name) {
            Ok(descr) => {
                found.insert(descr);
            }
            Err(e) => errors.push(format!("unsupported output: {e}")),
        },
        Value::Array(items) => {
            for item in items {
                collect(item, found, errors);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect(item, found, errors);
            }
        }
    }
}

/// `parseCacheEntry`.
fn parse_entry(line: &str) -> Result<(Hash, Value), String> {
    let value = json::parse(line).map_err(|e| e.to_string())?;
    let Value::Array(items) = value else {
        return Err(format!("expected JSON array, got '{}'", value.render()));
    };
    let mut items = items.into_iter();
    let (Some(input), Some(outputs)) = (items.next(), items.next()) else {
        return Err("expected array of size > 1".to_owned());
    };
    Ok((parse_hash(&input)?, outputs))
}

/// `Hash.fromJson?`.
fn parse_hash(value: &Value) -> Result<Hash, String> {
    match value {
        Value::String(s) => {
            // Lake's `isHex` accepts lowercase digits only.
            if !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err("invalid hash: expected hexadecimal string".to_owned());
            }
            Hash::parse_hex(s)
                .ok_or_else(|| "invalid hash: expected hexadecimal string of length 16".to_owned())
        }
        Value::Number(n) => n.as_u64().map(Hash).ok_or_else(|| {
            if n.is_nat() {
                "invalid hash: number too big".to_owned()
            } else {
                "invalid hash: number is not a natural".to_owned()
            }
        }),
        _ => Err("invalid hash: expected string or number".to_owned()),
    }
}

/// `Date.fromJson?`: a string `YYYY-MM-DD` that is a real date.
fn parse_date(value: &Value) -> Result<Date, String> {
    let Value::String(s) = value else {
        return Err("expected date".to_owned());
    };
    let number = |part: &str| -> Option<u32> {
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return Err("expected date".to_owned());
    };
    let (Some(y), Some(m), Some(d)) = (number(y), number(m), number(d)) else {
        return Err("expected date".to_owned());
    };
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let max_day = match m {
        2 if leap => 29,
        2 => 28,
        1..=7 => 30 + m % 2,
        _ => 31 - m % 2,
    };
    if !(1..=12).contains(&m) || d == 0 || d > max_day {
        return Err("expected date".to_owned());
    }
    Ok((y, m, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = "2026-03-17";

    fn parse(text: &str) -> Loaded {
        CacheMap::parse("f", text, SCHEMA).unwrap()
    }

    #[test]
    fn reads_the_file_of_lakecache_mathlib_org() {
        let text = "\"2026-03-17\"\n\
            [\"8afce0754b09a180\",\"f1f716bdaba9f17a.ltar\"]\n\
            [\"2b0c8bd52a0b9f17\",{\"o\":[\"267c41449060bef5.olean\"],\"m\":true,\"c\":null}]";
        let loaded = parse(text);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.map.len(), 2);
        let names: Vec<String> = loaded
            .map
            .descriptors()
            .unwrap()
            .iter()
            .map(ArtifactDescr::file_name)
            .collect();
        assert_eq!(names, ["267c41449060bef5.olean", "f1f716bdaba9f17a.ltar"]);
    }

    #[test]
    fn an_empty_file_is_an_error() {
        let e = CacheMap::parse("f", "", SCHEMA).unwrap_err();
        assert_eq!(e.to_string(), "f: expected schema version on line 1");
    }

    #[test]
    fn an_uppercase_hash_is_not_hexadecimal() {
        assert_eq!(
            parse_hash(&Value::String("000000000000000A".to_owned())),
            Err("invalid hash: expected hexadecimal string".to_owned())
        );
    }

    #[test]
    fn warns_on_bad_lines_and_keeps_the_rest() {
        let text = "\"2026-03-17\"\n\
            \n\
            [\"0000000000000001\"]\n\
            {\"a\":1}\n\
            [\"xyz\",1]\n\
            [\"00000000000001\",1]\n\
            [true,1]\n\
            [-1,1]\n\
            [18446744073709551616,1]\n\
            [3,[4,\"0000000000000005\"]]\n\
            [\"0000000000000003\",6]";
        let loaded = parse(text);
        assert_eq!(
            loaded.warnings,
            [
                "f: invalid JSON on line 2: offset 1: unexpected end of input",
                "f: invalid JSON on line 3: expected array of size > 1",
                "f: invalid JSON on line 4: expected JSON array, got '{\"a\": 1}'",
                "f: invalid JSON on line 5: invalid hash: expected hexadecimal string",
                "f: invalid JSON on line 6: invalid hash: expected hexadecimal string of length 16",
                "f: invalid JSON on line 7: invalid hash: expected string or number",
                "f: invalid JSON on line 8: invalid hash: number is not a natural",
                "f: invalid JSON on line 9: invalid hash: number too big",
            ]
        );
        // The last line for input 3 wins.
        assert_eq!(loaded.map.len(), 1);
        let descrs = loaded.map.descriptors().unwrap();
        assert_eq!(descrs, [ArtifactDescr::art(Hash(6))]);
    }

    #[test]
    fn warns_on_an_old_or_bad_header() {
        let old = parse("\"2025-12-01\"\n[1,2]");
        assert_eq!(
            old.warnings,
            ["f: unknown schema version '2025-12-01'; may not parse correctly"]
        );
        assert_eq!(old.map.len(), 1);
        assert_eq!(parse("\"2027-01-01\"").warnings, Vec::<String>::new());
        for bad in [
            "5",
            "\"2026-02-30\"",
            "\"2026-3\"",
            "\"x\"",
            "[\"2026-03-17\"]",
        ] {
            let loaded = parse(bad);
            assert_eq!(loaded.warnings.len(), 1, "{bad}");
            assert!(
                loaded.warnings[0].starts_with("f: invalid header on line 1: "),
                "{bad}"
            );
        }
    }

    #[test]
    fn unsupported_outputs_fail_the_whole_map() {
        let loaded = parse("\"2026-03-17\"\n[1,[\"main.olean\",1.5,2]]");
        let errors = loaded.map.descriptors().unwrap_err();
        assert_eq!(
            errors,
            [
                "unsupported output: expected artifact file name to be a content hash",
                "unsupported output; number is not a natural: 1.5",
            ]
        );
    }
}

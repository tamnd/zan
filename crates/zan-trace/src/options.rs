//! Lake's `LeanOptions` and the `options` input of a module trace.

use zan_hash::Hash;
use zan_imports::Name;

use crate::name::quick_cmp;
use crate::tree::BuildTrace;

/// A value of a Lean option in a Lake configuration (`LeanOptionValue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionValue {
    /// A string, such as `"x"`.
    Str(String),
    /// A boolean.
    Bool(bool),
    /// A natural number.
    Nat(u128),
}

impl OptionValue {
    /// `LeanOptionValue.asCliFlagValue`: the value after `=` in `-Dname=value`.
    ///
    /// Lake puts a string between `"` with no escapes, so a `"` in the
    /// string stays as it is.
    pub fn cli_value(&self) -> String {
        match self {
            OptionValue::Str(s) => format!("\"{s}\""),
            OptionValue::Bool(b) => b.to_string(),
            OptionValue::Nat(n) => n.to_string(),
        }
    }
}

/// Lake's `LeanOptions`: a `NameMap` of option values.
///
/// The map keeps the names in the order of `Name.quickCmp`, as Lake does.
/// This is the order of the `options` input of a module trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeanOptions {
    entries: Vec<(Name, OptionValue)>,
}

impl LeanOptions {
    /// No options.
    pub fn new() -> LeanOptions {
        LeanOptions::default()
    }

    /// Set an option. A value that is set again replaces the old value.
    pub fn insert(&mut self, name: Name, value: OptionValue) {
        match self.entries.binary_search_by(|(n, _)| quick_cmp(n, &name)) {
            Ok(i) => self.entries[i].1 = value,
            Err(i) => self.entries.insert(i, (name, value)),
        }
    }

    /// `LeanOptions.append` (`++`): the options of `other` replace the
    /// options with the same name.
    #[must_use]
    pub fn append(mut self, other: &LeanOptions) -> LeanOptions {
        for (name, value) in &other.entries {
            self.insert(name.clone(), value.clone());
        }
        self
    }

    /// The value of an option, if it is set.
    pub fn get(&self, name: &Name) -> Option<&OptionValue> {
        self.entries
            .binary_search_by(|(n, _)| quick_cmp(n, name))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    /// The options in the order of the map.
    pub fn iter(&self) -> impl Iterator<Item = (&Name, &OptionValue)> {
        self.entries.iter().map(|(n, v)| (n, v))
    }

    /// Whether no option is set.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Lake's `traceOptions`: one input `-Dname=value` for each option, in
    /// the order of the map.
    pub fn trace(&self, caption: &str) -> BuildTrace {
        self.iter()
            .fold(BuildTrace::nil(caption), |t, (name, value)| {
                let flag = format!("-D{name}={}", value.cli_value());
                t.mix(BuildTrace::of_hash(Hash::of_str(&flag), flag))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_set_again_replaces_the_old_value() {
        let mut a = LeanOptions::new();
        a.insert(Name::parse("autoImplicit"), OptionValue::Bool(true));
        a.insert(Name::parse("maxHeartbeats"), OptionValue::Nat(5));
        let mut b = LeanOptions::new();
        b.insert(Name::parse("autoImplicit"), OptionValue::Bool(false));
        let c = a.append(&b);
        assert_eq!(c.iter().count(), 2);
        assert_eq!(
            c.get(&Name::parse("autoImplicit")),
            Some(&OptionValue::Bool(false))
        );
    }

    #[test]
    fn a_string_value_has_no_escapes() {
        assert_eq!(
            OptionValue::Str("a \"b\"".into()).cli_value(),
            "\"a \"b\"\""
        );
        assert_eq!(OptionValue::Nat(60).cli_value(), "60");
        let mut o = LeanOptions::new();
        o.insert(Name::parse("pp.all"), OptionValue::Bool(true));
        let t = o.trace("options");
        assert_eq!(t.inputs[0].caption, "-Dpp.all=true");
        assert_eq!(t.inputs[0].hash, Hash::of_str("-Dpp.all=true"));
        assert_eq!(LeanOptions::new().trace("options").hash, Hash::NIL);
    }
}

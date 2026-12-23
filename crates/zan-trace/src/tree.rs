//! Lake's `BuildTrace`: a hash with a caption and the traces it was made
//! from.

use zan_hash::Hash;

use crate::file::{Input, InputValue};

/// A port of Lake's `BuildTrace` without the modification time.
///
/// Lake builds a trace with [`BuildTrace::nil`] and [`BuildTrace::mix`].
/// The hash of a trace is the hash of its first value mixed with the hash
/// of each input in order. The caption is not hashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTrace {
    /// The caption, such as `"deps"` or `"isModule: true"`.
    pub caption: String,
    /// The hash of the trace.
    pub hash: Hash,
    /// The traces that were mixed into this trace, in order.
    pub inputs: Vec<BuildTrace>,
}

impl BuildTrace {
    /// `BuildTrace.nil`: a trace with the hash 1723 and no inputs.
    pub fn nil(caption: impl Into<String>) -> BuildTrace {
        BuildTrace::of_hash(Hash::NIL, caption)
    }

    /// `BuildTrace.ofHash`: a trace with this hash and no inputs.
    pub fn of_hash(hash: Hash, caption: impl Into<String>) -> BuildTrace {
        BuildTrace {
            caption: caption.into(),
            hash,
            inputs: Vec::new(),
        }
    }

    /// `BuildTrace.mix`: add `other` as the last input. The caption stays.
    #[must_use]
    pub fn mix(mut self, other: BuildTrace) -> BuildTrace {
        self.hash = self.hash.mix(other.hash);
        self.inputs.push(other);
        self
    }

    /// `BuildTrace.withoutInputs`: the same hash and caption, with no
    /// inputs.
    #[must_use]
    pub fn without_inputs(&self) -> BuildTrace {
        BuildTrace::of_hash(self.hash, self.caption.clone())
    }

    /// Lake's `serializeInputs`: the input tree of a `.trace` file.
    ///
    /// An input with no inputs of its own is written as its hash. Any other
    /// input is written as its inputs, and its hash is not written.
    pub fn to_inputs(&self) -> Vec<Input> {
        self.inputs
            .iter()
            .map(|t| {
                if t.inputs.is_empty() {
                    Input::leaf(t.caption.clone(), t.hash)
                } else {
                    Input::node(t.caption.clone(), t.to_inputs())
                }
            })
            .collect()
    }

    /// Read back a node of a `.trace` file, or `None` if it holds a value
    /// that is not a hash or a list of inputs.
    ///
    /// The file has no hash for a node with inputs. This function takes it
    /// as the inputs mixed into [`Hash::NIL`], as for all nodes of a module
    /// trace.
    pub fn from_input(input: &Input) -> Option<BuildTrace> {
        match &input.value {
            InputValue::Hash(hash) => Some(BuildTrace::of_hash(*hash, input.caption.clone())),
            InputValue::Inputs(inputs) => inputs
                .iter()
                .try_fold(BuildTrace::nil(input.caption.clone()), |t, i| {
                    Some(t.mix(BuildTrace::from_input(i)?))
                }),
            InputValue::Other(_) => None,
        }
    }

    /// Read back the input tree of a `.trace` file as the inputs of a trace
    /// with this caption. See [`BuildTrace::from_input`].
    pub fn from_inputs(caption: impl Into<String>, inputs: &[Input]) -> Option<BuildTrace> {
        inputs.iter().try_fold(BuildTrace::nil(caption), |t, i| {
            Some(t.mix(BuildTrace::from_input(i)?))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_keeps_the_caption_and_pushes_the_input() {
        let t = BuildTrace::nil("deps").mix(BuildTrace::of_hash(Hash(5), "x"));
        assert_eq!(t.caption, "deps");
        assert_eq!(t.hash, Hash::NIL.mix(Hash(5)));
        assert_eq!(t.inputs.len(), 1);
        assert_eq!(t.without_inputs().inputs, []);
        assert_eq!(t.without_inputs().hash, t.hash);
    }

    #[test]
    fn a_tree_reads_back_with_the_same_hashes() {
        let inner = BuildTrace::nil("imports")
            .mix(BuildTrace::of_hash(Hash(1), "a"))
            .mix(BuildTrace::nil("empty"));
        let t = BuildTrace::nil("top")
            .mix(inner)
            .mix(BuildTrace::of_hash(Hash(9), "b"));
        let inputs = t.to_inputs();
        assert_eq!(inputs[0].caption, "imports");
        assert_eq!(inputs[1], Input::leaf("b", Hash(9)));
        assert_eq!(BuildTrace::from_inputs("top", &inputs), Some(t));
    }
}

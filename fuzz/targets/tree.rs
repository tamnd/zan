#![no_main]
//! The list of files of a tree in the store has exactly one form.

use libfuzzer_sys::fuzz_target;
use zan_store::Tree;

fuzz_target!(|data: &[u8]| {
    let Ok(tree) = Tree::decode(data) else { return };
    assert_eq!(tree.encode(), data);
    let again = Tree::new(tree.entries().to_vec()).expect("the entries are good");
    assert_eq!(again.id(), tree.id());
});

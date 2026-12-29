#![no_main]
//! Lakefiles, and the edits of `zan add`, `zan remove` and `zan update`.

use libfuzzer_sys::fuzz_target;
use zan_lakefile::{
    LakeVersion, Lakefile, LakefileError, NewRequire, NewSource, Pin, lean_require_names,
    lean_requires, set_lean_require_rev,
};

fuzz_target!(|text: &str| {
    lean(text);
    // The version comes from the length, so that a real file is an input.
    let lake = match text.len() % 10 {
        9 => LakeVersion::NEWEST,
        n => LakeVersion::new(30 + u32::try_from(n).expect("a digit")),
    };
    let file = match Lakefile::parse("lakefile.toml", text, lake) {
        Ok(file) => file,
        Err(error) => {
            let lines = text.matches('\n').count() + 1;
            match &error {
                LakefileError::Syntax { line, .. } => assert!((1..=lines).contains(line)),
                LakefileError::Decode { errors, .. } => {
                    assert!(errors.iter().all(|e| (1..=lines).contains(&e.line)));
                }
            }
            error.to_diagnostic();
            return;
        }
    };
    assert_eq!(file.to_string(), text);
    let new = NewRequire {
        name: "zan-fuzz".to_owned(),
        source: NewSource::Reservoir {
            scope: "zan".to_owned(),
            pin: Pin::Rev("v1".to_owned()),
        },
    };
    // Each edit reads its own result again, and gives an error if that is
    // not the wanted file.
    let _ = file.set_require_rev("zan-fuzz", "v2");
    let _ = file.remove_require("zan-fuzz");
    if let Ok(added) = file.add_require(&new) {
        let edited = added.file.set_require_rev("zan-fuzz", "v2");
        edited.expect("zan can edit the package that it added");
        let removed = added.file.remove_require("zan-fuzz");
        removed.expect("zan can remove the package that it added");
    }
});

fn lean(text: &str) {
    lean_require_names(text);
    for require in lean_requires(text).unwrap_or_default() {
        if let (Some(name), Some(rev)) = (require.name, require.rev) {
            let _ = set_lean_require_rev("lakefile.lean", text, &name.plain(), &rev, "v2");
        }
    }
}

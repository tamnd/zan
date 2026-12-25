//! Write a bundle and read it again.

mod common;

use std::io::Cursor;

use common::{bundle, index, plan, sample};
use zan_pack::{Error, Index, Kind, Reader, Writer, git_path, packed_size};

#[test]
fn a_bundle_reads_back() {
    use zan_catalogue::Platform::{LinuxAarch64, Windows};

    let parts = sample();
    let (bytes, written) = bundle(&parts);
    let mut reader = Reader::open(&bytes[..]).unwrap();
    assert_eq!(reader.index(), &written);
    assert_eq!(reader.id(), written.id());
    assert_eq!(written.file_size(), bytes.len() as u64);
    let mut kinds = Vec::new();
    while let Some(i) = reader.next() {
        let path = reader.index().parts()[i].path.clone();
        kinds.push(reader.index().kind(i));
        let mut data = Vec::new();
        reader.copy_to(&mut data).unwrap();
        let want = parts.iter().find(|(p, _)| *p == path).unwrap();
        assert!(data == want.1, "{path}");
    }
    reader.finish().unwrap();
    assert_eq!(
        kinds,
        [
            Kind::Zan(LinuxAarch64),
            Kind::Zan(Windows),
            Kind::Git(0),
            Kind::Git(1),
            Kind::Toolchain(0),
            Kind::Toolchain(1),
            Kind::Mathlib(0x01),
            Kind::Mathlib(0xfe),
        ]
    );
}

/// The program `tar` can take the zan binary out of a bundle, so the other
/// computer needs no zan before.
#[test]
fn the_tar_program_reads_a_bundle() {
    let parts = sample();
    let (bytes, _) = bundle(&parts);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("b.zanpack"), &bytes).unwrap();
    let tar = |args: &[&str]| {
        let out = std::process::Command::new("tar")
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "tar {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let list = tar(&["-tf", "b.zanpack"]);
    let names: Vec<&str> = list.lines().collect();
    assert_eq!(names.len(), parts.len() + 1);
    assert_eq!(names[..2], ["bundle.json", "zan/linux-aarch64/zan"]);
    tar(&["-xf", "b.zanpack", "zan/linux-aarch64/zan"]);
    let zan = dir.path().join("zan/linux-aarch64/zan");
    assert!(std::fs::read(&zan).unwrap() == parts[0].1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&zan).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "{mode:o}");
    }
}

#[test]
fn the_index_is_json() {
    let (_, index) = bundle(&sample());
    let json: serde_json::Value = serde_json::from_str(&index.encode()).unwrap();
    assert_eq!(json["format"], 1);
    assert_eq!(json["zan"], "0.0.12");
    assert_eq!(json["platforms"][1]["platform"], "windows-x86_64");
    assert_eq!(json["git"].as_array().unwrap().len(), 2);
    assert_eq!(json["parts"][0]["size"], 1000);
    assert_eq!(Index::parse(index.encode().as_bytes()).unwrap(), index);
}

/// The index of a project with no Git package and no Mathlib.
#[test]
fn an_index_with_empty_lists() {
    let planned = Index::plan(
        "0.0.12".into(),
        "leanprover/lean4:v4.37.1".into(),
        common::archives()[..1].to_vec(),
        Vec::new(),
        vec![
            ("toolchains/lean-4.37.1-windows.tar.zst".into(), 0),
            ("zan/windows-x86_64/zan.exe".into(), 0),
        ],
    )
    .unwrap();
    let text = planned.encode();
    assert!(text.contains("\"git\": [],"), "{text}");
    serde_json::from_str::<serde_json::Value>(&text).unwrap();
    assert_eq!(Index::parse(text.as_bytes()).unwrap(), planned);
}

/// The same commit in a different pack gives the same id. Each other byte
/// changes the id.
#[test]
fn the_id_covers_all_but_the_bytes_of_a_pack() {
    let parts = sample();
    let id = bundle(&parts).1.id();
    assert_eq!(id.to_string().len(), 64);
    for i in 0..parts.len() {
        let mut longer = parts.clone();
        longer[i].1.push(0);
        let mut other = parts.clone();
        other[i].1[0] ^= 1;
        let same = parts[i].0.starts_with("git/");
        for changed in [longer, other] {
            assert_eq!(bundle(&changed).1.id() == id, same, "{}", parts[i].0);
        }
    }
    let mut commits = common::commits();
    commits[0].rev = "c".repeat(40);
    let mut parts = parts;
    parts[2].0 = git_path(&commits[0]);
    let other = plan(commits, &parts).unwrap();
    let written = common::write(other, &parts);
    assert_ne!(written.1.id(), id);
}

/// The id is a part of the format, so it stays the same in each later zan.
#[test]
fn the_id_does_not_change() {
    let index = index(&sample());
    assert_eq!(
        index.id(),
        Index::parse(index.encode().as_bytes()).unwrap().id()
    );
    let mut text = b"zan-bundle-v1\n".to_vec();
    for line in index.encode().lines() {
        // The parts of Git have only their path.
        let line = match line.split_once(", \"size\"") {
            Some((path, _)) if path.contains("\"git/") => {
                format!("{path}}}{}", if line.ends_with(',') { "," } else { "" })
            }
            _ => line.to_owned(),
        };
        text.extend_from_slice(line.as_bytes());
        text.push(b'\n');
    }
    assert_eq!(index.id().to_string(), blake3::hash(&text).to_string());
}

#[test]
fn data_with_another_size_is_an_error() {
    let parts = sample();
    for size in [parts[0].1.len() - 1, parts[0].1.len() + 1, 0] {
        let mut writer = Writer::new(Cursor::new(Vec::new()), index(&parts)).unwrap();
        let e = writer.add(&vec![0; size][..]).unwrap_err();
        assert!(matches!(&e, Error::SizeChanged { path, .. } if *path == parts[0].0));
    }
}

/// The bundle can stand in a file after other data, and the writer leaves
/// that data as it is.
#[test]
fn the_writer_starts_where_the_output_is() {
    let parts = sample();
    let mut out = Cursor::new(b"before".to_vec());
    out.set_position(6);
    let mut writer = Writer::new(out, index(&parts)).unwrap();
    for (_, data) in &parts {
        writer.add(&data[..]).unwrap();
    }
    let (out, _) = writer.finish().unwrap();
    assert_eq!(out.position(), out.get_ref().len() as u64);
    let bytes = out.into_inner();
    assert_eq!(&bytes[..6], b"before");
    assert!(bytes[6..] == bundle(&parts).0);
}

#[test]
fn the_size_of_the_file_is_the_sum_of_its_entries() {
    let (bytes, index) = bundle(&sample());
    let parts: u64 = index.parts().iter().map(|p| packed_size(p.size)).sum();
    let text = index.encode().len() as u64;
    assert_eq!(bytes.len() as u64, packed_size(text) + parts + 1024);
}

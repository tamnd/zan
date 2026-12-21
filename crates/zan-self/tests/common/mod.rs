//! Helpers for the tests of `zan-self`: a fake installation and archives.

#![allow(dead_code, unreachable_pub)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use zan_self::{PathEdit, Receipt};

/// A `.tar.gz` archive with the given files. Names that end in `/` are
/// directories.
pub fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in files {
        let dir = name.ends_with('/');
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(b"0000755");
        header[108..115].copy_from_slice(b"0000000");
        header[116..123].copy_from_slice(b"0000000");
        header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
        header[136..147].copy_from_slice(b"14700000000");
        header[156] = if dir { b'5' } else { b'0' };
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        tar.extend_from_slice(&header);
        tar.extend_from_slice(data);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

/// A shell script that acts as `zan --version`.
pub fn fake_zan(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho 'zan {version}'\n").into_bytes()
}

/// A fake installation in a temporary directory.
#[derive(Debug)]
pub struct Install {
    pub root: tempfile::TempDir,
    pub home: PathBuf,
    pub bin: PathBuf,
    pub receipt: Receipt,
}

impl Install {
    /// Install a fake zan `version` with hard links `lean` and `lake`, and
    /// write the receipt.
    pub fn new(version: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("share/zan");
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let zan = bin.join("zan");
        fs::write(&zan, fake_zan(version)).unwrap();
        make_executable(&zan);
        fs::hard_link(&zan, bin.join("lean")).unwrap();
        fs::hard_link(&zan, bin.join("lake")).unwrap();
        let receipt = Receipt {
            installer: "install.sh".into(),
            version: version.into(),
            target: zan_self::TARGET.unwrap_or("unknown").into(),
            install_dir: bin.clone(),
            binary: "zan".into(),
            proxies: vec!["zanx".into(), "lean".into(), "lake".into()],
            download_url: None,
            path_edits: Vec::new(),
        };
        let install = Self {
            root,
            home,
            bin,
            receipt,
        };
        install.save();
        install
    }

    pub fn save(&self) {
        self.receipt
            .save(&self.home.join(zan_self::RECEIPT))
            .unwrap();
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    pub fn exe(&self) -> PathBuf {
        self.bin.join("zan")
    }

    pub fn add_edit(&mut self, edit: PathEdit) {
        self.receipt.path_edits.push(edit);
        self.save();
    }
}

#[cfg(unix)]
pub fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(not(unix))]
pub fn make_executable(_path: &Path) {}

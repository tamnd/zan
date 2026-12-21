//! Read the zan binary out of a release archive.
//!
//! A release has a `.tar.gz` archive for each Unix target and a `.zip`
//! archive for each Windows target. Both have one top directory,
//! `zan-<target>/`, with the binary in it. zan checks the SHA-256 of the
//! archive before it reads it, so these readers only need to be correct,
//! not hardened against hostile input. They still check sizes and CRCs.

use std::io::Read;

use flate2::read::{DeflateDecoder, GzDecoder};
use zan_fetch::tar::{Kind, Reader};

use crate::Error;

/// The largest binary that zan accepts from an archive.
pub const MAX_BINARY: u64 = 256 << 20;

/// Read the file `member` out of the archive `asset`, which has the bytes
/// `data`. The suffix of `asset` selects the format.
pub fn extract(asset: &str, data: &[u8], member: &str) -> Result<Vec<u8>, Error> {
    let bad = |message: String| Error::Archive {
        asset: asset.to_owned(),
        message,
    };
    let found = if crate::ends_with(asset, ".zip") {
        from_zip(data, member).map_err(bad)?
    } else if crate::ends_with(asset, ".tar.gz") || crate::ends_with(asset, ".tgz") {
        from_tar_gz(data, member).map_err(bad)?
    } else {
        return Err(bad("zan reads only .tar.gz and .zip archives".into()));
    };
    found.ok_or_else(|| Error::Archive {
        asset: asset.to_owned(),
        message: format!("it has no file `{member}`"),
    })
}

fn from_tar_gz(data: &[u8], member: &str) -> Result<Option<Vec<u8>>, String> {
    let mut tar = Reader::new(GzDecoder::new(data));
    while let Some(header) = tar.next_entry().map_err(|e| e.to_string())? {
        let path = header.path.strip_prefix("./").unwrap_or(&header.path);
        if path != member {
            continue;
        }
        if header.kind != Kind::File {
            return Err(format!("`{member}` is not a regular file"));
        }
        if header.size > MAX_BINARY {
            return Err(format!(
                "`{member}` has {} bytes, which is too large",
                header.size
            ));
        }
        let mut out = Vec::with_capacity(usize::try_from(header.size).unwrap_or(0));
        tar.data()
            .read_to_end(&mut out)
            .map_err(|e| e.to_string())?;
        return Ok(Some(out));
    }
    Ok(None)
}

const EOCD_SIG: u32 = 0x0605_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;

fn u16_at(data: &[u8], at: usize) -> Result<u16, String> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| "the zip data ends too early".to_owned())
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, String> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "the zip data ends too early".to_owned())
}

fn usize_of(n: u32) -> usize {
    usize::try_from(n).expect("a u32 fits in usize on the platforms of zan")
}

fn from_zip(data: &[u8], member: &str) -> Result<Option<Vec<u8>>, String> {
    // The end of central directory record is 22 bytes, followed by a
    // comment of at most 65,535 bytes.
    let lowest = data.len().saturating_sub(22 + 0xffff);
    let eocd = (lowest..=data.len().saturating_sub(22))
        .rev()
        .find(|&at| u32_at(data, at) == Ok(EOCD_SIG))
        .ok_or("it has no zip end record")?;
    let entries = u16_at(data, eocd + 10)?;
    let mut at = usize_of(u32_at(data, eocd + 16)?);
    for _ in 0..entries {
        if u32_at(data, at)? != CENTRAL_SIG {
            return Err("the zip central directory is damaged".into());
        }
        let flags = u16_at(data, at + 8)?;
        let method = u16_at(data, at + 10)?;
        let crc = u32_at(data, at + 16)?;
        let packed = u32_at(data, at + 20)?;
        let size = u32_at(data, at + 24)?;
        let name_len = usize::from(u16_at(data, at + 28)?);
        let extra_len = usize::from(u16_at(data, at + 30)?);
        let comment_len = usize::from(u16_at(data, at + 32)?);
        let local = usize_of(u32_at(data, at + 42)?);
        let name = data
            .get(at + 46..at + 46 + name_len)
            .ok_or("the zip data ends too early")?;
        at += 46 + name_len + extra_len + comment_len;
        // Zip archives from Windows tools can use `\` in names.
        let name = String::from_utf8_lossy(name).replace('\\', "/");
        if name != member {
            continue;
        }
        if flags & 1 != 0 {
            return Err(format!("`{member}` is encrypted"));
        }
        if packed == u32::MAX || size == u32::MAX {
            return Err("zan does not read zip64 archives".into());
        }
        if u64::from(size) > MAX_BINARY {
            return Err(format!("`{member}` has {size} bytes, which is too large"));
        }
        if u32_at(data, local)? != LOCAL_SIG {
            return Err("a zip local header is damaged".into());
        }
        let start = local
            + 30
            + usize::from(u16_at(data, local + 26)?)
            + usize::from(u16_at(data, local + 28)?);
        let raw = data
            .get(start..start + usize_of(packed))
            .ok_or("the zip data ends too early")?;
        let mut out = Vec::with_capacity(usize_of(size));
        match method {
            0 => out.extend_from_slice(raw),
            8 => {
                DeflateDecoder::new(raw)
                    .take(u64::from(size) + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| e.to_string())?;
            }
            _ => return Err(format!("`{member}` uses zip method {method}")),
        }
        if out.len() != usize_of(size) {
            return Err(format!("`{member}` does not have {size} bytes"));
        }
        let mut hasher = flate2::Crc::new();
        hasher.update(&out);
        if hasher.sum() != crc {
            return Err(format!("`{member}` fails its CRC check"));
        }
        return Ok(Some(out));
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder};

    use super::*;

    /// A `.tar.gz` archive with directories and files.
    pub(crate) fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, data) in files {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..107].copy_from_slice(b"0000755");
            header[108..115].copy_from_slice(b"0000000");
            header[116..123].copy_from_slice(b"0000000");
            let size = format!("{:011o}", data.len());
            header[124..135].copy_from_slice(size.as_bytes());
            header[136..147].copy_from_slice(b"14700000000");
            header[156] = if name.ends_with('/') { b'5' } else { b'0' };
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

    /// A `.zip` archive. Odd entries are stored, even entries are deflated.
    pub(crate) fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (i, (name, data)) in files.iter().enumerate() {
            let (method, packed) = if i % 2 == 0 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
                enc.write_all(data).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, data.to_vec())
            };
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let offset = u32::try_from(out.len()).unwrap();
            let common = |buf: &mut Vec<u8>| {
                buf.extend_from_slice(&20u16.to_le_bytes());
                buf.extend_from_slice(&0u16.to_le_bytes());
                buf.extend_from_slice(&method.to_le_bytes());
                buf.extend_from_slice(&[0; 4]);
                buf.extend_from_slice(&crc.sum().to_le_bytes());
                buf.extend_from_slice(&u32::try_from(packed.len()).unwrap().to_le_bytes());
                buf.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
                buf.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
                buf.extend_from_slice(&0u16.to_le_bytes());
            };
            out.extend_from_slice(&LOCAL_SIG.to_le_bytes());
            common(&mut out);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
            central.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            common(&mut central);
            // Comment length, disk, internal and external attributes.
            central.extend_from_slice(&[0; 10]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = u32::try_from(out.len()).unwrap();
        let count = u16::try_from(files.len()).unwrap();
        out.extend_from_slice(&central);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&u32::try_from(central.len()).unwrap().to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn reads_tar_gz() {
        let data = tar_gz(&[
            ("zan-x/", b""),
            ("zan-x/README.md", b"readme"),
            ("zan-x/zan", b"binary"),
        ]);
        let out = extract("zan-x.tar.gz", &data, "zan-x/zan").unwrap();
        assert_eq!(out, b"binary");
        let err = extract("zan-x.tar.gz", &data, "zan-y/zan").unwrap_err();
        assert!(err.to_string().contains("no file `zan-y/zan`"), "{err}");
        let err = extract("zan-x.tar.gz", &data[..data.len() / 2], "zan-x/zan").unwrap_err();
        assert!(matches!(err, Error::Archive { .. }), "{err}");
        let err = extract("zan-x.tar.gz", &data, "zan-x/").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn reads_zip() {
        let files: [(&str, &[u8]); 3] = [
            ("zan-w/README.md", b"readme readme readme"),
            ("zan-w/LICENSE", b"license"),
            ("zan-w/zan.exe", b"binary binary binary"),
        ];
        let data = zip(&files);
        for (name, bytes) in files {
            assert_eq!(extract("zan-w.zip", &data, name).unwrap(), bytes);
        }
        assert!(extract("zan-w.zip", &data, "zan-w/zan").is_err());
        assert!(extract("zan-w.zip", &data[..data.len() - 30], "zan-w/zan.exe").is_err());
        let mut broken = data.clone();
        // Change one byte of the stored LICENSE data, so the CRC fails.
        let at = broken.windows(7).position(|w| w == b"license").unwrap();
        broken[at] = b'L';
        let err = extract("zan-w.zip", &broken, "zan-w/LICENSE").unwrap_err();
        assert!(err.to_string().contains("CRC"), "{err}");
        assert!(extract("zan-w.7z", &data, "zan-w/zan.exe").is_err());
    }
}

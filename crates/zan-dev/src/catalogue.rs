//! `zan-dev catalogue`: make the toolchain catalogue again.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use zan_catalogue::upstream::{self, GithubAsset, Index, IndexEntry};
use zan_catalogue::{
    Asset, Catalogue, LEAN4, LEAN4_NIGHTLY, LEAN4_NIGHTLY_TEMPLATE, LEAN4_TEMPLATE, Origin,
    Platform, Release, Unpacked,
};
use zan_http::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use zan_version::Channel;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The default number of days of nightly builds in the catalogue.
const NIGHTLY_DAYS: i64 = 120;

struct Options {
    data: PathBuf,
    nightly_days: i64,
    unpack: Vec<(String, Platform)>,
    hash_missing: usize,
    work: PathBuf,
    check: bool,
}

fn parse_options(args: &[String]) -> Result<Options> {
    let mut options = Options {
        data: PathBuf::from("crates/zan-catalogue/data"),
        nightly_days: NIGHTLY_DAYS,
        unpack: Vec::new(),
        hash_missing: 0,
        work: std::env::temp_dir(),
        check: false,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("`{arg}` needs a value"));
        match arg.as_str() {
            "--data" => options.data = PathBuf::from(value()?),
            "--work" => options.work = PathBuf::from(value()?),
            "--nightly-days" => options.nightly_days = value()?.parse()?,
            "--hash-missing" => options.hash_missing = value()?.parse()?,
            "--unpack" => {
                let v = value()?;
                let (tag, platform) = v
                    .split_once('/')
                    .ok_or_else(|| format!("`{v}` is not TAG/PLATFORM"))?;
                let platform = Platform::parse(platform)
                    .ok_or_else(|| format!("`{platform}` is not a platform"))?;
                options.unpack.push((tag.to_owned(), platform));
            }
            "--check" => options.check = true,
            other => return Err(format!("unknown option `{other}`").into()),
        }
    }
    Ok(options)
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse_options(args)?;
    let bin_path = options.data.join("catalogue.bin");
    let text_path = options.data.join("catalogue.txt");
    if options.check {
        return check(&bin_path, &text_path);
    }
    let old = match fs::read(&bin_path) {
        Ok(bytes) => Some(zan_catalogue::decode(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };

    let client = zan_http::Client::new(zan_http::Config::default())?;
    let index = Index::parse(&client.get(upstream::INDEX_URL).bytes()?)?;
    let github = Github::new(&client);

    let mut lean4 = Origin {
        name: LEAN4.to_owned(),
        url_template: LEAN4_TEMPLATE.to_owned(),
        releases: Vec::new(),
    };
    for channel in [Channel::Stable, Channel::Beta] {
        for entry in index.list(channel) {
            let release = release(&github, old.as_ref(), &lean4, entry, channel)?;
            lean4.releases.push(release);
        }
    }

    let mut nightly = Origin {
        name: LEAN4_NIGHTLY.to_owned(),
        url_template: LEAN4_NIGHTLY_TEMPLATE.to_owned(),
        releases: Vec::new(),
    };
    let newest = index.nightly.iter().filter_map(|e| e.created_at).max();
    let cutoff = newest.unwrap_or(0) - options.nightly_days * 86_400;
    for entry in &index.nightly {
        if entry.created_at.is_some_and(|t| t >= cutoff) {
            let release = release(&github, old.as_ref(), &nightly, entry, Channel::Nightly)?;
            nightly.releases.push(release);
        }
    }

    for origin in [&mut lean4, &mut nightly] {
        sort_newest_first(origin);
    }
    let mut catalogue = Catalogue {
        generated_at: now(),
        index_etag: None,
        origins: vec![lean4, nightly],
    };
    hash_missing(&client, &mut catalogue, options.hash_missing)?;
    for (tag, platform) in &options.unpack {
        unpack(&client, &mut catalogue, tag, *platform, &options.work)?;
    }
    catalogue.validate()?;

    // Keep the old time if nothing else changed, so that a run with no new
    // release does not change the files.
    if let Some(old) = &old
        && old.origins == catalogue.origins
    {
        catalogue.generated_at = old.generated_at;
    }
    let bytes = zan_catalogue::encode(&catalogue);
    fs::create_dir_all(&options.data)?;
    fs::write(&bin_path, &bytes)?;
    fs::write(&text_path, zan_catalogue::to_text(&catalogue))?;
    let releases: usize = catalogue.origins.iter().map(|o| o.releases.len()).sum();
    let assets = catalogue
        .origins
        .iter()
        .flat_map(|o| &o.releases)
        .flat_map(|r| &r.assets);
    let (missing, missing_bytes) = assets
        .filter(|a| a.sha256.is_none())
        .fold((0, 0), |(n, b), a| (n + 1, b + a.size));
    eprintln!(
        "Wrote {} releases and {} assets ({} bytes) to {}, with {} GitHub API requests",
        releases,
        catalogue.asset_count(),
        bytes.len(),
        bin_path.display(),
        github.requests.get(),
    );
    eprintln!("{missing} assets ({missing_bytes} bytes) have no SHA-256");
    Ok(())
}

fn check(bin_path: &Path, text_path: &Path) -> Result<()> {
    let catalogue = zan_catalogue::decode(&fs::read(bin_path)?)?;
    let text = fs::read_to_string(text_path)?;
    if text != zan_catalogue::to_text(&catalogue) {
        return Err(format!(
            "`{}` does not match `{}`. Run `zan-dev catalogue` again",
            text_path.display(),
            bin_path.display()
        )
        .into());
    }
    eprintln!("The catalogue is valid: {} assets", catalogue.asset_count());
    Ok(())
}

/// Make the catalogue entry for one release of the index.
fn release(
    github: &Github<'_>,
    old: Option<&Catalogue>,
    origin: &Origin,
    entry: &IndexEntry,
    channel: Channel,
) -> Result<Release> {
    let tag = entry.name.clone();
    let mut version = None;
    let mut platforms = BTreeSet::new();
    for asset in &entry.assets {
        let Some((v, platform)) = zan_catalogue::split_asset_name(&asset.name) else {
            continue;
        };
        if *version.get_or_insert(v) != v {
            return Err(format!("`{tag}` has assets for two versions").into());
        }
        platforms.insert(platform);
    }
    let version = version
        .map_or_else(|| tag.strip_prefix('v').unwrap_or(&tag), |v| v)
        .to_owned();
    let mut release = Release {
        tag,
        version,
        channel,
        created_at: entry.created_at.unwrap_or(0),
        assets: Vec::new(),
    };
    for asset in &entry.assets {
        if let Some((_, platform)) = zan_catalogue::split_asset_name(&asset.name) {
            let expected = origin.url(&release, platform);
            if asset.url != expected {
                return Err(format!(
                    "the index URL `{}` is not the template URL `{expected}`",
                    asset.url
                )
                .into());
            }
        }
    }
    if platforms.is_empty() {
        return Ok(release);
    }

    let reuse = old
        .and_then(|c| c.origin(&origin.name))
        .and_then(|o| o.release(&release.tag))
        .filter(|r| {
            r.version == release.version
                && r.assets
                    .iter()
                    .map(|a| a.platform)
                    .eq(platforms.iter().copied())
        });
    if let Some(old) = reuse {
        release.assets.clone_from(&old.assets);
        return Ok(release);
    }

    let assets = github.release(&origin.name, &release.tag)?;
    for platform in platforms {
        let name = release.asset_name(platform);
        let asset = assets
            .iter()
            .find(|a| a.name == name)
            .ok_or_else(|| format!("GitHub has no asset `{name}` in `{}`", release.tag))?;
        release.assets.push(Asset {
            platform,
            size: asset.size,
            sha256: asset.sha256,
            computed: false,
            unpacked: None,
        });
    }
    Ok(release)
}

/// Download up to `limit` assets that have no SHA-256 and record their
/// SHA-256, newest first.
fn hash_missing(client: &zan_http::Client, catalogue: &mut Catalogue, limit: usize) -> Result<()> {
    let mut done = 0;
    for origin in &mut catalogue.origins {
        for i in 0..origin.releases.len() {
            for j in 0..origin.releases[i].assets.len() {
                if done == limit {
                    return Ok(());
                }
                let asset = origin.releases[i].assets[j];
                if asset.sha256.is_some() {
                    continue;
                }
                let url = origin.url(&origin.releases[i], asset.platform);
                eprintln!("Hashing {url}");
                let body = client.get(&url).limit(asset.size).send()?;
                let mut reader = zan_fetch::HashingReader::new(body, Some(asset.size));
                std::io::copy(&mut reader, &mut std::io::sink())?;
                let (sha256, size) = reader.finish();
                if size != asset.size {
                    return Err(format!("`{url}` has {size} bytes, not {}", asset.size).into());
                }
                let asset = &mut origin.releases[i].assets[j];
                asset.sha256 = Some(sha256.0);
                asset.computed = true;
                done += 1;
            }
        }
    }
    Ok(())
}

/// Download, verify and extract one asset, and record what it contains.
fn unpack(
    client: &zan_http::Client,
    catalogue: &mut Catalogue,
    tag: &str,
    platform: Platform,
    work: &Path,
) -> Result<()> {
    let (url, release) = catalogue
        .origins
        .iter_mut()
        .find_map(|o| {
            let i = o.releases.iter().position(|r| r.tag == tag)?;
            Some((o.url(&o.releases[i], platform), &mut o.releases[i]))
        })
        .ok_or_else(|| format!("the catalogue has no release `{tag}`"))?;
    let asset = release
        .assets
        .iter_mut()
        .find(|a| a.platform == platform)
        .ok_or_else(|| format!("`{tag}` has no asset for {platform}"))?;

    let scratch = tempfile_dir(work, "zan-catalogue")?;
    let dest = scratch.join("toolchain");
    let expected = zan_fetch::Expected {
        sha256: asset.sha256.map(zan_fetch::Sha256),
        size: Some(asset.size),
    };
    let options = zan_fetch::ExtractOptions {
        limits: zan_fetch::Limits::for_archive(asset.size),
        ..zan_fetch::ExtractOptions::default()
    };
    eprintln!("Downloading {url}");
    let result = (|| -> Result<Unpacked> {
        let unpacked = zan_fetch::download(client, &url, &dest, &expected, &options)?;
        let store = zan_store::Store::open(scratch.join("store"))?;
        let adopted = store.adopt(&dest)?;
        let s = &unpacked.summary;
        let entries = s.files + s.dirs + s.symlinks;
        if entries != adopted.tree.len() as u64 {
            return Err(format!(
                "the archive has {entries} entries, and the tree has {}",
                adopted.tree.len()
            )
            .into());
        }
        Ok(Unpacked {
            size: s.unpacked_size,
            entries: u32::try_from(entries)?,
            tree: *adopted.tree.id().as_bytes(),
        })
    })();
    remove_all(&scratch);
    asset.unpacked = Some(result?);
    Ok(())
}

fn sort_newest_first(origin: &mut Origin) {
    origin.releases.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.tag.cmp(&a.tag))
    });
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn tempfile_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    fs::create_dir_all(parent)?;
    for n in 0..1000u32 {
        let path = parent.join(format!("{prefix}-{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err("cannot make a scratch directory".into())
}

/// Delete a directory that can have read-only files and directories.
fn remove_all(path: &Path) {
    fn writable(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            let mut perms = meta.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    writable(&entry.path());
                }
            }
        }
    }
    writable(path);
    let _ = fs::remove_dir_all(path);
}

/// A client for the GitHub release API.
struct Github<'c> {
    client: &'c zan_http::Client,
    token: Option<String>,
    requests: std::cell::Cell<u32>,
}

impl<'c> Github<'c> {
    fn new(client: &'c zan_http::Client) -> Self {
        let token = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty());
        Self {
            client,
            token,
            requests: std::cell::Cell::new(0),
        }
    }

    fn release(&self, origin: &str, tag: &str) -> Result<Vec<GithubAsset>> {
        let url = format!("https://api.github.com/repos/{origin}/releases/tags/{tag}");
        let mut get = self.client.get(&url).header(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        if let Some(token) = &self.token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
            value.set_sensitive(true);
            get = get.header(AUTHORIZATION, value);
        }
        self.requests.set(self.requests.get() + 1);
        Ok(upstream::parse_github_release(&get.bytes()?)?)
    }
}

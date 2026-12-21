//! Checks of the embedded catalogue.

use zan_catalogue::{LEAN4, LEAN4_NIGHTLY, Platform, codec, embedded};
use zan_version::Channel;

#[test]
fn embedded_catalogue_is_valid() {
    let catalogue = zan_catalogue::decode(zan_catalogue::EMBEDDED).unwrap();
    assert_eq!(&catalogue, embedded());
    assert!(catalogue.origin(LEAN4).is_some());
    assert!(catalogue.origin(LEAN4_NIGHTLY).is_some());
}

#[test]
fn text_dump_is_fresh() {
    let text = include_str!("../data/catalogue.txt");
    assert!(
        text == codec::to_text(embedded()),
        "data/catalogue.txt does not match data/catalogue.bin. Run `cargo run -p zan-dev -- catalogue`"
    );
}

#[test]
fn known_release() {
    let lean4 = embedded().origin(LEAN4).unwrap();
    let release = lean4.release("v4.37.1").unwrap();
    assert_eq!(release.version, "4.37.1");
    assert_eq!(release.channel, Channel::Stable);
    let linux = release.asset(Platform::Linux).unwrap();
    assert_eq!(linux.size, 661_235_214);
    assert_eq!(
        codec::hex(&linux.sha256.unwrap()),
        "dd354d8f12414de3ca9c53290c70c38f4272bd6d6c9b659da24fd3438873bea1"
    );
    assert!(!linux.computed);
    let unpacked = linux.unpacked.unwrap();
    assert_eq!(unpacked.size, 3_484_985_473);
    assert_eq!(unpacked.entries, 19_377);
    assert_eq!(
        codec::hex(&unpacked.tree),
        "d085776aeb9255ad727092813d9280a22936706ddf150a326a7f05c8c3667cf1"
    );
    assert_eq!(
        lean4.url(release, Platform::Linux),
        "https://releases.lean-lang.org/lean4/v4.37.1/lean-4.37.1-linux.tar.zst"
    );
}

#[test]
fn channels_resolve() {
    let catalogue = embedded();
    let lean4 = catalogue.origin(LEAN4).unwrap();
    let stable = lean4.latest(Channel::Stable).unwrap();
    assert!(zan_version::LeanRelease::parse(&stable.tag).is_stable());
    for release in lean4
        .releases
        .iter()
        .filter(|r| r.channel == Channel::Stable)
    {
        let a = zan_version::LeanRelease::parse(&release.tag);
        let b = zan_version::LeanRelease::parse(&stable.tag);
        assert!(a <= b, "{} is newer than {}", release.tag, stable.tag);
    }
    let beta = lean4.latest(Channel::Beta).unwrap();
    assert!(beta.tag.contains("-rc") || beta.tag.contains("-m"));
    let nightly = catalogue.origin(LEAN4_NIGHTLY).unwrap();
    let newest = nightly.latest(Channel::Nightly).unwrap();
    assert!(newest.tag.starts_with("nightly-"));
    assert!(nightly.releases.iter().all(|r| r.tag <= newest.tag));
}

#[test]
fn every_asset_url_names_its_asset() {
    for origin in &embedded().origins {
        for release in &origin.releases {
            for asset in &release.assets {
                let url = origin.url(release, asset.platform);
                assert!(url.ends_with(&release.asset_name(asset.platform)), "{url}");
                assert!(url.starts_with("https://"), "{url}");
            }
        }
    }
}

#[test]
fn new_releases_have_github_digests() {
    // GitHub publishes asset digests for every release since v4.20.0.
    let lean4 = embedded().origin(LEAN4).unwrap();
    let v4_20 = zan_version::LeanRelease::parse("v4.20.0");
    for release in &lean4.releases {
        if zan_version::LeanRelease::parse(&release.tag) >= v4_20 {
            for asset in &release.assets {
                assert!(asset.sha256.is_some(), "{} {}", release.tag, asset.platform);
                assert!(!asset.computed, "{} {}", release.tag, asset.platform);
            }
        }
    }
}

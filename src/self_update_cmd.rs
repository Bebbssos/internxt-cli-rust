//! `ixr update` — replaces the running binary with the latest GitHub release.
//! Only meaningful for the standalone binary distribution (see `Commands::Update`
//! doc comment in main.rs for why package-manager installs should skip this).

use crate::output;
use anyhow::{Context, Result, anyhow};
use self_update::update::{Release, ReleaseAsset};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::io::Read;

fn owner_and_repo() -> Result<(&'static str, &'static str)> {
    // e.g. "https://github.com/Bebbssos/internxt-cli-rust" -> ("Bebbssos", "internxt-cli-rust")
    let repo_url = env!("CARGO_PKG_REPOSITORY");
    let path = repo_url
        .trim_end_matches('/')
        .rsplit("github.com/")
        .next()
        .context("CARGO_PKG_REPOSITORY is not a github.com URL")?;
    let mut parts = path.splitn(2, '/');
    let owner = parts.next().filter(|s| !s.is_empty());
    let repo = parts.next().filter(|s| !s.is_empty());
    owner.zip(repo).context("could not parse owner/repo from CARGO_PKG_REPOSITORY")
}

/// Releases sorted newest-first by semver (GitHub's own "newest created
/// first" order is a close approximation but not guaranteed to match semver
/// order, e.g. after a backported patch release).
fn sorted_releases(releases: &[Release]) -> Vec<(semver::Version, &Release)> {
    let mut parsed: Vec<(semver::Version, &Release)> = releases
        .iter()
        .filter_map(|r| semver::Version::parse(r.version.trim_start_matches('v')).ok().map(|v| (v, r)))
        .collect();
    parsed.sort_by(|a, b| b.0.cmp(&a.0));
    parsed
}

pub async fn run(check: bool, yes: bool, pre_release: bool, patch_only: bool, version: Option<String>) -> Result<()> {
    tokio::task::spawn_blocking(move || run_blocking(check, yes, pre_release, patch_only, version))
        .await
        .context("update task panicked")?
}

fn run_blocking(check: bool, yes: bool, pre_release: bool, patch_only: bool, version: Option<String>) -> Result<()> {
    let (owner, repo) = owner_and_repo()?;
    let current = env!("CARGO_PKG_VERSION");
    let current_semver = semver::Version::parse(current).context("CARGO_PKG_VERSION is not valid semver")?;

    let releases = self_update::backends::github::ReleaseList::configure()
        .repo_owner(owner)
        .repo_name(repo)
        .build()?
        .fetch()?;
    let all_sorted = sorted_releases(&releases);

    let (target_semver, is_explicit) = if let Some(requested) = version {
        let requested = requested.trim_start_matches('v');
        let requested_semver =
            semver::Version::parse(requested).with_context(|| format!("`--version {requested}` is not valid semver"))?;
        if !all_sorted.iter().any(|(v, _)| v == &requested_semver) {
            return Err(anyhow!("no release found for v{requested} in {owner}/{repo}"));
        }
        (requested_semver, true)
    } else {
        // Newest release first, skipping prereleases unless opted in.
        let mut candidates = all_sorted.iter().filter(|(v, _)| pre_release || v.pre.is_empty());

        let picked = if patch_only {
            // Same major.minor, higher patch only — mirrors semver-caret
            // "compatible" for 0.x (only patch bumps are non-breaking).
            candidates.find(|(v, _)| {
                v.major == current_semver.major && v.minor == current_semver.minor && v.patch > current_semver.patch
            })
        } else {
            candidates.next()
        };

        let Some((picked_semver, _)) = picked else {
            output::emit(
                &format!("✓ Already up to date (v{current})."),
                json!({ "current": current, "target": current, "updated": false }),
            );
            return Ok(());
        };
        (picked_semver.clone(), false)
    };

    let cmp = target_semver.cmp(&current_semver);
    if !is_explicit && cmp != Ordering::Greater {
        output::emit(
            &format!("✓ Already up to date (v{current})."),
            json!({ "current": current, "target": current, "updated": false }),
        );
        return Ok(());
    }
    if is_explicit && cmp == Ordering::Equal {
        output::emit(
            &format!("✓ Already at v{current}."),
            json!({ "current": current, "target": target_semver.to_string(), "updated": false }),
        );
        return Ok(());
    }

    let downgrading = cmp == Ordering::Less;
    let verb = if downgrading { "Downgrade" } else { "Update" };

    // When the caller didn't ask for --patch-only or an explicit --version,
    // flag it if a filtered-out newer release exists, so the messaging never
    // silently disagrees with what a plain `ixr update` would target.
    let mut note = String::new();
    if !is_explicit && patch_only {
        let true_latest = all_sorted.iter().find(|(v, _)| pre_release || v.pre.is_empty());
        if let Some((true_latest, _)) = true_latest
            && *true_latest > target_semver
        {
            note = format!(" (v{true_latest} is also available; run without --patch-only to get it)");
        }
    }

    if check {
        // Reproduce the exact same version-selection flags, so the printed
        // command actually installs what was just reported instead of
        // falling back to plain `ixr update`'s (possibly different) pick.
        let mut repro = String::new();
        if is_explicit {
            repro.push_str(&format!(" --version {target_semver}"));
        } else {
            if pre_release {
                repro.push_str(" --pre-release");
            }
            if patch_only {
                repro.push_str(" --patch-only");
            }
        }
        output::emit(
            &format!("{verb} available: v{current} -> v{target_semver}.{note} Run `ixr update{repro}` to install."),
            json!({ "current": current, "target": target_semver.to_string(), "downgrade": downgrading, "updated": false }),
        );
        return Ok(());
    }

    if !yes {
        if output::is_json() || output::is_non_interactive() {
            return Err(anyhow!(
                "The \"--yes\" flag is required to install updates in JSON / non-interactive mode."
            ));
        }
        use std::io::Write;
        print!("{verb} ixr v{current} -> v{target_semver}?{note} (y/N) ");
        std::io::stdout().flush().ok();
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        if s.trim().to_lowercase().chars().next() != Some('y') {
            return Err(anyhow!("User confirmation is required to install the update."));
        }
    }

    let release = all_sorted
        .iter()
        .find(|(v, _)| *v == target_semver)
        .map(|(_, r)| *r)
        .ok_or_else(|| anyhow!("no release found for v{target_semver} in {owner}/{repo}"))?;
    install_release(owner, repo, release, &target_semver)?;
    let status_version = target_semver.to_string();

    output::emit(
        &format!("✓ Updated to v{status_version}."),
        json!({ "current": current, "target": status_version, "downgrade": downgrading, "updated": true }),
    );
    Ok(())
}

/// The archive the release workflow publishes for `target` (`.github/workflows/
/// release.yml`, "Package" step): `ixr-<target>.zip` on Windows, else
/// `ixr-<target>.tar.gz`, next to its `<archive>.sha256`.
fn archive_name(target: &str) -> String {
    if target.contains("windows") {
        format!("ixr-{target}.zip")
    } else {
        format!("ixr-{target}.tar.gz")
    }
}

/// The archive and checksum assets for `target`, matched by exact name. The
/// release lists `ixr-<target>.tar.gz.sha256` right next to the archive, so a
/// substring match (what `self_update`'s own `asset_for` does) would pick
/// whichever the API happened to list first. Every release so far publishes a
/// checksum, so a missing one is refused rather than installed unverified.
fn select_assets<'a>(release: &'a Release, target: &str) -> Result<(&'a ReleaseAsset, &'a ReleaseAsset)> {
    let name = archive_name(target);
    let sum_name = format!("{name}.sha256");
    let find = |n: &str| release.assets.iter().find(|a| a.name == n);
    let archive = find(&name).ok_or_else(|| {
        anyhow!("release v{} has no build for this platform (expected asset `{name}`)", release.version)
    })?;
    let sum = find(&sum_name).ok_or_else(|| {
        anyhow!(
            "release v{} publishes no checksum for `{name}` (expected `{sum_name}`); refusing to install it unverified",
            release.version
        )
    })?;
    Ok((archive, sum))
}

/// The SHA-256 from a `sha256sum`/`shasum -a 256` line (`<hex>  <file>`, the
/// file name optionally `*`-prefixed for binary mode). A file name, when
/// present, must be `expected_name`: a checksum for some other file is no
/// checksum at all.
fn parse_sha256_file(text: &str, expected_name: &str) -> Result<[u8; 32]> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| anyhow!("checksum file for `{expected_name}` is empty"))?;
    let mut parts = line.split_whitespace();
    let hex_sum = parts.next().unwrap_or_default();
    if let Some(file) = parts.next() {
        let file = file.trim_start_matches('*');
        if file != expected_name {
            return Err(anyhow!("checksum file names `{file}`, not `{expected_name}`"));
        }
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_sum, &mut out)
        .map_err(|_| anyhow!("checksum file for `{expected_name}` has no valid SHA-256"))?;
    Ok(out)
}

/// Fail unless `actual` is the published digest.
fn verify_sha256(actual: &[u8], expected: &[u8; 32], name: &str) -> Result<()> {
    if actual != expected.as_slice() {
        return Err(anyhow!(
            "checksum mismatch for `{name}`: expected {}, got {}; the download was not installed",
            hex::encode(expected),
            hex::encode(actual)
        ));
    }
    Ok(())
}

/// Download `release`'s archive for this platform, verify it against the
/// published SHA-256, extract `ixr` and swap it in for the running binary.
fn install_release(owner: &str, repo: &str, release: &Release, version: &semver::Version) -> Result<()> {
    let target = self_update::get_target();
    let (archive, sum) = select_assets(release, target)?;
    // The public download URL (the API's asset URL needs an `Accept:
    // application/octet-stream` header `Download` can't be given from here).
    let url = |name: &str| format!("https://github.com/{owner}/{repo}/releases/download/v{version}/{name}");

    let mut sum_text = Vec::new();
    self_update::Download::from_url(&url(&sum.name))
        .download_to(&mut sum_text)
        .with_context(|| format!("downloading {}", sum.name))?;
    let expected = parse_sha256_file(&String::from_utf8_lossy(&sum_text), &archive.name)?;

    let tmp = self_update::TempDir::new()?;
    let archive_path = tmp.path().join(&archive.name);
    self_update::Download::from_url(&url(&archive.name))
        .show_progress(!output::is_json())
        .download_to(std::fs::File::create(&archive_path)?)
        .with_context(|| format!("downloading {}", archive.name))?;

    let mut hasher = Sha256::new();
    let mut f = std::fs::File::open(&archive_path)?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    verify_sha256(&hasher.finalize(), &expected, &archive.name)?;

    let bin = format!("ixr{}", std::env::consts::EXE_SUFFIX);
    self_update::Extract::from_source(&archive_path)
        .extract_file(tmp.path(), &bin)
        .with_context(|| format!("extracting {bin} from {}", archive.name))?;
    self_update::self_replace::self_replace(tmp.path().join(&bin)).context("replacing the running binary")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A release as `ReleaseList` builds it from the GitHub API; asset order is
    /// deliberately checksum-first, the order a substring match got wrong.
    fn release(names: &[&str]) -> Release {
        Release {
            name: "v0.3.2".into(),
            version: "0.3.2".into(),
            assets: names
                .iter()
                .map(|n| ReleaseAsset { name: n.to_string(), download_url: format!("https://api/{n}") })
                .collect(),
            ..Default::default()
        }
    }

    const ASSETS: &[&str] = &[
        "ixr-x86_64-unknown-linux-gnu.tar.gz.sha256",
        "ixr-x86_64-unknown-linux-gnu.tar.gz",
        "ixr-aarch64-unknown-linux-gnu.tar.gz.sha256",
        "ixr-aarch64-unknown-linux-gnu.tar.gz",
        "ixr-i686-unknown-linux-musl.tar.gz",
        "ixr-i686-unknown-linux-musl.tar.gz.sha256",
        "ixr-x86_64-pc-windows-msvc.zip.sha256",
        "ixr-x86_64-pc-windows-msvc.zip",
        "ixr-aarch64-pc-windows-msvc.zip",
        "ixr-aarch64-pc-windows-msvc.zip.sha256",
    ];

    #[test]
    fn assets_are_selected_by_exact_name() {
        let r = release(ASSETS);
        for (target, want) in [
            ("x86_64-unknown-linux-gnu", "ixr-x86_64-unknown-linux-gnu.tar.gz"),
            ("aarch64-unknown-linux-gnu", "ixr-aarch64-unknown-linux-gnu.tar.gz"),
            ("i686-unknown-linux-musl", "ixr-i686-unknown-linux-musl.tar.gz"),
            ("x86_64-pc-windows-msvc", "ixr-x86_64-pc-windows-msvc.zip"),
            ("aarch64-pc-windows-msvc", "ixr-aarch64-pc-windows-msvc.zip"),
        ] {
            let (a, s) = select_assets(&r, target).unwrap();
            assert_eq!(a.name, want);
            assert_eq!(s.name, format!("{want}.sha256"));
        }
    }

    #[test]
    fn missing_archive_or_checksum_is_refused() {
        let r = release(ASSETS);
        let e = select_assets(&r, "x86_64-unknown-freebsd").unwrap_err();
        assert!(e.to_string().contains("no build for this platform"), "{e}");
        // An archive without its checksum (or the reverse) is not installable.
        let r = release(&["ixr-x86_64-unknown-linux-gnu.tar.gz"]);
        let e = select_assets(&r, "x86_64-unknown-linux-gnu").unwrap_err();
        assert!(e.to_string().contains("no checksum"), "{e}");
        let r = release(&["ixr-x86_64-unknown-linux-gnu.tar.gz.sha256"]);
        assert!(select_assets(&r, "x86_64-unknown-linux-gnu").is_err());
    }

    #[test]
    fn checksum_files_parse_and_compare() {
        let name = "ixr-x86_64-unknown-linux-gnu.tar.gz";
        let digest: [u8; 32] = Sha256::digest(b"archive bytes").into();
        let hexd = hex::encode(digest);
        // sha256sum (Windows step) and `shasum -a 256` (Unix step) formats.
        for text in [format!("{hexd}  {name}\n"), format!("{hexd} *{name}\n"), format!("{hexd}\n")] {
            let want = parse_sha256_file(&text, name).unwrap();
            assert_eq!(want, digest);
            verify_sha256(&digest, &want, name).unwrap();
            let other: [u8; 32] = Sha256::digest(b"tampered").into();
            let e = verify_sha256(&other, &want, name).unwrap_err();
            assert!(e.to_string().contains("checksum mismatch"), "{e}");
        }
        assert!(parse_sha256_file(&format!("{hexd}  ixr-other.tar.gz\n"), name).is_err());
        assert!(parse_sha256_file("", name).is_err());
        assert!(parse_sha256_file(&format!("{}  {name}", &hexd[..63]), name).is_err());
        assert!(parse_sha256_file(&format!("zz{}  {name}", &hexd[2..]), name).is_err());
    }
}

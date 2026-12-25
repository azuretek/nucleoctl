//! `nucleoctl self-update`: move nucleoctl itself to another release, checked against the release's SHA256SUMS.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use serde::Deserialize;

/// The repository nucleoctl's own releases are published in.
pub const REPO: &str = "azuretek/nucleoctl";
/// This build's version: the release it was published as, stamped in by CI, or the crate's version for a local build.
pub const VERSION: &str = match option_env!("NUCLEOCTL_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
const SUMS: &str = "SHA256SUMS";

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

use crate::release::Channel;

/// The channel `self-update` last followed, kept in nucleoctl's state folder.
pub fn saved_channel(root: &Path) -> Option<Channel> {
    Channel::parse(std::fs::read_to_string(root.join("self-update-channel")).ok()?.trim())
}

pub fn save_channel(root: &Path, channel: Channel) -> anyhow::Result<()> {
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    std::fs::write(root.join("self-update-channel"), format!("{channel}\n")).context("saving the self-update channel")
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// What a self-update would do.
#[derive(Debug)]
pub struct Plan {
    pub from: String,
    pub to: String,
    pub asset: String,
    binary_url: String,
    sums_url: String,
    pub path: PathBuf,
}

/// The release asset for a platform, named as CI publishes it.
pub fn asset_name(os: &str, arch: &str) -> anyhow::Result<String> {
    let target = match (os, arch) {
        ("linux", "x86_64" | "aarch64") => format!("{arch}-unknown-linux-musl"),
        ("macos", "x86_64" | "aarch64") => format!("{arch}-apple-darwin"),
        ("windows", "x86_64" | "aarch64") => format!("{arch}-pc-windows-msvc"),
        _ => bail!("nucleoctl publishes no build for {arch} {os}"),
    };
    Ok(format!("nucleoctl-{target}{}", if os == "windows" { ".exe" } else { "" }))
}

fn get(url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
    let mut request = ureq::get(url).header("User-Agent", concat!("nucleoctl/", env!("CARGO_PKG_VERSION")));
    // Optional: lifts GitHub's anonymous limit of 60 requests an hour, which shared addresses can hit.
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    request
}

fn releases() -> anyhow::Result<Vec<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=100");
    get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut r| r.body_mut().read_json())
        .with_context(|| format!("reading the releases of {REPO}"))
}

/// The release to move to: the one `version` names, with or without its `v`, or the newest published.
fn choose<'a>(releases: &'a [Release], version: Option<&str>, channel: Channel) -> anyhow::Result<&'a Release> {
    let mut published = releases.iter().filter(|r| !r.draft);
    match version {
        Some(v) => {
            let tag = format!("v{}", v.trim_start_matches('v'));
            published.find(|r| r.tag_name == tag).ok_or_else(|| anyhow!("{REPO} has no published release {tag}"))
        }
        None => published.find(|r| channel.takes(r.prerelease)).ok_or_else(|| anyhow!("{}", channel.none_in(REPO))),
    }
}

fn plan_from(
    releases: &[Release],
    version: Option<&str>,
    channel: Channel,
    asset: &str,
    path: PathBuf,
) -> anyhow::Result<Plan> {
    let release = choose(releases, version, channel)?;
    let url = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.clone())
            .ok_or_else(|| anyhow!("release {} has no {name}", release.tag_name))
    };
    Ok(Plan {
        from: VERSION.to_string(),
        to: release.tag_name.trim_start_matches('v').to_string(),
        asset: asset.to_string(),
        binary_url: url(asset)?,
        sums_url: url(SUMS)?,
        path,
    })
}

/// Reads the releases and works out what a self-update to `version`, or the newest release, would do.
pub fn plan(version: Option<&str>, channel: Channel) -> anyhow::Result<Plan> {
    let asset = asset_name(std::env::consts::OS, std::env::consts::ARCH)?;
    let path = std::env::current_exe().context("finding nucleoctl's own path")?;
    refuse_package_managed(&std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()))?;
    plan_from(&releases()?, version, channel, &asset, path)
}

/// A nucleoctl that Homebrew installed is Homebrew's to update: replacing it in place would leave the Cellar
/// recording a version it no longer holds, and the next `brew upgrade` would put the old one back.
fn refuse_package_managed(path: &Path) -> anyhow::Result<()> {
    let parts: Vec<String> = path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if let Some(at) = parts.iter().position(|part| part == "Cellar") {
        let formula = parts.get(at + 1).map_or("nucleoctl", String::as_str);
        bail!("nucleoctl was installed with Homebrew; update it with: brew upgrade {formula}");
    }
    Ok(())
}

pub fn render(plan: &Plan) -> Vec<String> {
    vec![
        format!("Download {} from release {} (this is {})", plan.asset, plan.to, plan.from),
        format!("Check it against the release's {SUMS}; a mismatch changes nothing"),
        format!("Replace {} with it, then check the new binary runs", plan.path.display()),
    ]
}

/// The checksum `SHA256SUMS` lists for `name`, as lowercase hex.
fn listed_sum(sums: &str, name: &str) -> anyhow::Result<String> {
    sums.lines()
        .find_map(|line| {
            let (sum, file) = line.split_once(char::is_whitespace)?;
            (file.trim().trim_start_matches('*') == name).then(|| sum.to_ascii_lowercase())
        })
        .filter(|sum| sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("{SUMS} lists no checksum for {name}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Puts `bytes` in place of the binary at `path`, only once they match `expected`. The new file is written beside
/// the old one and renamed over it, so the binary at `path` is always whole.
fn replace(path: &Path, bytes: &[u8], expected: &str) -> anyhow::Result<()> {
    let actual = sha256_hex(bytes);
    if actual != expected {
        bail!("the download's SHA-256 is {actual}, but {SUMS} lists {expected}; nothing was changed");
    }
    let new = path.with_extension("new");
    std::fs::write(&new, bytes).with_context(|| format!("writing {}", new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    // Windows will not replace a running program, but will rename it out of the way.
    #[cfg(windows)]
    {
        let old = path.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(path, &old).with_context(|| format!("moving {} aside", path.display()))?;
    }
    std::fs::rename(&new, path).with_context(|| format!("replacing {}", path.display()))
}

fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    get(url)
        .call()
        .and_then(|mut r| r.body_mut().with_config().limit(256 * 1024 * 1024).read_to_vec())
        .with_context(|| format!("downloading {url}"))
}

/// Downloads, checks and installs the plan's binary, then runs it once.
pub fn apply(plan: &Plan, say: &mut dyn FnMut(&str)) -> anyhow::Result<()> {
    say(&format!("Downloading {} from {}", plan.asset, plan.to));
    let binary = download(&plan.binary_url)?;
    let sums = String::from_utf8(download(&plan.sums_url)?).context("reading SHA256SUMS")?;
    let expected = listed_sum(&sums, &plan.asset)?;
    say(&format!("Checked against {SUMS}; replacing {}", plan.path.display()));
    replace(&plan.path, &binary, &expected)?;
    let out = std::process::Command::new(&plan.path).arg("--version").output();
    match out {
        Ok(out) if out.status.success() => {
            say(&format!("Now running: {}", String::from_utf8_lossy(&out.stdout).trim()));
            Ok(())
        }
        Ok(out) => bail!("the new binary exited {} when asked its version", out.status),
        Err(err) => Err(err).context("running the new binary"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_homebrew_install_is_left_to_homebrew() {
        let err = refuse_package_managed(Path::new("/opt/homebrew/Cellar/nucleoctl-dev/0.1.0-dev.51/bin/nucleoctl"))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "nucleoctl was installed with Homebrew; update it with: brew upgrade nucleoctl-dev");
        assert!(refuse_package_managed(Path::new("/usr/local/Cellar/nucleoctl/1.0.0/bin/nucleoctl")).is_err());
        assert!(refuse_package_managed(Path::new("/opt/tools/bin/nucleoctl")).is_ok());
    }

    fn release(tag: &str, draft: bool, assets: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            draft,
            prerelease: true,
            assets: assets
                .iter()
                .map(|n| Asset { name: n.to_string(), browser_download_url: format!("https://example.test/{tag}/{n}") })
                .collect(),
        }
    }

    #[test]
    fn names_the_asset_ci_publishes_for_each_platform() {
        assert_eq!(asset_name("linux", "x86_64").unwrap(), "nucleoctl-x86_64-unknown-linux-musl");
        assert_eq!(asset_name("linux", "aarch64").unwrap(), "nucleoctl-aarch64-unknown-linux-musl");
        assert_eq!(asset_name("macos", "aarch64").unwrap(), "nucleoctl-aarch64-apple-darwin");
        assert_eq!(asset_name("macos", "x86_64").unwrap(), "nucleoctl-x86_64-apple-darwin");
        assert_eq!(asset_name("windows", "x86_64").unwrap(), "nucleoctl-x86_64-pc-windows-msvc.exe");
        assert_eq!(asset_name("windows", "aarch64").unwrap(), "nucleoctl-aarch64-pc-windows-msvc.exe");
        assert!(asset_name("freebsd", "x86_64").is_err());
    }

    #[test]
    fn chooses_the_newest_published_release_or_the_one_named() {
        let asset = "nucleoctl-x86_64-unknown-linux-musl";
        let releases = [
            release("v0.1.0-dev.20", true, &[asset, SUMS]),
            release("v0.1.0-dev.19", false, &[asset, SUMS]),
            release("v0.1.0-dev.18", false, &[asset]),
        ];
        let plan = plan_from(&releases, None, Channel::Dev, asset, "/bin/nucleoctl".into()).unwrap();
        assert_eq!(plan.to, "0.1.0-dev.19", "a draft is not published");
        assert_eq!(plan.binary_url, format!("https://example.test/v0.1.0-dev.19/{asset}"));
        assert_eq!(plan.sums_url, "https://example.test/v0.1.0-dev.19/SHA256SUMS");
        assert_eq!(
            plan_from(&releases, Some("0.1.0-dev.19"), Channel::Dev, asset, "/x".into()).unwrap().to,
            "0.1.0-dev.19"
        );
        let err =
            plan_from(&releases, Some("v0.1.0-dev.18"), Channel::Dev, asset, "/x".into()).unwrap_err().to_string();
        assert!(err.contains("has no SHA256SUMS"), "{err}");
        assert!(plan_from(&releases, Some("v9"), Channel::Dev, asset, "/x".into()).is_err());
    }

    #[test]
    fn stable_refuses_while_every_release_is_a_pre_release_and_the_channel_is_kept() {
        let asset = "nucleoctl-x86_64-unknown-linux-musl";
        let releases = [release("v0.1.0-dev.19", false, &[asset, SUMS])];
        let err = plan_from(&releases, None, Channel::Stable, asset, "/x".into()).unwrap_err().to_string();
        assert_eq!(err, "no stable release of azuretek/nucleoctl yet; pass --channel dev for the newest dev build");
        assert_eq!(plan_from(&releases, None, Channel::Dev, asset, "/x".into()).unwrap().to, "0.1.0-dev.19");
        let dir = std::env::temp_dir().join(format!("nucleoctl-channel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(saved_channel(&dir), None);
        save_channel(&dir, Channel::Dev).unwrap();
        assert_eq!(saved_channel(&dir), Some(Channel::Dev));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_a_checksum_from_sha256sums() {
        let sum = "a".repeat(64);
        let sums = format!("{}  nucleoctl-other\n{sum}  nucleoctl-x86_64-unknown-linux-musl\n", "b".repeat(64));
        assert_eq!(listed_sum(&sums, "nucleoctl-x86_64-unknown-linux-musl").unwrap(), sum);
        assert!(listed_sum(&sums, "nucleoctl-missing").is_err());
        assert!(listed_sum("short  nucleoctl-x\n", "nucleoctl-x").is_err());
    }

    #[test]
    fn replaces_the_binary_only_when_the_checksum_matches() {
        let dir = std::env::temp_dir().join(format!("nucleoctl-self-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nucleoctl");
        std::fs::write(&path, b"old").unwrap();
        let err = replace(&path, b"tampered", &sha256_hex(b"new")).unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        replace(&path, b"new", &sha256_hex(b"new")).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!path.with_extension("new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hashes_as_sha256sum_does() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}

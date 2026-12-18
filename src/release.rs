//! Finding the gateway image a Núcleo release ships, from the release itself.

use anyhow::{Context, bail};
use serde::Deserialize;

/// The repository whose releases name the gateway images.
pub const DEFAULT_RELEASES_REPO: &str = "azuretek/nucleo";
/// The image repository a version number is resolved against when the release cannot be read.
pub const DEFAULT_IMAGE_REPO: &str = "ghcr.io/azuretek/nucleo-gateway";

/// The label on a gateway container naming the channel its updates follow.
pub const LABEL_CHANNEL: &str = "nucleoctl.channel";

/// Which releases an install follows: tested ones, or the newest builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Channel {
    /// The newest full release.
    #[default]
    Stable,
    /// The newest release of any kind, pre-releases included.
    Dev,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Dev => "dev",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "stable" => Some(Channel::Stable),
            "dev" => Some(Channel::Dev),
            _ => None,
        }
    }

    /// Whether a release belongs to this channel.
    pub fn takes(self, prerelease: bool) -> bool {
        self == Channel::Dev || !prerelease
    }

    /// The refusal when a channel has nothing to offer.
    pub fn none_in(self, repo: &str) -> String {
        match self {
            Channel::Stable => format!("no stable release of {repo} yet; pass --channel dev for the newest dev build"),
            Channel::Dev => format!("{repo} has no published release"),
        }
    }
}

impl std::fmt::Display for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    body: Option<String>,
}

/// The image of the newest published release of `repo` on `channel`, read from the `Image:` line its notes carry.
pub fn newest_image(repo: &str, channel: Channel) -> anyhow::Result<String> {
    // A full page, so a stable release behind many dev builds is still found.
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=100");
    let mut request = ureq::get(&url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", concat!("nucleoctl/", env!("CARGO_PKG_VERSION")));
    // Optional: lifts GitHub's anonymous limit of 60 requests an hour, which shared addresses can hit.
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let releases: Vec<Release> = request
        .call()
        .with_context(|| format!("reading the releases of {repo}"))?
        .body_mut()
        .read_json()
        .with_context(|| format!("reading the releases of {repo}"))?;
    newest_image_in(&releases, channel, repo)
}

fn newest_image_in(releases: &[Release], channel: Channel, repo: &str) -> anyhow::Result<String> {
    let Some(release) = releases.iter().find(|r| !r.draft && channel.takes(r.prerelease)) else {
        bail!("{}", channel.none_in(repo))
    };
    match release.body.as_deref().and_then(image_in_notes) {
        Some(image) => Ok(image),
        None => bail!("release {} names no image in its notes", release.tag_name),
    }
}

/// The first `registry/.../nucleo-gateway:tag` reference in release notes, which carry it as
/// `Image: \`ghcr.io/owner/nucleo-gateway:0.0.1-dev.137\``.
fn image_in_notes(notes: &str) -> Option<String> {
    notes.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Image:")?.trim();
        let image = rest.trim_matches('`').trim();
        (crate::runtime::is_gateway_image(image) && image.contains(':')).then(|| image.to_string())
    })
}

/// The image for an explicit version, against the given image repository.
pub fn image_for_version(image_repo: &str, version: &str) -> String {
    format!("{image_repo}:{}", version.trim_start_matches('v'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, body: &str) -> Release {
        Release { tag_name: tag.into(), draft, prerelease: false, body: Some(body.into()) }
    }

    fn dev(tag: &str, body: &str) -> Release {
        Release { prerelease: true, ..release(tag, false, body) }
    }

    #[test]
    fn each_channel_takes_its_newest_release_and_stable_refuses_with_none() {
        let releases = [
            dev("v0.0.2-dev.3", "Image: `ghcr.io/example/nucleo-gateway:0.0.2-dev.3`"),
            release("v0.0.1", false, "Image: `ghcr.io/example/nucleo-gateway:0.0.1`"),
            dev("v0.0.1-dev.9", "Image: `ghcr.io/example/nucleo-gateway:0.0.1-dev.9`"),
        ];
        assert_eq!(
            newest_image_in(&releases, Channel::Dev, "o/r").unwrap(),
            "ghcr.io/example/nucleo-gateway:0.0.2-dev.3"
        );
        assert_eq!(newest_image_in(&releases, Channel::Stable, "o/r").unwrap(), "ghcr.io/example/nucleo-gateway:0.0.1");
        let only_dev = [dev("v0.0.2-dev.3", "Image: `ghcr.io/example/nucleo-gateway:0.0.2-dev.3`")];
        let err = newest_image_in(&only_dev, Channel::Stable, "o/r").unwrap_err().to_string();
        assert_eq!(err, "no stable release of o/r yet; pass --channel dev for the newest dev build");
        assert_eq!(Channel::parse("dev"), Some(Channel::Dev));
        assert_eq!(Channel::parse("nightly"), None);
        assert_eq!(Channel::default().to_string(), "stable");
    }

    #[test]
    fn reads_the_image_from_the_newest_published_release() {
        let releases = [
            release("v0.0.1-dev.9.abc", true, "Image: `ghcr.io/example/nucleo-gateway:0.0.1-dev.9`"),
            release("v0.0.1-dev.8.def", false, "Notes.\n\nImage: `ghcr.io/example/nucleo-gateway:0.0.1-dev.8`\nMore."),
            release("v0.0.1-dev.7.123", false, "Image: `ghcr.io/example/nucleo-gateway:0.0.1-dev.7`"),
        ];
        assert_eq!(
            newest_image_in(&releases, Channel::Stable, "o/r").unwrap(),
            "ghcr.io/example/nucleo-gateway:0.0.1-dev.8"
        );
    }

    #[test]
    fn a_release_without_an_image_line_is_an_error_not_a_guess() {
        let err =
            newest_image_in(&[release("v1", false, "no image here")], Channel::Stable, "o/r").unwrap_err().to_string();
        assert!(err.contains("names no image"), "{err}");
        let err = newest_image_in(&[], Channel::Dev, "o/r").unwrap_err().to_string();
        assert!(err.contains("no published release"), "{err}");
    }

    #[test]
    fn an_image_line_must_name_the_gateway_with_a_tag() {
        assert_eq!(image_in_notes("Image: `ghcr.io/example/other:1`"), None);
        assert_eq!(image_in_notes("Image: `ghcr.io/example/nucleo-gateway`"), None);
    }

    #[test]
    fn an_explicit_version_maps_to_its_image_with_or_without_a_v() {
        assert_eq!(
            image_for_version("ghcr.io/example/nucleo-gateway", "v1.2.3"),
            "ghcr.io/example/nucleo-gateway:1.2.3"
        );
        assert_eq!(
            image_for_version("ghcr.io/example/nucleo-gateway", "1.2.3"),
            "ghcr.io/example/nucleo-gateway:1.2.3"
        );
    }
}

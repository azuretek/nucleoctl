//! `nucleoctl update --build`: build a local gateway image on a Núcleo release.
//!
//! An install that adds its own tools to the gateway keeps a Dockerfile whose `FROM` names a Núcleo release. The
//! built image inherits that release's version label, so it is tagged `nucleo-gateway:<release>-local` from the
//! label rather than from anything the caller has to keep in step with the Dockerfile.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};

use crate::runtime::Runtime;
use crate::update::IMAGE_VERSION;

/// The repository a locally built gateway image is tagged into.
pub const LOCAL_REPO: &str = "nucleo-gateway";
/// The build argument a Dockerfile declares to be given the release image it builds on.
pub const NUCLEO_IMAGE_ARG: &str = "NUCLEO_IMAGE";

/// Whether `dir`'s Dockerfile declares `ARG name`, with or without a default.
pub fn declares_arg(dir: &Path, name: &str) -> anyhow::Result<bool> {
    let path = dir.join("Dockerfile");
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next().is_some_and(|w| w.eq_ignore_ascii_case("ARG"))
            && words.next().is_some_and(|arg| arg.split('=').next() == Some(name))
    }))
}

/// Reads `NAME=value` build arguments. The value may be empty or contain `=`; the name may not be empty.
pub fn parse_args(args: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    args.iter()
        .map(|arg| match arg.split_once('=') {
            Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
            _ => bail!("--build-arg takes NAME=value, not {arg:?}"),
        })
        .collect()
}

/// The build context: every file under `dir`, as a tar. A `.dockerignore` is refused rather than half honoured, so
/// the context is never different from what the folder's owner expects.
pub fn context(dir: &Path) -> anyhow::Result<Vec<u8>> {
    if !dir.join("Dockerfile").is_file() {
        bail!("{} has no Dockerfile", dir.display());
    }
    if dir.join(".dockerignore").exists() {
        bail!(
            "{} has a .dockerignore, which nucleoctl does not read yet; build the image with docker build and pass \
             it to --image instead",
            dir.display()
        );
    }
    let mut tar = tar::Builder::new(Vec::new());
    tar.follow_symlinks(false);
    tar.append_dir_all(".", dir).with_context(|| format!("reading {}", dir.display()))?;
    tar.into_inner().context("packing the build context")
}

/// The tag for an image built on `release`.
pub fn local_tag(release: &str) -> String {
    format!("{LOCAL_REPO}:{release}-local")
}

/// Builds `dir`'s Dockerfile, tags the image by the release it is built on, and returns the tag. Changes no
/// container; a failed build leaves nothing tagged.
pub async fn build<R: Runtime>(
    runtime: &R,
    dir: &Path,
    args: &BTreeMap<String, String>,
    progress: &mut dyn FnMut(&str),
) -> anyhow::Result<String> {
    let context = context(dir)?;
    let id = runtime.build(context, args, progress).await.with_context(|| format!("building {}", dir.display()))?;
    let image = runtime.local_image(&id).await?.with_context(|| format!("the image just built, {id}, is gone"))?;
    let release = image.labels.get(IMAGE_VERSION).map(String::as_str).unwrap_or_default();
    if release.is_empty() {
        bail!(
            "the image built from {} has no {IMAGE_VERSION} label, so it is not built on a Núcleo release; its FROM \
             must name a nucleo-gateway image",
            dir.display()
        );
    }
    if release.len() > 120 || !release.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        bail!("the image built from {} names its release {release:?}, which cannot be part of a tag", dir.display());
    }
    let tag = local_tag(release);
    runtime.tag(&id, &tag).await?;
    Ok(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under the system's temporary folder, removed when dropped.
    struct Folder(std::path::PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nucleoctl-build-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_build_arguments_and_refuses_one_without_a_name() {
        let args = parse_args(&["BASE=example/gateway:1".into(), "EMPTY=".into(), "EQ=a=b".into()]).unwrap();
        assert_eq!(args["BASE"], "example/gateway:1");
        assert_eq!(args["EMPTY"], "");
        assert_eq!(args["EQ"], "a=b");
        assert!(parse_args(&["NOVALUE".into()]).is_err());
        assert!(parse_args(&["=value".into()]).is_err());
    }

    #[test]
    fn packs_every_file_in_the_folder() {
        let folder = Folder::new("packs");
        std::fs::write(folder.0.join("Dockerfile"), "FROM example\n").unwrap();
        std::fs::create_dir(folder.0.join("tools")).unwrap();
        std::fs::write(folder.0.join("tools/list.txt"), "jq\n").unwrap();
        let tar = context(&folder.0).unwrap();
        let mut names: Vec<String> = tar::Archive::new(tar.as_slice())
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().trim_start_matches("./").to_string())
            .filter(|n| !n.is_empty() && !n.ends_with('/'))
            .collect();
        names.sort();
        assert_eq!(names, ["Dockerfile", "tools", "tools/list.txt"]);
    }

    #[test]
    fn finds_an_arg_the_dockerfile_declares() {
        let folder = Folder::new("declares");
        std::fs::write(folder.0.join("Dockerfile"), "# NUCLEO_IMAGE in a comment\nARG NUCLEO_IMAGE=ghcr.io/example/nucleo-gateway:1\narg OTHER\nFROM ${NUCLEO_IMAGE}\n").unwrap();
        assert!(declares_arg(&folder.0, "NUCLEO_IMAGE").unwrap());
        assert!(declares_arg(&folder.0, "OTHER").unwrap());
        assert!(!declares_arg(&folder.0, "NUCLEO").unwrap());
        assert!(!declares_arg(&folder.0, "BASE").unwrap());
    }

    #[test]
    fn refuses_a_folder_without_a_dockerfile_or_with_a_dockerignore() {
        let folder = Folder::new("refuses");
        assert!(context(&folder.0).unwrap_err().to_string().contains("no Dockerfile"));
        std::fs::write(folder.0.join("Dockerfile"), "FROM example\n").unwrap();
        std::fs::write(folder.0.join(".dockerignore"), "secrets\n").unwrap();
        assert!(context(&folder.0).unwrap_err().to_string().contains(".dockerignore"));
    }
}

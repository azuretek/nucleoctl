//! `nucleoctl secret`: the gateway's own secret store, reached through its CLI inside the container.
//!
//! A value in the store is write-only and the gateway picks it up without a restart, where a value in the
//! container's environment can be read by anyone who can run `docker inspect`. Values reach the store only on the
//! command's standard input, never in its arguments or environment, and nucleoctl never prints one.

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::install::cli;
use crate::runtime::{RunOutput, Runtime};

/// A store entry: its name and kind. The store's listing carries no value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub kind: String,
}

/// The kinds the store keeps: a write-only credential, or a readable setting.
pub const KINDS: [&str; 2] = ["secret", "env"];

/// A store name, as the store accepts them: a capital letter, then capitals, digits and underscores.
pub fn check_name(name: &str) -> anyhow::Result<()> {
    let b = name.as_bytes();
    let valid = (1..=128).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_');
    if !valid {
        bail!("{name:?} is not a secret name; names are a capital letter, then capitals, digits and underscores");
    }
    Ok(())
}

fn store(args: &[&str]) -> Vec<String> {
    cli(&[&["secrets", "store"], args].concat())
}

/// A store command's failure, from its own message; the store never echoes a value.
fn ok(run: RunOutput, what: &str) -> anyhow::Result<RunOutput> {
    if run.code != 0 {
        let said = if run.stderr.trim().is_empty() { run.stdout.trim() } else { run.stderr.trim() };
        bail!("{what} failed (exit {}): {said}", run.code);
    }
    Ok(run)
}

pub async fn list<R: Runtime>(runtime: &R, container: &str) -> anyhow::Result<Vec<Entry>> {
    let run = ok(runtime.exec(container, &store(&["list", "--json"]), &[]).await?, "listing the secret store")?;
    serde_json::from_str(run.stdout.trim()).context("reading the secret store's listing")
}

/// Stores one value under `name`, handed to the store on standard input.
pub async fn set<R: Runtime>(runtime: &R, container: &str, name: &str, kind: &str, value: &[u8]) -> anyhow::Result<()> {
    check_name(name)?;
    if value.is_empty() && kind == "secret" {
        bail!("the value for {name} is empty; the store keeps no empty secret");
    }
    let command = store(&["set", name, "--kind", kind, "--value-file", "-"]);
    ok(runtime.exec_input(container, &command, value).await?, &format!("storing {name}")).map(|_| ())
}

/// Writes one value through the gateway's secret provider `provider` as `id` with its `secrets put`, the value on
/// standard input. The gateway writes it where a reference `{ provider, id }` reads it: the store, or a vault
/// through the provider's plugin.
pub async fn put<R: Runtime>(
    runtime: &R,
    container: &str,
    provider: &str,
    id: &str,
    value: &[u8],
) -> anyhow::Result<()> {
    if value.is_empty() {
        bail!("the value for {id} is empty; a secret provider keeps no empty secret");
    }
    let command = cli(&["secrets", "put", "--provider", provider, id]);
    ok(runtime.exec_input(container, &command, value).await?, &format!("writing {id} through {provider}")).map(|_| ())
}

/// Whether the gateway's CLI has `secrets put`. An older one answers `secrets put --help` with the help of
/// `secrets` itself, so its usage line is what tells them apart.
pub async fn can_put<R: Runtime>(runtime: &R, container: &str) -> anyhow::Result<bool> {
    let run = runtime.exec(container, &cli(&["secrets", "put", "--help"]), &[]).await?;
    Ok(has_put(&run))
}

fn has_put(run: &RunOutput) -> bool {
    run.code == 0 && run.stdout.contains("secrets put") && run.stdout.contains("--provider")
}

/// Imports dotenv lines, handed to the store on standard input. Without a kind, each entry keeps its kind, and a
/// new one is a secret when its name ends like a credential's (`_API_KEY`, `_TOKEN`, ...).
pub async fn import<R: Runtime>(runtime: &R, container: &str, text: &[u8], kind: Option<&str>) -> anyhow::Result<()> {
    let mut args = vec!["import", "--yes"];
    if let Some(kind) = kind {
        args.extend(["--kind", kind]);
    }
    ok(runtime.exec_input(container, &store(&args), text).await?, "importing into the secret store").map(|_| ())
}

pub async fn remove<R: Runtime>(runtime: &R, container: &str, names: &[String]) -> anyhow::Result<()> {
    for name in names {
        check_name(name)?;
    }
    let mut args = vec!["rm"];
    args.extend(names.iter().map(String::as_str));
    args.push("--yes");
    ok(runtime.exec(container, &store(&args), &[]).await?, "removing from the secret store").map(|_| ())
}

/// The names a dotenv text sets, for a plan; a value is never kept. Quoted values over several lines are skipped
/// whole, the way the store reads them.
pub fn names_in(text: &str) -> Vec<String> {
    let mut names = vec![];
    let mut open: Option<char> = None;
    for line in text.lines() {
        if let Some(quote) = open {
            if line.trim_end().ends_with(quote) {
                open = None;
            }
            continue;
        }
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.split_once('=') {
            names.push(name.trim().to_string());
            let value = value.trim();
            if let Some(quote) = value.chars().next().filter(|c| *c == '"' || *c == '\'')
                && (value.len() == 1 || !value.ends_with(quote))
            {
                open = Some(quote);
            }
        }
    }
    names
}

pub fn render(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return "The secret store is empty.\n".into();
    }
    entries.iter().map(|e| format!("{:<6} {}\n", e.kind, e.name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_a_gateway_with_secrets_put_from_one_without() {
        let run = |code, stdout: &str| RunOutput { code, stdout: stdout.into(), stderr: String::new() };
        assert!(has_put(&run(
            0,
            "Usage: openclaw secrets put [options] <ID>\n\nOptions:\n  --provider <alias>  Provider alias\n"
        )));
        // An older CLI shows the help of secrets itself for an unknown subcommand, and exits 0.
        assert!(!has_put(&run(0, "Usage: openclaw secrets [options] [command]\n\nCommands:\n  store\n  reload\n")));
        assert!(!has_put(&run(1, "error: unknown command 'put'\n")));
    }

    #[test]
    fn accepts_the_names_the_store_accepts() {
        for name in ["A", "OPENAI_API_KEY", "X1_2"] {
            check_name(name).unwrap();
        }
        for name in ["", "lower", "1ABC", "A-B", "A B", &"A".repeat(129)] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn finds_the_names_a_dotenv_text_sets_without_keeping_a_value() {
        let text =
            "# keys\nAPI_TOKEN=hunter2\nexport LOG_LEVEL=debug\nPEM=\"-----BEGIN\nhunter3\n-----END\"\nAFTER='x'\n";
        assert_eq!(names_in(text), ["API_TOKEN", "LOG_LEVEL", "PEM", "AFTER"]);
    }
}

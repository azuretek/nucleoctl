//! Running one program on another machine over ssh, for `nucleoctl cuate`.
//!
//! The program and its arguments are quoted for the remote shell one by one, so an argument is passed as it is and
//! never read as shell syntax. The command runs in the remote user's login shell, so it finds what that user's
//! profile puts on PATH (Homebrew's `node` and `pnpm` on a Mac), as it would in a terminal there. A value that must
//! stay secret never goes into an argument: it travels on standard input or output only.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::cuate::Remote;
use crate::runtime::RunOutput;

/// The machine `ssh` reaches by this destination, as `ssh` itself names it: `user@host`, a host, or a `Host` entry
/// in the ssh config.
pub struct Ssh {
    host: String,
}

impl Ssh {
    pub fn new(host: &str) -> anyhow::Result<Self> {
        if host.is_empty() || host.starts_with('-') || host.chars().any(char::is_whitespace) {
            bail!("{host:?} is not an ssh destination");
        }
        Ok(Ssh { host: host.to_string() })
    }
}

impl Remote for Ssh {
    fn host(&self) -> &str {
        &self.host
    }

    fn run(&self, argv: &[String], input: Option<&[u8]>, timeout: Duration) -> anyhow::Result<RunOutput> {
        let line = argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
        // The login shell reads the user's profile, so the PATH is the one a terminal on that machine has.
        let remote = format!("exec \"$SHELL\" -lc {}", quote_word(&line));
        let mut child = Command::new("ssh")
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-T", "--", &self.host, &remote])
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            let bytes = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
        let mut out = child.stdout.take().context("reading ssh's output")?;
        let mut err = child.stderr.take().context("reading ssh's errors")?;
        let out = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = out.read_to_end(&mut b);
            b
        });
        let err = std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = err.read_to_end(&mut b);
            b
        });
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().context("waiting for ssh")? {
                break status;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "{} on {} did not finish within {} seconds, so it was stopped",
                    argv.first().map(String::as_str).unwrap_or("the command"),
                    self.host,
                    timeout.as_secs()
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let stdout = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
        let stderr = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
        let code = status.code().map(i64::from).unwrap_or(-1);
        if code == 255 {
            bail!("ssh could not reach {}: {}", self.host, stderr.trim());
        }
        Ok(RunOutput { code, stdout, stderr })
    }
}

/// One argument for a POSIX or zsh command line. A leading `~/` stays the remote user's home, which the remote
/// shell expands; everything else is quoted literally.
pub fn quote(arg: &str) -> String {
    match arg.strip_prefix("~/") {
        Some(rest) => format!("\"$HOME\"/{}", quote_word(rest)),
        None if arg == "~" => "\"$HOME\"".into(),
        None => quote_word(arg),
    }
}

fn quote_word(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_every_argument_literally_and_keeps_the_remote_home() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's $HOME; rm -rf /"), "'it'\\''s $HOME; rm -rf /'");
        assert_eq!(quote("~/Library/Application Support/x"), "\"$HOME\"/'Library/Application Support/x'");
        assert_eq!(quote("~"), "\"$HOME\"");
        assert_eq!(quote("a~/b"), "'a~/b'");
    }

    #[test]
    fn refuses_a_destination_ssh_would_read_as_an_option() {
        assert!(Ssh::new("-oProxyCommand=x").is_err());
        assert!(Ssh::new("").is_err());
        assert!(Ssh::new("a b").is_err());
        assert_eq!(Ssh::new("user@mac.example").unwrap().host(), "user@mac.example");
    }
}

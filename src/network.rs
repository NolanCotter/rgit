//! Network commands are deliberate compatibility boundaries in the small
//! hot binary.
//!
//! Keeping gitoxide's transport, checkout, credential, and HTTP machinery in
//! the same executable substantially increases binary size and process startup
//! time, penalizing every local `add`/`commit`. These commands therefore
//! forward verbatim to the system Git client. Credentials never pass through
//! rgit; the child Git process uses its normal credential helpers, askpass
//! programs, SSH configuration, and terminal interaction.
//!
//! This is a compatibility implementation, not a Rust-native network stack.
//! It is explicit rather than hidden because network operations are cold-path
//! operations compared with the local commit hot path.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::process::Command;

const CLONE_USAGE: &str = "usage: rgit clone [<git-clone-options>] <repository> [<directory>]\n\nCompatibility fallback: delegates verbatim to system `git clone`.";
const FETCH_USAGE: &str = "usage: rgit fetch [<git-fetch-options>] [<remote> [<refspec>...]]\n\nCompatibility fallback: delegates verbatim to system `git fetch`.";
const PUSH_USAGE: &str = "usage: rgit push [<git-push-options>] [<remote> [<refspec>...]]\n\nCompatibility fallback: delegates verbatim to system `git push`.";

pub fn clone(args: Vec<OsString>) -> Result<()> {
    if wants_help(&args) {
        println!("{CLONE_USAGE}");
        return Ok(());
    }
    delegated("clone", &args)
}

pub fn fetch(args: Vec<OsString>) -> Result<()> {
    if wants_help(&args) {
        println!("{FETCH_USAGE}");
        return Ok(());
    }
    delegated("fetch", &args)
}

pub fn push(args: Vec<OsString>) -> Result<()> {
    if wants_help(&args) {
        println!("{PUSH_USAGE}");
        return Ok(());
    }
    delegated("push", &args)
}

fn wants_help(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

fn delegated(subcommand: &str, args: &[OsString]) -> Result<()> {
    eprintln!("rgit {subcommand}: compatibility fallback; delegating to system `git {subcommand}`");
    let status = Command::new("git")
        .arg(subcommand)
        .args(args)
        .status()
        .with_context(|| {
            format!("failed to execute system `git {subcommand}` (is `git` on PATH?)")
        })?;
    if status.success() {
        Ok(())
    } else {
        bail!("system `git {subcommand}` fallback failed ({status})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_is_detected_without_delegate() {
        assert!(wants_help(&[OsString::from("--help")]));
        assert!(wants_help(&[OsString::from("-h")]));
        assert!(!wants_help(&[OsString::from("origin")]));
    }
}

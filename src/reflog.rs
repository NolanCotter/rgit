//! `rgit reflog` - show the reference log of HEAD or a branch.
//!
//! Implements `reflog [show] [-n <count>] [<ref>]` with Git's
//! `<short-oid> <ref>@{<n>}: <message>` format and `reflog exists <ref>`
//! (exit status 0/1). `expire` and `delete` are not implemented yet.

use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit reflog [show] [-n <count>] [<ref>] | rgit reflog exists <ref>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Show,
    Exists,
}

struct Options {
    action: Action,
    max: Option<usize>,
    refname: Option<String>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    match options.action {
        Action::Exists => {
            let name = options
                .refname
                .ok_or_else(|| anyhow!("{USAGE}"))?;
            let exists = repo
                .find_reference(name.as_str())
                .ok()
                .and_then(|reference| reference.log_exists().ok())
                .unwrap_or(false);
            std::process::exit(if exists { 0 } else { 1 });
        }
        Action::Show => {
            let name = options.refname.unwrap_or_else(|| "HEAD".to_owned());
            if let Ok(head) = repo.head()
                && head.is_unborn()
                && repo
                    .find_reference(name.as_str())
                    .map(|r| r.name().as_bstr() == b"HEAD")
                    .unwrap_or(false)
            {
                let branch = head
                    .referent_name()
                    .map(|n| n.shorten().to_str_lossy().into_owned())
                    .unwrap_or_else(|| "HEAD".to_owned());
                eprintln!(
                    "fatal: your current branch '{branch}' does not have any commits yet"
                );
                std::process::exit(128);
            }
            let reference = match repo.find_reference(name.as_str()) {
                Ok(reference) => reference,
                Err(_) => {
                    eprintln!(
                        "fatal: ambiguous argument '{name}': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
                    );
                    std::process::exit(128);
                }
            };
            let mut platform = reference.log_iter();
            let Some(lines) = platform.all().context("failed to read reflog")? else {
                // No reflog file for this reference: nothing to show.
                return Ok(());
            };
            // The file is oldest-first; git shows the newest entry as @{0}.
            let mut entries = Vec::new();
            for line in lines {
                entries.push(line.context("failed to parse reflog entry")?);
            }
            entries.reverse();
            let mut stdout = std::io::stdout().lock();
            for (position, line) in entries.into_iter().enumerate() {
                if options.max.is_some_and(|max| position >= max) {
                    break;
                }
                let oid = gix::ObjectId::from_hex(line.new_oid)
                    .map_err(|_| anyhow!("reflog entry has an invalid object id"))?;
                writeln!(
                    stdout,
                    "{} {}@{{{}}}: {}",
                    crate::diff::abbreviate(&repo, oid),
                    name,
                    position,
                    line.message
                )?;
            }
            Ok(())
        }
    }
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        action: Action::Show,
        max: None,
        refname: None,
    };
    let mut iter = args.iter();
    let mut parse_options = true;
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => {
                    parse_options = false;
                    continue;
                }
                "show" if options.refname.is_none() => continue,
                "exists" => {
                    options.action = Action::Exists;
                    continue;
                }
                "expire" | "delete" => {
                    bail!("`reflog {arg}` is not implemented yet");
                }
                "-n" | "--max-count" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `{arg}` requires a count"))?;
                    options.max = Some(parse_count(&value.to_string_lossy())?);
                    continue;
                }
                _ => {
                    if let Some(rest) = arg.strip_prefix("-n")
                        && !rest.is_empty()
                    {
                        options.max = Some(parse_count(rest)?);
                        continue;
                    }
                    if let Some(rest) = arg.strip_prefix("--max-count=") {
                        options.max = Some(parse_count(rest)?);
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported reflog argument `{arg}`\n\n{USAGE}");
                    }
                }
            }
        }
        if options.refname.is_some() {
            bail!("too many arguments\n\n{USAGE}");
        }
        options.refname = Some(arg.into_owned());
    }
    Ok(Some(options))
}

fn parse_count(value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| anyhow!("invalid count `{value}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_reflog_forms() {
        let opts = parse_args(&args(&[])).unwrap().expect("opts");
        assert_eq!(opts.action, Action::Show);
        assert!(opts.refname.is_none());

        let opts = parse_args(&args(&["-n", "2", "master"])).unwrap().expect("opts");
        assert_eq!(opts.max, Some(2));
        assert_eq!(opts.refname.as_deref(), Some("master"));

        let opts = parse_args(&args(&["show", "-n3"])).unwrap().expect("opts");
        assert_eq!(opts.max, Some(3));

        let opts = parse_args(&args(&["exists", "HEAD"])).unwrap().expect("opts");
        assert_eq!(opts.action, Action::Exists);

        assert!(parse_args(&args(&["expire"])).is_err());
        assert!(parse_args(&args(&["-n", "x"])).is_err());
        assert!(parse_args(&args(&["a", "b"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}

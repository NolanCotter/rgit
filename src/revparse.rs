//! `rgit rev-parse` - resolve revision specifications to object ids.
//!
//! Pure-Rust implementation built on `gix`; it never shells out to `git`.
//! Supports full and abbreviated object ids, ref names, `HEAD`, `^`/`~N`
//! ancestry suffixes and `^{tree}`/`^{commit}`/`^{}` peeling (via gix's
//! revision parser), plus `--verify`, `--short[=<n>]` and `-q/--quiet`.

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit rev-parse [--verify] [--short[=<n>]] [-q|--quiet] <rev>...";
const DEFAULT_SHORT: usize = 7;

struct Options {
    verify: bool,
    quiet: bool,
    short: Option<Option<usize>>,
    revs: Vec<String>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    if options.revs.is_empty() {
        bail!("{USAGE}");
    }
    if options.verify && options.revs.len() != 1 {
        bail!("`--verify` requires exactly one revision");
    }

    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let mut stdout = std::io::stdout().lock();
    for spec in &options.revs {
        match resolve(&repo, spec) {
            Ok(id) => match options.short {
                Some(Some(len)) => writeln!(stdout, "{}", abbreviate(&repo, id, len)),
                Some(None) => writeln!(stdout, "{}", abbreviate(&repo, id, DEFAULT_SHORT)),
                None => writeln!(stdout, "{id}"),
            }?,
            Err(err) => {
                if options.quiet {
                    let _ = stdout.flush();
                    std::process::exit(1);
                }
                if options.verify {
                    bail!("fatal: Needed a single revision");
                }
                if spec == "HEAD"
                    && repo
                        .head()
                        .map(|head| head.is_unborn())
                        .unwrap_or(false)
                {
                    // Matches git: echoes the literal name, then fails with 128.
                    writeln!(stdout, "HEAD")?;
                    let _ = stdout.flush();
                    eprintln!(
                        "fatal: ambiguous argument 'HEAD': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'"
                    );
                    std::process::exit(128);
                }
                return Err(err);
            }
        }
    }
    Ok(())
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        verify: false,
        quiet: false,
        short: None,
        revs: Vec::new(),
    };
    let mut parse_options = true;
    for raw in args.iter() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--verify" => {
                    options.verify = true;
                    continue;
                }
                "-q" | "--quiet" => {
                    options.quiet = true;
                    continue;
                }
                "--short" => {
                    options.short = Some(None);
                    continue;
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                _ => {
                    if let Some(value) = arg.strip_prefix("--short=") {
                        options.short = Some(Some(parse_len(value)?));
                        continue;
                    }
                    if let Some(value) = arg.strip_prefix("--abbrev=") {
                        options.short = Some(Some(parse_len(value)?));
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported rev-parse argument `{arg}`\n\n{USAGE}");
                    }
                }
            }
        }
        options.revs.push(arg.into_owned());
    }
    Ok(Some(options))
}

fn parse_len(value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| anyhow!("invalid abbreviation length `{value}`"))
}

fn resolve(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    repo.rev_parse_single(spec)
        .map(|id| id.detach())
        .map_err(|_| {
            anyhow!("unknown revision or path not in the working tree: '{spec}'")
        })
}

/// Abbreviate `id` to at least `min_len` hex chars, extending until the
/// prefix resolves unambiguously back to `id`.
fn abbreviate(repo: &gix::Repository, id: gix::ObjectId, min_len: usize) -> String {
    let hex = id.to_string();
    let hex_len = hex.len();
    let mut len = min_len.clamp(4, hex_len);
    while len < hex_len {
        match repo.rev_parse_single(&hex[..len]) {
            Ok(found) if found.detach() == id => break,
            _ => len += 1,
        }
    }
    hex[..len.min(hex_len)].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_option_forms() {
        let opts = parse_args(&args(&["--verify", "HEAD"])).unwrap().expect("opts");
        assert!(opts.verify);
        assert_eq!(opts.revs, ["HEAD"]);

        let opts = parse_args(&args(&["--short", "HEAD"])).unwrap().expect("opts");
        assert_eq!(opts.short, Some(None));

        let opts = parse_args(&args(&["--short=12", "HEAD"])).unwrap().expect("opts");
        assert_eq!(opts.short, Some(Some(12)));

        let opts = parse_args(&args(&["-q", "--", "-weird"])).unwrap().expect("opts");
        assert!(opts.quiet);
        assert_eq!(opts.revs, ["-weird"]);

        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--short=abc"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}

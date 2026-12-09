//! `rgit clean` - remove untracked files from the working tree.
//!
//! Supports `-n` (dry run), `-f` (force), `-d` (directories), `-q` (quiet)
//! and pathspecs. Honours `clean.requireForce` (default true): without
//! `-n`, `-f` or `-i` the command refuses to delete anything.
//! `-x`/`-X` (ignored files) and `-i` are not implemented yet.

use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit clean [-n] [-f] [-d] [-q] [--] [<pathspec>...]";

struct Options {
    dry_run: bool,
    force: bool,
    directories: bool,
    quiet: bool,
    paths: Vec<String>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;

    if !options.dry_run && !options.force && require_force(&repo) {
        eprintln!(
            "fatal: clean.requireForce defaults to true and neither -i, -n, nor -f given; refusing to clean"
        );
        std::process::exit(128);
    }

    let prefix = crate::index::current_prefix(&repo);
    let mut patterns: Vec<Vec<u8>> = options
        .paths
        .iter()
        .map(|p| {
            let normalised = p.trim_end_matches('/').replace('\\', "/").into_bytes();
            if prefix.is_empty() || normalised.is_empty() {
                normalised
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(&normalised);
                next
            }
        })
        .collect();
    if patterns.is_empty() && !prefix.is_empty() {
        let mut root = prefix.clone();
        root.pop(); // drop the trailing '/'
        patterns.push(root);
    }

    let index = crate::index::open_or_empty(&repo)?;
    let tracked: BTreeSet<Vec<u8>> = crate::index::index_entry_map(&index)
        .keys()
        .cloned()
        .collect();

    // Untracked files, one per entry; the status walk applies ignore rules.
    let mut untracked: BTreeSet<Vec<u8>> = BTreeSet::new();
    let iter = repo
        .status(gix::progress::Discard)
        .context("failed to initialize status")?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .into_iter(
            patterns
                .iter()
                .map(|p| gix::bstr::BString::from(p.as_slice())),
        )?;
    for item in iter {
        let item = item.context("failed to compute repository status")?;
        let gix::status::Item::IndexWorktree(item) = item else {
            continue;
        };
        if item.summary() != Some(gix::status::index_worktree::iter::Summary::Added) {
            continue;
        }
        untracked.insert(item.rela_path().to_vec());
    }

    // Collapse each untracked file into the highest directory that contains
    // no tracked entries. Git removes that directory only with -d; without
    // it, files inside untracked directories are not touched at all.
    let mut targets: std::collections::BTreeMap<Vec<u8>, bool> = std::collections::BTreeMap::new();
    for path in &untracked {
        let mut chosen: Option<Vec<u8>> = None;
        if let Some(position) = path.iter().rposition(|b| *b == b'/') {
            let mut dir = path[..position].to_vec();
            loop {
                let mut child_prefix = dir.clone();
                child_prefix.push(b'/');
                let has_tracked = tracked.iter().any(|t| t.starts_with(&child_prefix) || t == &dir);
                if has_tracked {
                    break;
                }
                chosen = Some(dir.clone());
                match dir.iter().rposition(|b| *b == b'/') {
                    Some(position) => dir.truncate(position),
                    None => break,
                }
            }
        }
        match (chosen, options.directories) {
            (Some(dir), true) => {
                targets.insert(dir, true);
            }
            (Some(_), false) => {}
            (None, _) => {
                targets.insert(path.clone(), false);
            }
        }
    }
    // An explicitly named, fully untracked directory is a target even
    // without -d (git removes it as a unit in that case).
    for pattern in &patterns {
        if pattern.is_empty() {
            continue;
        }
        let full = workdir.join(String::from_utf8_lossy(pattern).into_owned());
        if !full.is_dir() {
            continue;
        }
        let mut child_prefix = pattern.clone();
        child_prefix.push(b'/');
        let has_tracked = tracked
            .iter()
            .any(|t| t.starts_with(&child_prefix) || t == pattern);
        if has_tracked {
            continue;
        }
        targets.retain(|p, _| !(p.starts_with(&child_prefix) || p == pattern));
        targets.insert(pattern.clone(), true);
    }

    let mut stdout = std::io::stdout().lock();
    for (path, is_dir) in &targets {
        let display = if prefix.is_empty() {
            path.clone()
        } else {
            path[prefix.len()..].to_vec()
        };
        let display_text = String::from_utf8_lossy(&display);
        let is_dir = *is_dir;
        let shown = if is_dir {
            format!("{display_text}/")
        } else {
            display_text.into_owned()
        };
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        if options.dry_run {
            writeln!(stdout, "Would remove {shown}")?;
            continue;
        }
        if !options.quiet {
            writeln!(stdout, "Removing {shown}")?;
        }
        let result = if is_dir {
            std::fs::remove_dir_all(&full)
        } else {
            std::fs::remove_file(&full)
        };
        if let Err(err) = result {
            eprintln!("warning: failed to remove {}: {err}", full.display());
        }
    }
    Ok(())
}

fn require_force(repo: &gix::Repository) -> bool {
    match repo.config_snapshot().string("clean.requireForce") {
        Some(value) => {
            let lower = value.to_string().to_ascii_lowercase();
            !matches!(lower.as_str(), "false" | "no" | "off" | "0")
        }
        None => true,
    }
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        dry_run: false,
        force: false,
        directories: false,
        quiet: false,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => {
                    parse_options = false;
                    continue;
                }
                "-n" | "--dry-run" => options.dry_run = true,
                "-f" | "--force" => options.force = true,
                "-d" => options.directories = true,
                "-q" | "--quiet" => options.quiet = true,
                "-i" | "--interactive" => bail!("`clean --interactive` is not implemented yet"),
                "-x" | "-X" => bail!("`clean {arg}` (ignored files) is not implemented yet"),
                _ => {
                    if arg.starts_with("--") {
                        bail!("unsupported clean argument `{arg}`\n\n{USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        for ch in arg[1..].chars() {
                            match ch {
                                'n' => options.dry_run = true,
                                'f' => options.force = true,
                                'd' => options.directories = true,
                                'q' => options.quiet = true,
                                'x' | 'X' => bail!("`clean -{ch}` (ignored files) is not implemented yet"),
                                _ => bail!("unsupported clean flag `-{ch}`\n\n{USAGE}"),
                            }
                        }
                        continue;
                    }
                    options.paths.push(arg.into_owned());
                }
            }
        } else {
            options.paths.push(arg.into_owned());
        }
    }
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_clean_forms() {
        let opts = parse_args(&args(&["-n", "-d"])).unwrap().expect("opts");
        assert!(opts.dry_run && opts.directories && !opts.force);

        let opts = parse_args(&args(&["-fdq", "--", "src"])).unwrap().expect("opts");
        assert!(opts.force && opts.directories && opts.quiet);
        assert_eq!(opts.paths, ["src"]);

        assert!(parse_args(&args(&["-x"])).is_err());
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}

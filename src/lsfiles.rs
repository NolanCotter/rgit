//! `rgit ls-files` - list files in the index.
//!
//! Supports the default listing plus `-s/--stage`, `-t/--tag`,
//! `-d/--deleted`, `-m/--modified` and `-z`. Pathspec arguments (files or
//! directories, relative to the current directory) restrict the listing.
//! `--others`, and `--exclude-standard` for untracked files.

use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit ls-files [-s] [-t] [-d] [-m] [-z] [--] [<path>...]";

struct Options {
    stage: bool,
    tag: bool,
    deleted: bool,
    modified: bool,
    others: bool,
    cached: bool,
    exclude_standard: bool,
    nul: bool,
    paths: Vec<Vec<u8>>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(mut options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let prefix = crate::index::current_prefix(&repo);
    apply_prefix(&mut options.paths, &prefix);
    let index = crate::index::open_or_empty(&repo)?;
    let mut stdout = std::io::stdout().lock();

    let include_index = !options.others
        || options.cached
        || options.stage
        || options.deleted
        || options.modified;
    if options.others {
        let others = if options.exclude_standard {
            collect_untracked_exclude_standard(&repo)?
        } else {
            scan_all_untracked(&workdir, &index)?
        };
        for path in others {
            if !options.paths.is_empty() && !path_matches(&path, &options.paths) {
                continue;
            }
            let mut line = Vec::new();
            if options.tag {
                line.extend_from_slice(b"? ");
            }
            line.extend_from_slice(&path);
            line.push(if options.nul { 0 } else { b'\n' });
            stdout.write_all(&line)?;
        }
    }
    if !include_index {
        return Ok(());
    }

    for entry in index.entries() {
        let path: &[u8] = entry.path(&index);
        if !options.paths.is_empty() && !path_matches(path, &options.paths) {
            continue;
        }
        let exists = workdir
            .join(String::from_utf8_lossy(path).into_owned())
            .symlink_metadata()
            .is_ok();
        let modified = exists
            && !crate::index::worktree_entry_matches(&workdir, path, entry.id, entry.mode);
        // Deleted and modified are independent output filters in Git. With
        // both flags a deleted file is printed twice: once as removed and once
        // as changed. With neither flag every index entry is printed as cached.
        for filter in [None, Some(true), Some(false)] {
            let letter = match filter {
                None => {
                    if options.deleted || options.modified {
                        continue;
                    }
                    b'H'
                }
                Some(true) => {
                    if !options.deleted || exists {
                        continue;
                    }
                    b'R'
                }
                Some(false) => {
                    if !options.modified || (exists && !modified) {
                        continue;
                    }
                    b'C'
                }
            };

            let mut line: Vec<u8> = Vec::new();
            if options.tag {
                line.push(letter);
                line.push(b' ');
            }
            if options.stage {
                line.extend_from_slice(
                    format!(
                        "{:06o} {} {}\t",
                        mode_value(entry.mode),
                        entry.id,
                        stage_number(entry.stage())
                    )
                    .as_bytes(),
                );
            }
            line.extend_from_slice(path);
            line.push(if options.nul { 0 } else { b'\n' });
            stdout.write_all(&line)?;
        }
    }
    Ok(())
}

fn scan_all_untracked(
    workdir: &std::path::Path,
    index: &gix::index::File,
) -> Result<BTreeSet<Vec<u8>>> {
    let tracked: BTreeSet<Vec<u8>> = index
        .entries()
        .iter()
        .map(|entry| entry.path(index).to_vec())
        .collect();
    let mut out = BTreeSet::new();
    scan_untracked_dir(workdir, b"", &tracked, &mut out)?;
    Ok(out)
}

fn scan_untracked_dir(
    dir: &std::path::Path,
    prefix: &[u8],
    tracked: &BTreeSet<Vec<u8>>,
    out: &mut BTreeSet<Vec<u8>>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed to read directory {}", dir.display()))?
    {
        let entry = entry?;
        let name = os_bytes(&entry.file_name());
        if name == b".git" {
            continue;
        }
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name);
        let kind = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", entry.path().display()))?;
        if kind.is_dir() {
            scan_untracked_dir(&entry.path(), &rel, tracked, out)?;
        } else if (kind.is_file() || kind.is_symlink()) && !tracked.contains(&rel) {
            out.insert(rel);
        }
    }
    Ok(())
}

fn collect_untracked_exclude_standard(repo: &gix::Repository) -> Result<BTreeSet<Vec<u8>>> {
    use bstr::ByteSlice;
    let patterns: Vec<bstr::BString> = Vec::new();
    let iter = repo
        .status(gix::progress::Discard)
        .context("failed to initialize status")?
        .untracked_files(gix::status::UntrackedFiles::Files)
        .index_worktree_rewrites(None)
        .into_iter(patterns)?;
    let mut out = BTreeSet::new();
    for item in iter {
        if let gix::status::Item::IndexWorktree(item) = item.context("failed to scan worktree")?
            && item.summary() == Some(gix::status::index_worktree::iter::Summary::Added)
        {
            out.insert(item.rela_path().as_bytes().to_vec());
        }
    }
    Ok(out)
}

#[cfg(unix)]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().as_bytes().to_vec()
}

fn stage_number(stage: gix::index::entry::Stage) -> u8 {
    use gix::index::entry::Stage;
    match stage {
        Stage::Unconflicted => 0,
        Stage::Base => 1,
        Stage::Ours => 2,
        Stage::Theirs => 3,
    }
}

fn mode_value(mode: gix::index::entry::Mode) -> u32 {
    match mode {
        gix::index::entry::Mode::FILE => 0o100644,
        gix::index::entry::Mode::FILE_EXECUTABLE => 0o100755,
        gix::index::entry::Mode::SYMLINK => 0o120000,
        gix::index::entry::Mode::COMMIT => 0o160000,
        _ => 0o100644,
    }
}

fn path_matches(path: &[u8], specs: &[Vec<u8>]) -> bool {
    specs.iter().any(|spec| {
        spec.is_empty()
            || path == spec.as_slice()
            || (path.len() > spec.len()
                && &path[..spec.len()] == spec.as_slice()
                && path[spec.len()] == b'/')
    })
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        stage: false,
        tag: false,
        deleted: false,
        modified: false,
        others: false,
        cached: false,
        exclude_standard: false,
        nul: false,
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
                _ => {
                    if arg.starts_with("--") {
                        match arg.as_ref() {
                            "--stage" => options.stage = true,
                            "--tag" => options.tag = true,
                            "--deleted" => options.deleted = true,
                            "--modified" => options.modified = true,
                            "--others" => options.others = true,
                            "--cached" => options.cached = true,
                            "--exclude-standard" => options.exclude_standard = true,
                            _ => bail!("unsupported ls-files argument `{arg}`\n\n{USAGE}"),
                        }
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        for ch in arg[1..].chars() {
                            match ch {
                                's' => options.stage = true,
                                't' => options.tag = true,
                                'd' => options.deleted = true,
                                'm' => options.modified = true,
                                'o' => options.others = true,
                                'c' => options.cached = true,
                                'z' => options.nul = true,
                                _ => bail!("unsupported ls-files flag `-{ch}`\n\n{USAGE}"),
                            }
                        }
                        continue;
                    }
                }
            }
        }
        options.paths.push(resolve_pathspec(&arg));
    }
    Ok(Some(options))
}

fn resolve_pathspec(arg: &str) -> Vec<u8> {
    if arg == "." {
        return Vec::new();
    }
    let trimmed = arg.trim_end_matches('/');
    trimmed.replace('\\', "/").into_bytes()
}

/// Interpret pathspecs relative to the subdirectory the command ran from.
fn apply_prefix(paths: &mut [Vec<u8>], prefix: &[u8]) {
    if prefix.is_empty() {
        return;
    }
    for path in paths.iter_mut() {
        if path.is_empty() {
            *path = prefix.to_vec();
            path.pop();
            continue;
        }
        let mut next = prefix.to_vec();
        next.extend_from_slice(path);
        *path = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_ls_files_forms() {
        let opts = parse_args(&args(&["-s", "-t", "src"])).unwrap().expect("opts");
        assert!(opts.stage && opts.tag);
        assert_eq!(opts.paths, [b"src".to_vec()]);

        let opts = parse_args(&args(&["-dm", "--", "-weird"])).unwrap().expect("opts");
        assert!(opts.deleted && opts.modified);
        assert_eq!(opts.paths, [b"-weird".to_vec()]);

        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--others"])).unwrap().expect("opts").others);
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn matches_files_and_directories() {
        let specs = vec![b"src".to_vec(), b"a.txt".to_vec()];
        assert!(path_matches(b"a.txt", &specs));
        assert!(path_matches(b"src/main.rs", &specs));
        assert!(!path_matches(b"src2/main.rs", &specs));
        assert!(!path_matches(b"b.txt", &specs));
    }
}

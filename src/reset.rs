//! `rgit reset` - move HEAD and (depending on mode) reset the index and
//! working tree to match a tree-ish.
//!
//! `--soft` moves only the ref; `--mixed` (the default) also resets the
//! index; `--hard` also rewrites tracked worktree files. With pathspecs,
//! only those index entries are reset from the tree-ish (the worktree is
//! untouched unless `--hard` is given), matching `git reset -- <paths>`.
//! Untracked files are never touched by `--hard` unless a pathspec names a
//! path that exists in the target tree.

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

const USAGE: &str = "usage: rgit reset [--soft|--mixed|--hard] [-q] [<tree-ish>] [-- <path>...]";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Soft,
    Mixed,
    Hard,
}

struct Options {
    mode: Mode,
    mode_explicit: bool,
    quiet: bool,
    target: Option<String>,
    paths: Vec<Vec<u8>>,
}

type EntryMap = BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>;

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
    for path in options.paths.iter_mut() {
        if !prefix.is_empty() && !path.is_empty() {
            let mut next = prefix.clone();
            next.extend_from_slice(path);
            *path = next;
        }
    }

    // classify() re-evaluates the first operand against the repo: if it does
    // not resolve to a tree it becomes a pathspec against HEAD.
    let (target_spec, paths) = classify(&repo, &options)?;
    if options.mode == Mode::Soft && !paths.is_empty() {
        bail!("Cannot do soft reset with paths");
    }
    let target_commit = resolve_commit(&repo, &target_spec)?;
    let target_map = crate::diff::tree_map_for_spec(&repo, &target_spec)?;

    let mut index = crate::index::open_or_empty(&repo)?;
    let index_map = crate::index::index_entry_map(&index);

    if !paths.is_empty() {
        if options.mode == Mode::Hard {
            bail!("Cannot do hard reset with paths");
        }
        // Pathspec form: reset only the named entries.
        let matched: Vec<Vec<u8>> = matched_paths(&paths, &target_map, &index_map);
        apply_to_paths(
            &repo,
            &workdir,
            &mut index,
            &target_map,
            &matched,
            options.mode == Mode::Hard,
        )?;
        crate::index::write_index(&mut index)?;
        if options.mode == Mode::Mixed && !options.quiet {
            // Git reports all unstaged changes (worktree vs the new index).
            let resulting = crate::index::index_entry_map(&index);
            print_unstaged_after_reset(&workdir, &resulting);
        }
        return Ok(());
    }

    // Move HEAD first (like Git, which updates the ref before touching the
    // index/worktree for --soft/--mixed; for --hard the order is unobservable
    // except on failure, where Git also leaves a moved HEAD).
    move_head(&repo, target_commit, &target_spec)?;

    match options.mode {
        Mode::Soft => Ok(()),
        Mode::Mixed => {
            reset_index_to(&repo, &workdir, &mut index, &target_map)?;
            crate::index::write_index(&mut index)?;
            if !options.quiet {
                let resulting = crate::index::index_entry_map(&index);
                print_unstaged_after_reset(&workdir, &resulting);
            }
            Ok(())
        }
        Mode::Hard => {
            reset_hard(&repo, &workdir, &mut index, &index_map, &target_map)?;
            if !options.quiet {
                let subject = commit_subject(&repo, target_commit);
                println!(
                    "HEAD is now at {} {}",
                    crate::diff::abbreviate(&repo, target_commit),
                    subject
                );
            }
            Ok(())
        }
    }
}

fn classify(repo: &gix::Repository, options: &Options) -> Result<(String, Vec<Vec<u8>>)> {
    // options.target holds the first operand (if any); additional operands
    // beyond a resolvable tree-ish were classified as paths in parse_args by
    // position only. Re-evaluate: if a target was given but does not resolve
    // to a tree, treat it (and paths) as pathspecs against HEAD.
    match &options.target {
        Some(spec) if treeish_resolves(repo, spec) => Ok((spec.clone(), options.paths.clone())),
        Some(spec) => {
            let mut paths = vec![spec.replace('\\', "/").into_bytes()];
            paths.extend(options.paths.iter().cloned());
            Ok(("HEAD".to_owned(), paths))
        }
        None => Ok(("HEAD".to_owned(), options.paths.clone())),
    }
}

fn treeish_resolves(repo: &gix::Repository, spec: &str) -> bool {
    let Ok(id) = repo.rev_parse_single(spec) else {
        return false;
    };
    let Ok(object) = repo.find_object(id.detach()) else {
        return false;
    };
    object.peel_to_tree().is_ok()
}

fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid reference '{spec}'"))?;
    let object = repo.find_object(id)?;
    let commit = object
        .peel_to_commit()
        .with_context(|| format!("reference is not a commit: {spec}"))?;
    Ok(commit.id)
}

fn commit_subject(repo: &gix::Repository, commit_id: gix::ObjectId) -> String {
    let Ok(object) = repo.find_object(commit_id) else {
        return String::new();
    };
    let Ok(commit) = object.peel_to_commit() else {
        return String::new();
    };
    match commit.message_raw() {
        Ok(message) => message
            .lines()
            .next()
            .map(|l| l.to_str_lossy().into_owned())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

fn move_head(repo: &gix::Repository, target: gix::ObjectId, spec: &str) -> Result<()> {
    let message = format!("reset: moving to {spec}");
    match crate::branch::current_branch(repo) {
        Some(branch) => {
            let full = format!("refs/heads/{branch}");
            repo.reference(
                full.as_str(),
                target,
                gix::refs::transaction::PreviousValue::Any,
                message.as_str(),
            )
            .context("failed to move HEAD")?;
        }
        None => {
            let head_name: gix::refs::FullName = "HEAD".try_into()?;
            let edit = gix::refs::transaction::RefEdit::new(
                head_name,
                gix::refs::transaction::Change::Update {
                    log: gix::refs::transaction::LogChange {
                        mode: gix::refs::transaction::RefLog::AndReference,
                        force_create_reflog: false,
                        message: gix::bstr::BString::from(message),
                    },
                    expected: gix::refs::transaction::PreviousValue::Any,
                    new: gix::refs::Target::Object(target),
                },
            );
            repo.edit_reference(edit).context("failed to move HEAD")?;
        }
    }
    Ok(())
}

fn matched_paths(specs: &[Vec<u8>], target: &EntryMap, index: &EntryMap) -> Vec<Vec<u8>> {
    let mut matched: BTreeSet<Vec<u8>> = BTreeSet::new();
    for path in target.keys().chain(index.keys()) {
        if specs.iter().any(|s| path_matches(path, s)) {
            matched.insert(path.clone());
        }
    }
    matched.into_iter().collect()
}

fn path_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && &path[..spec.len()] == spec && path[spec.len()] == b'/')
}

fn stat_for_target_entry(
    workdir: &Path,
    path: &[u8],
    id: gix::ObjectId,
    mode: gix::index::entry::Mode,
) -> gix::index::entry::Stat {
    // Carry real stat data only when the worktree file matches the target
    // blob; otherwise zero the stat so later checks re-hash the file.
    if crate::index::worktree_entry_matches(workdir, path, id, mode) {
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        if let Ok(stat) = crate::index::stat_for_path(&full) {
            return stat;
        }
    }
    gix::index::entry::Stat::default()
}

/// Set index entries for `paths` from the target tree (removing entries the
/// tree lacks). With `hard`, also rewrite/remove the worktree files.
fn apply_to_paths(
    repo: &gix::Repository,
    workdir: &Path,
    index: &mut gix::index::File,
    target: &EntryMap,
    paths: &[Vec<u8>],
    hard: bool,
) -> Result<()> {
    for path in paths {
        match target.get(path.as_slice()) {
            Some((id, mode)) => {
                let entry = crate::checkout::EntryInfo {
                    id: *id,
                    mode: *mode,
                };
                if hard {
                    let full = workdir.join(String::from_utf8_lossy(path).into_owned());
                    if !crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
                        crate::checkout::write_worktree_entry(repo, &full, &entry)?;
                    }
                }
                let stat = stat_for_target_entry(workdir, path, *id, *mode);
                crate::index::upsert_entry(index, path.as_slice().into(), *id, *mode, stat);
            }
            None => {
                crate::index::remove_entry(index, path.as_slice().into());
                if hard {
                    let full = workdir.join(String::from_utf8_lossy(path).into_owned());
                    crate::checkout::remove_worktree_path(&full, None)?;
                    crate::checkout::prune_empty_parents(workdir, full.parent());
                }
            }
        }
    }
    Ok(())
}

fn reset_index_to(
    repo: &gix::Repository,
    workdir: &Path,
    index: &mut gix::index::File,
    target: &EntryMap,
) -> Result<()> {
    let _ = repo;
    let existing: Vec<Vec<u8>> = crate::index::index_entry_map(index).keys().cloned().collect();
    for path in &existing {
        crate::index::remove_entry(index, path.as_slice().into());
    }
    for (path, (id, mode)) in target {
        let stat = stat_for_target_entry(workdir, path, *id, *mode);
        crate::index::upsert_entry(index, path.as_slice().into(), *id, *mode, stat);
    }
    Ok(())
}

fn reset_hard(
    repo: &gix::Repository,
    workdir: &Path,
    index: &mut gix::index::File,
    index_map: &EntryMap,
    target: &EntryMap,
) -> Result<()> {
    // Worktree first: remove tracked files the target lacks, then write
    // files whose content differs from the target.
    let mut union: BTreeSet<Vec<u8>> = BTreeSet::new();
    union.extend(index_map.keys().cloned());
    union.extend(target.keys().cloned());
    for path in &union {
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        match target.get(path.as_slice()) {
            Some((id, mode)) => {
                if !crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
                    let entry = crate::checkout::EntryInfo {
                        id: *id,
                        mode: *mode,
                    };
                    crate::checkout::write_worktree_entry(repo, &full, &entry)?;
                }
            }
            None => {
                let old_entry = index_map.get(path.as_slice()).map(|(id, mode)| {
                    crate::checkout::EntryInfo {
                        id: *id,
                        mode: *mode,
                    }
                });
                crate::checkout::remove_worktree_path(&full, old_entry.as_ref())?;
                crate::checkout::prune_empty_parents(workdir, full.parent());
            }
        }
    }
    reset_index_to(repo, workdir, index, target)?;
    crate::index::write_index(index)?;
    Ok(())
}

fn print_unstaged_after_reset(workdir: &Path, index_map: &EntryMap) {
    let mut lines: Vec<String> = Vec::new();
    for (path, (id, mode)) in index_map {
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        if full.symlink_metadata().is_err() {
            lines.push(format!("D\t{}", String::from_utf8_lossy(path)));
        } else if !crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
            lines.push(format!("M\t{}", String::from_utf8_lossy(path)));
        }
    }
    if !lines.is_empty() {
        println!("Unstaged changes after reset:");
        for line in lines {
            println!("{line}");
        }
    }
    let _ = std::io::stdout().flush();
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        mode: Mode::Mixed,
        mode_explicit: false,
        quiet: false,
        target: None,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    for raw in args {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--soft" => {
                    options.mode = Mode::Soft;
                    options.mode_explicit = true;
                }
                "--mixed" => {
                    options.mode = Mode::Mixed;
                    options.mode_explicit = true;
                }
                "--hard" => {
                    options.mode = Mode::Hard;
                    options.mode_explicit = true;
                }
                "-q" | "--quiet" => options.quiet = true,
                "--" => parse_options = false,
                _ => {
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported reset argument `{arg}`\n\n{USAGE}");
                    }
                    push_operand(&mut options, &arg);
                }
            }
        } else {
            options.paths.push(arg.replace('\\', "/").into_bytes());
        }
    }
    Ok(Some(options))
}

fn push_operand(options: &mut Options, arg: &str) {
    // First operand is the tentative tree-ish; anything after it is a
    // pathspec. classify() re-checks the first operand against the repo:
    // if it does not resolve to a tree, it becomes a pathspec instead.
    if options.target.is_none() {
        options.target = Some(arg.to_owned());
    } else {
        options.paths.push(arg.replace('\\', "/").into_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_reset_forms() {
        let opts = parse_args(&args(&[])).unwrap().expect("opts");
        assert_eq!(opts.mode, Mode::Mixed);
        assert!(opts.target.is_none());

        let opts = parse_args(&args(&["--soft", "HEAD~1"])).unwrap().expect("opts");
        assert_eq!(opts.mode, Mode::Soft);
        assert!(opts.mode_explicit);
        assert_eq!(opts.target.as_deref(), Some("HEAD~1"));

        let opts = parse_args(&args(&["--hard", "-q"])).unwrap().expect("opts");
        assert_eq!(opts.mode, Mode::Hard);
        assert!(opts.quiet);

        let opts = parse_args(&args(&["--", "a.txt"])).unwrap().expect("opts");
        assert!(opts.target.is_none());
        assert_eq!(opts.paths, [b"a.txt".to_vec()]);

        let opts = parse_args(&args(&["HEAD", "b.txt"])).unwrap().expect("opts");
        assert_eq!(opts.target.as_deref(), Some("HEAD"));
        assert_eq!(opts.paths, [b"b.txt".to_vec()]);

        assert!(parse_args(&args(&["--keep"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn matches_pathspecs() {
        assert!(path_matches(b"src/a.txt", b"src"));
        assert!(path_matches(b"a.txt", b"a.txt"));
        assert!(!path_matches(b"src2/a.txt", b"src"));
    }
}

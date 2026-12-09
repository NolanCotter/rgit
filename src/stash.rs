//! `rgit stash` - save tracked index/worktree changes and restore them later.
//!
//! Implements Git's stash object model so system Git can inspect and apply
//! stashes written by rgit (and vice versa):
//!
//! * The stash entry is a commit `W` under `refs/stash` whose tree is the
//!   worktree state, whose first parent is the base commit `HEAD` at stash
//!   time, and whose second parent is an "index commit" `I` whose tree is
//!   the staged state and whose only parent is the same base commit.
//!   With `-u`/`--include-untracked` or `-a`/`--all`, a third parent `U`
//!   follows: a parentless commit whose tree holds only the untracked
//!   (or, for `--all`, also ignored) files, matching Git's object model.
//! * `refs/stash` reflog messages are the stash message (`WIP on ...` by
//!   default, or `On <branch>: <message>` with `-m`), which is what
//!   `stash list` prints.
//! * `push` (and bare `stash` / `save`) resets the worktree and index to
//!   `HEAD` after storing the stash (`--keep-index` resets to the index
//!   state instead) and, with `-u`/`-a`, removes the stashed untracked
//!   files from the worktree. Without those options untracked files are
//!   left alone.
//! * `apply`/`pop` perform an entry-level three-way merge of base/index/
//!   worktree trees and then restore any `U` files. Cases Git would merge
//!   at line level inside a file changed on both sides, and restorations
//!   that would overwrite an existing file, are refused without touching
//!   the worktree, so a refused apply never corrupts state; `pop` keeps
//!   the entry on failure.
//!
//! Limitations: `--patch`, `--staged`, and pathspecs on `push` are refused
//! as unsupported (no state is changed); line-level content merges are
//! refused instead of auto-merged.

use anyhow::{Context, Result, bail};
use bstr::{BStr, ByteSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: rgit stash [push] [-m <message>] [-k|--keep-index] [-q|--quiet]
   or: rgit stash list
   or: rgit stash show [-u|--include-untracked|--only-untracked] [--stat|--name-only|--name-status] [<stash>]
   or: rgit stash apply [--index] [-q|--quiet] [<stash>]
   or: rgit stash pop [--index] [-q|--quiet] [<stash>]
   or: rgit stash drop [-q|--quiet] [<stash>]
   or: rgit stash clear";

const PUSH_USAGE: &str = "usage: rgit stash push [-m <message>] [-k|--keep-index] [-q|--quiet] \
[-u|--include-untracked] [-a|--all]";

const REF_STASH: &str = "refs/stash";

type EntryMap = BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>;

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(first) = args.first() else {
        return push_command(&args, PushMode::Assumed);
    };
    match first.to_string_lossy().as_ref() {
        "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        "push" => push_command(&args[1..], PushMode::Explicit),
        "save" => save_command(&args[1..]),
        "list" => list_command(&args[1..]),
        "show" => show_command(&args[1..]),
        "apply" => apply_command(&args[1..]),
        "pop" => pop_command(&args[1..]),
        "drop" => drop_command(&args[1..]),
        "clear" => clear_command(&args[1..]),
        other if other.starts_with('-') => push_command(&args, PushMode::Assumed),
        other => bail!(
            "fatal: subcommand wasn't specified; 'push' can't be assumed due to \
             unexpected token '{other}'"
        ),
    }
}

// ---------------------------------------------------------------------------
// push / save
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum PushMode {
    Explicit,
    Assumed,
    Save,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UntrackedMode {
    #[default]
    None,
    Include,
    All,
}

#[derive(Default)]
struct PushOptions {
    keep_index: bool,
    quiet: bool,
    message: Option<String>,
    untracked: UntrackedMode,
    pathspecs: Vec<String>,
}

fn push_command(args: &[OsString], mode: PushMode) -> Result<()> {
    let Some(options) = parse_push_args(args, mode)? else {
        println!("{PUSH_USAGE}");
        return Ok(());
    };
    do_push(options)
}

fn save_command(args: &[OsString]) -> Result<()> {
    let Some(options) = parse_push_args(args, PushMode::Save)? else {
        println!("{PUSH_USAGE}");
        return Ok(());
    };
    do_push(options)
}

fn parse_push_args(args: &[OsString], mode: PushMode) -> Result<Option<PushOptions>> {
    let mut options = PushOptions::default();
    let mut message_words: Vec<String> = Vec::new();
    let mut parse_options = true;
    let mut iter = args.iter().peekable();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if !parse_options {
            push_operand(&mut options, &mut message_words, mode, &arg);
            continue;
        }
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--" => parse_options = false,
            "-k" | "--keep-index" => options.keep_index = true,
            "--no-keep-index" => options.keep_index = false,
            "-q" | "--quiet" => options.quiet = true,
            "--no-quiet" => options.quiet = false,
            "-m" | "--message" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("option `{arg}` requires a value"))?;
                options.message = Some(value.to_string_lossy().into_owned());
            }
            "-u" | "--include-untracked" => options.untracked = UntrackedMode::Include,
            "-a" | "--all" => options.untracked = UntrackedMode::All,
            "--no-include-untracked" | "--no-all" => options.untracked = UntrackedMode::None,
            "-p" | "--patch" => {
                bail!("unsupported stash push option `{arg}`: patch mode is not implemented yet")
            }
            "-S" | "--staged" => {
                bail!(
                    "unsupported stash push option `{arg}`: stashing only staged changes is not implemented yet"
                )
            }
            _ => {
                if let Some(rest) = arg.strip_prefix("--message=") {
                    options.message = Some(rest.to_owned());
                } else if arg.starts_with("--pathspec-from-file")
                    || arg.starts_with("--pathspec-file-nul")
                {
                    bail!("unsupported stash push option `{arg}`");
                } else if arg.starts_with("--") {
                    bail!("unsupported stash push argument `{arg}`\n\n{PUSH_USAGE}");
                } else if arg.starts_with('-') && arg.len() > 1 {
                    // Short-option cluster, e.g. `-kq`, `-qm <msg>`, `-m<msg>`.
                    let cluster = &arg[1..];
                    let mut offset = 0;
                    while offset < cluster.len() {
                        let ch = cluster[offset..].chars().next().expect("in cluster");
                        match ch {
                            'h' => return Ok(None),
                            'k' => options.keep_index = true,
                            'q' => options.quiet = true,
                            'm' => {
                                let attached = &cluster[offset + ch.len_utf8()..];
                                if !attached.is_empty() {
                                    options.message = Some(attached.to_owned());
                                } else {
                                    let value = iter.next().ok_or_else(|| {
                                        anyhow::anyhow!("option `-m` requires a value")
                                    })?;
                                    options.message = Some(value.to_string_lossy().into_owned());
                                }
                                offset = cluster.len();
                            }
                            'u' => options.untracked = UntrackedMode::Include,
                            'a' => options.untracked = UntrackedMode::All,
                            'p' => {
                                bail!(
                                    "unsupported stash push option `-p`: patch mode is not implemented yet"
                                )
                            }
                            'S' => bail!(
                                "unsupported stash push option `-S`: stashing only staged changes is not implemented yet"
                            ),
                            _ => bail!("unsupported stash push argument `-{ch}`\n\n{PUSH_USAGE}"),
                        }
                        offset += ch.len_utf8();
                    }
                } else if mode == PushMode::Assumed {
                    bail!(
                        "fatal: subcommand wasn't specified; 'push' can't be assumed due to \
                         unexpected token '{arg}'"
                    );
                } else {
                    push_operand(&mut options, &mut message_words, mode, &arg);
                }
            }
        }
    }
    if mode == PushMode::Save && !message_words.is_empty() {
        options.message = Some(message_words.join(" "));
    }
    Ok(Some(options))
}

fn push_operand(
    options: &mut PushOptions,
    message_words: &mut Vec<String>,
    mode: PushMode,
    arg: &str,
) {
    if mode == PushMode::Save {
        message_words.push(arg.to_owned());
    } else {
        options.pathspecs.push(arg.to_owned());
    }
}

fn do_push(options: PushOptions) -> Result<()> {
    if !options.pathspecs.is_empty() {
        bail!(
            "unsupported stash push pathspec `{}`: pathspec-limited stashes are not \
             implemented yet",
            options.pathspecs[0]
        );
    }
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;

    let head_commit = match repo.head_id() {
        Ok(id) => id.detach(),
        Err(_) => bail!("You do not have the initial commit yet"),
    };
    let head_tree = repo
        .find_object(head_commit)?
        .peel_to_tree()
        .context("HEAD does not point to a tree")?
        .id;
    let head_map = map_from_tree(&repo, head_tree)?;

    let mut index = checked_index(&repo)?;
    let index_map = crate::index::index_entry_map(&index);

    let mut hasher = WorktreeHasher::new(&repo, &index);
    let mut worktree_map: EntryMap = BTreeMap::new();
    for (path, entry) in &index_map {
        if let Some(actual) = hasher.actual_entry(&repo, &workdir, &index, path, Some(*entry))? {
            worktree_map.insert(path.clone(), actual);
        }
    }

    // With `-u`/`-a`, untracked (or also ignored) files are collected and
    // hashed before anything is stored, so a hashing failure changes no
    // worktree state. Their presence alone counts as a change to save.
    let untracked_map = collect_untracked_map(
        &repo,
        &workdir,
        &index,
        &index_map,
        &head_map,
        &mut hasher,
        options.untracked,
    )?;

    if index_map == head_map && worktree_map == index_map && untracked_map.is_empty() {
        if !options.quiet {
            println!("No local changes to save");
        }
        return Ok(());
    }

    // Conservative safety check: a path deleted from the index but still
    // present (modified) in the worktree would be overwritten by the reset
    // below. Real Git has a long-standing bug here; refuse instead. A path
    // captured in the untracked map is exempt: like Git's `clean` step, it
    // is saved away before the reset recreates the HEAD version.
    for (path, head_entry) in &head_map {
        if index_map.contains_key(path) || untracked_map.contains_key(path) {
            continue;
        }
        if let Some(actual) =
            hasher.actual_entry(&repo, &workdir, &index, path, Some(*head_entry))?
            && actual != *head_entry
        {
            bail!(
                "refusing to stash: the working tree file `{}` would be overwritten by \
                 the reset to HEAD (it is not in the index)",
                String::from_utf8_lossy(path)
            );
        }
    }

    let index_tree = tree_from_map(&repo, &index_map)?;
    let worktree_tree = tree_from_map(&repo, &worktree_map)?;

    let branch = crate::branch::current_branch(&repo).unwrap_or_else(|| "(no branch)".to_owned());
    let base_msg = format!(
        "{branch}: {} {}",
        crate::diff::abbreviate(&repo, head_commit),
        commit_subject(&repo, head_commit)
    );
    let index_commit = create_commit(
        &repo,
        &format!("index on {base_msg}\n"),
        index_tree,
        vec![head_commit],
    )?;
    let stash_msg = match options.message.as_deref().filter(|m| !m.is_empty()) {
        Some(message) => format!("On {branch}: {message}"),
        None => format!("WIP on {base_msg}"),
    };
    // Git creates the untracked commit whenever `-u`/`-a` was given, even
    // when the untracked set is empty.
    let untracked_commit = if options.untracked != UntrackedMode::None {
        let untracked_tree = tree_from_map(&repo, &untracked_map)?;
        Some(create_commit(
            &repo,
            &format!("untracked files on {base_msg}\n"),
            untracked_tree,
            Vec::new(),
        )?)
    } else {
        None
    };
    let mut stash_parents = vec![head_commit, index_commit];
    if let Some(untracked_commit) = untracked_commit {
        stash_parents.push(untracked_commit);
    }
    let stash_commit = create_commit(&repo, &stash_msg, worktree_tree, stash_parents)?;

    let reflog_msg = stash_msg.lines().next().unwrap_or("").to_owned();
    update_stash_ref(&repo, stash_commit, &reflog_msg, true)
        .context("failed to store stash in refs/stash")?;
    if !options.quiet {
        println!("Saved working directory and index state {stash_msg}");
    }

    let target_map = if options.keep_index {
        &index_map
    } else {
        &head_map
    };
    if options.untracked != UntrackedMode::None {
        // Mirror Git's `git clean` step (before the reset): remove the
        // stashed untracked files, then sweep directories left empty.
        for path in untracked_map.keys() {
            let full = workdir.join(path_buf_from_bytes(path));
            crate::checkout::remove_worktree_path(&full, None)?;
            crate::checkout::prune_empty_parents(&workdir, full.parent());
        }
        let gitlinks: BTreeSet<Vec<u8>> = index_map
            .iter()
            .chain(&head_map)
            .filter(|(_, (_, mode))| *mode == gix::index::entry::Mode::COMMIT)
            .map(|(path, _)| path.clone())
            .collect();
        remove_empty_untracked_dirs(&repo, &workdir, &index, options.untracked, &gitlinks);
    }
    let mut from_map = head_map.clone();
    from_map.extend(index_map.iter().map(|(k, v)| (k.clone(), *v)));
    reset_to_map(
        &repo, &workdir, &mut index, &index_map, from_map, target_map,
    )?;
    Ok(())
}

/// Collect the untracked files a `-u`/`-a` push would stash, hashed the
/// way `git add` would hash them. `-u` respects the standard exclude
/// rules; `-a` additionally includes ignored files. Nested repositories
/// and submodule interiors are never collected (Git's `clean` would refuse
/// them without a second `-f`, and its untracked listing ignores them).
fn collect_untracked_map(
    repo: &gix::Repository,
    workdir: &Path,
    index: &gix::index::File,
    index_map: &EntryMap,
    head_map: &EntryMap,
    hasher: &mut WorktreeHasher,
    mode: UntrackedMode,
) -> Result<EntryMap> {
    if mode == UntrackedMode::None {
        return Ok(EntryMap::new());
    }
    let paths = match mode {
        UntrackedMode::None => BTreeSet::new(),
        UntrackedMode::Include => collect_untracked_exclude_standard(repo)?
            .into_iter()
            .filter(|path| !index_map.contains_key(path))
            .filter(|path| !in_nested_repository(workdir, path, index_map, head_map))
            .collect(),
        UntrackedMode::All => {
            let mut paths = BTreeSet::new();
            scan_all_untracked_files(workdir, b"", index_map, head_map, &mut paths)?;
            paths
        }
    };
    let mut map = EntryMap::new();
    for path in paths {
        let mut actual = match hasher.actual_entry(repo, workdir, index, &path, None)? {
            Some(actual) => actual,
            // The filter pipeline can decline paths it does not know
            // (notably ignored files under `--all`); hash those directly.
            None => match hash_untracked_file_directly(repo, workdir, &path)? {
                Some(actual) => actual,
                None => continue,
            },
        };
        // The pipeline derives modes from the index when it can; an
        // untracked file's executable bit comes from the filesystem.
        #[cfg(unix)]
        if matches!(
            actual.1,
            gix::index::entry::Mode::FILE | gix::index::entry::Mode::FILE_EXECUTABLE
        ) {
            use std::os::unix::fs::PermissionsExt;
            let full = workdir.join(path_buf_from_bytes(&path));
            if let Ok(metadata) = full.symlink_metadata()
                && metadata.is_file()
            {
                actual.1 = if metadata.permissions().mode() & 0o111 != 0 {
                    gix::index::entry::Mode::FILE_EXECUTABLE
                } else {
                    gix::index::entry::Mode::FILE
                };
            }
        }
        ensure_blob_exists(repo, workdir, &path, actual)?;
        map.insert(path, actual);
    }
    Ok(map)
}

/// Hash an untracked file/symlink by reading it raw (used only when the
/// filter pipeline declines the path).
fn hash_untracked_file_directly(
    repo: &gix::Repository,
    workdir: &Path,
    path: &[u8],
) -> Result<Option<(gix::ObjectId, gix::index::entry::Mode)>> {
    use gix::index::entry::Mode;
    let full = workdir.join(path_buf_from_bytes(path));
    let metadata = match full.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("could not stat {}", full.display())),
    };
    if metadata.file_type().is_symlink() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let target = std::fs::read_link(&full)
                .with_context(|| format!("could not read symlink {}", full.display()))?;
            let id = repo.write_blob(target.as_os_str().as_bytes())?.detach();
            return Ok(Some((id, Mode::SYMLINK)));
        }
        #[cfg(not(unix))]
        return Ok(None);
    }
    if !metadata.is_file() {
        return Ok(None);
    }
    let content =
        std::fs::read(&full).with_context(|| format!("could not read {}", full.display()))?;
    let id = repo.write_blob(&content)?.detach();
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    Ok(Some((
        id,
        if executable {
            Mode::FILE_EXECUTABLE
        } else {
            Mode::FILE
        },
    )))
}

/// Untracked paths from the gix status iterator with standard excludes
/// applied (the same source `ls-files --others --exclude-standard` uses).
fn collect_untracked_exclude_standard(repo: &gix::Repository) -> Result<BTreeSet<Vec<u8>>> {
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

/// Every file/symlink in the worktree that is not in the index, including
/// ignored files. `.git` entries, nested repositories, and submodule
/// interiors are skipped.
fn scan_all_untracked_files(
    dir: &Path,
    prefix: &[u8],
    index_map: &EntryMap,
    head_map: &EntryMap,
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
            if is_gitlink_path(&rel, index_map, head_map)
                || entry.path().join(".git").symlink_metadata().is_ok()
            {
                continue;
            }
            scan_all_untracked_files(&entry.path(), &rel, index_map, head_map, out)?;
        } else if (kind.is_file() || kind.is_symlink()) && !index_map.contains_key(&rel) {
            out.insert(rel);
        }
    }
    Ok(())
}

fn is_gitlink_path(path: &[u8], index_map: &EntryMap, head_map: &EntryMap) -> bool {
    [index_map, head_map].iter().any(|map| {
        map.get(path)
            .is_some_and(|(_, mode)| *mode == gix::index::entry::Mode::COMMIT)
    })
}

/// True when `path` or any ancestor directory is a submodule gitlink or a
/// nested repository (contains a `.git` entry), so the path is not a plain
/// untracked file of this repository.
fn in_nested_repository(
    workdir: &Path,
    path: &[u8],
    index_map: &EntryMap,
    head_map: &EntryMap,
) -> bool {
    // The status iterator reports a nested repository (or submodule) as
    // the directory path itself, so the path is checked as well as its
    // ancestors.
    let mut candidates = ancestor_prefixes(path);
    candidates.push(path.to_vec());
    candidates.iter().any(|candidate| {
        is_gitlink_path(candidate, index_map, head_map)
            || workdir
                .join(path_buf_from_bytes(candidate))
                .join(".git")
                .symlink_metadata()
                .is_ok()
    })
}

/// The strict ancestor paths of `a/b/c`: `a`, `a/b`.
fn ancestor_prefixes(path: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (index, byte) in path.iter().enumerate() {
        if *byte == b'/' && index > 0 {
            out.push(path[..index].to_vec());
        }
    }
    out
}

fn is_strict_ancestor(ancestor: &[u8], path: &[u8]) -> bool {
    path.len() > ancestor.len()
        && &path[..ancestor.len()] == ancestor
        && path[ancestor.len()] == b'/'
}

/// The raw-content fallback in [`WorktreeHasher::actual_entry`] computes a
/// blob id without writing the object; materialise it so the untracked
/// tree never references a missing blob.
fn ensure_blob_exists(
    repo: &gix::Repository,
    workdir: &Path,
    path: &[u8],
    entry: (gix::ObjectId, gix::index::entry::Mode),
) -> Result<()> {
    if entry.1 == gix::index::entry::Mode::COMMIT || repo.find_object(entry.0).is_ok() {
        return Ok(());
    }
    let full = workdir.join(path_buf_from_bytes(path));
    #[cfg(unix)]
    if full
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        use std::os::unix::ffi::OsStrExt;
        let target = std::fs::read_link(&full)
            .with_context(|| format!("could not read symlink {}", full.display()))?;
        repo.write_blob(target.as_os_str().as_bytes())?;
        return Ok(());
    }
    let content =
        std::fs::read(&full).with_context(|| format!("could not read {}", full.display()))?;
    repo.write_blob(&content)?;
    Ok(())
}

/// Remove directories left empty after stashed untracked files were
/// deleted, mirroring `git clean -d`. With `-u`, ignored directories are
/// kept; with `-a` they go too. Gitlink and nested-repository directories
/// are never descended into or removed.
fn remove_empty_untracked_dirs(
    repo: &gix::Repository,
    workdir: &Path,
    index: &gix::index::File,
    mode: UntrackedMode,
    gitlinks: &BTreeSet<Vec<u8>>,
) {
    fn collect_dirs(
        dir: &Path,
        prefix: &[u8],
        gitlinks: &BTreeSet<Vec<u8>>,
        out: &mut Vec<Vec<u8>>,
    ) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let name = os_bytes(&entry.file_name());
            if name == b".git" {
                continue;
            }
            let mut rel = prefix.to_vec();
            if !rel.is_empty() {
                rel.push(b'/');
            }
            rel.extend_from_slice(&name);
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir || gitlinks.contains(&rel) {
                continue;
            }
            if entry.path().join(".git").symlink_metadata().is_ok() {
                continue;
            }
            out.push(rel.clone());
            collect_dirs(&entry.path(), &rel, gitlinks, out);
        }
    }

    let mut dirs = Vec::new();
    collect_dirs(workdir, b"", gitlinks, &mut dirs);
    // Deepest first, so nested empty directories collapse in one pass.
    dirs.sort_by_key(|path| std::cmp::Reverse(path.iter().filter(|b| **b == b'/').count()));

    let mut excludes = if mode == UntrackedMode::Include {
        repo.attributes(
            index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
            None,
        )
        .ok()
    } else {
        None
    };
    for rel in dirs {
        if gitlinks.contains(&rel) {
            continue;
        }
        if let Some(stack) = excludes.as_mut() {
            let rel_path = path_buf_from_bytes(&rel);
            let excluded = stack
                .at_path(rel_path.as_path(), Some(gix::index::entry::Mode::DIR))
                .map(|platform| platform.is_excluded())
                .unwrap_or(false);
            if excluded {
                continue;
            }
        }
        // `remove_dir` only succeeds on an empty directory.
        let _ = std::fs::remove_dir(workdir.join(path_buf_from_bytes(&rel)));
    }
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

// ---------------------------------------------------------------------------
// list / show
// ---------------------------------------------------------------------------

fn list_command(args: &[OsString]) -> Result<()> {
    if let Some(raw) = args.first() {
        match raw.to_string_lossy().as_ref() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unsupported stash list argument `{other}`"),
        }
    }
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    if repo.find_reference(REF_STASH).is_err() {
        return Ok(());
    }
    let entries = read_stash_reflog(&repo)?;
    let mut stdout = std::io::stdout().lock();
    if entries.is_empty() {
        // A stash ref without a reflog (unusual): fall back to entry 0
        // described by its commit subject.
        if let Ok(id) = repo.rev_parse_single(REF_STASH) {
            writeln!(
                stdout,
                "stash@{{0}}: {}",
                commit_subject(&repo, id.detach())
            )?;
        }
        return Ok(());
    }
    for (index, entry) in entries.iter().rev().enumerate() {
        let subject = entry.message.lines().next().unwrap_or("");
        writeln!(stdout, "stash@{{{index}}}: {subject}")?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShowOutput {
    Patch,
    Stat,
    NameOnly,
    NameStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShowUntracked {
    /// Not specified on the command line; `stash.showincludeuntracked`
    /// decides.
    None,
    /// `--no-include-untracked` was given explicitly.
    ExplicitNone,
    Include,
    Only,
}

struct ShowOptions {
    output: Option<ShowOutput>,
    context: u32,
    rename_ops: Vec<crate::diff::RenameOp>,
    untracked: ShowUntracked,
    spec: Option<String>,
    paths: Vec<Vec<u8>>,
}

fn show_command(args: &[OsString]) -> Result<()> {
    let Some(options) = parse_show_args(args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let rename_options = crate::diff::resolve_rename_options(&repo, &options.rename_ops)?;
    let info = load_stash_info(&repo, options.spec.as_deref())?;
    let config = repo.config_snapshot();
    let effective_untracked = match options.untracked {
        ShowUntracked::None
            if config
                .boolean("stash.showincludeuntracked")
                .unwrap_or(false) =>
        {
            ShowUntracked::Include
        }
        other => other,
    };
    let base_map = map_from_tree(&repo, info.b_tree)?;
    let work_map = map_from_tree(&repo, info.w_tree)?;
    let untracked_map = match (effective_untracked, info.u_tree) {
        (ShowUntracked::Include | ShowUntracked::Only, Some(u_tree)) => {
            Some(map_from_tree(&repo, u_tree)?)
        }
        _ => None,
    };
    // Like Git: `-u` diffs the base against worktree ∪ untracked,
    // `--only-untracked` diffs the empty tree against untracked alone,
    // and `-u` on a stash without a `U` parent is the plain diff.
    let (base_map, work_map) = match effective_untracked {
        ShowUntracked::Only => (EntryMap::new(), untracked_map.unwrap_or_default()),
        ShowUntracked::Include => match untracked_map {
            Some(untracked_map) => {
                if let Some(duplicate) = work_map
                    .keys()
                    .find(|path| untracked_map.contains_key(*path))
                {
                    bail!(
                        "worktree and untracked commit have duplicate entries: {}",
                        String::from_utf8_lossy(duplicate)
                    );
                }
                let mut merged = work_map;
                merged.extend(untracked_map);
                (base_map, merged)
            }
            None => (base_map, work_map),
        },
        ShowUntracked::None | ShowUntracked::ExplicitNone => (base_map, work_map),
    };
    let (changes, warning) = crate::diff::changes_between_maps_with_options(
        &repo,
        &base_map,
        &work_map,
        &[],
        &rename_options,
    )?;
    let prefix = crate::index::current_prefix(&repo);
    let pathspecs: Vec<Vec<u8>> = options
        .paths
        .iter()
        .map(|p| {
            if prefix.is_empty() || p.is_empty() {
                p.clone()
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(p);
                next
            }
        })
        .collect();
    let changes: Vec<_> = changes
        .into_iter()
        .filter(|change| {
            pathspecs.is_empty()
                || pathspecs.iter().any(|s| path_matches(&change.path, s))
                || change
                    .old_path
                    .as_ref()
                    .is_some_and(|old| pathspecs.iter().any(|s| path_matches(old, s)))
                || change
                    .copy_from
                    .as_ref()
                    .is_some_and(|old| pathspecs.iter().any(|s| path_matches(old, s)))
        })
        .collect();

    let show_stat = config.boolean("stash.showstat").unwrap_or(true);
    let show_patch = config.boolean("stash.showpatch").unwrap_or(false);
    let mut stdout = std::io::stdout().lock();
    match options.output {
        Some(ShowOutput::Patch) => {
            for change in &changes {
                crate::diff::write_patch(&repo, change, options.context, &mut stdout)?;
            }
        }
        Some(ShowOutput::Stat) => crate::diff::write_stat(&changes, &mut stdout)?,
        Some(ShowOutput::NameOnly) => crate::diff::write_name_output(&changes, false, &mut stdout)?,
        Some(ShowOutput::NameStatus) => {
            crate::diff::write_name_output(&changes, true, &mut stdout)?
        }
        None => match (show_stat, show_patch) {
            (true, true) => {
                crate::diff::write_stat(&changes, &mut stdout)?;
                for change in &changes {
                    crate::diff::write_patch(&repo, change, options.context, &mut stdout)?;
                }
            }
            (true, false) => crate::diff::write_stat(&changes, &mut stdout)?,
            (false, true) => {
                for change in &changes {
                    crate::diff::write_patch(&repo, change, options.context, &mut stdout)?;
                }
            }
            (false, false) => {}
        },
    }
    drop(stdout);
    if let Some(warning) = warning {
        eprint!("{warning}");
    }
    Ok(())
}

fn parse_show_args(args: &[OsString]) -> Result<Option<ShowOptions>> {
    let mut options = ShowOptions {
        output: None,
        context: 3,
        rename_ops: Vec::new(),
        untracked: ShowUntracked::None,
        spec: None,
        paths: Vec::new(),
    };
    let mut parse_options = true;
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if !parse_options {
            options.paths.push(arg.replace('\\', "/").into_bytes());
            continue;
        }
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--" => parse_options = false,
            "-u" | "--include-untracked" => options.untracked = ShowUntracked::Include,
            "--no-include-untracked" => options.untracked = ShowUntracked::ExplicitNone,
            "--only-untracked" => options.untracked = ShowUntracked::Only,
            "--stat" => options.output = Some(ShowOutput::Stat),
            "--name-only" => options.output = Some(ShowOutput::NameOnly),
            "--name-status" => options.output = Some(ShowOutput::NameStatus),
            "-p" | "--patch" => options.output = Some(ShowOutput::Patch),
            _ => {
                if let Some(rest) = arg.strip_prefix("--stat=") {
                    let _ = rest;
                    options.output = Some(ShowOutput::Stat);
                    continue;
                }
                if let Some(rest) = arg.strip_prefix("--unified=") {
                    options.context = parse_context(rest)?;
                    continue;
                }
                if let Some(result) =
                    crate::diff::parse_rename_long_option(&arg, &mut options.rename_ops)
                {
                    result?;
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    let token = &arg[1..];
                    let mut consumed = false;
                    for (pos, ch) in token.char_indices() {
                        let rest = &token[pos + ch.len_utf8()..];
                        match ch {
                            'h' => return Ok(None),
                            'u' => options.untracked = ShowUntracked::Include,
                            'p' => options.output = Some(ShowOutput::Patch),
                            'U' => {
                                if rest.is_empty() {
                                    let value = iter.next().ok_or_else(|| {
                                        anyhow::anyhow!("option `-U` requires a value")
                                    })?;
                                    options.context = parse_context(&value.to_string_lossy())?;
                                } else {
                                    options.context = parse_context(rest)?;
                                }
                                consumed = true;
                                break;
                            }
                            'M' => {
                                options.rename_ops.push(crate::diff::find_renames_op(rest)?);
                                consumed = true;
                                break;
                            }
                            'C' => {
                                options.rename_ops.push(crate::diff::find_copies_op(rest)?);
                                consumed = true;
                                break;
                            }
                            'B' => {
                                options.rename_ops.push(crate::diff::break_rewrites_op(rest)?);
                                consumed = true;
                                break;
                            }
                            'l' => {
                                let value = if rest.is_empty() {
                                    iter.next()
                                        .map(|v| v.to_string_lossy().into_owned())
                                        .ok_or_else(|| {
                                            anyhow::anyhow!("option `l` requires a value")
                                        })?
                                } else {
                                    rest.to_owned()
                                };
                                let limit = value.parse::<i64>().map_err(|_| {
                                    anyhow::anyhow!("invalid rename limit `{value}`")
                                })?;
                                options.rename_ops.push(crate::diff::RenameOp::RenameLimit(limit));
                                consumed = true;
                                break;
                            }
                            _ => {
                                bail!("unsupported stash show argument `{arg}`");
                            }
                        }
                    }
                    if consumed {
                        continue;
                    }
                    // Only flag characters that do not consume the rest
                    // of the token (e.g. -u, -p) fall through to here
                    // when the whole token was just those characters;
                    // anything else was already handled above.
                    continue;
                }
                if options.spec.is_some() {
                    bail!(
                        "Too many revisions specified: '{}' '{}'",
                        options.spec.as_deref().unwrap_or_default(),
                        arg
                    );
                }
                options.spec = Some(arg.into_owned());
            }
        }
    }
    Ok(Some(options))
}

fn parse_context(value: &str) -> Result<u32> {
    value
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("invalid context size `{value}`"))
}

// ---------------------------------------------------------------------------
// apply / pop
// ---------------------------------------------------------------------------

struct ApplyOptions {
    quiet: bool,
    index: Option<bool>,
    spec: Option<String>,
}

fn parse_apply_args(args: &[OsString], allow_labels: bool) -> Result<Option<ApplyOptions>> {
    let mut options = ApplyOptions {
        quiet: false,
        index: None,
        spec: None,
    };
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "-q" | "--quiet" => options.quiet = true,
            "--index" => options.index = Some(true),
            "--no-index" => options.index = Some(false),
            _ => {
                if allow_labels && arg.starts_with("--label-") {
                    // Accepted for compatibility; labels only affect
                    // conflict markers, which we do not produce.
                    if !arg.contains('=') {
                        iter.next()
                            .ok_or_else(|| anyhow::anyhow!("option `{arg}` requires a value"))?;
                    }
                    continue;
                }
                if arg.starts_with('-') && arg.len() > 1 {
                    bail!("unsupported stash apply argument `{arg}`");
                }
                if options.spec.is_some() {
                    bail!(
                        "Too many revisions specified: '{}' '{}'",
                        options.spec.as_deref().unwrap_or_default(),
                        arg
                    );
                }
                options.spec = Some(arg.into_owned());
            }
        }
    }
    Ok(Some(options))
}

fn apply_command(args: &[OsString]) -> Result<()> {
    let Some(options) = parse_apply_args(args, true)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let info = load_stash_info(&repo, options.spec.as_deref())?;
    apply_stash(&repo, &workdir, &info, options.index, options.quiet)
}

fn pop_command(args: &[OsString]) -> Result<()> {
    let Some(options) = parse_apply_args(args, false)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let (index, revision) = parse_ref_selector(options.spec.as_deref())?;
    let info = load_stash_info_for_selector(&repo, index, &revision)?;
    match apply_stash(&repo, &workdir, &info, options.index, options.quiet) {
        Ok(()) => drop_stash_entry(&repo, index, &revision, options.quiet),
        Err(err) => {
            println!("The stash entry is kept in case you need it again.");
            Err(err)
        }
    }
}

fn apply_stash(
    repo: &gix::Repository,
    workdir: &Path,
    info: &StashInfo,
    index_arg: Option<bool>,
    quiet: bool,
) -> Result<()> {
    let mut index = checked_index(repo)?;
    let current_index_map = crate::index::index_entry_map(&index);
    let base_map = map_from_tree(repo, info.b_tree)?;
    let stash_index_map = map_from_tree(repo, info.i_tree)?;
    let stash_work_map = map_from_tree(repo, info.w_tree)?;
    let untracked_map = match info.u_tree {
        Some(u_tree) => map_from_tree(repo, u_tree)?,
        None => EntryMap::new(),
    };

    let mut hasher = WorktreeHasher::new(repo, &index);
    // Current effective worktree state for indexed paths.
    let mut current_actual: EntryMap = BTreeMap::new();
    for (path, entry) in &current_index_map {
        if let Some(actual) = hasher.actual_entry(repo, workdir, &index, path, Some(*entry))? {
            current_actual.insert(path.clone(), actual);
        }
    }
    // Untracked files sitting where the merged result may need to write.
    let mut untracked_actual: EntryMap = BTreeMap::new();
    for path in stash_work_map.keys() {
        if current_index_map.contains_key(path) {
            continue;
        }
        if let Some(actual) = hasher.actual_entry(repo, workdir, &index, path, None)? {
            untracked_actual.insert(path.clone(), actual);
        }
    }

    let (merged_work, work_conflicts) = three_way(&base_map, &current_index_map, &stash_work_map);
    if !work_conflicts.is_empty() {
        bail!(
            "error: stash apply conflicts in the following files (both sides changed \
             them; a line-level merge is not supported):\n{}\nAborting",
            work_conflicts
                .iter()
                .map(|p| format!("\t{}", String::from_utf8_lossy(p)))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    let use_index = index_arg.unwrap_or_else(|| {
        repo.config_snapshot()
            .boolean("stash.index")
            .unwrap_or(false)
    });
    let has_index =
        use_index && stash_index_map != base_map && stash_index_map != current_index_map;
    let final_index_map = if has_index {
        let (merged_index, conflicts) = three_way(&base_map, &current_index_map, &stash_index_map);
        if !conflicts.is_empty() {
            bail!("error: conflicts in index. Try without --index.");
        }
        merged_index
    } else {
        // Unstage merged changes (keep the pre-apply index entries), except
        // for paths that did not exist in the index yet: those stay staged.
        let mut map = current_index_map.clone();
        for (path, entry) in &merged_work {
            map.entry(path.clone()).or_insert(*entry);
        }
        map
    };

    // Safety: never overwrite a dirty (unstaged) tracked file or an
    // untracked file with different content.
    let mut local_conflicts: Vec<String> = Vec::new();
    let mut untracked_conflicts: Vec<String> = Vec::new();
    let mut all_paths: BTreeSet<&Vec<u8>> = BTreeSet::new();
    all_paths.extend(merged_work.keys());
    all_paths.extend(current_actual.keys());
    all_paths.extend(untracked_actual.keys());
    for path in &all_paths {
        let desired = merged_work.get(*path);
        let current = current_actual
            .get(*path)
            .or_else(|| untracked_actual.get(*path));
        if desired == current {
            continue;
        }
        if let Some(indexed) = current_index_map.get(*path) {
            if current != Some(indexed) {
                local_conflicts.push(String::from_utf8_lossy(path).into_owned());
            }
        } else if current.is_some() {
            untracked_conflicts.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    if !local_conflicts.is_empty() {
        let mut message = String::from(
            "error: Your local changes to the following files would be overwritten by merge:\n",
        );
        for path in local_conflicts {
            message.push_str(&format!("\t{path}\n"));
        }
        message.push_str("Please commit your changes or stash them before you merge.\nAborting");
        bail!(message);
    }
    if !untracked_conflicts.is_empty() {
        let mut message = String::from(
            "error: The following untracked working tree files would be overwritten by merge:\n",
        );
        for path in untracked_conflicts {
            message.push_str(&format!("\t{path}\n"));
        }
        message.push_str("Please move or remove them before you merge.\nAborting");
        bail!(message);
    }

    // Untracked restoration is checked against the merged result and the
    // current worktree before anything is written, so a conflict refuses
    // the whole apply without mutation (Git itself would restore the
    // non-conflicting untracked files and fail; rgit keeps its
    // no-partial-apply guarantee). A path the merge deletes from the index
    // may be recreated as an untracked file, and a path already present
    // with identical content is a no-op.
    let mut restore_conflicts: Vec<String> = Vec::new();
    for (path, entry) in &untracked_map {
        if merged_work.get(path) == Some(entry) {
            continue;
        }
        let mut conflict = merged_work.contains_key(path)
            || merged_work
                .keys()
                .any(|merged| is_strict_ancestor(path, merged) || is_strict_ancestor(merged, path));
        if !conflict {
            for ancestor in ancestor_prefixes(path) {
                let full = workdir.join(path_buf_from_bytes(&ancestor));
                if let Ok(metadata) = full.symlink_metadata()
                    && !(metadata.is_dir() && !metadata.file_type().is_symlink())
                {
                    let tracked_deleted = current_index_map.contains_key(&ancestor)
                        && !merged_work.contains_key(&ancestor);
                    if !tracked_deleted {
                        conflict = true;
                        break;
                    }
                }
            }
        }
        if !conflict {
            let full = workdir.join(path_buf_from_bytes(path));
            match full.symlink_metadata() {
                Err(_) => {}
                Ok(metadata) => {
                    let is_real_dir = metadata.is_dir() && !metadata.file_type().is_symlink();
                    if is_real_dir {
                        // An empty directory is cleared by the write; a
                        // non-empty one is in the way.
                        conflict = is_nonempty_dir(&full);
                    } else if current_index_map.contains_key(path)
                        && !merged_work.contains_key(path)
                    {
                        // Tracked file deleted by the merge; cleanliness
                        // was already checked above.
                    } else {
                        match hasher.actual_entry(repo, workdir, &index, path, None) {
                            Ok(Some(actual)) if actual == *entry => {}
                            _ => conflict = true,
                        }
                    }
                }
            }
        }
        if conflict {
            restore_conflicts.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    if !restore_conflicts.is_empty() {
        let mut message = String::from(
            "error: could not restore untracked files from stash; the following \
             paths already exist with different content:\n",
        );
        for path in restore_conflicts {
            message.push_str(&format!("\t{path}\n"));
        }
        message.push_str("Please move or remove them before you merge.\nAborting");
        bail!(message);
    }

    // Removals first, then writes (mirrors checkout ordering).
    for path in &all_paths {
        let desired = merged_work.get(*path);
        let current = current_actual
            .get(*path)
            .or_else(|| untracked_actual.get(*path));
        if desired == current {
            continue;
        }
        let full = workdir.join(path_buf_from_bytes(path));
        match desired {
            Some(_) => {}
            None => {
                let old =
                    current_index_map
                        .get(*path)
                        .map(|(id, mode)| crate::checkout::EntryInfo {
                            id: *id,
                            mode: *mode,
                        });
                if let Some(entry) = &old
                    && entry.mode == gix::index::entry::Mode::COMMIT
                    && is_nonempty_dir(&full)
                {
                    // Non-empty submodule directory: leave it in place.
                    continue;
                }
                crate::checkout::remove_worktree_path(&full, old.as_ref())?;
                crate::checkout::prune_empty_parents(workdir, full.parent());
            }
        }
    }
    for path in &all_paths {
        let desired = merged_work.get(*path);
        let current = current_actual
            .get(*path)
            .or_else(|| untracked_actual.get(*path));
        if desired == current {
            continue;
        }
        if let Some((id, mode)) = desired {
            let full = workdir.join(path_buf_from_bytes(path));
            let entry = crate::checkout::EntryInfo {
                id: *id,
                mode: *mode,
            };
            crate::checkout::write_worktree_entry(repo, &full, &entry)?;
        }
    }

    // Restore stashed untracked files on top of the merged worktree. They
    // deliberately stay out of the index.
    for (path, (id, mode)) in &untracked_map {
        if merged_work.get(path) == Some(&(*id, *mode)) {
            continue;
        }
        if crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
            continue;
        }
        let full = workdir.join(path_buf_from_bytes(path));
        let entry = crate::checkout::EntryInfo {
            id: *id,
            mode: *mode,
        };
        crate::checkout::write_worktree_entry(repo, &full, &entry)?;
    }

    write_index_to_map(workdir, &mut index, &final_index_map)?;

    if !quiet {
        // Git prints `git status` after a successful apply; a status
        // failure must not turn the apply itself into a failure.
        let _ = crate::status::run(Vec::new());
    }
    Ok(())
}

/// Entry-level three-way merge: picks `theirs` when only theirs changed,
/// `ours` when only ours changed, and reports a conflict where both sides
/// changed the same path differently. Returns (merged, conflict paths).
fn three_way(base: &EntryMap, ours: &EntryMap, theirs: &EntryMap) -> (EntryMap, Vec<Vec<u8>>) {
    let mut paths: BTreeSet<&Vec<u8>> = BTreeSet::new();
    paths.extend(base.keys());
    paths.extend(ours.keys());
    paths.extend(theirs.keys());
    let mut merged = EntryMap::new();
    let mut conflicts = Vec::new();
    for path in paths {
        let b = base.get(path);
        let o = ours.get(path);
        let t = theirs.get(path);
        let picked = if o == t {
            o
        } else if b == o {
            t
        } else if b == t {
            o
        } else {
            conflicts.push(path.clone());
            continue;
        };
        if let Some(entry) = picked {
            merged.insert(path.clone(), *entry);
        }
    }
    (merged, conflicts)
}

// ---------------------------------------------------------------------------
// drop / clear
// ---------------------------------------------------------------------------

fn drop_command(args: &[OsString]) -> Result<()> {
    let mut quiet = false;
    let mut spec: Option<String> = None;
    for raw in args {
        let arg = raw.to_string_lossy();
        match arg.as_ref() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-q" | "--quiet" => quiet = true,
            _ => {
                if arg.starts_with('-') && arg.len() > 1 {
                    bail!("unsupported stash drop argument `{arg}`");
                }
                if spec.is_some() {
                    bail!(
                        "Too many revisions specified: '{}' '{}'",
                        spec.as_deref().unwrap_or_default(),
                        arg
                    );
                }
                spec = Some(arg.into_owned());
            }
        }
    }
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let (index, revision) = parse_ref_selector(spec.as_deref())?;
    drop_stash_entry(&repo, index, &revision, quiet)
}

fn drop_stash_entry(
    repo: &gix::Repository,
    index: usize,
    revision: &str,
    quiet: bool,
) -> Result<()> {
    if repo.find_reference(REF_STASH).is_err() {
        bail!("No stash entries found.");
    }
    let mut entries = read_stash_reflog(repo)?;
    if entries.is_empty() {
        bail!("'{revision}' is not a valid reference");
    }
    if index >= entries.len() {
        let name = revision.split('@').next().unwrap_or(REF_STASH);
        bail!("fatal: log for '{name}' only has {} entries", entries.len());
    }
    let pos = entries.len() - 1 - index;
    let dropped = entries[pos].new;
    entries.remove(pos);
    if entries.is_empty() {
        delete_stash_ref(repo)?;
        remove_stash_reflog_files(repo);
    } else {
        // Repair the previous-oid chain around the removed entry, point
        // the ref at the remaining newest entry, then rewrite the reflog
        // file to exactly the remaining entries.
        let null = gix::ObjectId::null(repo.object_hash());
        let mut previous = null;
        for entry in entries.iter_mut() {
            entry.previous = previous;
            previous = entry.new;
        }
        let new_head = entries.last().expect("non-empty").new;
        update_stash_ref(repo, new_head, "", false)?;
        write_stash_reflog(repo, &entries)?;
    }
    if !quiet {
        println!("Dropped {revision} ({dropped})");
    }
    Ok(())
}

fn clear_command(args: &[OsString]) -> Result<()> {
    if let Some(raw) = args.first() {
        match raw.to_string_lossy().as_ref() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("git stash clear with arguments is unimplemented (`{other}`)"),
        }
    }
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    if repo.find_reference(REF_STASH).is_ok() {
        delete_stash_ref(&repo)?;
        remove_stash_reflog_files(&repo);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Stash entry loading
// ---------------------------------------------------------------------------

#[allow(dead_code)] // commit ids kept for topology validation/diagnostics
struct StashInfo {
    w_commit: gix::ObjectId,
    b_commit: gix::ObjectId,
    i_commit: gix::ObjectId,
    u_commit: Option<gix::ObjectId>,
    w_tree: gix::ObjectId,
    b_tree: gix::ObjectId,
    i_tree: gix::ObjectId,
    u_tree: Option<gix::ObjectId>,
    revision: String,
}

/// Parse a pop/drop selector into (reflog index from newest, display string).
/// Only stash-ref forms are accepted, mirroring Git's `is_stash_ref` check.
fn parse_ref_selector(spec: Option<&str>) -> Result<(usize, String)> {
    let Some(spec) = spec else {
        return Ok((0, "refs/stash@{0}".to_owned()));
    };
    if !spec.is_empty() && spec.bytes().all(|b| b.is_ascii_digit()) {
        let index: usize = spec
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid stash entry `{spec}`"))?;
        return Ok((index, format!("refs/stash@{{{spec}}}")));
    }
    if spec == REF_STASH || spec == "stash" {
        return Ok((0, spec.to_owned()));
    }
    for prefix in ["refs/stash@{", "stash@{"] {
        if let Some(rest) = spec.strip_prefix(prefix)
            && let Some(digits) = rest.strip_suffix('}')
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let index: usize = digits
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid stash entry `{spec}`"))?;
            return Ok((index, spec.to_owned()));
        }
    }
    bail!("'{spec}' is not a stash reference")
}

fn load_stash_info_for_selector(
    repo: &gix::Repository,
    index: usize,
    revision: &str,
) -> Result<StashInfo> {
    if repo.find_reference(REF_STASH).is_err() {
        bail!("No stash entries found.");
    }
    let entries = read_stash_reflog(repo)?;
    if entries.is_empty() {
        bail!("'{revision}' is not a valid reference");
    }
    if index >= entries.len() {
        let name = revision.split('@').next().unwrap_or(REF_STASH);
        bail!("fatal: log for '{name}' only has {} entries", entries.len());
    }
    let w_commit = entries[entries.len() - 1 - index].new;
    stash_info_from_commit(repo, w_commit, revision.to_owned())
}

fn load_stash_info(repo: &gix::Repository, spec: Option<&str>) -> Result<StashInfo> {
    let revision = match spec {
        None => {
            if repo.find_reference(REF_STASH).is_err() {
                bail!("No stash entries found.");
            }
            "refs/stash@{0}".to_owned()
        }
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            format!("refs/stash@{{{s}}}")
        }
        Some(s) => s.to_owned(),
    };
    let id = match repo.rev_parse_single(revision.as_str()) {
        Ok(id) => id.detach(),
        Err(_) => {
            // Produce Git's out-of-range message for reflog selectors.
            if let Some((name, index)) = reflog_selector_parts(&revision)
                && repo.find_reference(REF_STASH).is_ok()
            {
                let count = read_stash_reflog(repo).map(|e| e.len()).unwrap_or(0);
                if count > index {
                    // Reflog exists but gix could not resolve it; fall
                    // through to the generic message below.
                } else if count > 0 {
                    bail!("fatal: log for '{name}' only has {count} entries");
                }
            }
            bail!("'{revision}' is not a valid reference")
        }
    };
    stash_info_from_commit(repo, id, revision)
}

/// Split `name@{n}` reflog selectors into (name, n).
fn reflog_selector_parts(revision: &str) -> Option<(&str, usize)> {
    let (name, rest) = revision.split_once("@{")?;
    let digits = rest.strip_suffix('}')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((name, digits.parse().ok()?))
}

fn stash_info_from_commit(
    repo: &gix::Repository,
    w_commit: gix::ObjectId,
    revision: String,
) -> Result<StashInfo> {
    let not_stash = || anyhow::anyhow!("'{revision}' is not a stash-like commit");
    let object = repo
        .find_object(w_commit)
        .with_context(|| format!("'{revision}' is not a stash-like commit"))?;
    let commit = object.peel_to_commit().map_err(|_| not_stash())?;
    let parents: Vec<gix::ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
    if parents.len() < 2 || parents.len() > 3 {
        return Err(not_stash());
    }
    let (b_commit, i_commit) = (parents[0], parents[1]);
    let i_parents = commit_parents(repo, i_commit).ok_or_else(not_stash)?;
    if i_parents.len() != 1 || i_parents[0] != b_commit {
        return Err(not_stash());
    }
    let u_commit = if parents.len() == 3 {
        let u_parents = commit_parents(repo, parents[2]).ok_or_else(not_stash)?;
        if !u_parents.is_empty() {
            return Err(not_stash());
        }
        Some(parents[2])
    } else {
        None
    };
    let tree_of = |id: gix::ObjectId| -> Result<gix::ObjectId> {
        Ok(repo
            .find_object(id)?
            .peel_to_tree()
            .with_context(|| format!("'{revision}' is not a stash-like commit"))?
            .id)
    };
    let u_tree = match u_commit {
        Some(u_commit) => Some(tree_of(u_commit)?),
        None => None,
    };
    Ok(StashInfo {
        w_commit: commit.id,
        b_commit,
        i_commit,
        u_commit,
        w_tree: tree_of(w_commit)?,
        b_tree: tree_of(b_commit)?,
        i_tree: tree_of(i_commit)?,
        u_tree,
        revision,
    })
}

fn commit_parents(repo: &gix::Repository, id: gix::ObjectId) -> Option<Vec<gix::ObjectId>> {
    let object = repo.find_object(id).ok()?;
    let commit = object.peel_to_commit().ok()?;
    Some(commit.parent_ids().map(|p| p.detach()).collect())
}

// ---------------------------------------------------------------------------
// Reflog handling
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StashReflogEntry {
    previous: gix::ObjectId,
    new: gix::ObjectId,
    signature: String,
    message: String,
}

fn read_stash_reflog(repo: &gix::Repository) -> Result<Vec<StashReflogEntry>> {
    let mut buf: Vec<u8> = Vec::new();
    let Some(iter) = repo
        .refs
        .reflog_iter(REF_STASH, &mut buf)
        .map_err(|err| anyhow::anyhow!("could not read refs/stash reflog: {err}"))?
    else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    for line in iter {
        let line =
            line.map_err(|err| anyhow::anyhow!("could not parse refs/stash reflog: {err}"))?;
        let signature = line.signature;
        let signature_text = match signature.time() {
            Ok(time) => {
                // `Time.offset` is in seconds; reflogs store ±HHMM.
                let offset_seconds = time.offset;
                let sign = if offset_seconds < 0 { '-' } else { '+' };
                let abs = offset_seconds.abs();
                format!(
                    "{} <{}> {} {}{:02}{:02}",
                    signature.name.to_str_lossy(),
                    signature.email.to_str_lossy(),
                    time.seconds,
                    sign,
                    abs / 3600,
                    (abs % 3600) / 60
                )
            }
            Err(_) => format!(
                "{} <{}>",
                signature.name.to_str_lossy(),
                signature.email.to_str_lossy()
            ),
        };
        entries.push(StashReflogEntry {
            previous: line.previous_oid(),
            new: line.new_oid(),
            signature: signature_text,
            message: line.message.to_str_lossy().into_owned(),
        });
    }
    Ok(entries)
}

fn stash_reflog_candidates(repo: &gix::Repository) -> Vec<PathBuf> {
    let mut candidates = vec![
        repo.common_dir().join("logs/refs/stash"),
        repo.git_dir().join("logs/refs/stash"),
        repo.path().join("logs/refs/stash"),
    ];
    candidates.dedup();
    candidates
}

fn remove_stash_reflog_files(repo: &gix::Repository) {
    for path in stash_reflog_candidates(repo) {
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write_stash_reflog(repo: &gix::Repository, entries: &[StashReflogEntry]) -> Result<()> {
    let path = stash_reflog_candidates(repo)
        .into_iter()
        .find(|p| p.is_file())
        .unwrap_or_else(|| repo.common_dir().join("logs/refs/stash"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut contents = String::new();
    for entry in entries {
        let message = entry.message.lines().next().unwrap_or("");
        contents.push_str(&format!(
            "{} {} {}\t{message}\n",
            entry.previous, entry.new, entry.signature
        ));
    }
    let tmp = path.with_file_name(format!(".stash-reflog.tmp-{}", std::process::id()));
    std::fs::write(&tmp, contents).with_context(|| format!("failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Ref updates
// ---------------------------------------------------------------------------

fn update_stash_ref(
    repo: &gix::Repository,
    new_id: gix::ObjectId,
    reflog_message: &str,
    force_create_reflog: bool,
) -> Result<()> {
    let name: gix::refs::FullName = REF_STASH.try_into()?;
    let edit = gix::refs::transaction::RefEdit::new(
        name,
        gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog,
                message: gix::bstr::BString::from(reflog_message),
            },
            expected: gix::refs::transaction::PreviousValue::Any,
            new: gix::refs::Target::Object(new_id),
        },
    );
    repo.edit_reference(edit)?;
    Ok(())
}

fn delete_stash_ref(repo: &gix::Repository) -> Result<()> {
    let name: gix::refs::FullName = REF_STASH.try_into()?;
    let edit = gix::refs::transaction::RefEdit::new(
        name,
        gix::refs::transaction::Change::Delete {
            expected: gix::refs::transaction::PreviousValue::MustExist,
            log: gix::refs::transaction::RefLog::AndReference,
        },
    );
    repo.edit_reference(edit)
        .with_context(|| format!("failed to delete {REF_STASH}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Index / worktree plumbing
// ---------------------------------------------------------------------------

fn checked_index(repo: &gix::Repository) -> Result<gix::index::File> {
    let index = crate::index::open_or_empty(repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            bail!("you have unresolved conflicts; finish the merge first");
        }
        if entry
            .flags
            .contains(gix::index::entry::Flags::INTENT_TO_ADD)
        {
            bail!(
                "unsupported index entry with intent-to-add flags at `{}`",
                String::from_utf8_lossy(entry.path(&index))
            );
        }
        if entry
            .flags
            .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            bail!(
                "unsupported skip-worktree index entry at `{}`",
                String::from_utf8_lossy(entry.path(&index))
            );
        }
        if entry.id.is_null() {
            bail!(
                "unsupported null object id in index at `{}`",
                String::from_utf8_lossy(entry.path(&index))
            );
        }
    }
    Ok(index)
}

fn map_from_tree(repo: &gix::Repository, tree_id: gix::ObjectId) -> Result<EntryMap> {
    let index = repo.index_from_tree(&tree_id)?;
    Ok(crate::index::index_entry_map(&index))
}

fn tree_from_map(repo: &gix::Repository, map: &EntryMap) -> Result<gix::ObjectId> {
    let mut state = gix::index::State::new(repo.object_hash());
    for (path, (id, mode)) in map {
        state.dangerously_push_entry(
            Default::default(),
            *id,
            gix::index::entry::Flags::empty(),
            *mode,
            BStr::new(path),
        );
    }
    state.sort_entries();
    let index = gix::index::File::from_state(state, repo.index_path());
    crate::tree::write_tree_from_index(repo, &index)
}

fn create_commit(
    repo: &gix::Repository,
    message: &str,
    tree: gix::ObjectId,
    parents: Vec<gix::ObjectId>,
) -> Result<gix::ObjectId> {
    Ok(repo
        .new_commit(message, tree, parents)
        .context("failed to create stash commit (is a user identity configured?)")?
        .id)
}

fn commit_subject(repo: &gix::Repository, commit_id: gix::ObjectId) -> String {
    let Ok(object) = repo.find_object(commit_id) else {
        return String::new();
    };
    let Ok(commit) = object.peel_to_commit() else {
        return String::new();
    };
    let Ok(message) = commit.message_raw() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for line in message.lines() {
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        parts.push(line.to_str_lossy().into_owned());
    }
    parts.join(" ")
}

/// Reset worktree paths in `from_map` ∪ `target_map` to `target_map` and
/// rewrite the index to `target_map`. Untracked files outside those maps are
/// never touched.
fn reset_to_map(
    repo: &gix::Repository,
    workdir: &Path,
    index: &mut gix::index::File,
    current_index_map: &EntryMap,
    from_map: EntryMap,
    target_map: &EntryMap,
) -> Result<()> {
    let mut paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    paths.extend(from_map.keys().cloned());
    paths.extend(target_map.keys().cloned());
    // Removals first.
    for path in &paths {
        if target_map.contains_key(path) {
            continue;
        }
        let full = workdir.join(path_buf_from_bytes(path));
        let old = current_index_map
            .get(path)
            .or_else(|| from_map.get(path))
            .map(|(id, mode)| crate::checkout::EntryInfo {
                id: *id,
                mode: *mode,
            });
        if let Some(entry) = &old
            && entry.mode == gix::index::entry::Mode::COMMIT
            && is_nonempty_dir(&full)
        {
            // Non-empty submodule directory: leave it in place.
            continue;
        }
        crate::checkout::remove_worktree_path(&full, old.as_ref())?;
        crate::checkout::prune_empty_parents(workdir, full.parent());
    }
    for path in &paths {
        let Some((id, mode)) = target_map.get(path) else {
            continue;
        };
        if !crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
            let full = workdir.join(path_buf_from_bytes(path));
            let entry = crate::checkout::EntryInfo {
                id: *id,
                mode: *mode,
            };
            crate::checkout::write_worktree_entry(repo, &full, &entry)?;
        }
    }
    write_index_to_map(workdir, index, target_map)
}

fn write_index_to_map(
    workdir: &Path,
    index: &mut gix::index::File,
    target_map: &EntryMap,
) -> Result<()> {
    let existing: Vec<Vec<u8>> = crate::index::index_entry_map(index)
        .keys()
        .cloned()
        .collect();
    for path in existing {
        crate::index::remove_entry(index, path.as_slice().as_bstr());
    }
    for (path, (id, mode)) in target_map {
        let stat = if crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
            let full = workdir.join(path_buf_from_bytes(path));
            crate::index::stat_for_path(&full).unwrap_or_default()
        } else {
            gix::index::entry::Stat::default()
        };
        crate::index::upsert_entry(index, BStr::new(path), *id, *mode, stat);
    }
    crate::index::write_index(index)
}

fn is_nonempty_dir(path: &Path) -> bool {
    path.is_dir() && std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_some())
}

fn path_buf_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn path_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && &path[..spec.len()] == spec && path[spec.len()] == b'/')
}

/// Hashes worktree files the way `git add` would (clean-filter pipeline when
/// available, raw bytes otherwise), with a fast path for files that already
/// match their index entry byte-for-byte.
struct WorktreeHasher<'repo> {
    pipeline: Option<gix::filter::Pipeline<'repo>>,
}

impl<'repo> WorktreeHasher<'repo> {
    fn new(repo: &'repo gix::Repository, index: &gix::index::File) -> Self {
        let pipeline = repo
            .attributes(
                index,
                gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
                gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
                None,
            )
            .ok()
            .and_then(|stack| gix::filter::Pipeline::new(repo, stack.detach()).ok());
        Self { pipeline }
    }

    /// The effective worktree entry at `path`, or `None` if absent. `expected`
    /// (usually the index entry) enables the byte-for-byte fast path.
    fn actual_entry(
        &mut self,
        repo: &gix::Repository,
        workdir: &Path,
        index: &gix::index::File,
        path: &[u8],
        expected: Option<(gix::ObjectId, gix::index::entry::Mode)>,
    ) -> Result<Option<(gix::ObjectId, gix::index::entry::Mode)>> {
        use gix::index::entry::Mode;
        if let Some((_id, mode)) = expected
            && mode == Mode::COMMIT
        {
            // Submodule gitlinks pass through unchanged, like Git.
            return Ok(expected);
        }
        let full = workdir.join(path_buf_from_bytes(path));
        let metadata = match full.symlink_metadata() {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("could not stat {}", full.display()));
            }
        };
        if metadata.is_dir() {
            bail!(
                "refusing to stash: `{}` is a directory where a file was expected",
                String::from_utf8_lossy(path)
            );
        }
        if metadata.file_type().is_symlink() {
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let target = std::fs::read_link(&full)
                    .with_context(|| format!("could not read symlink {}", full.display()))?;
                let bytes = target.as_os_str().as_bytes();
                if let Some((id, Mode::SYMLINK)) = expected
                    && crate::index::blob_object_id(bytes, id.kind()) == id
                {
                    return Ok(expected);
                }
                let id = repo.write_blob(bytes)?.detach();
                return Ok(Some((id, Mode::SYMLINK)));
            }
            #[cfg(not(unix))]
            {
                bail!("symlinks are not supported on this platform");
            }
        }
        if !metadata.is_file() {
            bail!(
                "refusing to stash: unsupported file type at `{}`",
                String::from_utf8_lossy(path)
            );
        }
        if let Some((id, mode)) = expected
            && crate::index::worktree_entry_matches(workdir, path, id, mode)
        {
            return Ok(expected);
        }
        if let Some(pipeline) = self.pipeline.as_mut() {
            let filtered = pipeline
                .worktree_file_to_object(BStr::new(path), index)
                .with_context(|| {
                    format!(
                        "could not hash `{}` for stash",
                        String::from_utf8_lossy(path)
                    )
                })?;
            return Ok(match filtered {
                Some((id, kind, _)) => {
                    let mode = match kind {
                        gix_object::tree::EntryKind::Blob => Mode::FILE,
                        gix_object::tree::EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
                        gix_object::tree::EntryKind::Link => Mode::SYMLINK,
                        gix_object::tree::EntryKind::Commit => Mode::COMMIT,
                        gix_object::tree::EntryKind::Tree => {
                            bail!(
                                "refusing to stash: `{}` resolves to a tree",
                                String::from_utf8_lossy(path)
                            )
                        }
                    };
                    Some((id, mode))
                }
                None => None,
            });
        }
        // Raw fallback (mirrors the documented limitation elsewhere in rgit).
        let content =
            std::fs::read(&full).with_context(|| format!("could not read {}", full.display()))?;
        let id = crate::index::blob_object_id(&content, repo.object_hash());
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        Ok(Some((
            id,
            if executable {
                Mode::FILE_EXECUTABLE
            } else {
                Mode::FILE
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn oid(fill: u8) -> gix::ObjectId {
        gix::hash::ObjectId::from_bytes_or_panic(&[fill; 20])
    }

    fn entry(fill: u8) -> (gix::ObjectId, gix::index::entry::Mode) {
        (oid(fill), gix::index::entry::Mode::FILE)
    }

    fn map(pairs: &[(&[u8], u8)]) -> EntryMap {
        pairs
            .iter()
            .map(|(path, fill)| (path.to_vec(), entry(*fill)))
            .collect()
    }

    #[test]
    fn parses_push_forms() {
        let opts = parse_push_args(&args(&[]), PushMode::Explicit)
            .unwrap()
            .expect("opts");
        assert!(!opts.keep_index && !opts.quiet && opts.message.is_none());

        let opts = parse_push_args(&args(&["-m", "hello world"]), PushMode::Explicit)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.message.as_deref(), Some("hello world"));

        let opts = parse_push_args(&args(&["-kq", "-mmsg"]), PushMode::Explicit)
            .unwrap()
            .expect("opts");
        assert!(opts.keep_index && opts.quiet);
        assert_eq!(opts.message.as_deref(), Some("msg"));

        let opts = parse_push_args(
            &args(&["--keep-index", "--message=hi there"]),
            PushMode::Explicit,
        )
        .unwrap()
        .expect("opts");
        assert!(opts.keep_index);
        assert_eq!(opts.message.as_deref(), Some("hi there"));

        // Paths after `--` become pathspecs (refused later, before any I/O).
        let opts = parse_push_args(&args(&["--", "a.txt"]), PushMode::Explicit)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.pathspecs, ["a.txt"]);

        // `-u`/`-a` select the untracked mode; when both appear, the last
        // one wins (Git's parse-options behaviour), including clusters.
        for (values, expected) in [
            (vec!["--include-untracked"], UntrackedMode::Include),
            (vec!["-u"], UntrackedMode::Include),
            (vec!["--all"], UntrackedMode::All),
            (vec!["-a"], UntrackedMode::All),
            (vec!["-u", "-a"], UntrackedMode::All),
            (vec!["-a", "-u"], UntrackedMode::Include),
            (vec!["--all", "--include-untracked"], UntrackedMode::Include),
            (vec!["-a", "--no-include-untracked"], UntrackedMode::None),
            (vec!["--no-all"], UntrackedMode::None),
        ] {
            let opts = parse_push_args(&args(&values), PushMode::Explicit)
                .unwrap()
                .expect("opts");
            assert_eq!(opts.untracked, expected, "{values:?}");
        }
        let opts = parse_push_args(&args(&["-uk"]), PushMode::Explicit)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.untracked, UntrackedMode::Include);
        assert!(opts.keep_index);
        // The bare assumed form accepts the same options (`git stash -u`).
        let opts = parse_push_args(&args(&["-u"]), PushMode::Assumed)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.untracked, UntrackedMode::Include);

        assert!(parse_push_args(&args(&["--patch"]), PushMode::Explicit).is_err());
        assert!(parse_push_args(&args(&["--staged"]), PushMode::Explicit).is_err());
        assert!(parse_push_args(&args(&["--bogus"]), PushMode::Explicit).is_err());
        assert!(parse_push_args(&args(&["-m"]), PushMode::Explicit).is_err());
        assert!(
            parse_push_args(&args(&["--help"]), PushMode::Explicit)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn assumed_push_rejects_bare_words_like_git() {
        assert!(parse_push_args(&args(&["some", "words"]), PushMode::Assumed).is_err());
        let opts = parse_push_args(&args(&["-m", "x"]), PushMode::Assumed)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.message.as_deref(), Some("x"));
    }

    #[test]
    fn save_joins_message_words() {
        let opts = parse_push_args(&args(&["legacy", "message", "words"]), PushMode::Save)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.message.as_deref(), Some("legacy message words"));
    }

    #[test]
    fn parses_ref_selectors() {
        assert_eq!(
            parse_ref_selector(None).unwrap(),
            (0, "refs/stash@{0}".to_owned())
        );
        assert_eq!(
            parse_ref_selector(Some("0")).unwrap(),
            (0, "refs/stash@{0}".to_owned())
        );
        assert_eq!(
            parse_ref_selector(Some("2")).unwrap(),
            (2, "refs/stash@{2}".to_owned())
        );
        assert_eq!(
            parse_ref_selector(Some("stash@{1}")).unwrap(),
            (1, "stash@{1}".to_owned())
        );
        assert_eq!(
            parse_ref_selector(Some("refs/stash@{3}")).unwrap(),
            (3, "refs/stash@{3}".to_owned())
        );
        assert_eq!(
            parse_ref_selector(Some("refs/stash")).unwrap(),
            (0, "refs/stash".to_owned())
        );
        // Raw commit ids are not stash references for pop/drop.
        assert!(parse_ref_selector(Some("cef9d6970ce796a9110137aa3218f320b66350bf")).is_err());
        assert!(parse_ref_selector(Some("HEAD")).is_err());
        assert!(parse_ref_selector(Some("stash@{x}")).is_err());
    }

    #[test]
    fn three_way_picks_the_changed_side() {
        let base = map(&[(b"a", 1), (b"b", 1), (b"c", 1), (b"d", 1)]);
        // ours changes b, theirs changes c, both delete d identically.
        let ours = map(&[(b"a", 1), (b"b", 2), (b"c", 1)]);
        let theirs = map(&[(b"a", 1), (b"b", 1), (b"c", 3)]);
        let (merged, conflicts) = three_way(&base, &ours, &theirs);
        assert!(conflicts.is_empty());
        assert_eq!(merged, map(&[(b"a", 1), (b"b", 2), (b"c", 3)]));

        // Both sides change the same path differently: conflict.
        let ours = map(&[(b"a", 2)]);
        let theirs = map(&[(b"a", 3)]);
        let base = map(&[(b"a", 1)]);
        let (_merged, conflicts) = three_way(&base, &ours, &theirs);
        assert_eq!(conflicts, [b"a".to_vec()]);

        // Theirs adds a new path: taken.
        let base = map(&[(b"a", 1)]);
        let theirs = map(&[(b"a", 1), (b"new", 9)]);
        let (merged, conflicts) = three_way(&base, &base.clone(), &theirs);
        assert!(conflicts.is_empty());
        assert_eq!(merged.get(b"new".as_slice()), Some(&entry(9)));
    }

    #[test]
    fn parses_show_and_apply_forms() {
        let opts = parse_show_args(&args(&["--name-only", "stash@{1}"]))
            .unwrap()
            .expect("opts");
        assert_eq!(opts.output, Some(ShowOutput::NameOnly));
        assert_eq!(opts.spec.as_deref(), Some("stash@{1}"));

        let opts = parse_show_args(&args(&["--stat"])).unwrap().expect("opts");
        assert_eq!(opts.output, Some(ShowOutput::Stat));
        assert!(opts.spec.is_none());
        assert_eq!(opts.untracked, ShowUntracked::None);

        for (values, expected) in [
            (vec!["-u"], ShowUntracked::Include),
            (vec!["--include-untracked"], ShowUntracked::Include),
            (vec!["--only-untracked"], ShowUntracked::Only),
            (vec!["--no-include-untracked"], ShowUntracked::ExplicitNone),
        ] {
            let opts = parse_show_args(&args(&values)).unwrap().expect("opts");
            assert_eq!(opts.untracked, expected, "{values:?}");
        }

        let opts = parse_apply_args(&args(&["--index", "-q", "1"]), true)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.index, Some(true));
        assert!(opts.quiet);
        assert_eq!(opts.spec.as_deref(), Some("1"));

        assert!(parse_apply_args(&args(&["--label-ours", "x"]), false).is_err());
        assert!(parse_show_args(&args(&["1", "2"])).is_err());
    }
}

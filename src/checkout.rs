//! `rgit checkout` / `rgit switch` - move HEAD to another branch or commit.
//!
//! Updates the working tree and index so that paths which differ between the
//! current HEAD and the target are rewritten, while local (staged or
//! unstaged) changes to paths that are identical in both trees are carried
//! over untouched. Checkout refuses to overwrite local changes or untracked
//! files that the target would replace, matching Git's safety properties.
//! `--force` overrides those refusals.
//!
//! `checkout -`/`switch -` resolves the previous checkout target from HEAD's reflog.
//! Limitation: Clean-filter handling during
//! the worktree comparison hashes raw file contents, so repositories relying
//! on CRLF conversion or custom clean filters may see spurious refusals.

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

const CHECKOUT_USAGE: &str = "usage: rgit checkout [-f] [--detach] [-b <new-branch> [<start>]] <branch|commit>";
const SWITCH_USAGE: &str = "usage: rgit switch [-f] [--detach] [-c <new-branch> [<start>]] <branch>";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Checkout,
    Switch,
}

struct Options {
    force: bool,
    detach: bool,
    create: Option<(String, bool)>, // (name, force-create-if-exists)
    target: Option<String>,
    paths: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct EntryInfo {
    pub(crate) id: gix::ObjectId,
    pub(crate) mode: gix::index::entry::Mode,
}

pub fn run(args: Vec<OsString>, mode: Mode) -> Result<()> {
    let usage = match mode {
        Mode::Checkout => CHECKOUT_USAGE,
        Mode::Switch => SWITCH_USAGE,
    };
    let Some(mut options) = parse_args(&args, mode, usage)? else {
        println!("{usage}");
        return Ok(());
    };

    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    if options.target.as_deref() == Some("-") && options.paths.is_empty() {
        options.target = Some(previous_checkout_target(&repo)?);
    }
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let Some(workdir) = repo.workdir().map(|p| p.to_owned()) else {
        bail!("this operation must be run in a work tree");
    };

    if !options.paths.is_empty() {
        if mode == Mode::Switch {
            bail!("`switch` does not accept pathspecs");
        }
        return restore_paths(&repo, &workdir, &options);
    }

    // Resolve the target: either an existing/new branch (symbolic HEAD) or a
    // detached commit.
    enum Target {
        Branch(String),
        Detached(gix::ObjectId, String),
    }
    let target: Target = if let Some((name, force_create)) = &options.create {
        crate::branch::validate_branch_name(name)?;
        let start_spec = options.target.as_deref();
        let oid = resolve_commit(&repo, start_spec.unwrap_or("HEAD"))?;
        let full = format!("refs/heads/{name}");
        if repo.find_reference(full.as_str()).is_ok() {
            if !force_create {
                bail!("a branch named '{name}' already exists");
            }
            repo.reference(
                full.as_str(),
                oid,
                gix::refs::transaction::PreviousValue::Any,
                format!("branch: Created from {}", start_spec.unwrap_or("HEAD")).as_str(),
            )?;
        } else {
            repo.reference(
                full.as_str(),
                oid,
                gix::refs::transaction::PreviousValue::MustNotExist,
                format!("branch: Created from {}", start_spec.unwrap_or("HEAD")).as_str(),
            )?;
        }
        Target::Branch(name.clone())
    } else {
        let spec = options
            .target
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("{usage}"))?;
        let local_branch = format!("refs/heads/{spec}");
        if !options.detach && repo.find_reference(local_branch.as_str()).is_ok() {
            Target::Branch(spec.to_owned())
        } else if mode == Mode::Switch && !options.detach {
            bail!("invalid reference: {spec}");
        } else {
            let oid = resolve_commit(&repo, spec)?;
            Target::Detached(oid, spec.to_owned())
        }
    };

    let (target_commit, target_ref) = match &target {
        Target::Branch(name) => {
            let oid = resolve_commit(&repo, name)?;
            (oid, gix::refs::Target::Symbolic(
                format!("refs/heads/{name}").as_str().try_into()?,
            ))
        }
        Target::Detached(oid, _) => (*oid, gix::refs::Target::Object(*oid)),
    };

    // Already on the requested branch: no-op, like Git.
    let current_branch = crate::branch::current_branch(&repo);
    if let Target::Branch(name) = &target
        && current_branch.as_deref() == Some(name.as_str())
        && options.create.is_none()
    {
        println!("Already on '{name}'");
        return Ok(());
    }

    let current_index = crate::index::open_or_empty(&repo)?;
    if current_index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
    {
        bail!("you have unresolved conflicts; finish the merge first");
    }
    let current_map = entry_map(&current_index);

    let head_map: BTreeMap<Vec<u8>, EntryInfo> = match repo.head_tree_id() {
        Ok(tree_id) => {
            let tree_oid = tree_id.detach();
            entry_map(&repo.index_from_tree(&tree_oid)?)
        }
        Err(_) => BTreeMap::new(),
    };
    let target_tree = peel_to_tree(&repo, target_commit)?;
    let target_index = repo.index_from_tree(&target_tree)?;
    let target_map = entry_map(&target_index);

    let all_paths: BTreeSet<&Vec<u8>> = head_map.keys().chain(target_map.keys()).collect();

    let mut removals: Vec<Vec<u8>> = Vec::new();
    let mut writes: Vec<(Vec<u8>, EntryInfo)> = Vec::new();
    let mut local_conflicts: Vec<String> = Vec::new();
    let mut untracked_conflicts: Vec<String> = Vec::new();

    for path in all_paths {
        let head = head_map.get(path);
        let target_entry = target_map.get(path);
        let unchanged = match (head, target_entry) {
            (Some(h), Some(t)) => h.id == t.id && h.mode == t.mode,
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            continue;
        }
        let staged_entry = current_map.get(path);
        let staged_dirty = match (head, staged_entry) {
            (Some(h), Some(s)) => s.id != h.id || s.mode != h.mode,
            (None, Some(_)) => true,
            (Some(_), None) => true,
            (None, None) => false,
        };
        let full_path = workdir.join(path_bytes_to_path(path));
        if let Some(t) = target_entry {
            // Path is created or changed by the target.
            match head {
                Some(h) => {
                    if staged_dirty || !worktree_clean(&repo, &full_path, h) {
                        if options.force {
                            writes.push((path.clone(), t.clone()));
                        } else {
                            local_conflicts.push(path_string(path));
                        }
                    } else {
                        writes.push((path.clone(), t.clone()));
                    }
                }
                None => {
                    // Only in target: staged entry or untracked file conflict.
                    if staged_entry.is_some() {
                        local_conflicts.push(path_string(path));
                    } else if full_path.symlink_metadata().is_ok() {
                        if path_is_dir(&full_path) && dir_is_empty(&full_path) {
                            writes.push((path.clone(), t.clone()));
                        } else if !options.force && !worktree_matches(&repo, &full_path, t) {
                            untracked_conflicts.push(path_string(path));
                        } else {
                            writes.push((path.clone(), t.clone()));
                        }
                    } else {
                        writes.push((path.clone(), t.clone()));
                    }
                }
            }
        } else if let Some(h) = head {
            // Path exists only in HEAD: removed by the target.
            if staged_dirty || !worktree_clean(&repo, &full_path, h) {
                if options.force {
                    removals.push(path.clone());
                } else {
                    local_conflicts.push(path_string(path));
                }
            } else {
                removals.push(path.clone());
            }
        }
    }
    // Directory/file conflicts from untracked entries in the way are caught
    // again at write time and reported then.

    if !options.force && (!local_conflicts.is_empty() || !untracked_conflicts.is_empty()) {
        let mut message = String::new();
        if !local_conflicts.is_empty() {
            message.push_str("error: Your local changes to the following files would be overwritten by checkout:\n");
            for path in &local_conflicts {
                message.push_str(&format!("\t{path}\n"));
            }
            message.push_str("Please commit your changes or stash them before you switch branches.\n");
        }
        if !untracked_conflicts.is_empty() {
            message.push_str("error: The following untracked working tree files would be overwritten by checkout:\n");
            for path in &untracked_conflicts {
                message.push_str(&format!("\t{path}\n"));
            }
            message.push_str("Please move or remove them before you switch branches.\n");
        }
        message.push_str("Aborting");
        bail!("{message}");
    }

    // Apply removals first (clears the way for file<->directory changes),
    // then writes.
    for path in &removals {
        let full_path = workdir.join(path_bytes_to_path(path));
        remove_worktree_path(&full_path, head_map.get(path))?;
        prune_empty_parents(&workdir, full_path.parent());
    }
    let mut written_stat: BTreeMap<Vec<u8>, gix::index::entry::Stat> = BTreeMap::new();
    for (path, entry) in &writes {
        let full_path = workdir.join(path_bytes_to_path(path));
        write_worktree_entry(&repo, &full_path, entry)?;
        written_stat.insert(path.clone(), crate::index::stat_for_path(&full_path)?);
    }

    // Rebuild the index: start from the current one so carried staged
    // changes survive, then apply removals and writes.
    let mut index = crate::index::open_or_empty(&repo)?;
    for path in &removals {
        crate::index::remove_entry(&mut index, path.as_slice().as_bstr());
    }
    for (path, entry) in &writes {
        let stat = written_stat[path];
        crate::index::upsert_entry(&mut index, path.as_slice().as_bstr(), entry.id, entry.mode, stat);
    }
    crate::index::write_index(&mut index)?;

    // Move HEAD (with a reflog entry like Git's).
    let from_label = current_branch
        .clone()
        .unwrap_or_else(|| short_id(repo.head_id().map(|id| id.detach()).ok()));
    let to_label = match &target {
        Target::Branch(name) => name.clone(),
        Target::Detached(_, spec) => spec.clone(),
    };
    let head_name: gix::refs::FullName = "HEAD".try_into()?;
    let edit = gix::refs::transaction::RefEdit::new(
        head_name,
        gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: gix::bstr::BString::from(format!("checkout: moving from {from_label} to {to_label}")),
            },
            expected: gix::refs::transaction::PreviousValue::Any,
            new: target_ref,
        },
    );
    let old_head = repo
        .head_id()
        .map(|id| id.detach())
        .unwrap_or_else(|_| gix::ObjectId::null(repo.object_hash()));
    let reflog_message = format!("checkout: moving from {from_label} to {to_label}");
    repo.edit_reference(edit).context("failed to update HEAD")?;
    // gix does not append to HEAD's reflog for a symbolic-target update even
    // though `RefLog::AndReference` is requested. Git does, and `checkout -`
    // depends on those entries, so append the entry explicitly.
    if let Ok(new_head) = repo.head_id().map(|id| id.detach()) {
        crate::merge::append_head_reflog(&repo, old_head, new_head, &reflog_message)?;
    }

    if let Target::Branch(name) = &target {
        eprintln!("Switched to branch '{name}'");
    }
    let _ = std::io::stdout().flush();
    Ok(())
}

fn parse_args(args: &[OsString], mode: Mode, usage: &str) -> Result<Option<Options>> {
    let mut options = Options {
        force: false,
        detach: false,
        create: None,
        target: None,
        paths: Vec::new(),
    };
    let mut operands: Vec<String> = Vec::new();
    let mut saw_dashdash = false;
    let mut iter = args.iter();
    let mut parse_options = true;
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "-f" | "--force" => {
                    options.force = true;
                    continue;
                }
                "--detach" => {
                    options.detach = true;
                    continue;
                }
                "-b" | "-B" | "-c" | "-C" => {
                    let force_create = arg.ends_with('B') || arg.ends_with('C');
                    let name = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("option `{arg}` requires a branch name\n\n{usage}"))?;
                    options.create = Some((name.to_string_lossy().into_owned(), force_create));
                    continue;
                }
                "--" => {
                    parse_options = false;
                    saw_dashdash = true;
                    continue;
                }
                _ => {
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported checkout argument `{arg}`\n\n{usage}");
                    }
                }
            }
        }
        if saw_dashdash {
            options.paths.push(arg.into_owned());
        } else {
            operands.push(arg.into_owned());
        }
    }
    if !options.paths.is_empty() {
        if options.create.is_some() {
            bail!("`-b` cannot be used with pathspecs

{usage}");
        }
        if options.detach {
            bail!("`--detach` cannot be used with pathspecs

{usage}");
        }
        match operands.len() {
            0 => {}
            1 => options.target = Some(operands.into_iter().next().expect("one operand")),
            _ => bail!("{usage}"),
        }
    } else {
        match operands.len() {
            0 => {
                if options.create.is_none() {
                    bail!("{usage}");
                }
            }
            1 => options.target = Some(operands.into_iter().next().expect("one operand")),
            2 if options.create.is_some() => {
                let mut iter = operands.into_iter();
                options.target = Some(iter.nth(1).expect("second operand"));
            }
            _ => bail!("{usage}"),
        }
    }
    if mode == Mode::Switch && options.detach && options.create.is_some() {
        bail!("`switch --detach` cannot be combined with `-c`");
    }
    Ok(Some(options))
}

fn previous_checkout_target(repo: &gix::Repository) -> Result<String> {
    let path = repo.path().join("logs/HEAD");
    let Ok(contents) = std::fs::read_to_string(&path) else {
        bail!("there is no previous checkout");
    };
    for line in contents.lines().rev() {
        let Some((_, message)) = line.split_once('\t') else {
            continue;
        };
        let Some(movement) = message.strip_prefix("checkout: moving from ") else {
            continue;
        };
        if let Some((from, _)) = movement.rsplit_once(" to ") {
            return Ok(from.to_owned());
        }
    }
    bail!("there is no previous checkout")
}

fn restore_paths(repo: &gix::Repository, workdir: &Path, options: &Options) -> Result<()> {
    let mut index = crate::index::open_or_empty(repo)?;
    if index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
    {
        bail!("you have unresolved conflicts; finish the merge first");
    }
    let current_map = entry_map(&index);
    let prefix = crate::index::current_prefix(repo);
    let specs = normalize_pathspecs(&options.paths, &prefix)?;

    let source_map = if let Some(spec) = options.target.as_deref() {
        let id = repo
            .rev_parse_single(spec)
            .map(|id| id.detach())
            .with_context(|| format!("invalid reference: {spec}"))?;
        let object = repo.find_object(id).context("failed to read revision object")?;
        let tree = object
            .peel_to_tree()
            .with_context(|| format!("reference is not a tree-ish: {spec}"))?;
        entry_map(&repo.index_from_tree(&tree.id)?)
    } else {
        current_map.clone()
    };

    for (spec, original) in &specs {
        if !source_map.keys().any(|path| pathspec_matches(path, spec)) {
            bail!("error: pathspec '{original}' did not match any file(s) known to git");
        }
    }

    let mut writes: Vec<(Vec<u8>, EntryInfo)> = source_map
        .iter()
        .filter(|(path, _)| specs.iter().any(|(spec, _)| pathspec_matches(path, spec)))
        .map(|(path, entry)| (path.clone(), entry.clone()))
        .collect();
    writes.sort_by(|a, b| a.0.cmp(&b.0));

    // Unlike a branch checkout, the pathspec restore form never deletes
    // tracked entries that are absent from the source tree; it only writes
    // paths that exist in the source. This is observable Git behaviour.
    let removals: Vec<Vec<u8>> = Vec::new();

    for path in &removals {
        let full_path = workdir.join(path_bytes_to_path(path));
        remove_worktree_path(&full_path, current_map.get(path))?;
        prune_empty_parents(workdir, full_path.parent());
    }

    let mut stats: BTreeMap<Vec<u8>, gix::index::entry::Stat> = BTreeMap::new();
    for (path, entry) in &writes {
        let full_path = workdir.join(path_bytes_to_path(path));
        write_worktree_entry(repo, &full_path, entry)?;
        stats.insert(path.clone(), crate::index::stat_for_path(&full_path)?);
    }

    // Refresh stat information for worktree restores, and for tree restores
    // make the affected portion of the index match the source tree exactly.
    let mut index_changed = false;
    for path in &removals {
        index_changed |= crate::index::remove_entry(&mut index, path.as_slice().as_bstr());
    }
    for (path, entry) in &writes {
        if options.target.is_some()
            || current_map
                .get(path)
                .is_some_and(|old| old.id == entry.id && old.mode == entry.mode)
        {
            let stat = stats[path];
            crate::index::upsert_entry(&mut index, path.as_slice().as_bstr(), entry.id, entry.mode, stat);
            index_changed = true;
        }
    }
    if index_changed {
        crate::index::write_index(&mut index)?;
    }
    Ok(())
}

fn normalize_pathspecs(
    args: &[String],
    prefix: &[u8],
) -> Result<Vec<(Vec<u8>, String)>> {
    let mut out = Vec::new();
    for original in args {
        let mut text = original.as_str();
        if text.starts_with('/') || text.contains('\0') {
            bail!("unsupported pathspec '{original}'");
        }
        while let Some(rest) = text.strip_prefix("./") {
            text = rest;
        }
        while text.ends_with('/') && text != "/" {
            text = &text[..text.len() - 1];
        }
        if text.split('/').any(|part| part == "..") {
            bail!("unsupported pathspec '{original}'");
        }
        let mut path = Vec::new();
        if text == "." || text.is_empty() {
            path.extend_from_slice(prefix.strip_suffix(b"/").unwrap_or(prefix));
        } else {
            path.extend_from_slice(prefix);
            path.extend_from_slice(text.as_bytes());
        }
        out.push((path, original.clone()));
    }
    Ok(out)
}

fn pathspec_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && path.starts_with(spec) && path[spec.len()] == b'/')
}

fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid reference: {spec}"))?;
    let object = repo.find_object(id).context("failed to read revision object")?;
    let commit = object
        .peel_to_commit()
        .with_context(|| format!("reference is not a commit: {spec}"))?;
    Ok(commit.id)
}

fn peel_to_tree(repo: &gix::Repository, commit: gix::ObjectId) -> Result<gix::ObjectId> {
    let object = repo.find_object(commit)?;
    let tree = object.peel_to_tree().context("failed to peel commit to tree")?;
    Ok(tree.id)
}

fn entry_map(index: &gix::index::File) -> BTreeMap<Vec<u8>, EntryInfo> {
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        let path: &[u8] = entry.path(index);
        map.insert(
            path.to_vec(),
            EntryInfo {
                id: entry.id,
                mode: entry.mode,
            },
        );
    }
    map
}

fn path_bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

fn path_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn short_id(id: Option<gix::ObjectId>) -> String {
    match id {
        Some(id) => id.to_string()[..7].to_owned(),
        None => "HEAD".to_owned(),
    }
}

fn path_is_dir(path: &Path) -> bool {
    path.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false)
}

fn dir_is_empty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => false,
    }
}

/// True when the worktree file at `full_path` matches the index entry
/// (content and executable bit), ignoring filters/CRLF conversion.
fn worktree_matches(
    repo: &gix::Repository,
    full_path: &Path,
    entry: &EntryInfo,
) -> bool {
    let Ok(object) = repo.find_object(entry.id) else {
        return false;
    };
    let expected: &[u8] = &object.data;
    let metadata = match full_path.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    if entry.mode == gix::index::entry::Mode::SYMLINK {
        if !metadata.file_type().is_symlink() {
            return false;
        }
        return std::fs::read_link(full_path)
            .map(|target| {
                use std::os::unix::ffi::OsStrExt;
                target.as_os_str().as_bytes() == expected
            })
            .unwrap_or(false);
    }
    if metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = metadata.permissions().mode() & 0o111 != 0;
        let want_executable = entry.mode == gix::index::entry::Mode::FILE_EXECUTABLE;
        if executable != want_executable {
            return false;
        }
    }
    match std::fs::read(full_path) {
        Ok(bytes) => bytes == expected,
        Err(_) => false,
    }
}

fn worktree_clean(repo: &gix::Repository, full_path: &Path, entry: &EntryInfo) -> bool {
    worktree_matches(repo, full_path, entry)
}

pub(crate) fn remove_worktree_path(full_path: &Path, head_entry: Option<&EntryInfo>) -> Result<()> {
    let metadata = match full_path.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        // Submodule (gitlink) directory: only remove when empty.
        if dir_is_empty(full_path) {
            std::fs::remove_dir(full_path).with_context(|| format!("failed to remove {}", full_path.display()))?;
        } else if matches!(head_entry.map(|e| e.mode), Some(gix::index::entry::Mode::COMMIT)) {
            bail!("refusing to remove non-empty submodule directory {}", full_path.display());
        }
        return Ok(());
    }
    std::fs::remove_file(full_path).with_context(|| format!("failed to remove {}", full_path.display()))?;
    Ok(())
}

pub(crate) fn write_worktree_entry(
    repo: &gix::Repository,
    full_path: &Path,
    entry: &EntryInfo,
) -> Result<()> {
    if let Some(parent) = full_path.parent() {
        // Clear any file/dir conflicts in the way (already vetted above for
        // tracked paths; this handles empty directories).
        if parent.symlink_metadata().map(|m| m.is_file()).unwrap_or(false) {
            std::fs::remove_file(parent)?;
        }
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    if full_path.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false) {
        // Empty directory left behind by a removed path.
        if dir_is_empty(full_path) {
            let _ = std::fs::remove_dir(full_path);
        } else {
            bail!("untracked directory {} would be overwritten by checkout", full_path.display());
        }
    }
    match entry.mode {
        gix::index::entry::Mode::SYMLINK => {
            let object = repo.find_object(entry.id)?;
            let target = path_bytes_to_path(&object.data);
            let _ = std::fs::remove_file(full_path);
            std::os::unix::fs::symlink(&target, full_path)
                .with_context(|| format!("failed to create symlink {}", full_path.display()))?;
        }
        gix::index::entry::Mode::COMMIT => {
            std::fs::create_dir_all(full_path)
                .with_context(|| format!("failed to create submodule directory {}", full_path.display()))?;
        }
        _ => {
            let object = repo.find_object(entry.id)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(full_path)
                .with_context(|| format!("failed to write {}", full_path.display()))?;
            use std::io::Write as _;
            file.write_all(&object.data)
                .with_context(|| format!("failed to write {}", full_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if entry.mode == gix::index::entry::Mode::FILE_EXECUTABLE {
                    0o755
                } else {
                    0o644
                };
                let _ = std::fs::set_permissions(full_path, std::fs::Permissions::from_mode(mode));
            }
            let _ = file.flush();
        }
    }
    Ok(())
}

pub(crate) fn prune_empty_parents(workdir: &Path, mut parent: Option<&Path>) {
    while let Some(dir) = parent {
        if dir == workdir {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        parent = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_checkout_forms() {
        let opts = parse_args(&args(&["feature"]), Mode::Checkout, CHECKOUT_USAGE)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.target.as_deref(), Some("feature"));
        assert!(!opts.force && !opts.detach && opts.create.is_none());

        let opts = parse_args(&args(&["-f", "--detach", "abc123"]), Mode::Checkout, CHECKOUT_USAGE)
            .unwrap()
            .expect("opts");
        assert!(opts.force && opts.detach);

        let opts = parse_args(&args(&["-b", "new", "HEAD~1"]), Mode::Checkout, CHECKOUT_USAGE)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.create, Some(("new".to_owned(), false)));
        assert_eq!(opts.target.as_deref(), Some("HEAD~1"));

        let opts = parse_args(&args(&["-c", "new"]), Mode::Switch, SWITCH_USAGE)
            .unwrap()
            .expect("opts");
        assert_eq!(opts.create, Some(("new".to_owned(), false)));

        assert!(parse_args(&args(&["--bogus", "x"]), Mode::Checkout, CHECKOUT_USAGE).is_err());
        assert!(parse_args(&args(&[]), Mode::Checkout, CHECKOUT_USAGE).is_err());
        assert!(parse_args(&args(&["--help"]), Mode::Checkout, CHECKOUT_USAGE).unwrap().is_none());
    }
}

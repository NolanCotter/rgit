//! `rgit merge` - merge another commit into HEAD.
//!
//! Uses gix's native three-way tree/blob merge implementation. Supports
//! fast-forward merges, already-up-to-date detection, automatic merge
//! commits, conflicted merges with stage 1/2/3 index entries and conflict
//! marker worktree files, `--ff-only`, `--no-ff`, and `--abort`.
//!
//! Current limitations: merge output is less detailed than Git's for some
//! conflict classes, `-m` custom messages, `--squash`, `--no-commit`, and
//! merge strategies/options are not implemented. Worktree writing uses raw
//! blob content (the same limitation as branch checkout) rather than smudge
//! filters.

use anyhow::{Context, Result, bail};
use bstr::{BStr, ByteSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;

const USAGE: &str = "usage: rgit merge [--ff-only|--no-ff] <commit>\n   or: rgit merge --abort";

pub(crate) type EntryMap = BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>;

#[derive(Default, Debug)]
struct Options {
    ff_only: bool,
    no_ff: bool,
    abort: bool,
    target: Option<String>,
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

    if options.abort {
        return abort_merge(&repo, &workdir);
    }
    let spec = options
        .target
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
    if repo.path().join("MERGE_HEAD").exists() {
        bail!("You have not concluded your merge (MERGE_HEAD exists)");
    }

    let head_commit = repo
        .head_id()
        .map(|id| id.detach())
        .context("cannot merge on an unborn HEAD")?;
    let their_commit = resolve_commit(&repo, spec)?;
    let head_tree = peel_tree(&repo, head_commit)?;
    let their_tree = peel_tree(&repo, their_commit)?;
    let head_map = tree_map_for_id(&repo, head_tree)?;
    let mut index = crate::index::open_or_empty(&repo)?;
    refuse_unmerged(&index)?;

    if is_ancestor(&repo, their_commit, head_commit)? {
        println!("Already up to date.");
        return Ok(());
    }
    let fast_forward = is_ancestor(&repo, head_commit, their_commit)?;
    if fast_forward && !options.no_ff {
        let target_map = tree_map_for_id(&repo, their_tree)?;
        ensure_safe_update(&workdir, &index, &head_map, &target_map)?;
        println!(
            "Updating {}..{}",
            crate::diff::abbreviate(&repo, head_commit),
            crate::diff::abbreviate(&repo, their_commit)
        );
        println!("Fast-forward");
        apply_tree_to_worktree(&repo, &workdir, &head_map, &target_map)?;
        write_stage_zero_index(&workdir, &mut index, &target_map)?;
        write_orig_head(&repo, head_commit)?;
        move_head(
            &repo,
            their_commit,
            &format!("merge {spec}: Fast-forward"),
        )?;
        print_stat(&repo, &head_map, &target_map)?;
        clear_merge_state(&repo);
        return Ok(());
    }
    if options.ff_only {
        bail!("Not possible to fast-forward, aborting.");
    }

    // True three-way merge. gix writes auto-resolved blobs while computing
    // the outcome; the tree editor is then finalized into a real tree object.
    let current_label = BStr::new(b"HEAD");
    let other_label = BStr::new(spec.as_bytes());
    let labels = gix::merge::blob::builtin_driver::text::Labels {
        ancestor: None,
        current: Some(current_label),
        other: Some(other_label),
    };
    let merge_options: gix::merge::commit::Options = repo.tree_merge_options()?.into();
    let outcome = repo
        .merge_commits(head_commit, their_commit, labels, merge_options)
        .context("failed to compute merge")?;
    let unresolved = outcome
        .tree_merge
        .has_unresolved_conflicts(gix::merge::tree::TreatAsUnresolved::git());
    let index_plan = outcome.tree_merge.index.clone();
    let mut tree_editor = outcome.tree_merge.tree;
    let merged_tree = tree_editor.write().context("failed to write merge tree")?.detach();
    drop(tree_editor);

    let merged_map = tree_map_for_id(&repo, merged_tree)?;
    ensure_safe_update(&workdir, &index, &head_map, &merged_map)?;
    write_orig_head(&repo, head_commit)?;
    apply_tree_to_worktree(&repo, &workdir, &head_map, &merged_map)?;
    write_merge_index(&repo, &index, &index_plan)?;
    let message = merge_message(&repo, spec);

    if unresolved {
        write_conflict_state(&repo, their_commit, &message)?;
        println!("Automatic merge failed; fix conflicts and then commit the result.");
        std::process::exit(1);
    }

    let commit_id = repo
        .commit("HEAD", message.as_str(), merged_tree, vec![head_commit, their_commit])
        .context("failed to create merge commit")?;
    let _ = commit_id;
    clear_merge_state(&repo);
    println!("Merge made by the 'ort' strategy.");
    print_stat(&repo, &head_map, &merged_map)?;
    Ok(())
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options::default();
    for raw in args {
        let arg = raw.to_string_lossy();
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--ff-only" => options.ff_only = true,
            "--no-ff" => options.no_ff = true,
            "--ff" => {}
            "--abort" => options.abort = true,
            _ if arg.starts_with('-') => bail!("unsupported merge argument `{arg}`\n\n{USAGE}"),
            _ => {
                if options.target.is_some() {
                    bail!("too many merge operands\n\n{USAGE}");
                }
                options.target = Some(arg.into_owned());
            }
        }
    }
    if options.abort && (options.target.is_some() || options.ff_only || options.no_ff) {
        bail!("`--abort` cannot be combined with merge options or operands");
    }
    if options.ff_only && options.no_ff {
        bail!("`--ff-only` and `--no-ff` cannot be combined");
    }
    Ok(Some(options))
}

pub(crate) fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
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

pub(crate) fn peel_tree(repo: &gix::Repository, commit: gix::ObjectId) -> Result<gix::ObjectId> {
    Ok(repo
        .find_object(commit)?
        .peel_to_tree()
        .context("failed to peel commit to tree")?
        .id)
}

pub(crate) fn tree_map_for_id(repo: &gix::Repository, tree: gix::ObjectId) -> Result<EntryMap> {
    Ok(crate::index::index_entry_map(&repo.index_from_tree(&tree)?))
}

pub(crate) fn refuse_unmerged(index: &gix::index::File) -> Result<()> {
    if index
        .entries()
        .iter()
        .any(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
    {
        bail!("you have unresolved conflicts; finish the merge first");
    }
    Ok(())
}

fn same_entry(
    a: Option<&(gix::ObjectId, gix::index::entry::Mode)>,
    b: Option<&(gix::ObjectId, gix::index::entry::Mode)>,
) -> bool {
    a == b
}

/// Refuse to overwrite staged/unstaged local changes or conflicting
/// untracked files on paths the merge would change. Dirty files that are
/// identical in HEAD and the merge result are outside this check and carry.
pub(crate) fn ensure_safe_update(
    workdir: &Path,
    index: &gix::index::File,
    head: &EntryMap,
    target: &EntryMap,
) -> Result<()> {
    let index_map = crate::index::index_entry_map(index);
    let mut paths = BTreeSet::new();
    paths.extend(head.keys().cloned());
    paths.extend(target.keys().cloned());
    let mut local = Vec::new();
    let mut untracked = Vec::new();
    for path in paths {
        let before = head.get(&path);
        let after = target.get(&path);
        if same_entry(before, after) {
            continue;
        }
        let indexed = index_map.get(&path);
        if indexed != before {
            local.push(String::from_utf8_lossy(&path).into_owned());
            continue;
        }
        let full = workdir.join(String::from_utf8_lossy(&path).into_owned());
        match (before, after) {
            (Some((id, mode)), _) => {
                if !crate::index::worktree_entry_matches(workdir, &path, *id, *mode) {
                    local.push(String::from_utf8_lossy(&path).into_owned());
                }
            }
            (None, Some((id, mode))) => {
                if full.symlink_metadata().is_ok()
                    && !crate::index::worktree_entry_matches(workdir, &path, *id, *mode)
                {
                    untracked.push(String::from_utf8_lossy(&path).into_owned());
                }
            }
            (None, None) => {}
        }
    }
    if !local.is_empty() {
        let mut message = String::from("error: Your local changes to the following files would be overwritten by merge:\n");
        for path in local {
            message.push_str(&format!("\t{path}\n"));
        }
        message.push_str("Please commit your changes or stash them before you merge.\nAborting");
        bail!(message);
    }
    if !untracked.is_empty() {
        let mut message = String::from("error: The following untracked working tree files would be overwritten by merge:\n");
        for path in untracked {
            message.push_str(&format!("\t{path}\n"));
        }
        message.push_str("Please move or remove them before you merge.\nAborting");
        bail!(message);
    }
    Ok(())
}

pub(crate) fn apply_tree_to_worktree(
    repo: &gix::Repository,
    workdir: &Path,
    before_map: &EntryMap,
    target_map: &EntryMap,
) -> Result<()> {
    let mut paths = BTreeSet::new();
    paths.extend(before_map.keys().cloned());
    paths.extend(target_map.keys().cloned());
    for path in paths {
        let full = workdir.join(String::from_utf8_lossy(&path).into_owned());
        match target_map.get(&path) {
            Some((id, mode)) => {
                if !crate::index::worktree_entry_matches(workdir, &path, *id, *mode) {
                    let entry = crate::checkout::EntryInfo { id: *id, mode: *mode };
                    crate::checkout::write_worktree_entry(repo, &full, &entry)?;
                }
            }
            None => {
                let old = before_map.get(&path).map(|(id, mode)| crate::checkout::EntryInfo {
                    id: *id,
                    mode: *mode,
                });
                crate::checkout::remove_worktree_path(&full, old.as_ref())?;
                crate::checkout::prune_empty_parents(workdir, full.parent());
            }
        }
    }
    Ok(())
}

pub(crate) fn write_stage_zero_index(
    workdir: &Path,
    index: &mut gix::index::File,
    target: &EntryMap,
) -> Result<()> {
    let existing: Vec<Vec<u8>> = crate::index::index_entry_map(index).keys().cloned().collect();
    for path in existing {
        crate::index::remove_entry(index, path.as_slice().as_bstr());
    }
    for (path, (id, mode)) in target {
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        let stat = crate::index::stat_for_path(&full)?;
        crate::index::upsert_entry(index, path.as_slice().as_bstr(), *id, *mode, stat);
    }
    crate::index::write_index(index)
}

pub(crate) fn write_merge_index(
    repo: &gix::Repository,
    existing: &gix::index::File,
    plan: &gix::merge::tree::IndexPlan,
) -> Result<()> {
    let validate = Default::default();
    let state = plan.to_index(
        gix::merge::tree::TreatAsUnresolved::git(),
        Some(existing),
        repo,
        validate,
    )?;
    let mut file = gix::index::File::from_state(state, repo.index_path());
    crate::index::write_index(&mut file)
}

pub(crate) fn is_ancestor(repo: &gix::Repository, ancestor: gix::ObjectId, descendant: gix::ObjectId) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let walk = repo.rev_walk([descendant]).all()?;
    for info in walk {
        if info?.id().detach() == ancestor {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn move_head(repo: &gix::Repository, target: gix::ObjectId, message: &str) -> Result<()> {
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
    )
    .with_deref(true);
    repo.edit_reference(edit)?;
    Ok(())
}

fn merge_message(repo: &gix::Repository, spec: &str) -> String {
    let branch_ref = format!("refs/heads/{spec}");
    if repo.find_reference(branch_ref.as_str()).is_ok() {
        format!("Merge branch '{spec}'\n")
    } else {
        format!("Merge commit '{spec}'\n")
    }
}

pub(crate) fn write_orig_head(repo: &gix::Repository, head: gix::ObjectId) -> Result<()> {
    std::fs::write(repo.path().join("ORIG_HEAD"), format!("{head}\n"))?;
    Ok(())
}

fn write_conflict_state(repo: &gix::Repository, their: gix::ObjectId, message: &str) -> Result<()> {
    std::fs::write(repo.path().join("MERGE_HEAD"), format!("{their}\n"))?;
    std::fs::write(repo.path().join("MERGE_MSG"), message)?;
    std::fs::write(repo.path().join("MERGE_MODE"), "")?;
    Ok(())
}

pub(crate) fn clear_merge_state(repo: &gix::Repository) {
    for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
        let _ = std::fs::remove_file(repo.path().join(name));
    }
}

fn abort_merge(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    if !repo.path().join("MERGE_HEAD").exists() {
        bail!("There is no merge to abort (MERGE_HEAD missing).");
    }
    let head = repo.head_id()?.detach();
    let tree = peel_tree(repo, head)?;
    let target = tree_map_for_id(repo, tree)?;
    let mut index = crate::index::open_or_empty(repo)?;
    let index_map = crate::index::index_entry_map(&index);
    apply_tree_to_worktree(repo, workdir, &index_map, &target)?;
    write_stage_zero_index(workdir, &mut index, &target)?;
    clear_merge_state(repo);
    Ok(())
}

pub(crate) fn print_stat(repo: &gix::Repository, before: &EntryMap, after: &EntryMap) -> Result<()> {
    let changes = crate::diff::changes_between_maps(repo, before, after, &[])?;
    let mut stdout = std::io::stdout().lock();
    crate::diff::write_stat(&changes, &mut stdout)?;
    crate::diff::write_mode_lines(&changes, &mut stdout)
}

/// Write a fresh stage-0-only index describing `target` exactly. Unlike
/// [`write_stage_zero_index`], which edits the existing index in place, this
/// drops any conflict stages left over from an aborted operation.
pub(crate) fn write_stage_zero_index_fresh(
    repo: &gix::Repository,
    workdir: &Path,
    target: &EntryMap,
) -> Result<()> {
    let mut index = gix::index::File::from_state(
        gix::index::State::new(repo.object_hash()),
        repo.index_path(),
    );
    for (path, (id, mode)) in target {
        let full = workdir.join(String::from_utf8_lossy(path).into_owned());
        let stat = crate::index::stat_for_path(&full)
            .with_context(|| format!("failed to stat {}", full.display()))?;
        crate::index::upsert_entry(&mut index, path.as_slice().as_bstr(), *id, *mode, stat);
    }
    crate::index::write_index(&mut index)
}

/// Map describing the paths currently present in the worktree according to
/// `index` (any stage), falling back to `fallback` for paths the index does
/// not mention. Used as the removal baseline when restoring the worktree
/// after an aborted sequencer operation: conflicted paths whose stage-0
/// entry is gone must still be removed/rewritten.
pub(crate) fn index_baseline_map(index: &gix::index::File, fallback: &EntryMap) -> EntryMap {
    let mut map: EntryMap = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() == gix::index::entry::Stage::Ours {
            let path: &[u8] = entry.path(index);
            map.insert(path.to_vec(), (entry.id, entry.mode));
        }
    }
    for entry in index.entries() {
        let path: &[u8] = entry.path(index);
        map.entry(path.to_vec()).or_insert((entry.id, entry.mode));
    }
    for (path, entry) in fallback {
        map.entry(path.clone()).or_insert(*entry);
    }
    map
}

/// Read a file containing a single object id (e.g. `CHERRY_PICK_HEAD`).
pub(crate) fn read_id_file(path: &Path) -> Result<gix::ObjectId> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    gix::ObjectId::from_hex(text.trim().as_bytes())
        .with_context(|| format!("invalid object id in {}", path.display()))
}

/// The outcome of an explicit three-way tree merge whose ancestor tree was
/// chosen by the caller (unlike `merge_commits`, which derives a merge base).
pub(crate) struct ExplicitMerge {
    pub(crate) tree: gix::ObjectId,
    pub(crate) index_plan: gix::merge::tree::IndexPlan,
    pub(crate) unresolved: bool,
    pub(crate) conflict_paths: Vec<Vec<u8>>,
}

pub(crate) fn merge_trees_explicit(
    repo: &gix::Repository,
    ancestor_tree: gix::ObjectId,
    our_tree: gix::ObjectId,
    their_tree: gix::ObjectId,
    other_label: &[u8],
) -> Result<ExplicitMerge> {
    let labels = gix::merge::blob::builtin_driver::text::Labels {
        ancestor: None,
        current: Some(BStr::new(b"HEAD")),
        other: Some(BStr::new(other_label)),
    };
    let outcome = repo
        .merge_trees(
            ancestor_tree,
            our_tree,
            their_tree,
            labels,
            repo.tree_merge_options()?,
        )
        .context("failed to compute three-way merge")?;
    let unresolved = outcome.has_unresolved_conflicts(gix::merge::tree::TreatAsUnresolved::git());
    let index_plan = outcome.index.clone();
    let conflict_paths = conflict_paths_from_plan(repo, &index_plan);
    let mut tree_editor = outcome.tree;
    let tree = tree_editor
        .write()
        .context("failed to write merged tree")?
        .detach();
    Ok(ExplicitMerge {
        tree,
        index_plan,
        unresolved,
        conflict_paths,
    })
}

fn conflict_paths_from_plan(
    repo: &gix::Repository,
    plan: &gix::merge::tree::IndexPlan,
) -> Vec<Vec<u8>> {
    let validate = Default::default();
    let Ok(state) = plan.to_index(
        gix::merge::tree::TreatAsUnresolved::git(),
        None::<&gix::index::State>,
        repo,
        validate,
    ) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut paths = Vec::new();
    for entry in state.entries() {
        if entry.stage() == gix::index::entry::Stage::Unconflicted {
            continue;
        }
        let path: &[u8] = entry.path(&state);
        if seen.insert(path.to_vec()) {
            paths.push(path.to_vec());
        }
    }
    paths
}

/// Facts about a commit needed to replay it (cherry-pick / rebase).
#[allow(dead_code)]
pub(crate) struct CommitInfo {
    pub(crate) id: gix::ObjectId,
    pub(crate) tree: gix::ObjectId,
    pub(crate) parents: Vec<gix::ObjectId>,
    pub(crate) author: gix::actor::Signature,
    pub(crate) message: Vec<u8>,
    pub(crate) encoding: Option<Vec<u8>>,
}

impl CommitInfo {
    pub(crate) fn subject(&self) -> String {
        subject_of_message(&self.message)
    }
}

pub(crate) fn subject_of_message(message: &[u8]) -> String {
    for line in message.split(|&b| b == b'\n') {
        let line = match line.strip_suffix(b"\r") {
            Some(stripped) => stripped,
            None => line,
        };
        let trimmed = line.trim_ascii();
        if !trimmed.is_empty() {
            return String::from_utf8_lossy(trimmed).into_owned();
        }
    }
    String::new()
}

pub(crate) fn commit_info(repo: &gix::Repository, id: gix::ObjectId) -> Result<CommitInfo> {
    let object = repo
        .find_object(id)
        .with_context(|| format!("failed to read commit {id}"))?;
    if object.kind != gix::object::Kind::Commit {
        bail!("object {id} is not a commit");
    }
    let commit = object.into_commit();
    let author_ref = commit.author().context("failed to parse commit author")?;
    let author: gix::actor::Signature = author_ref.into();
    let encoding = commit
        .decode()
        .ok()
        .and_then(|decoded| decoded.encoding.map(|value| value.to_vec()));
    let message = commit
        .message_raw()
        .map(|raw| raw.to_vec())
        .unwrap_or_default();
    let tree = commit.tree_id()?.detach();
    let parents: Vec<gix::ObjectId> = commit.parent_ids().map(|parent| parent.detach()).collect();
    Ok(CommitInfo {
        id,
        tree,
        parents,
        author,
        message,
        encoding,
    })
}

/// Write a new commit object preserving `author` (with its original date)
/// and using the repository's current committer identity. No reference is
/// updated; callers move HEAD/the branch themselves so they control the
/// reflog message.
pub(crate) fn create_pick_commit(
    repo: &gix::Repository,
    author: &gix::actor::Signature,
    message: &[u8],
    encoding: Option<&[u8]>,
    tree: gix::ObjectId,
    parents: &[gix::ObjectId],
) -> Result<gix::ObjectId> {
    let committer: gix::actor::Signature = match repo.committer() {
        Some(Ok(sig)) => sig.into(),
        Some(Err(err)) => {
            return Err(err).context("invalid committer identity");
        }
        None => bail!("Committer identity is not configured"),
    };
    let commit = gix_object::Commit {
        message: gix::bstr::BString::from(message.to_vec()),
        tree,
        author: author.clone(),
        committer,
        encoding: encoding.map(|value| gix::bstr::BString::from(value.to_vec())),
        parents: parents.iter().copied().collect(),
        extra_headers: Default::default(),
    };
    let id = repo
        .write_object(commit)
        .context("failed to write commit object")?
        .detach();
    Ok(id)
}

pub(crate) fn set_head_detached(
    repo: &gix::Repository,
    target: gix::ObjectId,
    message: &str,
) -> Result<()> {
    edit_ref(
        repo,
        "HEAD",
        gix::refs::Target::Object(target),
        message,
        false,
    )
}

pub(crate) fn set_head_symbolic(
    repo: &gix::Repository,
    branch_full: &str,
    message: &str,
) -> Result<()> {
    // gix writes no HEAD reflog entry when the symbolic target resolves to
    // the oid HEAD already points at (e.g. reattaching HEAD to the branch
    // a rebase just updated to the detached HEAD commit), but Git logs
    // the reattach anyway. Detect that case and append the entry by hand.
    let target_id = repo
        .find_reference(branch_full)
        .ok()
        .map(|reference| reference.id().detach());
    let current_id = repo.head_id().ok().map(|id| id.detach());
    let full: gix::refs::FullName = branch_full.try_into()?;
    edit_ref(
        repo,
        "HEAD",
        gix::refs::Target::Symbolic(full),
        message,
        false,
    )?;
    if let (Some(old), Some(new)) = (current_id, target_id)
        && old == new
    {
        append_head_reflog(repo, old, new, message)?;
    }
    Ok(())
}

/// Append one entry to `.git/logs/HEAD` in Git's reflog format, using the
/// current committer identity.
pub(crate) fn append_head_reflog(
    repo: &gix::Repository,
    old: gix::ObjectId,
    new: gix::ObjectId,
    message: &str,
) -> Result<()> {
    append_reflog(repo, "HEAD", old, new, message)
}

/// Append one entry to a reference's reflog in Git's format, using the
/// current committer identity.
pub(crate) fn append_reflog(
    repo: &gix::Repository,
    reference: &str,
    old: gix::ObjectId,
    new: gix::ObjectId,
    message: &str,
) -> Result<()> {
    let committer = match repo.committer() {
        Some(Ok(sig)) => sig,
        _ => return Ok(()),
    };
    let time = committer.time().unwrap_or_default();
    let path = repo.path().join("logs").join(reference);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = format!(
        "{old} {new} {} <{}> {} {}\t{message}\n",
        committer.name.to_str_lossy(),
        committer.email.to_str_lossy(),
        time.seconds,
        format_offset(time.offset),
    );
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    file.write_all(line.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

pub(crate) fn update_ref(
    repo: &gix::Repository,
    full_ref: &str,
    target: gix::ObjectId,
    message: &str,
) -> Result<()> {
    edit_ref(
        repo,
        full_ref,
        gix::refs::Target::Object(target),
        message,
        false,
    )
}

fn edit_ref(
    repo: &gix::Repository,
    name: &str,
    new: gix::refs::Target,
    message: &str,
    deref: bool,
) -> Result<()> {
    let full_name: gix::refs::FullName = name.try_into()?;
    let mut edit = gix::refs::transaction::RefEdit::new(
        full_name,
        gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: gix::bstr::BString::from(message),
            },
            expected: gix::refs::transaction::PreviousValue::Any,
            new,
        },
    );
    if deref {
        edit = edit.with_deref(true);
    }
    repo.edit_reference(edit)?;
    Ok(())
}

/// Format a signature time the way Git prints it in commit summaries, e.g.
/// `Thu Apr 7 22:13:13 2005 +0200`.
pub(crate) fn format_git_date(time: gix::date::Time) -> String {
    let local = time.seconds + i64::from(time.offset);
    let days = local.div_euclid(86_400);
    let secs = local.rem_euclid(86_400);
    let weekday =
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][(days + 4).rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{weekday} {} {day} {:02}:{:02}:{:02} {year} {}",
        months[(month - 1) as usize],
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
        format_offset(time.offset),
    )
}

pub(crate) fn format_offset(offset: i32) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let abs = offset.abs();
    format!("{sign}{:02}{:02}", abs / 3600, (abs % 3600) / 60)
}

/// `(year, month, day)` for a count of days since 1970-01-01 (the
/// civil-from-days algorithm), valid for the date ranges Git commits use.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// Print the summary Git prints for a cherry-pick-style commit: the
/// `[branch id] subject` line, the preserved Author line and date, and the
/// diffstat from `before` to `after`.
pub(crate) fn print_pick_summary(
    repo: &gix::Repository,
    new_id: gix::ObjectId,
    author: &gix::actor::Signature,
    message: &[u8],
    before: &EntryMap,
    after: &EntryMap,
) -> Result<()> {
    let branch_label =
        crate::branch::current_branch(repo).unwrap_or_else(|| "detached HEAD".to_owned());
    println!(
        "[{branch_label} {}] {}",
        crate::diff::abbreviate(repo, new_id),
        subject_of_message(message),
    );
    println!(
        " Author: {} <{}>",
        author.name.to_str_lossy(),
        author.email.to_str_lossy(),
    );
    println!(" Date: {}", format_git_date(author.time));
    let changes = crate::diff::changes_between_maps(repo, before, after, &[])?;
    let mut stdout = std::io::stdout().lock();
    crate::diff::write_stat_summary(&changes, &mut stdout)
}

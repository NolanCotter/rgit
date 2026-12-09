//! `rgit rebase` - replay the branch's commits onto another base.
//!
//! Supports the ordinary non-interactive form `rgit rebase <upstream>
//! [<branch>]` for linear history: commits in `<upstream>..<branch>` are
//! replayed onto the upstream (or `--onto`) tip with their original
//! authors and messages and the current committer. A pick whose patch is
//! already contained upstream (the three-way result is unchanged) is
//! skipped, originally-empty commits are kept, and when the upstream is
//! already an ancestor the command reports the branch up to date. When
//! HEAD is an ancestor of the upstream the branch simply fast-forwards.
//!
//! The replay is computed with explicit three-way tree merges first; HEAD
//! is then detached at the target with a `rebase (start)` reflog entry,
//! moved per pick (`rebase (pick): <subject>`), and finally the branch is
//! updated (`rebase (finish): refs/heads/<branch> onto <id>`) and HEAD
//! reattached (`rebase (finish): returning to refs/heads/<branch>`),
//! mirroring Git's reflog shape.
//!
//! A conflicted pick stops the rebase with a `.git/rebase-merge` state
//! directory (the same files Git writes), stage 1/2/3 index entries, and
//! conflict-marker worktree files. Resolve and stage the resolution, then
//! `rgit rebase --continue`; `--skip` drops the pick and `--abort`
//! restores the original branch tip. State left by system Git is honoured,
//! and Git can continue or abort a rebase stopped by rgit.
//!
//! Limitations: merge commits in the replayed range are rejected, there
//! is no interactive/todo editing, no `--root`/`--autosquash`/`--apply`
//! backend, and worktree writing uses raw blob content like the rest of
//! rgit. With no upstream operand, the upstream configured through
//! `branch.<name>.remote` and `branch.<name>.merge` is inferred.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const USAGE: &str = "usage: rgit rebase [--onto <newbase>] [<upstream> [<branch>]]\n   or: rgit rebase (--continue | --skip | --abort)";

#[derive(Default, Debug)]
struct Options {
    upstream: Option<String>,
    branch: Option<String>,
    onto: Option<String>,
    action: Action,
}

#[derive(Default, Debug, PartialEq, Eq, Clone, Copy)]
enum Action {
    #[default]
    Pick,
    Continue,
    Skip,
    Abort,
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

    match options.action {
        Action::Continue => continue_rebase(&repo, &workdir),
        Action::Skip => skip_rebase(&repo, &workdir),
        Action::Abort => abort_rebase(&repo, &workdir),
        Action::Pick => fresh_rebase(&repo, &workdir, &options),
    }
}

fn infer_upstream(repo: &gix::Repository) -> Result<String> {
    let branch = crate::branch::current_branch(repo).ok_or_else(|| {
        anyhow::anyhow!("cannot infer an upstream while HEAD is detached\n\n{USAGE}")
    })?;
    let config = repo.config_snapshot();
    let remote = config
        .string(format!("branch.{branch}.remote").as_str())
        .map(|value| String::from_utf8_lossy(&value).into_owned());
    let merge = config
        .string(format!("branch.{branch}.merge").as_str())
        .map(|value| String::from_utf8_lossy(&value).into_owned());
    let (Some(remote), Some(merge)) = (remote, merge) else {
        bail!(
            "There is no tracking information for the current branch.\n\
             Please specify which branch you want to rebase against.\n\
             See git-rebase(1) for details.\n\n\
             \x20   git rebase '<branch>'\n\n\
             If you wish to set tracking information for this branch you can do so with:\n\n\
             \x20   git branch --set-upstream-to=<remote>/<branch> {branch}"
        );
    };
    if remote == "." {
        return Ok(merge);
    }
    if let Some(short) = merge.strip_prefix("refs/heads/") {
        return Ok(format!("refs/remotes/{remote}/{short}"));
    }
    Ok(merge)
}

fn fresh_rebase(repo: &gix::Repository, workdir: &Path, options: &Options) -> Result<()> {
    if repo.path().join("rebase-merge").exists() || repo.path().join("rebase-apply").exists() {
        bail!(
            "error: a rebase is already in progress\n\
             hint: finish it with `rgit rebase --continue`, drop the current commit \
             with `rgit rebase --skip`, or undo it with `rgit rebase --abort`"
        );
    }
    if repo.path().join("CHERRY_PICK_HEAD").exists() {
        bail!("error: a cherry-pick is already in progress");
    }
    if repo.path().join("MERGE_HEAD").exists() {
        bail!("You have not concluded your merge (MERGE_HEAD exists)");
    }

    let head_id = repo
        .head_id()
        .map(|id| id.detach())
        .context("cannot rebase on an unborn HEAD")?;
    let head_tree = crate::merge::peel_tree(repo, head_id)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;

    let index = crate::index::open_or_empty(repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    crate::merge::refuse_unmerged(&index)?;
    if crate::index::index_entry_map(&index) != head_map {
        bail!(
            "error: cannot rebase: Your index contains uncommitted changes.\n\
             error: Please commit or stash them."
        );
    }
    let mut unstaged = false;
    for (path, (id, mode)) in &head_map {
        if !crate::index::worktree_entry_matches(workdir, path, *id, *mode) {
            unstaged = true;
            break;
        }
    }
    if unstaged {
        bail!(
            "error: cannot rebase: You have unstaged changes.\n\
             error: Please commit or stash them."
        );
    }

    let (branch_full, orig_id) = match &options.branch {
        Some(name) => {
            let full = format!("refs/heads/{name}");
            repo.find_reference(full.as_str())
                .with_context(|| format!("invalid branch '{name}'"))?;
            (Some(full), crate::merge::resolve_commit(repo, name)?)
        }
        None => match crate::branch::current_branch(repo) {
            Some(short) => (Some(format!("refs/heads/{short}")), head_id),
            None => (None, head_id),
        },
    };

    let inferred_upstream;
    let upstream_spec = match options.upstream.as_deref() {
        Some(spec) => spec,
        None => {
            inferred_upstream = infer_upstream(repo)?;
            inferred_upstream.as_str()
        }
    };
    let upstream_id = crate::merge::resolve_commit(repo, upstream_spec)?;
    let (onto_id, onto_spec) = match &options.onto {
        Some(spec) => (crate::merge::resolve_commit(repo, spec)?, spec.as_str()),
        None => (upstream_id, upstream_spec),
    };

    if options.onto.is_none() && crate::merge::is_ancestor(repo, upstream_id, orig_id)? {
        let label = branch_full
            .as_deref()
            .map(|full| full.strip_prefix("refs/heads/").unwrap_or(full))
            .unwrap_or("HEAD");
        println!("Current branch {label} is up to date.");
        return Ok(());
    }

    let base_id = repo
        .merge_base(upstream_id, orig_id)
        .context("failed to find merge base")?
        .map(|id| id.detach());
    let chain = first_parent_chain(repo, orig_id, base_id)?;
    let plan = plan_picks(repo, onto_id, &chain)?;

    let baseline_map = head_map;
    match &plan.conflict {
        Some(conflict) => {
            let merged_map = crate::merge::tree_map_for_id(repo, conflict.merged_tree)?;
            crate::merge::ensure_safe_update(workdir, &index, &baseline_map, &merged_map)?;
            crate::merge::write_orig_head(repo, orig_id)?;
            let conflict_pos = plan.successes.len() + plan.skipped;
            let remaining = &chain[conflict_pos + 1..];
            print_progress(
                0,
                plan.successes.len() + 1,
                chain.len().saturating_sub(plan.skipped),
            );
            set_detached_start(repo, onto_id, onto_spec)?;
            move_through_picks(repo, &plan.successes)?;
            crate::merge::apply_tree_to_worktree(repo, workdir, &baseline_map, &merged_map)?;
            crate::merge::write_merge_index(repo, &index, &conflict.index_plan)?;
            write_stop_files(repo, &conflict.merged_tree, conflict.orig_id)?;
            write_stop_state(
                repo,
                branch_full.as_deref(),
                orig_id,
                onto_id,
                &plan.done_ids,
                remaining,
                conflict.orig_id,
                conflict_pos + 1,
                chain.len(),
            )?;
            stop_on_conflict(repo, conflict);
        }
        None => {
            let final_map = crate::merge::tree_map_for_id(repo, plan.final_tree)?;
            crate::merge::ensure_safe_update(workdir, &index, &baseline_map, &final_map)?;
            crate::merge::write_orig_head(repo, orig_id)?;
            print_progress(0, plan.successes.len(), plan.successes.len());
            set_detached_start(repo, onto_id, onto_spec)?;
            move_through_picks(repo, &plan.successes)?;
            crate::merge::apply_tree_to_worktree(repo, workdir, &baseline_map, &final_map)?;
            crate::merge::write_stage_zero_index_fresh(repo, workdir, &final_map)?;
            finish_refs(repo, branch_full.as_deref(), plan.final_id, onto_id)?;
            clear_rebase_files(repo);
            eprintln!("{}", successfully_message(branch_full.as_deref()));
            Ok(())
        }
    }
}

fn continue_rebase(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    let state = read_state(repo)?;
    let stopped_id = crate::merge::read_id_file(&state.dir.join("stopped-sha"))
        .context("rebase state is missing `stopped-sha`")?;
    let info = crate::merge::commit_info(repo, stopped_id)?;
    let head_id = repo
        .head_id()
        .map(|id| id.detach())
        .context("HEAD does not point to a commit")?;
    let head_tree = crate::merge::peel_tree(repo, head_id)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;

    let index = crate::index::open_or_empty(repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    if index
        .entries()
        .iter()
        .any(|entry| entry.stage() != gix::index::entry::Stage::Unconflicted)
    {
        bail!(
            "error: Committing is not possible because you have unmerged files.\n\
             hint: resolve the conflicts, stage them with `git add`, then run \
             `git rebase --continue`."
        );
    }
    let tree = crate::tree::write_tree_from_index(repo, &index)?;
    let resolved_map = crate::merge::tree_map_for_id(repo, tree)?;
    let message = continue_message(&state.dir, &info);

    let mut current_id = head_id;
    if tree != head_tree {
        let new_id = crate::merge::create_pick_commit(
            repo,
            &info.author,
            &message,
            info.encoding.as_deref(),
            tree,
            &[head_id],
        )?;
        crate::merge::set_head_detached(
            repo,
            new_id,
            &format!(
                "rebase (continue): {}",
                crate::merge::subject_of_message(&message)
            ),
        )?;
        crate::merge::print_pick_summary(
            repo,
            new_id,
            &info.author,
            &message,
            &head_map,
            &resolved_map,
        )?;
        current_id = new_id;
    }

    let remaining = read_pick_ids(&state.dir.join("git-rebase-todo"));
    let done_before = read_pick_ids(&state.dir.join("done"));
    let total = read_usize_file(&state.dir.join("end"))
        .unwrap_or_else(|| done_before.len() + remaining.len());
    let plan = plan_picks(repo, current_id, &remaining)?;
    resume_after_plan(
        repo,
        workdir,
        &state,
        &index,
        &resolved_map,
        &done_before,
        &remaining,
        total,
        &plan,
    )
}

fn skip_rebase(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    let state = read_state(repo)?;
    let head_id = repo
        .head_id()
        .map(|id| id.detach())
        .context("HEAD does not point to a commit")?;
    let head_tree = crate::merge::peel_tree(repo, head_id)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;

    let index = crate::index::open_or_empty(repo)?;
    let baseline = restore_baseline(repo, &index, &head_map);
    crate::merge::apply_tree_to_worktree(repo, workdir, &baseline, &head_map)?;
    crate::merge::write_stage_zero_index_fresh(repo, workdir, &head_map)?;
    for name in ["MERGE_MSG", "AUTO_MERGE", "REBASE_HEAD"] {
        let _ = std::fs::remove_file(repo.path().join(name));
    }

    let remaining = read_pick_ids(&state.dir.join("git-rebase-todo"));
    let done_before = read_pick_ids(&state.dir.join("done"));
    let total = read_usize_file(&state.dir.join("end"))
        .unwrap_or_else(|| done_before.len() + remaining.len());
    let plan = plan_picks(repo, head_id, &remaining)?;
    let fresh_index = crate::index::open_or_empty(repo)?;
    resume_after_plan(
        repo,
        workdir,
        &state,
        &fresh_index,
        &head_map,
        &done_before,
        &remaining,
        total,
        &plan,
    )
}

fn abort_rebase(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    let state = read_state(repo)?.clone();
    let orig_tree = crate::merge::peel_tree(repo, state.orig_head)?;
    let orig_map = crate::merge::tree_map_for_id(repo, orig_tree)?;
    let head_map = match repo.head_id() {
        Ok(id) => {
            let tree = crate::merge::peel_tree(repo, id.detach())?;
            crate::merge::tree_map_for_id(repo, tree)?
        }
        Err(_) => crate::merge::EntryMap::new(),
    };
    let index = crate::index::open_or_empty(repo)?;
    let baseline = restore_baseline(repo, &index, &head_map);
    crate::merge::apply_tree_to_worktree(repo, workdir, &baseline, &orig_map)?;
    crate::merge::write_stage_zero_index_fresh(repo, workdir, &orig_map)?;
    clear_rebase_state(repo);
    match &state.branch_full {
        Some(full) => crate::merge::set_head_symbolic(
            repo,
            full,
            &format!("rebase (abort): returning to {full}"),
        )?,
        None => crate::merge::set_head_detached(
            repo,
            state.orig_head,
            "rebase (abort): returning to HEAD",
        )?,
    }
    Ok(())
}

/// Shared tail of `--continue`/`--skip`: either stop on the plan's conflict
/// (rewriting the state directory) or move HEAD through the planned picks,
/// apply the final tree over `baseline_map`, and finish the rebase.
#[allow(clippy::too_many_arguments)]
fn resume_after_plan(
    repo: &gix::Repository,
    workdir: &Path,
    state: &RebaseState,
    index: &gix::index::File,
    baseline_map: &crate::merge::EntryMap,
    done_before: &[gix::ObjectId],
    remaining: &[gix::ObjectId],
    total: usize,
    plan: &Plan,
) -> Result<()> {
    match &plan.conflict {
        Some(conflict) => {
            let merged_map = crate::merge::tree_map_for_id(repo, conflict.merged_tree)?;
            crate::merge::ensure_safe_update(workdir, index, baseline_map, &merged_map)?;
            let conflict_pos = plan.successes.len() + plan.skipped;
            print_progress(done_before.len(), plan.successes.len() + 1, total);
            move_through_picks(repo, &plan.successes)?;
            crate::merge::apply_tree_to_worktree(repo, workdir, baseline_map, &merged_map)?;
            crate::merge::write_merge_index(repo, index, &conflict.index_plan)?;
            write_stop_files(repo, &conflict.merged_tree, conflict.orig_id)?;
            let mut done_ids = done_before.to_vec();
            done_ids.extend_from_slice(&plan.done_ids);
            write_stop_state(
                repo,
                state.branch_full.as_deref(),
                state.orig_head,
                state.onto,
                &done_ids,
                &remaining[conflict_pos + 1..],
                conflict.orig_id,
                done_before.len() + conflict_pos + 1,
                total,
            )?;
            stop_on_conflict(repo, conflict);
        }
        None => {
            let final_map = crate::merge::tree_map_for_id(repo, plan.final_tree)?;
            crate::merge::ensure_safe_update(workdir, index, baseline_map, &final_map)?;
            print_progress(done_before.len(), plan.successes.len(), total);
            move_through_picks(repo, &plan.successes)?;
            crate::merge::apply_tree_to_worktree(repo, workdir, baseline_map, &final_map)?;
            crate::merge::write_stage_zero_index_fresh(repo, workdir, &final_map)?;
            finish_refs(
                repo,
                state.branch_full.as_deref(),
                plan.final_id,
                state.onto,
            )?;
            clear_rebase_state(repo);
            eprintln!("{}", successfully_message(state.branch_full.as_deref()));
            Ok(())
        }
    }
}

struct PlannedPick {
    new_id: gix::ObjectId,
    subject: String,
}

struct ConflictPlan {
    orig_id: gix::ObjectId,
    subject: String,
    merged_tree: gix::ObjectId,
    index_plan: gix::merge::tree::IndexPlan,
    conflict_paths: Vec<Vec<u8>>,
}

struct Plan {
    successes: Vec<PlannedPick>,
    skipped: usize,
    final_id: gix::ObjectId,
    final_tree: gix::ObjectId,
    conflict: Option<ConflictPlan>,
    /// Original ids recorded in `done` (successful picks plus the
    /// conflicted pick, not skips).
    done_ids: Vec<gix::ObjectId>,
}

/// Replay `picks` (oldest first) onto `onto_id` as pure tree merges plus
/// commit-object writes. No reference, index, or worktree mutation happens
/// here; callers apply the resulting plan.
fn plan_picks(
    repo: &gix::Repository,
    onto_id: gix::ObjectId,
    picks: &[gix::ObjectId],
) -> Result<Plan> {
    let mut current_id = onto_id;
    let mut current_tree = crate::merge::peel_tree(repo, onto_id)?;
    let mut successes = Vec::new();
    let mut done_ids = Vec::new();
    let mut skipped = 0usize;
    let mut conflict = None;

    for &orig_id in picks {
        let info = crate::merge::commit_info(repo, orig_id)?;
        if info.parents.len() > 1 {
            bail!(
                "error: cannot rebase: commit {orig_id} is a merge commit; \
                 rgit rebase only supports linear history"
            );
        }
        let base_tree = match info.parents.first() {
            Some(parent) => crate::merge::peel_tree(repo, *parent)?,
            None => repo.empty_tree().id,
        };
        let other_label = format!(
            "{} ({})",
            crate::diff::abbreviate(repo, orig_id),
            info.subject()
        );
        let merged = crate::merge::merge_trees_explicit(
            repo,
            base_tree,
            current_tree,
            info.tree,
            other_label.as_bytes(),
        )?;
        if merged.unresolved {
            done_ids.push(orig_id);
            conflict = Some(ConflictPlan {
                orig_id,
                subject: info.subject(),
                merged_tree: merged.tree,
                index_plan: merged.index_plan,
                conflict_paths: merged.conflict_paths,
            });
            break;
        }
        if merged.tree == current_tree && info.tree != base_tree {
            // The patch is already contained upstream; Git drops it.
            skipped += 1;
            continue;
        }
        let new_id = crate::merge::create_pick_commit(
            repo,
            &info.author,
            &info.message,
            info.encoding.as_deref(),
            merged.tree,
            &[current_id],
        )?;
        successes.push(PlannedPick {
            new_id,
            subject: info.subject(),
        });
        done_ids.push(orig_id);
        current_id = new_id;
        current_tree = merged.tree;
    }

    Ok(Plan {
        successes,
        skipped,
        final_id: current_id,
        final_tree: current_tree,
        conflict,
        done_ids,
    })
}

/// The commits in `stop_at..head` (exclusive of `stop_at`) in replay order,
/// following first parents only.
fn first_parent_chain(
    repo: &gix::Repository,
    head: gix::ObjectId,
    stop_at: Option<gix::ObjectId>,
) -> Result<Vec<gix::ObjectId>> {
    let mut reversed = Vec::new();
    let mut current = head;
    loop {
        if Some(current) == stop_at {
            break;
        }
        let info = crate::merge::commit_info(repo, current)?;
        if info.parents.len() > 1 {
            bail!(
                "error: cannot rebase: commit {current} is a merge commit; \
                 rgit rebase only supports linear history"
            );
        }
        reversed.push(current);
        match info.parents.first() {
            Some(parent) => current = *parent,
            None => break,
        }
    }
    reversed.reverse();
    Ok(reversed)
}

#[derive(Clone)]
struct RebaseState {
    dir: PathBuf,
    branch_full: Option<String>,
    orig_head: gix::ObjectId,
    onto: gix::ObjectId,
}

fn read_state(repo: &gix::Repository) -> Result<RebaseState> {
    let dir = repo.path().join("rebase-merge");
    if !dir.is_dir() {
        bail!("fatal: no rebase in progress");
    }
    let head_name = std::fs::read_to_string(dir.join("head-name"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let branch_full = if head_name.is_empty() || head_name == "detached HEAD" {
        None
    } else {
        Some(head_name)
    };
    let orig_head = crate::merge::read_id_file(&dir.join("orig-head"))
        .context("rebase state is missing `orig-head`")?;
    let onto =
        crate::merge::read_id_file(&dir.join("onto")).context("rebase state is missing `onto`")?;
    Ok(RebaseState {
        dir,
        branch_full,
        orig_head,
        onto,
    })
}

fn read_pick_ids(path: &Path) -> Vec<gix::ObjectId> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("pick")
            && let Some(hex) = fields.next()
            && let Ok(id) = gix::ObjectId::from_hex(hex.as_bytes())
        {
            ids.push(id);
        }
    }
    ids
}

fn read_usize_file(path: &Path) -> Option<usize> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<usize>().ok()
}

fn continue_message(dir: &Path, info: &crate::merge::CommitInfo) -> Vec<u8> {
    match std::fs::read(dir.join("message")) {
        Ok(mut message) if !message.is_empty() => {
            if !message.ends_with(b"\n") {
                message.push(b'\n');
            }
            message
        }
        _ => info.message.clone(),
    }
}

fn restore_baseline(
    repo: &gix::Repository,
    index: &gix::index::File,
    fallback: &crate::merge::EntryMap,
) -> crate::merge::EntryMap {
    match crate::merge::read_id_file(&repo.path().join("AUTO_MERGE")) {
        Ok(auto_tree) => match crate::merge::tree_map_for_id(repo, auto_tree) {
            Ok(map) => map,
            Err(_) => crate::merge::index_baseline_map(index, fallback),
        },
        Err(_) => crate::merge::index_baseline_map(index, fallback),
    }
}

fn set_detached_start(
    repo: &gix::Repository,
    onto_id: gix::ObjectId,
    onto_spec: &str,
) -> Result<()> {
    crate::merge::set_head_detached(
        repo,
        onto_id,
        &format!("rebase (start): checkout {onto_spec}"),
    )
}

fn move_through_picks(repo: &gix::Repository, successes: &[PlannedPick]) -> Result<()> {
    for pick in successes {
        crate::merge::set_head_detached(
            repo,
            pick.new_id,
            &format!("rebase (pick): {}", pick.subject),
        )?;
    }
    Ok(())
}

fn finish_refs(
    repo: &gix::Repository,
    branch_full: Option<&str>,
    final_id: gix::ObjectId,
    onto_id: gix::ObjectId,
) -> Result<()> {
    if let Some(full) = branch_full {
        crate::merge::update_ref(
            repo,
            full,
            final_id,
            &format!("rebase (finish): {full} onto {onto_id}"),
        )?;
        crate::merge::set_head_symbolic(
            repo,
            full,
            &format!("rebase (finish): returning to {full}"),
        )?;
    }
    Ok(())
}

fn successfully_message(branch_full: Option<&str>) -> String {
    match branch_full {
        Some(full) => format!("Successfully rebased and updated {full}."),
        None => "Successfully rebased and updated detached HEAD.".to_owned(),
    }
}

fn print_progress(done_before: usize, attempted: usize, total: usize) {
    for i in 1..=attempted {
        eprintln!(
            "Rebasing ({}/{})",
            done_before + i,
            total.max(done_before + attempted)
        );
    }
}

fn write_stop_files(
    repo: &gix::Repository,
    merged_tree: &gix::ObjectId,
    conflict_orig_id: gix::ObjectId,
) -> Result<()> {
    std::fs::write(repo.path().join("AUTO_MERGE"), format!("{merged_tree}\n"))?;
    std::fs::write(
        repo.path().join("REBASE_HEAD"),
        format!("{conflict_orig_id}\n"),
    )?;
    let info = crate::merge::commit_info(repo, conflict_orig_id)?;
    std::fs::write(repo.path().join("MERGE_MSG"), &info.message)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_stop_state(
    repo: &gix::Repository,
    branch_full: Option<&str>,
    orig_head: gix::ObjectId,
    onto: gix::ObjectId,
    done_ids: &[gix::ObjectId],
    remaining_ids: &[gix::ObjectId],
    conflict_orig_id: gix::ObjectId,
    msgnum: usize,
    end: usize,
) -> Result<()> {
    let info = crate::merge::commit_info(repo, conflict_orig_id)?;
    let dir = repo.path().join("rebase-merge");
    std::fs::create_dir_all(&dir)?;

    let head_name = match branch_full {
        Some(full) => format!("{full}\n"),
        None => "detached HEAD\n".to_owned(),
    };
    std::fs::write(dir.join("head-name"), head_name)?;
    std::fs::write(dir.join("orig-head"), format!("{orig_head}\n"))?;
    std::fs::write(dir.join("onto"), format!("{onto}\n"))?;
    std::fs::write(dir.join("stopped-sha"), format!("{conflict_orig_id}\n"))?;
    std::fs::write(dir.join("done"), pick_lines(repo, done_ids)?)?;
    std::fs::write(
        dir.join("git-rebase-todo"),
        pick_lines(repo, remaining_ids)?,
    )?;
    let mut backup: Vec<gix::ObjectId> = vec![conflict_orig_id];
    backup.extend_from_slice(remaining_ids);
    std::fs::write(
        dir.join("git-rebase-todo.backup"),
        pick_lines(repo, &backup)?,
    )?;

    let mut message = info.message.clone();
    if !message.ends_with(b"\n") {
        message.push(b'\n');
    }
    std::fs::write(dir.join("message"), message)?;

    let author_date = format!(
        "@{} {}",
        info.author.time.seconds,
        crate::merge::format_offset(info.author.time.offset)
    );
    let script = format!(
        "GIT_AUTHOR_NAME={}\nGIT_AUTHOR_EMAIL={}\nGIT_AUTHOR_DATE={}\n",
        shell_quote(&info.author.name),
        shell_quote(&info.author.email),
        shell_quote(author_date.as_bytes()),
    );
    std::fs::write(dir.join("author-script"), script)?;
    std::fs::write(dir.join("msgnum"), format!("{msgnum}\n"))?;
    std::fs::write(dir.join("end"), format!("{end}\n"))?;
    std::fs::write(dir.join("interactive"), "")?;

    if let Ok(patch) = conflict_patch(repo, &info) {
        let _ = std::fs::write(dir.join("patch"), patch);
    }
    Ok(())
}

fn pick_lines(repo: &gix::Repository, ids: &[gix::ObjectId]) -> Result<String> {
    let mut out = String::new();
    for id in ids {
        let info = crate::merge::commit_info(repo, *id)?;
        out.push_str(&format!("pick {id} # {}\n", info.subject()));
    }
    Ok(out)
}

fn conflict_patch(repo: &gix::Repository, info: &crate::merge::CommitInfo) -> Result<Vec<u8>> {
    let base_map = match info.parents.first() {
        Some(parent) => {
            let tree = crate::merge::peel_tree(repo, *parent)?;
            crate::merge::tree_map_for_id(repo, tree)?
        }
        None => crate::merge::EntryMap::new(),
    };
    let info_map = crate::merge::tree_map_for_id(repo, info.tree)?;
    let changes = crate::diff::changes_between_maps(repo, &base_map, &info_map, &[])?;
    let mut buf: Vec<u8> = Vec::new();
    for change in &changes {
        crate::diff::write_patch(repo, change, 3, &mut buf)?;
    }
    Ok(buf)
}

fn shell_quote(bytes: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(bytes);
    format!("'{}'", lossy.replace('\'', "'\\''"))
}

fn stop_on_conflict(repo: &gix::Repository, conflict: &ConflictPlan) -> ! {
    for path in &conflict.conflict_paths {
        println!(
            "CONFLICT (content): Merge conflict in {}",
            String::from_utf8_lossy(path)
        );
    }
    let abbrev = crate::diff::abbreviate(repo, conflict.orig_id);
    eprintln!("error: could not apply {abbrev}... {}", conflict.subject);
    eprintln!("hint: Resolve all conflicts manually, mark them as resolved with");
    eprintln!("hint: \"git add/rm <conflicted_files>\", then run \"git rebase --continue\".");
    eprintln!("hint: You can instead skip this commit: run \"git rebase --skip\".");
    eprintln!(
        "hint: To abort and get back to the state before \"git rebase\", run \"git rebase --abort\"."
    );
    eprintln!("hint: Disable this message with \"git config set advice.mergeConflict false\"");
    eprintln!("Could not apply {abbrev}... # {}", conflict.subject);
    std::process::exit(1)
}

fn clear_rebase_files(repo: &gix::Repository) {
    for name in ["MERGE_MSG", "AUTO_MERGE", "REBASE_HEAD"] {
        let _ = std::fs::remove_file(repo.path().join(name));
    }
}

fn clear_rebase_state(repo: &gix::Repository) {
    clear_rebase_files(repo);
    let dir = repo.path().join("rebase-merge");
    if dir.is_dir() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let apply = repo.path().join("rebase-apply");
    if apply.is_dir() {
        let _ = std::fs::remove_dir_all(&apply);
    }
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--continue" => set_action(&mut options, Action::Continue)?,
                "--skip" => set_action(&mut options, Action::Skip)?,
                "--abort" => set_action(&mut options, Action::Abort)?,
                "-i" | "--interactive" => {
                    bail!("interactive rebase is not supported by rgit\n\n{USAGE}")
                }
                "--onto" => {
                    let value = iter.next().ok_or_else(|| {
                        anyhow::anyhow!("option `--onto` requires a value\n\n{USAGE}")
                    })?;
                    options.onto = Some(value.to_string_lossy().into_owned());
                }
                "--" => parse_options = false,
                _ => {
                    if let Some(value) = arg.strip_prefix("--onto=") {
                        options.onto = Some(value.to_owned());
                    } else if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported rebase argument `{arg}`\n\n{USAGE}");
                    } else {
                        operands.push(arg.into_owned());
                    }
                }
            }
        } else {
            operands.push(arg.into_owned());
        }
    }
    if options.action != Action::Pick {
        if !operands.is_empty() || options.onto.is_some() {
            bail!(
                "`--{}` cannot be combined with other arguments\n\n{USAGE}",
                action_name(options.action)
            );
        }
        return Ok(Some(options));
    }
    match operands.len() {
        1 => options.upstream = Some(operands.into_iter().next().expect("one operand")),
        2 => {
            let mut iter = operands.into_iter();
            options.upstream = Some(iter.next().expect("first operand"));
            options.branch = Some(iter.next().expect("second operand"));
        }
        0 => {}
        _ => bail!("{USAGE}"),
    }
    Ok(Some(options))
}

fn set_action(options: &mut Options, action: Action) -> Result<()> {
    if options.action != Action::Pick && options.action != action {
        bail!("conflicting rebase actions");
    }
    options.action = action;
    Ok(())
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Continue => "continue",
        Action::Skip => "skip",
        Action::Abort => "abort",
        Action::Pick => "pick",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_rebase_forms() {
        let opts = parse_args(&args(&[])).unwrap().unwrap();
        assert_eq!(opts.upstream, None);
        assert_eq!(opts.branch, None);

        let opts = parse_args(&args(&["--onto", "onto"])).unwrap().unwrap();
        assert_eq!(opts.upstream, None);
        assert_eq!(opts.onto.as_deref(), Some("onto"));

        let opts = parse_args(&args(&["main"])).unwrap().unwrap();
        assert_eq!(opts.upstream.as_deref(), Some("main"));
        assert_eq!(opts.branch, None);
        let opts = parse_args(&args(&["--onto", "newbase", "main", "feature"]))
            .unwrap()
            .unwrap();
        assert_eq!(opts.onto.as_deref(), Some("newbase"));
        assert_eq!(opts.upstream.as_deref(), Some("main"));
        assert_eq!(opts.branch.as_deref(), Some("feature"));
        let opts = parse_args(&args(&["--onto=newbase", "main"])).unwrap().unwrap();
        assert_eq!(opts.onto.as_deref(), Some("newbase"));
    }

    #[test]
    fn rejects_bad_forms() {
        assert!(parse_args(&args(&[])).unwrap().is_some());
        assert!(parse_args(&args(&["--onto", "x"])).unwrap().is_some());
        assert!(parse_args(&args(&["-i", "main"])).is_err());
        assert!(parse_args(&args(&["--continue", "main"])).is_err());
        assert!(parse_args(&args(&["--abort", "--skip"])).is_err());
        assert!(parse_args(&args(&["a", "b", "c"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}

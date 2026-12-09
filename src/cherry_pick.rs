//! `rgit cherry-pick` - replay one commit on top of HEAD.
//!
//! The picked commit is applied as a three-way merge using its parent's
//! tree as the merge base (the empty tree for a root commit), HEAD's tree
//! as "ours", and the picked tree as "theirs". The original author (name,
//! email, and date) and the original message are preserved; the committer
//! is the current identity, exactly like Git.
//!
//! Conflicts stop the operation with `CHERRY_PICK_HEAD`, `MERGE_MSG`, and
//! `AUTO_MERGE` written, stages 1/2/3 in the index, and conflict-marker
//! worktree files, so the resolution can be finished with `rgit add`
//! followed by `rgit cherry-pick --continue`, discarded with `--skip`, or
//! undone with `--abort` (all three also understand state left by Git).
//! A pick whose result is already contained in HEAD stops the same way
//! (with only `CHERRY_PICK_HEAD`); use `--skip` to drop it.
//!
//! Limitations: exactly one commit per invocation (`--mainline` selects the
//! parent for merge commits), no `-x`, `--signoff`, or editor support, and
//! worktree writing uses raw blob content like the rest of rgit.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::path::Path;

const USAGE: &str = "usage: rgit cherry-pick [--allow-empty] [-m <parent-number>] <commit>\n   or: rgit cherry-pick (--continue | --skip | --abort)";

#[derive(Default, Debug)]
struct Options {
    commit: Option<String>,
    mainline: Option<usize>,
    allow_empty: bool,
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
        Action::Continue => continue_pick(&repo, &workdir),
        Action::Skip => skip_pick(&repo, &workdir),
        Action::Abort => abort_pick(&repo, &workdir),
        Action::Pick => {
            let spec = options
                .commit
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
            pick_one(&repo, &workdir, spec, &options)
        }
    }
}

fn pick_one(repo: &gix::Repository, workdir: &Path, spec: &str, options: &Options) -> Result<()> {
    if repo.path().join("CHERRY_PICK_HEAD").exists() {
        bail!(
            "error: cherry-pick is already in progress\n\
             hint: finish it with `rgit cherry-pick --continue`, drop it with \
             `rgit cherry-pick --skip`, or undo it with `rgit cherry-pick --abort`"
        );
    }
    if repo.path().join("MERGE_HEAD").exists() {
        bail!("You have not concluded your merge (MERGE_HEAD exists)");
    }
    if repo.path().join("rebase-merge").exists() || repo.path().join("rebase-apply").exists() {
        bail!("a rebase is already in progress");
    }

    let head_commit = repo
        .head_id()
        .map(|id| id.detach())
        .context("cannot cherry-pick on an unborn HEAD")?;
    let pick_id = crate::merge::resolve_commit(repo, spec)?;
    let info = crate::merge::commit_info(repo, pick_id)?;

    let base_parent = select_base_parent(&info, options.mainline, pick_id)?;
    let base_tree = match base_parent {
        Some(parent) => crate::merge::peel_tree(repo, parent)?,
        None => repo.empty_tree().id,
    };
    let head_tree = crate::merge::peel_tree(repo, head_commit)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;

    let index = crate::index::open_or_empty(repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    crate::merge::refuse_unmerged(&index)?;
    // Git refuses to run a sequencer step on top of staged changes at all.
    let index_map = crate::index::index_entry_map(&index);
    if index_map != head_map {
        bail!(
            "error: your local changes would be overwritten by cherry-pick.\n\
             hint: commit your changes or stash them to proceed.\n\
             fatal: cherry-pick failed"
        );
    }

    let other_label = format!(
        "{} ({})",
        crate::diff::abbreviate(repo, pick_id),
        info.subject()
    );
    let merged = crate::merge::merge_trees_explicit(
        repo,
        base_tree,
        head_tree,
        info.tree,
        other_label.as_bytes(),
    )?;
    let merged_map = crate::merge::tree_map_for_id(repo, merged.tree)?;

    // Refuse to clobber local work on paths this pick changes before any
    // state is written.
    crate::merge::ensure_safe_update(workdir, &index, &head_map, &merged_map)?;

    if merged.unresolved {
        crate::merge::write_orig_head(repo, head_commit)?;
        crate::merge::apply_tree_to_worktree(repo, workdir, &head_map, &merged_map)?;
        crate::merge::write_merge_index(repo, &index, &merged.index_plan)?;
        write_cherry_pick_state(repo, pick_id, &info, merged.tree, &merged.conflict_paths)?;
        for path in &merged.conflict_paths {
            println!(
                "CONFLICT (content): Merge conflict in {}",
                String::from_utf8_lossy(path)
            );
        }
        eprintln!(
            "error: could not apply {}... {}",
            crate::diff::abbreviate(repo, pick_id),
            info.subject()
        );
        eprintln!("hint: After resolving the conflicts, mark them with");
        eprintln!("hint: \"git add/rm <pathspec>\", then run");
        eprintln!("hint: \"git cherry-pick --continue\".");
        eprintln!("hint: You can instead skip this commit with \"git cherry-pick --skip\".");
        eprintln!("hint: To abort and get back to the state before \"git cherry-pick\",");
        eprintln!("hint: run \"git cherry-pick --abort\".");
        eprintln!("hint: Disable this message with \"git config set advice.mergeConflict false\"");
        std::process::exit(1);
    }

    if merged.tree == head_tree && !options.allow_empty {
        // Already contained in HEAD: stop like Git does, with only
        // CHERRY_PICK_HEAD written, so --skip/--abort can clear it.
        crate::merge::write_orig_head(repo, head_commit)?;
        std::fs::write(repo.path().join("CHERRY_PICK_HEAD"), format!("{pick_id}\n"))?;
        print_empty_stop(repo, pick_id);
        std::process::exit(1);
    }

    let new_id = crate::merge::create_pick_commit(
        repo,
        &info.author,
        &info.message,
        info.encoding.as_deref(),
        merged.tree,
        &[head_commit],
    )?;
    crate::merge::apply_tree_to_worktree(repo, workdir, &head_map, &merged_map)?;
    crate::merge::write_stage_zero_index_fresh(repo, workdir, &merged_map)?;
    crate::merge::write_orig_head(repo, head_commit)?;
    crate::merge::move_head(repo, new_id, &format!("cherry-pick: {}", info.subject()))?;
    clear_cherry_pick_state(repo);
    crate::merge::print_pick_summary(
        repo,
        new_id,
        &info.author,
        &info.message,
        &head_map,
        &merged_map,
    )
}

fn select_base_parent(
    info: &crate::merge::CommitInfo,
    mainline: Option<usize>,
    pick_id: gix::ObjectId,
) -> Result<Option<gix::ObjectId>> {
    if let Some(number) = mainline {
        if number == 0 || number > info.parents.len() {
            bail!("error: commit {pick_id} has no parent number {number} for --mainline");
        }
        return Ok(Some(info.parents[number - 1]));
    }
    match info.parents.len() {
        0 => Ok(None),
        1 => Ok(Some(info.parents[0])),
        _ => bail!(
            "error: commit {pick_id} is a merge but no -m option was given.\n\
             fatal: cherry-pick failed"
        ),
    }
}

fn continue_pick(repo: &gix::Repository, _workdir: &Path) -> Result<()> {
    let pick_id = require_cherry_pick_head(repo)?;
    let info = crate::merge::commit_info(repo, pick_id)?;
    let head_commit = repo
        .head_id()
        .map(|id| id.detach())
        .context("cannot continue a cherry-pick on an unborn HEAD")?;
    let head_tree = crate::merge::peel_tree(repo, head_commit)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;

    let index = crate::index::open_or_empty(repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    crate::merge::refuse_unmerged(&index)?;
    let tree = crate::tree::write_tree_from_index(repo, &index)?;
    if tree == head_tree {
        print_empty_stop(repo, pick_id);
        std::process::exit(1);
    }
    let resolved_map = crate::merge::tree_map_for_id(repo, tree)?;
    let message = continue_message(repo, &info);

    let new_id = crate::merge::create_pick_commit(
        repo,
        &info.author,
        &message,
        info.encoding.as_deref(),
        tree,
        &[head_commit],
    )?;
    crate::merge::move_head(
        repo,
        new_id,
        &format!(
            "commit (cherry-pick): {}",
            crate::merge::subject_of_message(&message)
        ),
    )?;
    clear_cherry_pick_state(repo);
    crate::merge::print_pick_summary(
        repo,
        new_id,
        &info.author,
        &message,
        &head_map,
        &resolved_map,
    )
}

/// The message for `--continue`: `MERGE_MSG` when present (with Git's
/// trailing `# Conflicts:` comment block stripped), else the picked
/// commit's own message.
fn continue_message(repo: &gix::Repository, info: &crate::merge::CommitInfo) -> Vec<u8> {
    let path = repo.path().join("MERGE_MSG");
    let Ok(raw) = std::fs::read(&path) else {
        return info.message.clone();
    };
    let mut kept: Vec<u8> = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        if line.starts_with(b"#") {
            break;
        }
        kept.extend_from_slice(line);
        kept.push(b'\n');
    }
    while kept.last() == Some(&b'\n') && kept.get(kept.len().saturating_sub(2)) == Some(&b'\n') {
        kept.pop();
    }
    if kept.is_empty() {
        info.message.clone()
    } else {
        kept
    }
}

fn skip_pick(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    require_cherry_pick_head(repo)?;
    restore_head_state(repo, workdir)?;
    clear_cherry_pick_state(repo);
    Ok(())
}

fn abort_pick(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    require_cherry_pick_head(repo)?;
    restore_head_state(repo, workdir)?;
    clear_cherry_pick_state(repo);
    Ok(())
}

fn require_cherry_pick_head(repo: &gix::Repository) -> Result<gix::ObjectId> {
    let path = repo.path().join("CHERRY_PICK_HEAD");
    if !path.exists() {
        bail!("error: no cherry-pick or revert in progress\nfatal: cherry-pick failed");
    }
    crate::merge::read_id_file(&path)
}

/// Restore worktree and index to the current HEAD tree (HEAD does not move
/// during a cherry-pick) and drop any conflict stages.
fn restore_head_state(repo: &gix::Repository, workdir: &Path) -> Result<()> {
    let head_commit = repo
        .head_id()
        .map(|id| id.detach())
        .context("HEAD does not point to a commit")?;
    let head_tree = crate::merge::peel_tree(repo, head_commit)?;
    let head_map = crate::merge::tree_map_for_id(repo, head_tree)?;
    let index = crate::index::open_or_empty(repo)?;
    let baseline = match crate::merge::read_id_file(&repo.path().join("AUTO_MERGE")) {
        Ok(auto_tree) => match crate::merge::tree_map_for_id(repo, auto_tree) {
            Ok(map) => map,
            Err(_) => crate::merge::index_baseline_map(&index, &head_map),
        },
        Err(_) => crate::merge::index_baseline_map(&index, &head_map),
    };
    crate::merge::apply_tree_to_worktree(repo, workdir, &baseline, &head_map)?;
    crate::merge::write_stage_zero_index_fresh(repo, workdir, &head_map)
}

fn write_cherry_pick_state(
    repo: &gix::Repository,
    pick_id: gix::ObjectId,
    info: &crate::merge::CommitInfo,
    merged_tree: gix::ObjectId,
    conflict_paths: &[Vec<u8>],
) -> Result<()> {
    std::fs::write(repo.path().join("CHERRY_PICK_HEAD"), format!("{pick_id}\n"))?;
    std::fs::write(repo.path().join("AUTO_MERGE"), format!("{merged_tree}\n"))?;
    let mut message = info.message.clone();
    if !message.ends_with(b"\n") {
        message.push(b'\n');
    }
    if !conflict_paths.is_empty() {
        message.extend_from_slice(b"\n# Conflicts:\n");
        for path in conflict_paths {
            message.extend_from_slice(b"#\t");
            message.extend_from_slice(path);
            message.push(b'\n');
        }
    }
    std::fs::write(repo.path().join("MERGE_MSG"), message)?;
    Ok(())
}

fn clear_cherry_pick_state(repo: &gix::Repository) {
    for name in ["CHERRY_PICK_HEAD", "MERGE_MSG", "AUTO_MERGE"] {
        let _ = std::fs::remove_file(repo.path().join(name));
    }
    let sequencer = repo.path().join("sequencer");
    if sequencer.is_dir() {
        let _ = std::fs::remove_dir_all(&sequencer);
    }
}

fn print_empty_stop(repo: &gix::Repository, pick_id: gix::ObjectId) {
    match crate::branch::current_branch(repo) {
        Some(branch) => println!("On branch {branch}"),
        None => println!(
            "HEAD detached at {}",
            crate::diff::abbreviate(repo, pick_id)
        ),
    }
    println!(
        "You are currently cherry-picking commit {}.",
        crate::diff::abbreviate(repo, pick_id)
    );
    println!("  (all conflicts fixed: run \"git cherry-pick --continue\")");
    println!("  (use \"git cherry-pick --skip\" to skip this patch)");
    println!("  (use \"git cherry-pick --abort\" to cancel the cherry-pick operation)");
    println!();
    println!("nothing to commit, working tree clean");
    eprintln!("The previous cherry-pick is now empty, possibly due to conflict resolution.");
    eprintln!("If you wish to commit it anyway, use:");
    eprintln!();
    eprintln!("    git commit --allow-empty");
    eprintln!();
    eprintln!("Otherwise, please use 'git cherry-pick --skip'");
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
                "--allow-empty" => options.allow_empty = true,
                "-m" | "--mainline" => {
                    let value = iter.next().ok_or_else(|| {
                        anyhow::anyhow!("option `{arg}` requires a value\n\n{USAGE}")
                    })?;
                    options.mainline =
                        Some(parse_mainline(&value.to_string_lossy(), arg.as_ref())?);
                }
                "--" => parse_options = false,
                _ => {
                    if let Some(value) = arg.strip_prefix("--mainline=") {
                        options.mainline = Some(parse_mainline(value, "--mainline")?);
                    } else if let Some(value) = arg.strip_prefix("-m")
                        && !value.is_empty()
                        && value.bytes().next().is_some_and(|b| b.is_ascii_digit())
                    {
                        options.mainline = Some(parse_mainline(value, "-m")?);
                    } else if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported cherry-pick argument `{arg}`\n\n{USAGE}");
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
        if !operands.is_empty() || options.mainline.is_some() || options.allow_empty {
            bail!(
                "`--{}` cannot be combined with other arguments\n\n{USAGE}",
                action_name(options.action)
            );
        }
        return Ok(Some(options));
    }
    match operands.len() {
        1 => options.commit = Some(operands.into_iter().next().expect("one operand")),
        0 => bail!("{USAGE}"),
        _ => bail!("rgit cherry-pick supports exactly one commit\n\n{USAGE}"),
    }
    Ok(Some(options))
}

fn set_action(options: &mut Options, action: Action) -> Result<()> {
    if options.action != Action::Pick && options.action != action {
        bail!("conflicting cherry-pick actions");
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

fn parse_mainline(value: &str, option: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| anyhow::anyhow!("invalid parent number `{value}` for `{option}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_pick_forms() {
        for argv in [
            vec!["abc"],
            vec!["-m", "1", "abc"],
            vec!["-m1", "abc"],
            vec!["--mainline", "2", "abc"],
            vec!["--mainline=2", "abc"],
            vec!["--allow-empty", "abc"],
            vec!["--", "-weird-ref"],
        ] {
            assert!(parse_args(&args(&argv)).is_ok(), "argv: {argv:?}");
        }
        let opts = parse_args(&args(&["-m1", "abc"])).unwrap().unwrap();
        assert_eq!(opts.mainline, Some(1));
        assert_eq!(opts.commit.as_deref(), Some("abc"));
    }

    #[test]
    fn parses_actions_and_rejects_combinations() {
        assert_eq!(
            parse_args(&args(&["--continue"])).unwrap().unwrap().action,
            Action::Continue
        );
        assert!(parse_args(&args(&["--abort", "abc"])).is_err());
        assert!(parse_args(&args(&["--continue", "--skip"])).is_err());
        assert!(parse_args(&args(&["--bogus", "abc"])).is_err());
        assert!(parse_args(&args(&["a", "b"])).is_err());
        assert!(parse_args(&args(&[])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }
}

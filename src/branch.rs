//! `rgit branch` - list, create, delete, and rename branches.
//!
//! Pure-Rust implementation built on `gix`; it never shells out to `git`.
//! Supported: listing (`-a`, `-r`, `-v`), `--show-current`, creation
//! (`<name> [<start>]`), deletion (`-d` refuses unmerged branches, `-D`
//! forces), renaming (`-m`, `-M`), copying (`-c`, `-C`), and upstream
//! configuration (`-u`/`--set-upstream-to`, `--unset-upstream`).

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit branch [--show-current] [--list [<pattern>...]] [-a] [-r] [-v] [<name> [<start>]] | -d [-f] <name>... | -m [-f] [<old>] <new> | -c [-f] [<old>] <new> | (-u|--set-upstream-to) <upstream> [<branch>] | --unset-upstream [<branch>]";

enum ListFilter {
    Contains { commit: String, invert: bool },
    Merged { commit: String, invert: bool },
}

enum Action {
    List {
        all: bool,
        remotes_only: bool,
        verbose: bool,
        patterns: Vec<String>,
        filters: Vec<ListFilter>,
    },
    ShowCurrent,
    Create {
        name: String,
        start: Option<String>,
    },
    Delete {
        force: bool,
        names: Vec<String>,
    },
    Rename {
        force: bool,
        old: Option<String>,
        new: String,
    },
    Copy {
        force: bool,
        old: Option<String>,
        new: String,
    },
    SetUpstream {
        upstream: String,
        branch: Option<String>,
    },
    UnsetUpstream {
        branch: Option<String>,
    },
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(action) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let mut stdout = std::io::stdout().lock();
    match action {
        Action::ShowCurrent => {
            if let Some(name) = current_branch(&repo) {
                writeln!(stdout, "{name}")?;
            }
            Ok(())
        }
        Action::List {
            all,
            remotes_only,
            verbose,
            patterns,
            filters,
        } => list_branches(&repo, all, remotes_only, verbose, &patterns, &filters, &mut stdout),
        Action::Create { name, start } => create_branch(&repo, &name, start.as_deref()),
        Action::Delete { force, names } => {
            for name in &names {
                delete_branch(&repo, name, force, &mut stdout)?;
            }
            Ok(())
        }
        Action::Rename { force, old, new } => rename_branch(&repo, old.as_deref(), &new, force),
        Action::Copy { force, old, new } => copy_branch(&repo, old.as_deref(), &new, force),
        Action::SetUpstream { upstream, branch } => {
            set_upstream(&repo, &upstream, branch.as_deref())
        }
        Action::UnsetUpstream { branch } => unset_upstream(&repo, branch.as_deref()),
    }
}

fn parse_args(args: &[OsString]) -> Result<Option<Action>> {
    let mut all = false;
    let mut remotes_only = false;
    let mut verbose = false;
    let mut show_current = false;
    let mut list_flag = false;
    let mut force = false;
    let mut mode = Mode::List;
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    let mut upstream_to: Option<String> = None;
    let mut unset_upstream_flag = false;
    let mut list_filters: Vec<ListFilter> = Vec::new();

    let mut preprocessed: Vec<OsString> = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options && (arg == "-u" || arg == "--set-upstream-to") {
            let Some(value) = iter.next() else {
                bail!("`{arg}` requires a value\n\n{USAGE}");
            };
            upstream_to = Some(value.to_string_lossy().into_owned());
            continue;
        }
        if parse_options && arg.starts_with("--set-upstream-to=") {
            upstream_to = Some(arg.trim_start_matches("--set-upstream-to=").to_owned());
            continue;
        }
        if parse_options && arg == "--unset-upstream" {
            unset_upstream_flag = true;
            continue;
        }
        if parse_options {
            let filter = if arg == "--contains" || arg.starts_with("--contains=") {
                Some((true, false, arg.strip_prefix("--contains=").map(str::to_owned)))
            } else if arg == "--no-contains" || arg.starts_with("--no-contains=") {
                Some((true, true, arg.strip_prefix("--no-contains=").map(str::to_owned)))
            } else if arg == "--merged" || arg.starts_with("--merged=") {
                Some((false, false, arg.strip_prefix("--merged=").map(str::to_owned)))
            } else if arg == "--no-merged" || arg.starts_with("--no-merged=") {
                Some((false, true, arg.strip_prefix("--no-merged=").map(str::to_owned)))
            } else {
                None
            };
            if let Some((contains, invert, inline)) = filter {
                let commit = match inline {
                    Some(value) if !value.is_empty() => value,
                    _ => match iter.peek().map(|value| value.to_string_lossy().into_owned()) {
                        Some(value) if !value.starts_with('-') => {
                            iter.next();
                            value
                        }
                        _ => "HEAD".to_owned(),
                    },
                };
                if contains {
                    list_filters.push(ListFilter::Contains { commit, invert });
                } else {
                    list_filters.push(ListFilter::Merged { commit, invert });
                }
                continue;
            }
        }
        if arg == "--" {
            parse_options = false;
        }
        preprocessed.push(raw.clone());
    }

    parse_options = true;
    for raw in preprocessed {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--show-current" => {
                    show_current = true;
                    continue;
                }
                "--list" => {
                    list_flag = true;
                    continue;
                }
                "--" => {
                    parse_options = false;
                    continue;
                }
                _ => {
                    if arg.starts_with('-') && arg.len() > 1 && !arg.starts_with("--") {
                        for ch in arg[1..].chars() {
                            match ch {
                                'a' => all = true,
                                'r' => remotes_only = true,
                                'v' => verbose = true,
                                'd' => mode = Mode::Delete,
                                'D' => {
                                    mode = Mode::Delete;
                                    force = true;
                                }
                                'm' => mode = Mode::Rename,
                                'M' => {
                                    mode = Mode::Rename;
                                    force = true;
                                }
                                'f' => force = true,
                                'c' => mode = Mode::Copy,
                                'C' => {
                                    mode = Mode::Copy;
                                    force = true;
                                }
                                _ => bail!("unsupported branch flag `-{ch}`\n\n{USAGE}"),
                            }
                        }
                        continue;
                    }
                    if arg.starts_with("--") {
                        bail!("unsupported branch argument `{arg}`\n\n{USAGE}");
                    }
                }
            }
        }
        operands.push(arg.into_owned());
    }

    if upstream_to.is_some() || unset_upstream_flag {
        if show_current || list_flag || mode != Mode::List || all || remotes_only || verbose || force || !list_filters.is_empty() {
            bail!("upstream configuration cannot be combined with other branch arguments");
        }
        if upstream_to.is_some() && unset_upstream_flag {
            bail!("`--set-upstream-to` and `--unset-upstream` cannot be combined");
        }
        let branch = match operands.len() {
            0 => None,
            1 => Some(operands.into_iter().next().expect("one operand")),
            _ => bail!("too many arguments for upstream configuration"),
        };
        if let Some(upstream) = upstream_to {
            return Ok(Some(Action::SetUpstream { upstream, branch }));
        }
        return Ok(Some(Action::UnsetUpstream { branch }));
    }

    if show_current {
        if mode != Mode::List || all || remotes_only || verbose || !operands.is_empty() || !list_filters.is_empty() {
            bail!("`--show-current` cannot be combined with other branch arguments");
        }
        return Ok(Some(Action::ShowCurrent));
    }

    match mode {
        Mode::List => {
            if list_flag || !list_filters.is_empty() {
                return Ok(Some(Action::List {
                    all,
                    remotes_only,
                    verbose,
                    patterns: operands,
                    filters: list_filters,
                }));
            }
            match operands.len() {
                0 => Ok(Some(Action::List {
                    all,
                    remotes_only,
                    verbose,
                    patterns: Vec::new(),
                    filters: Vec::new(),
                })),
                1 => Ok(Some(Action::Create {
                    name: operands.into_iter().next().expect("one operand"),
                    start: None,
                })),
                2 => {
                    let mut iter = operands.into_iter();
                    let name = iter.next().expect("first operand");
                    let start = iter.next().expect("second operand");
                    Ok(Some(Action::Create {
                        name,
                        start: Some(start),
                    }))
                }
                _ => bail!("too many arguments for `branch`"),
            }
        }
        Mode::Delete => {
            if operands.is_empty() {
                bail!("branch `-d` requires at least one branch name");
            }
            Ok(Some(Action::Delete {
                force,
                names: operands,
            }))
        }
        Mode::Rename => copy_rename_action(operands, force, false),
        Mode::Copy => copy_rename_action(operands, force, true),
    }
}

fn copy_rename_action(operands: Vec<String>, force: bool, copy: bool) -> Result<Option<Action>> {
    let (old, new) = match operands.len() {
        1 => (None, operands.into_iter().next().expect("one operand")),
        2 => {
            let mut iter = operands.into_iter();
            (Some(iter.next().expect("first operand")), iter.next().expect("second operand"))
        }
        _ if copy => bail!("branch `-c` requires one or two arguments"),
        _ => bail!("branch `-m` requires one or two arguments"),
    };
    if copy {
        Ok(Some(Action::Copy { force, old, new }))
    } else {
        Ok(Some(Action::Rename { force, old, new }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Delete,
    Rename,
    Copy,
}

fn upstream_branch(repo: &gix::Repository, branch: Option<&str>) -> Result<String> {
    match branch {
        Some(name) => {
            if repo.find_reference(format!("refs/heads/{name}").as_str()).is_err() {
                bail!("branch '{name}' does not exist");
            }
            Ok(name.to_owned())
        }
        None => current_branch(repo)
            .ok_or_else(|| anyhow::anyhow!("could not set upstream while HEAD is detached")),
    }
}

fn write_branch_config(repo: &gix::Repository, branch: &str, key: &str, value: Option<&str>) -> Result<()> {
    let path = repo.git_dir().join("config");
    let key = crate::config::parse_key(&format!("branch.{branch}.{key}"))?;
    crate::config::edit_config_file(&path, &key, value, false, false).map(|_| ())
}

fn set_upstream(repo: &gix::Repository, upstream: &str, branch: Option<&str>) -> Result<()> {
    let branch = upstream_branch(repo, branch)?;
    let local = format!("refs/heads/{upstream}");
    let remote_tracking = format!("refs/remotes/{upstream}");
    let (remote, merge) = if repo.find_reference(local.as_str()).is_ok() {
        (".".to_owned(), local)
    } else if repo.find_reference(remote_tracking.as_str()).is_ok() {
        let Some((remote, remote_branch)) = upstream.split_once('/') else {
            bail!("invalid upstream '{upstream}'");
        };
        if repo
            .config_snapshot()
            .string(format!("remote.{remote}.url").as_str())
            .is_none()
        {
            bail!("the requested upstream branch '{upstream}' does not exist");
        }
        (remote.to_owned(), format!("refs/heads/{remote_branch}"))
    } else {
        bail!("the requested upstream branch '{upstream}' does not exist");
    };
    write_branch_config(repo, branch.as_str(), "remote", Some(&remote))?;
    write_branch_config(repo, branch.as_str(), "merge", Some(&merge))?;
    println!("branch '{branch}' set up to track '{upstream}'.");
    Ok(())
}

fn unset_upstream(repo: &gix::Repository, branch: Option<&str>) -> Result<()> {
    let branch = upstream_branch(repo, branch)?;
    write_branch_config(repo, branch.as_str(), "remote", None)?;
    write_branch_config(repo, branch.as_str(), "merge", None)?;
    Ok(())
}

pub(crate) fn current_branch(repo: &gix::Repository) -> Option<String> {
    let full = repo.head_name().ok()??;
    Some(full.shorten().to_str_lossy().into_owned())
}

fn list_branches(
    repo: &gix::Repository,
    all: bool,
    remotes_only: bool,
    verbose: bool,
    patterns: &[String],
    filters: &[ListFilter],
    out: &mut dyn Write,
) -> Result<()> {
    let current = current_branch(repo);
    let filters = resolve_list_filters(repo, filters)?;
    let mut entries: Vec<(String, gix::ObjectId, bool)> = Vec::new();
    if !remotes_only {
        let refs = repo.references()?;
        let mut iter = refs.local_branches()?;
        for item in &mut iter {
            let reference = item.context("failed to read a local branch reference")?;
            let name = reference.name().shorten().to_str_lossy().into_owned();
            let oid = reference.id().detach();
            let is_current = current.as_deref() == Some(name.as_str());
            if branch_patterns_match(patterns, &name) && branch_filters_match(repo, &filters, oid)? {
                entries.push((name, oid, is_current));
            }
        }
    }
    if all || remotes_only {
        let refs = repo.references()?;
        let mut iter = refs.remote_branches()?;
        for item in &mut iter {
            let reference = item.context("failed to read a remote branch reference")?;
            let short_name = reference.name().shorten().to_str_lossy().into_owned();
            let name = format!("remotes/{short_name}");
            let oid = reference.id().detach();
            if branch_patterns_match(patterns, &short_name) && branch_filters_match(repo, &filters, oid)? {
                entries.push((name, oid, false));
            }
        }
    }
    // `git branch -v` pads names so the hashes line up in a column.
    let width = entries.iter().map(|(name, _, _)| name.len()).max().unwrap_or(0);
    for (name, oid, is_current) in &entries {
        writeln!(out, "{}", format_line(name, *oid, *is_current, verbose, width, repo))?;
    }
    Ok(())
}

struct ResolvedListFilter {
    contains: bool,
    invert: bool,
    commit: gix::ObjectId,
}

fn resolve_list_filters(repo: &gix::Repository, filters: &[ListFilter]) -> Result<Vec<ResolvedListFilter>> {
    let mut resolved = Vec::new();
    for filter in filters {
        let (contains, invert, spec) = match filter {
            ListFilter::Contains { commit, invert } => (true, *invert, commit),
            ListFilter::Merged { commit, invert } => (false, *invert, commit),
        };
        resolved.push(ResolvedListFilter {
            contains,
            invert,
            commit: resolve_commit(repo, spec)?,
        });
    }
    Ok(resolved)
}

fn branch_filters_match(
    repo: &gix::Repository,
    filters: &[ResolvedListFilter],
    tip: gix::ObjectId,
) -> Result<bool> {
    for filter in filters {
        let matches = if filter.contains {
            is_ancestor(repo, filter.commit, tip)?
        } else {
            is_ancestor(repo, tip, filter.commit)?
        };
        if matches == filter.invert {
            return Ok(false);
        }
    }
    Ok(true)
}

fn branch_patterns_match(patterns: &[String], name: &str) -> bool {
    patterns.is_empty()
        || patterns
            .iter()
            .any(|pattern| branch_glob_match(pattern.as_bytes(), name.as_bytes()))
}

fn branch_glob_match(pattern: &[u8], value: &[u8]) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let Some(star) = pattern.iter().position(|byte| *byte == b'*') else {
        return pattern == value;
    };
    let (head, rest) = (&pattern[..star], &pattern[star + 1..]);
    if value.len() < head.len() || &value[..head.len()] != head {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    (head.len()..=value.len()).any(|split| branch_glob_match(rest, &value[split..]))
}

fn format_line(
    name: &str,
    oid: gix::ObjectId,
    is_current: bool,
    verbose: bool,
    width: usize,
    repo: &gix::Repository,
) -> String {
    let prefix = if is_current { "* " } else { "  " };
    if verbose {
        let short = &oid.to_string()[..7.min(oid.to_string().len())];
        let subject = commit_subject(repo, oid);
        if subject.is_empty() {
            format!("{prefix}{name:<width$} {short}")
        } else {
            format!("{prefix}{name:<width$} {short} {subject}")
        }
    } else {
        format!("{prefix}{name}")
    }
}

fn commit_subject(repo: &gix::Repository, oid: gix::ObjectId) -> String {
    let Ok(object) = repo.find_object(oid) else {
        return String::new();
    };
    let Ok(commit) = object.peel_to_commit() else {
        return String::new();
    };
    match commit.message_raw() {
        Ok(message) => message
            .lines()
            .next()
            .map(|line| line.to_str_lossy().into_owned())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("unknown revision '{spec}'"))?;
    let object = repo.find_object(id).context("failed to read revision object")?;
    let commit = object
        .peel_to_commit()
        .with_context(|| format!("revision '{spec}' is not a commit"))?;
    Ok(commit.id)
}

fn create_branch(repo: &gix::Repository, name: &str, start: Option<&str>) -> Result<()> {
    validate_branch_name(name)?;
    let start_spec = start.unwrap_or("HEAD");
    let oid = resolve_commit(repo, start_spec)?;
    let full = format!("refs/heads/{name}");
    if repo.find_reference(full.as_str()).is_ok() {
        bail!("a branch named '{name}' already exists");
    }
    repo.reference(
        full.as_str(),
        oid,
        gix::refs::transaction::PreviousValue::MustNotExist,
        format!("branch: Created from {start_spec}").as_str(),
    )
    .map_err(|_| anyhow::anyhow!("a branch named '{name}' already exists"))?;
    Ok(())
}

fn delete_branch(
    repo: &gix::Repository,
    name: &str,
    force: bool,
    out: &mut dyn Write,
) -> Result<()> {
    if current_branch(repo).as_deref() == Some(name) {
        bail!("cannot delete branch '{name}' checked out at HEAD");
    }
    let full = format!("refs/heads/{name}");
    let Some(reference) = repo.find_reference(full.as_str()).ok() else {
        bail!("branch '{name}' not found");
    };
    let oid = reference.id().detach();
    if !force {
        let head_id = repo
            .head_id()
            .context("HEAD does not point to a commit")?
            .detach();
        if oid != head_id && !is_ancestor(repo, oid, head_id)? {
            bail!("the branch '{name}' is not fully merged");
        }
    }
    delete_reference(repo, &full)?;
    writeln!(out, "Deleted branch {name} (was {}).", &oid.to_string()[..7])?;
    Ok(())
}

fn rename_branch(repo: &gix::Repository, old: Option<&str>, new: &str, force: bool) -> Result<()> {
    copy_or_rename_branch(repo, old, new, force, false)
}

fn copy_branch(repo: &gix::Repository, old: Option<&str>, new: &str, force: bool) -> Result<()> {
    copy_or_rename_branch(repo, old, new, force, true)
}

fn copy_or_rename_branch(
    repo: &gix::Repository,
    old: Option<&str>,
    new: &str,
    force: bool,
    copy: bool,
) -> Result<()> {
    validate_branch_name(new)?;
    let current = current_branch(repo);
    let old_name = match old {
        Some(old) => old.to_owned(),
        None => current.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "cannot {} a detached HEAD",
                if copy { "copy" } else { "rename" }
            )
        })?,
    };
    let old_full = format!("refs/heads/{old_name}");
    let Some(reference) = repo.find_reference(old_full.as_str()).ok() else {
        bail!("branch '{old_name}' not found");
    };
    let oid = reference.id().detach();
    let new_full = format!("refs/heads/{new}");

    // Git treats copying or renaming a branch onto itself as a successful
    // no-op.
    if old_full == new_full {
        return Ok(());
    }
    if !force && repo.find_reference(new_full.as_str()).is_ok() {
        bail!("a branch named '{new}' already exists");
    }

    let verb = if copy { "copied" } else { "renamed" };
    let transition = format!("Branch: {verb} {old_full} to {new_full}");
    let old_log_path = repo.git_dir().join("logs").join(&old_full);
    let old_log = std::fs::read(&old_log_path).unwrap_or_default();
    let previous = if force {
        gix::refs::transaction::PreviousValue::Any
    } else {
        gix::refs::transaction::PreviousValue::MustNotExist
    };
    repo.reference(new_full.as_str(), oid, previous, transition.as_str())
        .map_err(|_| anyhow::anyhow!("a branch named '{new}' already exists"))?;

    copy_branch_config(repo, old_name.as_str(), new, !copy)?;

    // A branch copy/rename carries the source branch's reflog to the
    // destination and then appends one copy/rename transition entry. The
    // reference creation above writes an ordinary creation entry first, so
    // replace that log with the carried source log before appending.
    let new_log_path = repo.git_dir().join("logs").join(&new_full);
    if let Some(parent) = new_log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&new_log_path, old_log)
        .with_context(|| format!("failed to write {}", new_log_path.display()))?;
    crate::merge::append_reflog(repo, new_full.as_str(), oid, oid, transition.as_str())?;

    if !copy {
        delete_reference(repo, &old_full)?;
        if current.as_deref() == Some(old_name.as_str()) {
            std::fs::write(repo.git_dir().join("HEAD"), format!("ref: {new_full}\n"))
                .context("failed to update HEAD after branch rename")?;
        }
    }
    Ok(())
}

fn copy_branch_config(
    repo: &gix::Repository,
    old: &str,
    new: &str,
    remove_old: bool,
) -> Result<()> {
    let path = repo.git_dir().join("config");
    let entries: Vec<crate::config::Entry> = crate::config::read_entries(&path)
        .into_iter()
        .filter(|entry| entry.section == "branch" && entry.subsection.as_deref() == Some(old))
        .collect();
    for entry in &entries {
        let key = crate::config::parse_key(&format!("branch.{new}.{}", entry.key))?;
        crate::config::edit_config_file(&path, &key, entry.value.as_deref(), true, false)?;
    }
    if remove_old {
        let mut keys = std::collections::BTreeSet::new();
        for entry in entries {
            keys.insert(entry.key);
        }
        for key_name in keys {
            let key = crate::config::parse_key(&format!("branch.{old}.{key_name}"))?;
            crate::config::edit_config_file(&path, &key, None, false, true)?;
        }
    }
    Ok(())
}

fn delete_reference(repo: &gix::Repository, full: &str) -> Result<()> {
    let name: gix::refs::FullName = full
        .try_into()
        .with_context(|| format!("invalid reference name '{full}'"))?;
    let edit = gix::refs::transaction::RefEdit::new(
        name,
        gix::refs::transaction::Change::Delete {
            expected: gix::refs::transaction::PreviousValue::MustExist,
            log: gix::refs::transaction::RefLog::AndReference,
        },
    );
    repo.edit_reference(edit)
        .with_context(|| format!("failed to delete reference '{full}'"))?;
    Ok(())
}

fn is_ancestor(repo: &gix::Repository, ancestor: gix::ObjectId, descendant: gix::ObjectId) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let walk = repo.rev_walk([descendant]).all()?;
    for info in walk {
        let info = info.context("failed to walk commit history")?;
        if info.id().detach() == ancestor {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn validate_branch_name(name: &str) -> Result<()> {
    let invalid = name.is_empty()
        || name.starts_with('-')
        || name.contains("..")
        || name.contains("@{")
        || name == "@"
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'));
    if invalid {
        bail!("'{name}' is not a valid branch name");
    }
    for component in name.split('/') {
        if component.is_empty()
            || component.starts_with('.')
            || component.ends_with(".lock")
        {
            bail!("'{name}' is not a valid branch name");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_list_create_delete_rename_forms() {
        assert!(matches!(
            parse_args(&args(&[])).unwrap(),
            Some(Action::List { .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-a", "-v"])).unwrap(),
            Some(Action::List {
                all: true,
                verbose: true,
                ..
            })
        ));
        assert!(matches!(
            parse_args(&args(&["--show-current"])).unwrap(),
            Some(Action::ShowCurrent)
        ));
        assert!(matches!(
            parse_args(&args(&["feature"])).unwrap(),
            Some(Action::Create { .. })
        ));
        assert!(matches!(
            parse_args(&args(&["feature", "HEAD~1"])).unwrap(),
            Some(Action::Create { .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-D", "feature"])).unwrap(),
            Some(Action::Delete { force: true, .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-m", "newname"])).unwrap(),
            Some(Action::Rename { old: None, .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-m", "old", "new"])).unwrap(),
            Some(Action::Rename { old: Some(_), .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-c", "newcopy"])).unwrap(),
            Some(Action::Copy { old: None, force: false, .. })
        ));
        assert!(matches!(
            parse_args(&args(&["-C", "old", "new"])).unwrap(),
            Some(Action::Copy { old: Some(_), force: true, .. })
        ));
        assert!(parse_args(&args(&["-h"])).unwrap().is_none());
        assert!(parse_args(&args(&["--bogus"])).is_err());
    }

    #[test]
    fn validates_branch_names() {
        assert!(validate_branch_name("feature/x-1").is_ok());
        for bad in ["", "-x", "a b", "a..b", "a@{1}", "@", "/a", "a/", "a.", ".a", "a.lock", "a:b"] {
            assert!(validate_branch_name(bad).is_err(), "{bad:?} should be invalid");
        }
    }
}

//! `rgit branch` - list, create, delete, and rename branches.
//!
//! Pure-Rust implementation built on `gix`; it never shells out to `git`.
//! Supported: listing (`-a`, `-r`, `-v`), `--show-current`, creation
//! (`<name> [<start>]`), deletion (`-d` refuses unmerged branches, `-D`
//! forces), and renaming (`-m`, `-M`).

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit branch [--show-current] [-a] [-r] [-v] [<name> [<start>]] | -d [-f] <name>... | -m [-f] [<old>] <new>";

enum Action {
    List {
        all: bool,
        remotes_only: bool,
        verbose: bool,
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
        } => list_branches(&repo, all, remotes_only, verbose, &mut stdout),
        Action::Create { name, start } => create_branch(&repo, &name, start.as_deref()),
        Action::Delete { force, names } => {
            for name in &names {
                delete_branch(&repo, name, force, &mut stdout)?;
            }
            Ok(())
        }
        Action::Rename { force, old, new } => rename_branch(&repo, old.as_deref(), &new, force),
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

    for raw in args {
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
                                'c' | 'C' => bail!("`branch -c/-C` is not implemented yet"),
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

    if show_current {
        if mode != Mode::List || all || remotes_only || verbose || !operands.is_empty() {
            bail!("`--show-current` cannot be combined with other branch arguments");
        }
        return Ok(Some(Action::ShowCurrent));
    }

    match mode {
        Mode::List => {
            if list_flag && !operands.is_empty() {
                bail!("branch patterns are not implemented yet");
            }
            match operands.len() {
                0 => Ok(Some(Action::List {
                    all,
                    remotes_only,
                    verbose,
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
        Mode::Rename => match operands.len() {
            1 => Ok(Some(Action::Rename {
                force,
                old: None,
                new: operands.into_iter().next().expect("one operand"),
            })),
            2 => {
                let mut iter = operands.into_iter();
                let old = iter.next().expect("first operand");
                let new = iter.next().expect("second operand");
                Ok(Some(Action::Rename {
                    force,
                    old: Some(old),
                    new,
                }))
            }
            _ => bail!("branch `-m` requires one or two arguments"),
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Delete,
    Rename,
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
    out: &mut dyn Write,
) -> Result<()> {
    let current = current_branch(repo);
    let mut entries: Vec<(String, gix::ObjectId, bool)> = Vec::new();
    if !remotes_only {
        let refs = repo.references()?;
        let mut iter = refs.local_branches()?;
        for item in &mut iter {
            let reference = item.context("failed to read a local branch reference")?;
            let name = reference.name().shorten().to_str_lossy().into_owned();
            let oid = reference.id().detach();
            let is_current = current.as_deref() == Some(name.as_str());
            entries.push((name, oid, is_current));
        }
    }
    if all || remotes_only {
        let refs = repo.references()?;
        let mut iter = refs.remote_branches()?;
        for item in &mut iter {
            let reference = item.context("failed to read a remote branch reference")?;
            let name = format!("remotes/{}", reference.name().shorten().to_str_lossy());
            let oid = reference.id().detach();
            entries.push((name, oid, false));
        }
    }
    // `git branch -v` pads names so the hashes line up in a column.
    let width = entries.iter().map(|(name, _, _)| name.len()).max().unwrap_or(0);
    for (name, oid, is_current) in &entries {
        writeln!(out, "{}", format_line(name, *oid, *is_current, verbose, width, repo))?;
    }
    Ok(())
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

fn rename_branch(
    repo: &gix::Repository,
    old: Option<&str>,
    new: &str,
    force: bool,
) -> Result<()> {
    validate_branch_name(new)?;
    let current = current_branch(repo);
    let old_name = match old {
        Some(old) => old.to_owned(),
        None => current
            .clone()
            .ok_or_else(|| anyhow::anyhow!("cannot rename a detached HEAD"))?,
    };
    let old_full = format!("refs/heads/{old_name}");
    let Some(reference) = repo.find_reference(old_full.as_str()).ok() else {
        bail!("branch '{old_name}' not found");
    };
    let oid = reference.id().detach();
    let new_full = format!("refs/heads/{new}");
    if !force && repo.find_reference(new_full.as_str()).is_ok() {
        bail!("a branch named '{new}' already exists");
    }
    let previous = if force {
        gix::refs::transaction::PreviousValue::Any
    } else {
        gix::refs::transaction::PreviousValue::MustNotExist
    };
    repo.reference(
        new_full.as_str(),
        oid,
        previous,
        format!("Branch: renamed {old_full} to {new_full}").as_str(),
    )
    .map_err(|_| anyhow::anyhow!("a branch named '{new}' already exists"))?;
    delete_reference(repo, &old_full)?;
    if current.as_deref() == Some(old_name.as_str()) {
        std::fs::write(
            repo.git_dir().join("HEAD"),
            format!("ref: {new_full}\n"),
        )
        .context("failed to update HEAD after branch rename")?;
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

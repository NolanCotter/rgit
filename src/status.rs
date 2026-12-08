//! `rgit status` - report HEAD, index and working tree state.
//!
//! This is a pure-Rust implementation built on `gix`; it never shells out to
//! `git`. It implements Git's default long format and machine-readable
//! porcelain v1 output for the common file states.

use anyhow::{Context, Result, bail};
use bstr::{BString, ByteSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit status [--porcelain] [--short]";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputMode {
    Long,
    Porcelain,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let mode = parse_args(&args)?;
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let mut stdout = std::io::stdout().lock();
    write_status_mode(&repo, &mut stdout, mode)
}

fn parse_args(args: &[OsString]) -> Result<OutputMode> {
    match args {
        [] => Ok(OutputMode::Long),
        [arg] => match arg.to_str() {
            Some("--porcelain") => Ok(OutputMode::Porcelain),
            Some("--short" | "-s") => Ok(OutputMode::Porcelain),
            Some("-h" | "--help") => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            _ => bail!(
                "unsupported status argument `{}`\n\n{USAGE}",
                arg.to_string_lossy()
            ),
        },
        _ => bail!("too many status arguments\n\n{USAGE}"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StagedKind {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

impl StagedKind {
    fn xy(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Renamed => 'R',
            Self::Copied => 'C',
        }
    }

    fn long_label(self) -> &'static str {
        match self {
            Self::Added => "new file:   ",
            Self::Deleted => "deleted:    ",
            Self::Modified => "modified:   ",
            Self::Renamed => "renamed:    ",
            Self::Copied => "copied:     ",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorktreeKind {
    Deleted,
    Modified,
    TypeChanged,
    Renamed,
    Copied,
    IntentToAdd,
    Conflicted,
}

impl WorktreeKind {
    fn xy(self) -> char {
        match self {
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::TypeChanged => 'T',
            Self::Renamed => 'R',
            Self::Copied => 'C',
            Self::IntentToAdd => 'A',
            Self::Conflicted => 'U',
        }
    }

    fn long_label(self) -> &'static str {
        match self {
            Self::Deleted => "deleted:    ",
            Self::Modified => "modified:   ",
            Self::TypeChanged => "typechange: ",
            Self::Renamed => "renamed:    ",
            Self::Copied => "copied:     ",
            Self::IntentToAdd => "new file:   ",
            Self::Conflicted => "conflicted: ",
        }
    }
}

struct StatusData {
    unborn: bool,
    heading: BString,
    staged: BTreeMap<BString, StagedKind>,
    /// For staged renames/copies: new path -> source path.
    staged_source: BTreeMap<BString, BString>,
    worktree: BTreeMap<BString, WorktreeKind>,
    untracked: BTreeSet<BString>,
}

/// Write the human-readable status of `repo` to `out`.
#[cfg(test)]
fn write_status(repo: &gix::Repository, out: &mut dyn Write) -> Result<()> {
    write_status_mode(repo, out, OutputMode::Long)
}

fn write_status_mode(repo: &gix::Repository, out: &mut dyn Write, mode: OutputMode) -> Result<()> {
    if repo.workdir().is_none() {
        bail!("this operation must be run in a work tree");
    }

    let data = collect_status(repo)?;
    match mode {
        OutputMode::Long => write_long(&data, out),
        OutputMode::Porcelain => write_porcelain(&data, out),
    }
}

fn collect_status(repo: &gix::Repository) -> Result<StatusData> {
    let head = repo.head().context("failed to read HEAD")?;
    let unborn = head.is_unborn();
    let heading = if unborn || !head.is_detached() {
        format!("On branch {}", branch_name(&head)).into()
    } else {
        let short = head
            .id()
            .map(|id| id.shorten_or_id().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        format!("HEAD detached at {short}").into()
    };
    drop(head);

    let mut staged = BTreeMap::new();
    let mut staged_source = BTreeMap::new();
    let mut worktree = BTreeMap::new();
    let mut untracked = BTreeSet::new();

    let patterns: Vec<BString> = Vec::new();
    let iter = repo
        .status(gix::progress::Discard)
        .context("failed to initialize status")?
        .untracked_files(gix::status::UntrackedFiles::Collapsed)
        .index_worktree_rewrites(None)
        .into_iter(patterns)?;

    for item in iter {
        let item = item.context("failed to compute repository status")?;
        match item {
            gix::status::Item::TreeIndex(change) => {
                let (kind, path, source) = describe_index_change(&change);
                if let Some(source) = source {
                    staged_source.insert(path.clone(), source);
                }
                staged.insert(path, kind);
            }
            gix::status::Item::IndexWorktree(item) => {
                let Some(summary) = item.summary() else {
                    continue;
                };
                let mut path = item.rela_path().to_owned();
                if summary == gix::status::index_worktree::iter::Summary::Added {
                    if directory_path(repo, &path) && !path.ends_with(b"/") {
                        path.push(b'/');
                    }
                    untracked.insert(path);
                } else if let Some(kind) = describe_worktree_summary(summary) {
                    worktree.insert(path, kind);
                }
            }
        }
    }

    Ok(StatusData {
        unborn,
        heading,
        staged,
        staged_source,
        worktree,
        untracked,
    })
}

fn directory_path(repo: &gix::Repository, path: &[u8]) -> bool {
    let Some(workdir) = repo.workdir() else {
        return false;
    };
    workdir.join(path.to_str_lossy().as_ref()).is_dir()
}

fn write_porcelain(data: &StatusData, out: &mut dyn Write) -> Result<()> {
    let mut tracked_paths = BTreeSet::new();
    tracked_paths.extend(data.staged.keys().cloned());
    tracked_paths.extend(data.worktree.keys().cloned());

    for path in tracked_paths {
        let x = data.staged.get(&path).map(|kind| kind.xy()).unwrap_or(' ');
        let y = data
            .worktree
            .get(&path)
            .map(|kind| kind.xy())
            .unwrap_or(' ');
        out.write_all(&[x as u8, y as u8, b' '])?;
        if let Some(source) = data.staged_source.get(&path) {
            write_porcelain_path(out, source)?;
            out.write_all(b" -> ")?;
        }
        write_porcelain_path(out, &path)?;
        out.write_all(b"\n")?;
    }
    for path in &data.untracked {
        out.write_all(b"?? ")?;
        write_porcelain_path(out, path)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn write_porcelain_path(out: &mut dyn Write, path: &[u8]) -> Result<()> {
    if needs_quote(path) {
        out.write_all(b"\"")?;
        for &byte in path {
            match byte {
                b'\\' => out.write_all(b"\\\\")?,
                b'\"' => out.write_all(b"\\\"")?,
                b'\n' => out.write_all(b"\\n")?,
                b'\t' => out.write_all(b"\\t")?,
                b'\r' => out.write_all(b"\\r")?,
                0x07 => out.write_all(b"\\a")?,
                0x08 => out.write_all(b"\\b")?,
                0x0b => out.write_all(b"\\v")?,
                0x0c => out.write_all(b"\\f")?,
                byte if !(0x20..0x80).contains(&byte) => {
                    write!(out, "\\{:03o}", byte)?;
                }
                byte => out.write_all(&[byte])?,
            }
        }
        out.write_all(b"\"")?;
    } else {
        out.write_all(path)?;
    }
    Ok(())
}

fn needs_quote(path: &[u8]) -> bool {
    path.iter().any(|byte| {
        byte.is_ascii_whitespace()
            || *byte < 0x20
            || *byte >= 0x80
            || *byte == b'\"'
            || *byte == b'\\'
    })
}

fn write_long(data: &StatusData, out: &mut dyn Write) -> Result<()> {
    out.write_all(&data.heading)?;
    out.write_all(b"\n")?;

    if data.unborn {
        out.write_all(b"\nNo commits yet\n\n")?;
    }

    if !data.staged.is_empty() {
        out.write_all(b"Changes to be committed:\n")?;
        if data.unborn {
            out.write_all(b"  (use \"git rm --cached <file>...\" to unstage)\n")?;
        } else {
            out.write_all(b"  (use \"git restore --staged <file>...\" to unstage)\n")?;
        }
        for (path, kind) in &data.staged {
            out.write_all(b"\t")?;
            out.write_all(kind.long_label().as_bytes())?;
            if let Some(source) = data.staged_source.get(path) {
                out.write_all(source)?;
                out.write_all(b" -> ")?;
            }
            out.write_all(path)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"\n")?;
    }

    if !data.worktree.is_empty() {
        out.write_all(b"Changes not staged for commit:\n")?;
        if data
            .worktree
            .values()
            .any(|kind| *kind == WorktreeKind::Deleted)
        {
            out.write_all(b"  (use \"git add/rm <file>...\" to update what will be committed)\n")?;
        } else {
            out.write_all(b"  (use \"git add <file>...\" to update what will be committed)\n")?;
        }
        out.write_all(
            b"  (use \"git restore <file>...\" to discard changes in working directory)\n",
        )?;
        for (path, kind) in &data.worktree {
            out.write_all(b"\t")?;
            out.write_all(kind.long_label().as_bytes())?;
            out.write_all(path)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"\n")?;
    }

    if !data.untracked.is_empty() {
        out.write_all(b"Untracked files:\n")?;
        out.write_all(b"  (use \"git add <file>...\" to include in what will be committed)\n")?;
        for path in &data.untracked {
            out.write_all(b"\t")?;
            out.write_all(path)?;
            out.write_all(b"\n")?;
        }
        out.write_all(b"\n")?;
    }

    if data.staged.is_empty() {
        if !data.worktree.is_empty() {
            out.write_all(
                b"no changes added to commit (use \"git add\" and/or \"git commit -a\")\n",
            )?;
        } else if !data.untracked.is_empty() {
            out.write_all(
                b"nothing added to commit but untracked files present (use \"git add\" to track)\n",
            )?;
        } else if data.unborn {
            out.write_all(b"nothing to commit (create/copy files and use \"git add\" to track)\n")?;
        } else {
            out.write_all(b"nothing to commit, working tree clean\n")?;
        }
    }

    Ok(())
}

fn branch_name(head: &gix::Head<'_>) -> String {
    head.referent_name()
        .map(|name| name.shorten().to_str_lossy().into_owned())
        .unwrap_or_else(|| "HEAD".to_string())
}

fn describe_index_change(
    change: &gix::diff::index::Change,
) -> (StagedKind, BString, Option<BString>) {
    use gix::diff::index::ChangeRef;
    match change {
        ChangeRef::Addition { location, .. } => {
            (StagedKind::Added, location.as_ref().to_owned(), None)
        }
        ChangeRef::Deletion { location, .. } => {
            (StagedKind::Deleted, location.as_ref().to_owned(), None)
        }
        ChangeRef::Modification { location, .. } => {
            (StagedKind::Modified, location.as_ref().to_owned(), None)
        }
        ChangeRef::Rewrite {
            location,
            source_location,
            copy,
            ..
        } => (
            if *copy {
                StagedKind::Copied
            } else {
                StagedKind::Renamed
            },
            location.as_ref().to_owned(),
            Some(source_location.as_ref().to_owned()),
        ),
    }
}

fn describe_worktree_summary(
    summary: gix::status::index_worktree::iter::Summary,
) -> Option<WorktreeKind> {
    use gix::status::index_worktree::iter::Summary;
    Some(match summary {
        Summary::Removed => WorktreeKind::Deleted,
        Summary::Added => return None,
        Summary::Modified => WorktreeKind::Modified,
        Summary::TypeChange => WorktreeKind::TypeChanged,
        Summary::Renamed => WorktreeKind::Renamed,
        Summary::Copied => WorktreeKind::Copied,
        Summary::IntentToAdd => WorktreeKind::IntentToAdd,
        Summary::Conflict => WorktreeKind::Conflicted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(repo: &gix::Repository) -> String {
        let mut out = Vec::new();
        write_status(repo, &mut out).expect("status rendering succeeds");
        String::from_utf8(out).expect("status output is UTF-8")
    }

    #[test]
    fn unborn_repository_reports_branch_and_no_commits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = gix::init(dir.path()).expect("init");

        let text = render(&repo);
        assert!(text.contains("On branch "), "{text}");
        assert!(text.contains("No commits yet"), "{text}");
        assert!(text.contains("nothing to commit"), "{text}");
    }

    #[test]
    fn untracked_files_are_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = gix::init(dir.path()).expect("init");
        std::fs::write(dir.path().join("hello.txt"), b"hello").expect("write file");

        let text = render(&repo);
        assert!(text.contains("Untracked files:"), "{text}");
        assert!(text.contains("hello.txt"), "{text}");
    }

    #[test]
    fn detached_head_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let tree = repo.empty_tree().id;
        let signature = gix::actor::SignatureRef {
            name: b"Test Author".as_bstr(),
            email: b"test@example.com".as_bstr(),
            time: "1700000000 +0000",
        };
        let commit = repo
            .new_commit_as(
                signature,
                signature,
                "initial\n",
                tree,
                gix::commit::NO_PARENT_IDS,
            )
            .expect("commit");
        repo.reference(
            "HEAD",
            commit.id,
            gix::refs::transaction::PreviousValue::Any,
            "detach HEAD for test",
        )
        .expect("detach HEAD");

        let text = render(&repo);
        assert!(text.contains("HEAD detached at "), "{text}");
    }

    #[test]
    fn porcelain_quotes_paths_with_spaces() {
        let mut out = Vec::new();
        write_porcelain_path(&mut out, b"space dir/").expect("write path");
        assert_eq!(out, b"\"space dir/\"");
    }
}

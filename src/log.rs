//! `rgit log` - walk commit ancestry from HEAD.
//!
//! This is a pure-Rust implementation built on `gix`; it never shells out to
//! `git`. Each commit is printed on a single compact line:
//!
//! ```text
//! <abbreviated-id> <ISO-8601 date> <author name>: <subject>
//! ```
//!
//! Supports `-n <count>`, `-n<count>`, `--max-count <count>`,
//! `--max-count=<count>` and `--first-parent`.
//!
//! # Limitations
//!
//! - Only `HEAD` is walked; revision arguments, ranges and pathspec filtering
//!   are not implemented yet.
//! - No `--all`, `--reverse`, graph, decoration or custom pretty formats.
//! - The default ordering is gix's breadth-first walk, which matches
//!   `git log` on linear history but may interleave branches differently on
//!   merge-heavy history. Use `--first-parent` for strict first-parent order.

use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit log [-n <count>|--max-count <count>] [--first-parent]";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Options {
    max_count: Option<usize>,
    first_parent: bool,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };

    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let mut stdout = std::io::stdout().lock();
    write_log(&repo, options, &mut stdout)
}

/// Parse command-line arguments; `Ok(None)` means help was requested.
fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(raw) = args.next() {
        let arg = raw.to_string_lossy();
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--first-parent" => options.first_parent = true,
            "-n" | "--max-count" => {
                let value = args
                    .next()
                    .map(|value| value.to_string_lossy().into_owned())
                    .ok_or_else(|| anyhow!("`{arg}` requires a value\n\n{USAGE}"))?;
                options.max_count = Some(parse_count(&value)?);
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--max-count=") {
                    options.max_count = Some(parse_count(value)?);
                } else if let Some(value) = arg.strip_prefix("-n") {
                    options.max_count = Some(parse_count(value)?);
                } else {
                    bail!("unsupported log argument `{arg}`\n\n{USAGE}");
                }
            }
        }
    }
    Ok(Some(options))
}

fn parse_count(value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|_| anyhow!("invalid max-count `{value}`"))
}

/// Write the commit history of `repo`'s HEAD to `out`.
fn write_log(repo: &gix::Repository, options: Options, out: &mut dyn Write) -> Result<()> {
    let head = repo.head().context("failed to read HEAD")?;
    if head.is_unborn() {
        let branch = head
            .referent_name()
            .map(|name| name.shorten().to_str_lossy().into_owned())
            .unwrap_or_else(|| "HEAD".to_string());
        bail!("your current branch '{branch}' does not have any commits yet");
    }
    let head_id = head
        .id()
        .context("HEAD does not point to a commit")?
        .detach();
    drop(head);

    let mut platform = repo.rev_walk([head_id]);
    if options.first_parent {
        platform = platform.first_parent_only();
    }
    let walk = platform.all().context("failed to start commit walk")?;

    for (commit_index, info) in walk
        .take(options.max_count.unwrap_or(usize::MAX))
        .enumerate()
    {
        let info = info.context("failed to walk commit history")?;
        let commit = info.object().context("failed to read commit object")?;
        let author = commit.author().context("failed to parse commit author")?;
        let time = author.time().context("failed to parse commit time")?;
        let message = commit
            .message_raw()
            .context("failed to parse commit message")?;

        if commit_index != 0 {
            writeln!(out)?;
        }
        writeln!(out, "commit {}", info.id())?;
        writeln!(
            out,
            "Author: {} <{}>",
            author.name.to_str_lossy(),
            author.email.to_str_lossy()
        )?;
        writeln!(out, "Date:   {}", format_time(time))?;
        writeln!(out)?;
        for line in message.lines() {
            writeln!(out, "    {}", line.to_str_lossy())?;
        }
    }

    Ok(())
}

fn format_time(time: gix::date::Time) -> String {
    time.format(gix::date::time::format::DEFAULT)
        .unwrap_or_else(|_| time.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix_hash::ObjectId;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn signature() -> gix::actor::SignatureRef<'static> {
        gix::actor::SignatureRef {
            name: b"Test Author".as_bstr(),
            email: b"test@example.com".as_bstr(),
            time: "1700000000 +0000",
        }
    }

    /// Create a commit object and return its id.
    fn commit(repo: &gix::Repository, subject: &str, parents: Vec<ObjectId>) -> ObjectId {
        let tree = repo.empty_tree().id;
        repo.new_commit_as(
            signature(),
            signature(),
            format!("{subject}\n"),
            tree,
            parents,
        )
        .expect("commit")
        .id
    }

    /// Point HEAD directly at `id` (detached), which is enough for walking.
    fn set_head(repo: &gix::Repository, id: ObjectId) {
        repo.reference(
            "HEAD",
            id,
            gix::refs::transaction::PreviousValue::Any,
            "test: move HEAD",
        )
        .expect("update HEAD");
    }

    fn render(repo: &gix::Repository, options: Options) -> String {
        let mut out = Vec::new();
        write_log(repo, options, &mut out).expect("log rendering succeeds");
        String::from_utf8(out).expect("log output is UTF-8")
    }

    #[test]
    fn parses_max_count_forms() {
        assert_eq!(
            parse_args(&args(&["-n", "5"])).unwrap().unwrap().max_count,
            Some(5)
        );
        assert_eq!(
            parse_args(&args(&["-n5"])).unwrap().unwrap().max_count,
            Some(5)
        );
        assert_eq!(
            parse_args(&args(&["--max-count=5"]))
                .unwrap()
                .unwrap()
                .max_count,
            Some(5)
        );
        assert_eq!(
            parse_args(&args(&["--max-count", "5"]))
                .unwrap()
                .unwrap()
                .max_count,
            Some(5)
        );
        assert!(
            parse_args(&args(&["--first-parent"]))
                .unwrap()
                .unwrap()
                .first_parent
        );
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["-n"])).is_err());
        assert!(parse_args(&args(&["-n", "abc"])).is_err());
        assert!(parse_args(&args(&["-h"])).unwrap().is_none());
    }

    #[test]
    fn unborn_head_is_reported_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = gix::init(dir.path()).expect("init");

        let err = write_log(&repo, Options::default(), &mut Vec::new()).expect_err("unborn HEAD");
        assert!(
            err.to_string().contains("does not have any commits yet"),
            "{err}"
        );
    }

    #[test]
    fn walks_newest_first_and_honors_max_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let first = commit(&repo, "first", vec![]);
        let second = commit(&repo, "second", vec![first]);
        let third = commit(&repo, "third", vec![second]);
        set_head(&repo, third);

        let text = render(
            &repo,
            Options {
                max_count: Some(2),
                first_parent: false,
            },
        );
        assert_eq!(text.matches("commit ").count(), 2, "{text}");
        assert!(text.starts_with(&format!("commit {third}\n")), "{text}");
        assert!(text.contains("    third\n"), "{text}");
        assert!(text.contains("    second\n"), "{text}");
        assert!(
            text.contains("Author: Test Author <test@example.com>"),
            "{text}"
        );
        assert!(text.contains("2023 +0000"), "{text}");
    }

    #[test]
    fn first_parent_skips_merged_branch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let root = commit(&repo, "root", vec![]);
        let main = commit(&repo, "main", vec![root]);
        let side = commit(&repo, "side", vec![root]);
        let merge = commit(&repo, "merge", vec![main, side]);
        set_head(&repo, merge);

        let all = render(&repo, Options::default());
        assert!(all.contains("side"), "{all}");

        let first_parent = render(
            &repo,
            Options {
                max_count: None,
                first_parent: true,
            },
        );
        assert!(first_parent.contains("merge"), "{first_parent}");
        assert!(first_parent.contains("main"), "{first_parent}");
        assert!(first_parent.contains("root"), "{first_parent}");
        assert!(!first_parent.contains("side"), "{first_parent}");
    }
}

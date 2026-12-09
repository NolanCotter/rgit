//! `rgit log` - walk commit ancestry from HEAD.
//!
//! This is a pure-Rust implementation built on `gix`; it never shells out to
//! `git`. Its default output follows Git's full commit/author/date/message
//! format, while `--oneline` prints the abbreviated id and subject.
//!
//! Supports `-n <count>`, `-n<count>`, `--max-count <count>`,
//! `--max-count=<count>`, `--first-parent`, `--oneline`, one optional
//! starting revision (defaulting to `HEAD`), the revision ranges
//! `<A>..<B>` and `<A>...<B>` (either end may be omitted and then defaults
//! to `HEAD`), and pathspec filtering after `--`:
//! `rgit log [<revision>|<range>] -- <path>...` only prints commits that
//! touch one of the given files or directory prefixes. Pathspecs are
//! interpreted relative to the subdirectory `rgit` was invoked from, just
//! like the other commands in this crate.
//!
//! # Limitations
//!
//! - Only a single revision or range argument is supported; multiple
//!   positive/negative (`^<rev>`) revision arguments are not.
//! - Pathspecs are plain file paths or directory prefixes: glob and
//!   pathspec-magic forms are rejected instead of being matched.
//! - A merge commit counts as touching a pathspec when its tree differs
//!   from every parent's tree on that pathspec (Git's TREESAME notion for
//!   the commit itself); Git's additional history simplification, which
//!   rewrites parents and prunes side branches, is not reproduced.
//! - No `--all`, `--reverse`, graph, decoration or custom pretty formats.
//! - The default ordering is gix's breadth-first walk, which matches
//!   `git log` on linear history but may interleave branches differently on
//!   merge-heavy history. Use `--first-parent` for strict first-parent order.

use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit log [-n <count>|--max-count <count>] [--first-parent] [--oneline] [<revision>|<A>..<B>|<A>...<B>] [-- <path>...]";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Options {
    max_count: Option<usize>,
    first_parent: bool,
    oneline: bool,
    revision: Option<String>,
    /// Raw pathspecs from after `--`, normalized against the invocation
    /// directory only when the log is written.
    pathspecs: Vec<String>,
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
///
/// Everything after a bare `--` is a pathspec, even if it looks like an
/// option. Before `--`, at most one positional argument (a revision or a
/// revision range) is accepted, as before.
fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut seen_separator = false;
    let mut args = args.iter();
    while let Some(raw) = args.next() {
        let arg = raw.to_string_lossy();
        if seen_separator {
            options.pathspecs.push(arg.into_owned());
            continue;
        }
        match arg.as_ref() {
            "-h" | "--help" => return Ok(None),
            "--" => seen_separator = true,
            "--first-parent" => options.first_parent = true,
            "--oneline" => options.oneline = true,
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
                } else if !arg.starts_with('-') && options.revision.is_none() {
                    options.revision = Some(arg.into_owned());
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

/// A parsed revision argument: either a single revision or a range.
/// An omitted range end is `None` here and resolves to `HEAD`, matching
/// Git's `A..` / `..B` / `A...` / `...B` forms.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RevisionSpec {
    Single(String),
    Range {
        left: Option<String>,
        right: Option<String>,
        symmetric: bool,
    },
}

/// Split a revision argument into a single revision or an `A..B` /
/// `A...B` range. Ref names cannot contain `..`, so the first dot run
/// unambiguously delimits the range; anything beyond one range operator
/// is rejected.
fn parse_revision_spec(spec: &str) -> Result<RevisionSpec> {
    let empty = |phase: &str| -> Option<String> {
        if phase.is_empty() {
            None
        } else {
            Some(phase.to_string())
        }
    };
    if let Some((left, right)) = spec.split_once("...") {
        if (left.is_empty() && right.is_empty()) || right.starts_with('.') || right.contains("..") {
            bail!("invalid revision range '{spec}'");
        }
        return Ok(RevisionSpec::Range {
            left: empty(left),
            right: empty(right),
            symmetric: true,
        });
    }
    if let Some((left, right)) = spec.split_once("..") {
        if (left.is_empty() && right.is_empty()) || right.contains("..") {
            bail!("invalid revision range '{spec}'");
        }
        return Ok(RevisionSpec::Range {
            left: empty(left),
            right: empty(right),
            symmetric: false,
        });
    }
    Ok(RevisionSpec::Single(spec.to_string()))
}

/// Resolve `HEAD`, keeping the friendly unborn-branch error. Used when no
/// revision is given and for omitted range ends.
fn resolve_head(repo: &gix::Repository) -> Result<gix::ObjectId> {
    let head = repo.head().context("failed to read HEAD")?;
    if head.is_unborn() {
        let branch = head
            .referent_name()
            .map(|name| name.shorten().to_str_lossy().into_owned())
            .unwrap_or_else(|| "HEAD".to_string());
        bail!("your current branch '{branch}' does not have any commits yet");
    }
    let id = head
        .id()
        .context("HEAD does not point to a commit")?
        .detach();
    drop(head);
    Ok(id)
}

/// Resolve one range end: an omitted end means `HEAD`.
fn resolve_end(repo: &gix::Repository, end: Option<&str>) -> Result<gix::ObjectId> {
    match end {
        Some(spec) => crate::merge::resolve_commit(repo, spec),
        None => resolve_head(repo),
    }
}

/// Every commit reachable from `tip` (both parents, or only the first
/// parent when `first_parent_only` is set).
fn reachable(
    repo: &gix::Repository,
    tip: gix::ObjectId,
    first_parent_only: bool,
) -> Result<HashSet<gix::ObjectId>> {
    let mut seen = HashSet::new();
    let mut stack = vec![tip];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let commit = repo
            .find_commit(id)
            .with_context(|| format!("failed to read commit {id}"))?;
        for parent in commit.parent_ids() {
            stack.push(parent.detach());
            if first_parent_only {
                break;
            }
        }
    }
    Ok(seen)
}

/// The walk tips for a revision argument plus the set of commits to
/// exclude from the walk:
///
/// * single revision: walk the revision, exclude nothing;
/// * `A..B`: walk `B`, exclude everything reachable from `A`;
/// * `A...B`: walk both ends, exclude everything reachable from both
///   ends (i.e. the ancestors of the merge base(s), included), which
///   leaves Git's symmetric-difference set.
fn walk_tips_and_excluded(
    repo: &gix::Repository,
    revision: Option<&str>,
    first_parent_only: bool,
) -> Result<(Vec<gix::ObjectId>, HashSet<gix::ObjectId>)> {
    let Some(revision) = revision else {
        return Ok((vec![resolve_head(repo)?], HashSet::new()));
    };
    match parse_revision_spec(revision)? {
        RevisionSpec::Single(spec) => {
            let tip = crate::merge::resolve_commit(repo, &spec)?;
            Ok((vec![tip], HashSet::new()))
        }
        RevisionSpec::Range {
            left,
            right,
            symmetric: false,
        } => {
            let left_id = resolve_end(repo, left.as_deref())?;
            let right_id = resolve_end(repo, right.as_deref())?;
            let excluded = reachable(repo, left_id, first_parent_only)?;
            Ok((vec![right_id], excluded))
        }
        RevisionSpec::Range {
            left,
            right,
            symmetric: true,
        } => {
            let left_id = resolve_end(repo, left.as_deref())?;
            let right_id = resolve_end(repo, right.as_deref())?;
            let left_reachable = reachable(repo, left_id, first_parent_only)?;
            let right_reachable = reachable(repo, right_id, first_parent_only)?;
            let excluded: HashSet<gix::ObjectId> = left_reachable
                .intersection(&right_reachable)
                .copied()
                .collect();
            let mut tips = vec![left_id];
            if right_id != left_id {
                tips.push(right_id);
            }
            Ok((tips, excluded))
        }
    }
}

/// Normalize raw pathspecs against the repository-relative `prefix` of
/// the invocation directory (empty at the worktree root, otherwise
/// ending in `/`). `.` and empty components vanish, `..` pops one
/// component and is rejected above the worktree root, and a trailing
/// slash is dropped, so `dir/` and `dir` both become the directory
/// prefix `dir`. Glob and pathspec-magic characters are rejected,
/// matching the documented subset.
fn normalize_pathspecs(raw: &[String], prefix: &[u8]) -> Result<Vec<Vec<u8>>> {
    let base: Vec<Vec<u8>> = prefix
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .map(<[u8]>::to_vec)
        .collect();
    let mut out = Vec::with_capacity(raw.len());
    for original in raw {
        if original.starts_with('/')
            || original.contains('\0')
            || original.chars().any(|c| matches!(c, '*' | '?' | '['))
        {
            bail!("unsupported pathspec '{original}'");
        }
        let mut parts = base.clone();
        for part in original.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        bail!("pathspec '{original}' is outside the repository");
                    }
                }
                _ => parts.push(part.as_bytes().to_vec()),
            }
        }
        let mut joined = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                joined.push(b'/');
            }
            joined.extend_from_slice(part);
        }
        out.push(joined);
    }
    Ok(out)
}

/// True when `path` is exactly `spec` or lives underneath it as a
/// directory prefix. The empty spec (the worktree root) matches every
/// path.
fn pathspec_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && &path[..spec.len()] == spec && path[spec.len()] == b'/')
}

type TreeMap = BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>;

fn tree_map(
    repo: &gix::Repository,
    commit_id: gix::ObjectId,
    cache: &mut HashMap<gix::ObjectId, TreeMap>,
) -> Result<TreeMap> {
    let commit = repo
        .find_commit(commit_id)
        .with_context(|| format!("failed to read commit {commit_id}"))?;
    let tree_id = commit.tree_id()?.detach();
    if let Some(map) = cache.get(&tree_id) {
        return Ok(map.clone());
    }
    let map = crate::merge::tree_map_for_id(repo, tree_id)?;
    cache.insert(tree_id, map.clone());
    Ok(map)
}

/// True when going from `before` to `after` changes at least one path
/// matched by `specs` (added, removed, or repointed).
fn differs_on_pathspecs(before: &TreeMap, after: &TreeMap, specs: &[Vec<u8>]) -> bool {
    let mut paths: HashSet<&[u8]> = HashSet::new();
    paths.extend(before.keys().map(Vec::as_slice));
    paths.extend(after.keys().map(Vec::as_slice));
    paths.into_iter().any(|path| {
        specs.iter().any(|spec| pathspec_matches(path, spec)) && before.get(path) != after.get(path)
    })
}

/// True when `commit_id` touches the pathspecs: its tree differs from
/// its (first) parent's tree on a matched path, with a root commit
/// compared against the empty tree. A merge commit touches the pathspec
/// only when it differs from *every* parent there (Git's TREESAME rule
/// for the commit itself); history simplification is not reproduced, so
/// side-branch commits are still visited.
fn commit_touches_pathspecs(
    repo: &gix::Repository,
    commit_id: gix::ObjectId,
    parents: &[gix::ObjectId],
    specs: &[Vec<u8>],
    cache: &mut HashMap<gix::ObjectId, TreeMap>,
) -> Result<bool> {
    let after = tree_map(repo, commit_id, cache)?;
    if parents.is_empty() {
        return Ok(differs_on_pathspecs(&TreeMap::new(), &after, specs));
    }
    for parent in parents {
        let before = tree_map(repo, *parent, cache)?;
        if !differs_on_pathspecs(&before, &after, specs) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Write the commit history selected by `options` to `out`.
fn write_log(repo: &gix::Repository, options: Options, out: &mut dyn Write) -> Result<()> {
    let (tips, excluded) =
        walk_tips_and_excluded(repo, options.revision.as_deref(), options.first_parent)?;
    let pathspecs = if options.pathspecs.is_empty() {
        Vec::new()
    } else {
        normalize_pathspecs(&options.pathspecs, &crate::index::current_prefix(repo))?
    };

    let mut platform = repo.rev_walk(tips);
    if options.first_parent {
        platform = platform.first_parent_only();
    }
    let walk = platform.all().context("failed to start commit walk")?;

    let limit = options.max_count.unwrap_or(usize::MAX);
    let mut emitted = 0usize;
    let mut tree_cache: HashMap<gix::ObjectId, TreeMap> = HashMap::new();
    for info in walk {
        if emitted >= limit {
            break;
        }
        let info = info.context("failed to walk commit history")?;
        let commit_id = info.id().detach();
        if excluded.contains(&commit_id) {
            continue;
        }
        let commit = info.object().context("failed to read commit object")?;
        let parents: Vec<gix::ObjectId> = commit.parent_ids().map(|id| id.detach()).collect();
        if !pathspecs.is_empty()
            && !commit_touches_pathspecs(repo, commit_id, &parents, &pathspecs, &mut tree_cache)?
        {
            continue;
        }
        let author = commit.author().context("failed to parse commit author")?;
        let time = author.time().context("failed to parse commit time")?;
        let message = commit
            .message_raw()
            .context("failed to parse commit message")?;

        if options.oneline {
            writeln!(
                out,
                "{} {}",
                crate::diff::abbreviate(repo, commit_id),
                crate::merge::subject_of_message(message)
            )?;
            emitted += 1;
            continue;
        }

        if emitted != 0 {
            writeln!(out)?;
        }
        writeln!(out, "commit {}", info.id())?;
        if parents.len() > 1 {
            let shorts: Vec<String> = parents
                .iter()
                .map(|parent| crate::diff::abbreviate(repo, *parent))
                .collect();
            writeln!(out, "Merge: {}", shorts.join(" "))?;
        }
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
        emitted += 1;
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
        let parsed = parse_args(&args(&["--oneline", "HEAD~1"]))
            .unwrap()
            .unwrap();
        assert!(parsed.oneline);
        assert_eq!(parsed.revision.as_deref(), Some("HEAD~1"));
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
                ..Default::default()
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
                ..Default::default()
            },
        );
        assert!(first_parent.contains("merge"), "{first_parent}");
        assert!(first_parent.contains("main"), "{first_parent}");
        assert!(first_parent.contains("root"), "{first_parent}");
        assert!(!first_parent.contains("side"), "{first_parent}");
    }

    #[test]
    fn oneline_prints_abbreviated_id_and_subject() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let first = commit(&repo, "first subject", vec![]);
        let second = commit(&repo, "second subject", vec![first]);
        set_head(&repo, second);

        let text = render(
            &repo,
            Options {
                oneline: true,
                ..Default::default()
            },
        );
        assert_eq!(
            text,
            format!(
                "{} second subject\n{} first subject\n",
                &second.to_string()[..7],
                &first.to_string()[..7]
            )
        );
    }

    #[test]
    fn parses_revision_spec_forms() {
        assert_eq!(
            parse_revision_spec("HEAD~1").unwrap(),
            RevisionSpec::Single("HEAD~1".to_string())
        );
        assert_eq!(
            parse_revision_spec("A..B").unwrap(),
            RevisionSpec::Range {
                left: Some("A".to_string()),
                right: Some("B".to_string()),
                symmetric: false,
            }
        );
        assert_eq!(
            parse_revision_spec("A...B").unwrap(),
            RevisionSpec::Range {
                left: Some("A".to_string()),
                right: Some("B".to_string()),
                symmetric: true,
            }
        );
        assert_eq!(
            parse_revision_spec("A..").unwrap(),
            RevisionSpec::Range {
                left: Some("A".to_string()),
                right: None,
                symmetric: false,
            }
        );
        assert_eq!(
            parse_revision_spec("..B").unwrap(),
            RevisionSpec::Range {
                left: None,
                right: Some("B".to_string()),
                symmetric: false,
            }
        );
        // Bare dot runs have no range end at all; Git does not treat
        // them as ranges either.
        assert!(parse_revision_spec("..").is_err());
        assert!(parse_revision_spec("...").is_err());
        assert!(parse_revision_spec("A..B..C").is_err());
        assert!(parse_revision_spec("A....B").is_err());
        assert!(parse_revision_spec("A...B..C").is_err());
    }

    #[test]
    fn parses_separator_pathspecs() {
        let parsed = parse_args(&args(&["--oneline", "A..B", "--", "f.txt", "dir/"]))
            .unwrap()
            .unwrap();
        assert!(parsed.oneline);
        assert_eq!(parsed.revision.as_deref(), Some("A..B"));
        assert_eq!(parsed.pathspecs, ["f.txt", "dir/"]);

        // Options may come before or after the revision, and pathspecs
        // keep leading dashes after `--`.
        let parsed = parse_args(&args(&["HEAD~1", "-n", "2", "--", "-weird"]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.revision.as_deref(), Some("HEAD~1"));
        assert_eq!(parsed.max_count, Some(2));
        assert_eq!(parsed.pathspecs, ["-weird"]);

        // A bare trailing separator adds no pathspecs.
        let parsed = parse_args(&args(&["--"])).unwrap().unwrap();
        assert!(parsed.pathspecs.is_empty());

        // Only one revision argument is supported.
        assert!(parse_args(&args(&["A", "B"])).is_err());
    }

    #[test]
    fn normalizes_pathspecs_against_prefix() {
        let specs = |raw: &[&str], prefix: &[u8]| {
            normalize_pathspecs(
                &raw.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                prefix,
            )
            .unwrap()
        };
        assert_eq!(specs(&["f.txt"], b""), [b"f.txt".to_vec()]);
        assert_eq!(specs(&["./f.txt"], b""), [b"f.txt".to_vec()]);
        assert_eq!(specs(&["dir/"], b""), [b"dir".to_vec()]);
        assert_eq!(specs(&["."], b""), [Vec::<u8>::new()]);
        assert_eq!(specs(&["b.txt"], b"dir/"), [b"dir/b.txt".to_vec()]);
        assert_eq!(specs(&["."], b"dir/"), [b"dir".to_vec()]);
        assert_eq!(specs(&["../f.txt"], b"dir/"), [b"f.txt".to_vec()]);
        assert!(normalize_pathspecs(&["../f.txt".to_string()], b"").is_err());
        assert!(normalize_pathspecs(&["/abs".to_string()], b"").is_err());
        assert!(normalize_pathspecs(&["*.txt".to_string()], b"").is_err());
    }

    #[test]
    fn pathspec_matching_uses_directory_prefixes() {
        assert!(pathspec_matches(b"dir/b.txt", b"dir"));
        assert!(pathspec_matches(b"dir", b"dir"));
        assert!(pathspec_matches(b"anything/at/all", b""));
        assert!(!pathspec_matches(b"dir2/b.txt", b"dir"));
        assert!(!pathspec_matches(b"dir", b"dir/b.txt"));
    }

    #[test]
    fn differs_on_pathspecs_detects_changes() {
        let one = ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
        let two = ObjectId::from_hex(b"2222222222222222222222222222222222222222").unwrap();
        let mode = gix::index::entry::Mode::FILE;
        let before: TreeMap = [(b"a.txt".to_vec(), (one, mode))].into_iter().collect();
        let after: TreeMap = [
            (b"a.txt".to_vec(), (two, mode)),
            (b"dir/b.txt".to_vec(), (one, mode)),
        ]
        .into_iter()
        .collect();
        assert!(differs_on_pathspecs(&before, &after, &[b"a.txt".to_vec()]));
        assert!(differs_on_pathspecs(&before, &after, &[b"dir".to_vec()]));
        assert!(!differs_on_pathspecs(&before, &after, &[b"other".to_vec()]));
        assert!(!differs_on_pathspecs(&after, &after, &[b"a.txt".to_vec()]));
        assert!(differs_on_pathspecs(
            &after,
            &TreeMap::new(),
            &[b"dir".to_vec()]
        ));
    }

    #[test]
    fn two_dot_and_missing_end_ranges() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let first = commit(&repo, "first", vec![]);
        let second = commit(&repo, "second", vec![first]);
        let third = commit(&repo, "third", vec![second]);
        set_head(&repo, third);

        let render_range = |revision: String| {
            render(
                &repo,
                Options {
                    oneline: true,
                    revision: Some(revision),
                    ..Default::default()
                },
            )
        };
        let subjects = |text: &str| -> Vec<String> {
            text.lines()
                .map(|line| line.split(' ').nth(1).unwrap_or("").to_string())
                .collect()
        };

        assert_eq!(
            subjects(&render_range(format!("{first}..{third}"))),
            ["third", "second"]
        );
        assert_eq!(subjects(&render_range(format!("{second}.."))), ["third"]);
        assert_eq!(
            subjects(&render_range(format!("..{second}"))),
            Vec::<String>::new()
        );
        // A pathspec on empty-tree commits matches nothing, so the
        // range collapses to empty output rather than failing.
        let text = render(
            &repo,
            Options {
                oneline: true,
                revision: Some(format!("{first}..{third}")),
                pathspecs: vec!["f.txt".to_string()],
                ..Default::default()
            },
        );
        assert_eq!(text, "");
    }

    #[test]
    fn three_dot_range_is_symmetric_difference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut repo = gix::init(dir.path()).expect("init");
        repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
        let root = commit(&repo, "root", vec![]);
        let main = commit(&repo, "main", vec![root]);
        let side = commit(&repo, "side", vec![root]);
        set_head(&repo, main);

        let render_range = |revision: String| {
            render(
                &repo,
                Options {
                    oneline: true,
                    revision: Some(revision),
                    ..Default::default()
                },
            )
        };
        let lines = render_range(format!("{main}...{side}"));
        assert!(lines.contains("main"), "{lines}");
        assert!(lines.contains("side"), "{lines}");
        assert!(!lines.contains("root"), "{lines}");
        assert_eq!(lines.lines().count(), 2, "{lines}");

        // Same range with the ends swapped yields the same two commits.
        let swapped = render_range(format!("{side}...{main}"));
        let mut a: Vec<&str> = lines.lines().collect();
        let mut b: Vec<&str> = swapped.lines().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);

        // Two-dot keeps only the right-hand side of the divergence.
        let two_dot = render_range(format!("{main}..{side}"));
        assert!(two_dot.contains("side"), "{two_dot}");
        assert!(!two_dot.contains("main"), "{two_dot}");
        assert!(!two_dot.contains("root"), "{two_dot}");
    }
}

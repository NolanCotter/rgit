//! `rgit tag` - list, create, and delete tags.
//!
//! Supports listing (`-l` with an optional glob pattern, `-n[<lines>]`
//! annotation display, `--points-at <rev>`), lightweight creation, annotated
//! creation (`-a -m <message>`), forceful recreation (`-f`), and deletion
//! (`-d`). Signing (`-s`/`-u`) and verification (`-v`) are not implemented.

use anyhow::{Context, Result, anyhow, bail};
use bstr::ByteSlice;
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit tag [-l] [-n[<num>]] [--points-at <rev>] [--contains [<rev>]] [--no-contains [<rev>]] [<pattern>]\n       rgit tag [-a] [-m <message>] [-f] <name> [<rev>]\n       rgit tag -d <name>...";

struct Options {
    list: bool,
    delete: bool,
    annotate: bool,
    force: bool,
    message: Option<String>,
    annotation_lines: Option<usize>,
    points_at: Option<String>,
    contains: Vec<(String, bool)>,
    operands: Vec<String>,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    if options.delete {
        return delete_tags(&repo, &options.operands);
    }
    if options.list || (options.operands.is_empty() && options.message.is_none()) {
        return list_tags(&repo, &options);
    }
    create_tag(&repo, &options)
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        list: false,
        delete: false,
        annotate: false,
        force: false,
        message: None,
        annotation_lines: None,
        points_at: None,
        contains: Vec::new(),
        operands: Vec::new(),
    };
    let mut iter = args.iter().peekable();
    let mut parse_options = true;
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "-l" | "--list" => options.list = true,
                "-d" | "--delete" => options.delete = true,
                "-a" | "--annotate" => options.annotate = true,
                "-f" | "--force" => options.force = true,
                "-m" | "--message" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `-m` requires a message"))?;
                    options.message = Some(value.to_string_lossy().into_owned());
                    options.annotate = true;
                }
                "--points-at" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow!("option `--points-at` requires a revision"))?;
                    options.points_at = Some(value.to_string_lossy().into_owned());
                }
                "--contains" | "--no-contains" => {
                    let invert = arg == "--no-contains";
                    let commit = match iter.peek().map(|value| value.to_string_lossy().into_owned()) {
                        Some(value) if !value.starts_with('-') => {
                            iter.next();
                            value
                        }
                        _ => "HEAD".to_owned(),
                    };
                    options.contains.push((commit, invert));
                    options.list = true;
                }
                "--" => parse_options = false,
                _ => {
                    if let Some(rest) = arg.strip_prefix("--contains=") {
                        options.contains.push((if rest.is_empty() { "HEAD".to_owned() } else { rest.to_owned() }, false));
                        options.list = true;
                        continue;
                    }
                    if let Some(rest) = arg.strip_prefix("--no-contains=") {
                        options.contains.push((if rest.is_empty() { "HEAD".to_owned() } else { rest.to_owned() }, true));
                        options.list = true;
                        continue;
                    }
                    if let Some(rest) = arg.strip_prefix("--message=") {
                        options.message = Some(rest.to_owned());
                        options.annotate = true;
                        continue;
                    }
                    if let Some(rest) = arg.strip_prefix("-n") {
                        options.annotation_lines = Some(if rest.is_empty() {
                            1
                        } else {
                            rest.parse::<usize>()
                                .map_err(|_| anyhow!("invalid `-n` count `{rest}`"))?
                        });
                        continue;
                    }
                    if let Some(rest) = arg.strip_prefix("-m") {
                        options.message = Some(rest.to_owned());
                        options.annotate = true;
                        continue;
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported tag argument `{arg}`\n\n{USAGE}");
                    }
                    options.operands.push(arg.into_owned());
                }
            }
        } else {
            options.operands.push(arg.into_owned());
        }
    }
    if options.annotate && options.message.is_none() {
        bail!("annotated tag requires a message with `-m` (editor not supported)");
    }
    if options.delete && options.operands.is_empty() {
        bail!("tag `-d` requires at least one tag name");
    }
    if !options.list && !options.delete && options.operands.len() > 2 {
        bail!("too many arguments for `tag`");
    }
    if options.list && options.operands.len() > 1 {
        bail!("too many arguments for `tag -l`");
    }
    Ok(Some(options))
}

struct TagInfo {
    name: String,
    oid: gix::ObjectId,
}

fn collect_tags(repo: &gix::Repository) -> Result<Vec<TagInfo>> {
    let refs = repo.references()?;
    let mut tags = Vec::new();
    let mut iter = refs.all()?;
    for item in &mut iter {
        let reference = item.context("failed to read a reference")?;
        let full = reference.name();
        if !full.as_bstr().starts_with(b"refs/tags/") {
            continue;
        }
        let name = full.shorten().to_str_lossy().into_owned();
        let oid = reference.id().detach();
        tags.push(TagInfo { name, oid });
    }
    tags.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tags)
}

fn list_tags(repo: &gix::Repository, options: &Options) -> Result<()> {
    let points_at_commit = match &options.points_at {
        Some(spec) => Some(resolve_commit(repo, spec)?),
        None => None,
    };
    let pattern = options.operands.first();
    let mut contains_filters = Vec::new();
    for (spec, invert) in &options.contains {
        contains_filters.push((resolve_commit(repo, spec)?, *invert));
    }
    let mut tags: Vec<TagInfo> = collect_tags(repo)?
        .into_iter()
        .filter(|t| pattern.is_none_or(|p| glob_match(p.as_bytes(), t.name.as_bytes())))
        .filter(|t| {
            points_at_commit.is_none_or(|commit| tag_points_at(repo, t.oid, commit))
        })
        .collect();
    if !contains_filters.is_empty() {
        let mut kept = Vec::new();
        for tag in tags {
            if tag_contains_filters_match(repo, &contains_filters, tag.oid)? {
                kept.push(tag);
            }
        }
        tags = kept;
    }
    tags.sort_by(|a, b| a.name.cmp(&b.name));

    let mut stdout = std::io::stdout().lock();
    match options.annotation_lines {
        None => {
            for tag in &tags {
                writeln!(stdout, "{}", tag.name)?;
            }
        }
        Some(lines) => {
            for tag in &tags {
                let annotation = tag_annotation(repo, tag.oid, lines);
                if annotation.is_empty() {
                    writeln!(stdout, "{}", tag.name)?;
                } else {
                    // Git pads the name to at least 16 columns (names longer
                    // than that get a single trailing space).
                    let spaces = if tag.name.len() < 16 {
                        " ".repeat(16 - tag.name.len())
                    } else {
                        " ".to_owned()
                    };
                    writeln!(stdout, "{}{}{}", tag.name, spaces, annotation)?;
                }
            }
        }
    }
    Ok(())
}

fn tag_contains_filters_match(
    repo: &gix::Repository,
    filters: &[(gix::ObjectId, bool)],
    tag_oid: gix::ObjectId,
) -> Result<bool> {
    let object = repo.find_object(tag_oid)?;
    let target = object
        .peel_to_commit()
        .with_context(|| format!("tag object {tag_oid} does not peel to a commit"))?;
    for (filter_commit, invert) in filters {
        let contains = commit_is_ancestor(repo, *filter_commit, target.id)?;
        if contains == *invert {
            return Ok(false);
        }
    }
    Ok(true)
}

fn commit_is_ancestor(repo: &gix::Repository, ancestor: gix::ObjectId, descendant: gix::ObjectId) -> Result<bool> {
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

fn tag_points_at(repo: &gix::Repository, tag_oid: gix::ObjectId, commit: gix::ObjectId) -> bool {
    let Ok(object) = repo.find_object(tag_oid) else {
        return false;
    };
    match object.kind {
        gix::object::Kind::Tag => object
            .peel_to_commit()
            .map(|c| c.id == commit)
            .unwrap_or(false),
        _ => tag_oid == commit,
    }
}

fn tag_annotation(repo: &gix::Repository, tag_oid: gix::ObjectId, max_lines: usize) -> String {
    let Ok(object) = repo.find_object(tag_oid) else {
        return String::new();
    };
    // Annotated tags show their message; lightweight tags show the target
    // commit's message. Continuation lines are indented by four spaces.
    let message: String = if object.kind == gix::object::Kind::Tag {
        let text = String::from_utf8_lossy(&object.data).into_owned();
        text.split_once("\n\n").map(|x| x.1).unwrap_or("").to_owned()
    } else if let Ok(commit) = object.peel_to_commit() {
        match commit.message_raw() {
            Ok(m) => m.to_str_lossy().into_owned(),
            Err(_) => String::new(),
        }
    } else {
        return String::new();
    };
    let trimmed = message.trim_end_matches('\n');
    trimmed
        .lines()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n    ")
}

fn glob_match(pattern: &[u8], value: &[u8]) -> bool {
    if pattern.is_empty() {
        return true;
    }
    let Some(star) = pattern.iter().position(|b| *b == b'*') else {
        return pattern == value;
    };
    let (head, rest) = (&pattern[..star], &pattern[star + 1..]);
    if value.len() < head.len() || &value[..head.len()] != head {
        return false;
    }
    if rest.is_empty() {
        return true;
    }
    (head.len()..=value.len()).any(|split| glob_match(rest, &value[split..]))
}

fn resolve_commit(repo: &gix::Repository, spec: &str) -> Result<gix::ObjectId> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("unknown revision '{spec}'"))?;
    let object = repo.find_object(id)?;
    let commit = object
        .peel_to_commit()
        .with_context(|| format!("revision '{spec}' is not a commit"))?;
    Ok(commit.id)
}

fn create_tag(repo: &gix::Repository, options: &Options) -> Result<()> {
    let name = options
        .operands
        .first()
        .ok_or_else(|| anyhow!("{USAGE}"))?;
    crate::branch::validate_branch_name(name)?;
    let spec = options.operands.get(1).map(String::as_str).unwrap_or("HEAD");
    let target_id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("unknown revision '{spec}'"))?;
    let full = format!("refs/tags/{name}");
    if repo.find_reference(full.as_str()).is_ok() && !options.force {
        bail!("tag '{name}' already exists");
    }

    let ref_oid = if options.annotate {
        let object = repo.find_object(target_id)?;
        let message = options.message.clone().unwrap_or_default();
        let tagger = match repo.committer() {
            Some(Ok(sig)) => {
                let time = sig.time().context("invalid committer time")?;
                Some(gix::actor::Signature {
                    name: sig.name.to_owned(),
                    email: sig.email.to_owned(),
                    time,
                })
            }
            _ => None,
        };
        let tag = gix_object::Tag {
            target: target_id,
            target_kind: object.kind,
            name: name.as_bytes().into(),
            tagger,
            message: message.into_bytes().into(),
            signature: None,
        };
        repo.write_object(tag).context("failed to write tag object")?.detach()
    } else {
        target_id
    };

    let previous = if options.force {
        gix::refs::transaction::PreviousValue::Any
    } else {
        gix::refs::transaction::PreviousValue::MustNotExist
    };
    repo.reference(full.as_str(), ref_oid, previous, "")
        .map_err(|_| anyhow!("tag '{name}' already exists"))?;
    Ok(())
}

fn delete_tags(repo: &gix::Repository, names: &[String]) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    for name in names {
        crate::branch::validate_branch_name(name)?;
        let full = format!("refs/tags/{name}");
        let existing = repo.find_reference(full.as_str()).ok();
        let Some(reference) = existing else {
            bail!("tag '{name}' not found");
        };
        let oid = reference.id().detach();
        delete_reference(repo, &full)?;
        writeln!(stdout, "Deleted tag '{name}' (was {})", crate::diff::abbreviate(repo, oid))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_tag_forms() {
        let opts = parse_args(&args(&[])).unwrap().expect("opts");
        assert!(opts.operands.is_empty());

        let opts = parse_args(&args(&["-l", "v*"])).unwrap().expect("opts");
        assert!(opts.list);
        assert_eq!(opts.operands, ["v*"]);

        let opts = parse_args(&args(&["-a", "-m", "msg", "v1"])).unwrap().expect("opts");
        assert!(opts.annotate);
        assert_eq!(opts.message.as_deref(), Some("msg"));

        let opts = parse_args(&args(&["-n3", "-l"])).unwrap().expect("opts");
        assert_eq!(opts.annotation_lines, Some(3));

        let opts = parse_args(&args(&["-d", "v1", "v2"])).unwrap().expect("opts");
        assert!(opts.delete);
        assert_eq!(opts.operands.len(), 2);

        assert!(parse_args(&args(&["-d"])).is_err());
        assert!(parse_args(&args(&["-a", "v1"])).is_err());
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn glob_matches_prefixes() {
        assert!(glob_match(b"v*", b"v1.2"));
        assert!(glob_match(b"v1.*", b"v1.2"));
        assert!(glob_match(b"release-*", b"release-2024"));
        assert!(!glob_match(b"v*", b"other"));
        assert!(glob_match(b"exact", b"exact"));
        assert!(!glob_match(b"exact", b"exactly"));
    }
}

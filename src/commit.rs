//! Fast `rgit commit` implementation.
//!
//! This module owns argument parsing and the commit itself. Index access and
//! tree writing are delegated to the contracts implemented by the parallel
//! `index` and `tree` modules:
//!
//! - `crate::index::open_or_empty(repo) -> gix::index::File`
//! - `crate::tree::write_tree_from_index(repo, index) -> gix::ObjectId`
//!
//! No objects are written by shelling out to `git`; the commit object and the
//! reference update are performed by `gix` (`Repository::commit`).

use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsString;

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    messages: Vec<String>,
    allow_empty: bool,
    no_verify: bool,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(args) = parse_args(args)? else {
        println!("{}", usage());
        return Ok(());
    };

    let mut message = build_message(&args.messages)?;

    let repo = discover_repository()?;
    if repo.workdir().is_none() {
        bail!("this operation must be run in a work tree");
    }
    crate::repo_safety::ensure_supported_repository(&repo)?;

    // `pre-commit` runs before the index is read so hooks that update the
    // index affect this commit. `--no-verify` bypasses this hook.
    if !args.no_verify {
        crate::hooks::run(&repo, "pre-commit", &[])?;
    }

    // Load the index through the shared contract. Tree writing reuses any
    // still-valid cache-tree data; the refreshed cache is written back before
    // the commit object and reference update below.
    let mut index = crate::index::open_or_empty(&repo)?;
    crate::repo_safety::ensure_supported_index(&index)?;
    let written_tree = crate::tree::write_tree_from_index_with_cache(&repo, &index)?;
    let tree_id = written_tree.id;

    // The first (and only) parent is the peeled HEAD commit when HEAD is
    // born. On an unborn HEAD there is no parent; that is a root commit.
    let head = repo.head()?;
    let is_unborn = head.is_unborn();
    let parents: Vec<gix::ObjectId> = if is_unborn {
        Vec::new()
    } else {
        vec![repo.head_id()?.detach()]
    };
    let is_root_commit = parents.is_empty();

    // Refuse a no-op commit (`HEAD` already points at the tree we would
    // commit) unless the user explicitly asked for an empty commit. For an
    // unborn HEAD, `head_tree_id_or_empty` yields the empty tree, so an
    // initial commit with nothing staged is refused the same way.
    let head_tree_id: gix::ObjectId = repo.head_tree_id_or_empty()?.detach();
    if !args.allow_empty && tree_id == head_tree_id {
        bail!(
            "nothing to commit, tree is unchanged \
             (pass --allow-empty to create an empty commit)"
        );
    }

    // Persist the refreshed cache-tree before the commit object/reference is
    // created. The cache describes the index independently of whether HEAD
    // later moves, and installing it here prevents an index-lock failure from
    // being reported only after a commit has already been created.
    crate::index::write_index_with_tree(&mut index, &written_tree.cache_tree)?;

    // Prepare the commit-message file and run the message hooks. Even with
    // `--no-verify`, Git still runs `prepare-commit-msg`; the flag only skips
    // `pre-commit` and `commit-msg`.
    let message_file = repo.path().join("COMMIT_EDITMSG");
    std::fs::write(&message_file, message.as_bytes())
        .with_context(|| format!("failed to write {}", message_file.display()))?;
    let message_file_arg = crate::hooks::hook_arg_path(&message_file, &repo);
    crate::hooks::run(
        &repo,
        "prepare-commit-msg",
        &[message_file_arg.clone(), OsString::from("message")],
    )?;
    message = read_hook_edited_message(&message_file)?;
    if !args.no_verify {
        crate::hooks::run(&repo, "commit-msg", &[message_file_arg])?;
        message = read_hook_edited_message(&message_file)?;
    }

    // Capture the display branch before the commit moves HEAD. Display-only
    // failures must not turn a successful commit into a reported failure, so
    // this falls back to a generic label instead of propagating errors.
    let branch = display_head_name(&repo);

    // `Repository::commit` resolves author/committer from the normal git
    // configuration (including `GIT_AUTHOR_*`/`GIT_COMMITTER_*` environment
    // via identity permissions), writes the commit object, and updates the
    // reference `HEAD` points to (or HEAD itself when detached), provided
    // the first parent still matches the current reference target.
    let commit_id = repo.commit("HEAD", message.as_str(), tree_id, parents)?;

    // `post-commit` cannot affect the commit and its failure is ignored by
    // Git. Still execute it as an arbitrary user program and surface a warning
    // if it could not be run successfully.
    if let Err(err) = crate::hooks::run(&repo, "post-commit", &[]) {
        eprintln!("rgit: warning: post-commit hook failed: {err:#}");
    }

    // Concise git-like summary: `[branch <id>] <subject>`. The full id is
    // printed (not an abbreviation) so callers can consume it verbatim.
    let subject = subject_line(&message);
    if is_root_commit {
        println!("[{branch} (root-commit) {commit_id}] {subject}");
    } else {
        println!("[{branch} {commit_id}] {subject}");
    }
    Ok(())
}

fn read_hook_edited_message(path: &std::path::Path) -> Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    String::from_utf8(bytes)
        .map_err(|_| anyhow!("commit message hook produced non-UTF-8 message data"))
}

/// Discover the repository for the current directory.
///
/// Discovery honours `GIT_DIR` and friends (like git itself, and like a
/// caller running from a hook would expect) and enables reading the git
/// installation's own configuration (`permissions.config.git_binary`), which
/// is off by default in gix but needed for a full normal configuration view
/// (e.g. identity configured only in the installation config).
fn discover_repository() -> Result<gix::Repository> {
    let mut options = gix::open::Options::default();
    options.permissions.config.git_binary = true;
    Ok(gix::discover_with_environment_overrides_opts(
        ".",
        gix::discover::upwards::Options::default(),
        options,
    )?)
}

fn display_head_name(repo: &gix::Repository) -> String {
    match repo.head_name() {
        Ok(Some(name)) => {
            let short = name.shorten().to_string();
            if short.is_empty() {
                "HEAD".to_owned()
            } else {
                short
            }
        }
        Ok(None) => "detached HEAD".to_owned(),
        Err(_) => "HEAD".to_owned(),
    }
}

fn subject_line(message: &str) -> &str {
    message.lines().next().unwrap_or("")
}

/// Join repeated `-m`/`--message` values with a blank line between
/// paragraphs, as git does, and ensure a single trailing newline.
fn build_message(messages: &[String]) -> Result<String> {
    if messages.is_empty() {
        bail!(
            "no commit message given: pass -m <message> \
             (opening an editor is not supported yet)\n\n{}",
            usage()
        );
    }
    let joined = messages.join("\n\n");
    if joined.trim().is_empty() {
        bail!("empty commit message: pass a non-empty -m <message>");
    }
    let mut message = joined;
    if !message.ends_with('\n') {
        message.push('\n');
    }
    Ok(message)
}

/// Parse commit arguments.
///
/// Returns `Ok(None)` when help was requested. Supported forms:
///
/// - `-m <msg>`, `-m<msg>`, `--message <msg>`, `--message=<msg>` (repeatable)
/// - `--allow-empty`
/// - `-n` / `--no-verify` (accepted, currently a no-op), `--verify`
/// - `-h` / `--help`
///
/// Short flags may be clustered up to `-m`, e.g. `-nm <msg>`.
fn parse_args(args: Vec<OsString>) -> Result<Option<Args>> {
    let mut parsed = Args::default();
    let mut iter = args.into_iter();

    while let Some(raw) = iter.next() {
        let arg = raw_to_string(raw)?;

        if arg == "-h" || arg == "--help" {
            return Ok(None);
        } else if arg == "-m" || arg == "--message" {
            let Some(value) = iter.next() else {
                bail!("option `{arg}` requires a value\n\n{}", usage());
            };
            parsed.messages.push(raw_to_string(value)?);
        } else if let Some(value) = arg.strip_prefix("--message=") {
            parsed.messages.push(value.to_owned());
        } else if arg == "--allow-empty" {
            parsed.allow_empty = true;
        } else if arg == "--no-verify" {
            parsed.no_verify = true;
        } else if arg == "--verify" {
            parsed.no_verify = false;
        } else if arg == "--" {
            bail!(
                "unexpected argument `--`: committing specific paths is not supported\n\n{}",
                usage()
            );
        } else if arg.starts_with("--") {
            bail!("unknown option `{arg}`\n\n{}", usage());
        } else if arg.starts_with('-') && arg.len() > 1 {
            // Short-option cluster, e.g. `-n`, `-mfoo`, `-nm foo`.
            let cluster = &arg[1..];
            let mut offset = 0;
            while offset < cluster.len() {
                let ch = cluster[offset..]
                    .chars()
                    .next()
                    .expect("offset is inside the cluster");
                match ch {
                    'h' => return Ok(None),
                    'n' => {
                        parsed.no_verify = true;
                        offset += ch.len_utf8();
                    }
                    'm' => {
                        let attached = &cluster[offset + ch.len_utf8()..];
                        if !attached.is_empty() {
                            parsed.messages.push(attached.to_owned());
                        } else {
                            let Some(value) = iter.next() else {
                                bail!("option `-m` requires a value\n\n{}", usage());
                            };
                            parsed.messages.push(raw_to_string(value)?);
                        }
                        // A `-m` value consumes the rest of the cluster.
                        offset = cluster.len();
                    }
                    _ => bail!("unknown option `-{ch}`\n\n{}", usage()),
                }
            }
        } else {
            bail!(
                "unexpected argument `{arg}`: committing specific paths is not supported; \
                 stage changes first, then commit without paths\n\n{}",
                usage()
            );
        }
    }

    Ok(Some(parsed))
}

fn raw_to_string(value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|_| anyhow!("argument is not valid UTF-8"))
}

fn usage() -> &'static str {
    "usage: rgit commit [-m <message>] [--allow-empty] [--no-verify]\n\
     \n\
     Options:\n\
     \x20 -m, --message <message>   Commit message; may be repeated, \
     paragraphs are joined with a blank line\n\
     \x20     --allow-empty         Create a commit even if the tree is unchanged\n\
     \x20 -n, --no-verify           Accepted for compatibility; bypasses pre-commit and commit-msg hooks\n\
     \x20 -h, --help                Show this help"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Args>> {
        parse_args(args.iter().map(OsString::from).collect())
    }

    fn parse_ok(args: &[&str]) -> Args {
        parse(args).expect("parsing succeeds").expect("not help")
    }

    #[test]
    fn repeated_messages_are_joined_with_a_blank_line() {
        let args = parse_ok(&["-m", "subject", "-m", "body"]);
        assert_eq!(build_message(&args.messages).unwrap(), "subject\n\nbody\n");
    }

    #[test]
    fn message_accepts_all_common_forms() {
        for argv in [
            vec!["-m", "subject"],
            vec!["-msubject"],
            vec!["--message", "subject"],
            vec!["--message=subject"],
        ] {
            let args = parse_ok(&argv);
            assert_eq!(args.messages, vec!["subject".to_owned()], "argv: {argv:?}");
            assert_eq!(build_message(&args.messages).unwrap(), "subject\n");
        }
    }

    #[test]
    fn allow_empty_and_no_verify_flags() {
        let args = parse_ok(&["--allow-empty", "--no-verify", "-m", "x"]);
        assert!(args.allow_empty);
        assert!(args.no_verify);

        let args = parse_ok(&["-n", "-m", "x"]);
        assert!(args.no_verify);
        assert!(!args.allow_empty);
    }

    #[test]
    fn short_cluster_nm_takes_next_value_as_message() {
        let args = parse_ok(&["-nm", "x"]);
        assert!(args.no_verify);
        assert_eq!(args.messages, vec!["x".to_owned()]);
    }

    #[test]
    fn help_returns_none() {
        assert_eq!(parse(&["--help"]).unwrap(), None);
        assert_eq!(parse(&["-h"]).unwrap(), None);
    }

    #[test]
    fn missing_message_value_is_an_error() {
        assert!(parse(&["-m"]).is_err());
        assert!(parse(&["--message"]).is_err());
        assert!(parse(&["-nm"]).is_err());
    }

    #[test]
    fn missing_or_empty_message_is_an_error() {
        let args = parse_ok(&[]);
        assert!(build_message(&args.messages).is_err());

        let args = parse_ok(&["-m", "  "]);
        assert!(build_message(&args.messages).is_err());

        let args = parse_ok(&["--message="]);
        assert!(build_message(&args.messages).is_err());
    }

    #[test]
    fn unknown_option_and_positional_are_errors() {
        assert!(parse(&["--amend"]).is_err());
        assert!(parse(&["-a"]).is_err());
        assert!(parse(&["-m", "x", "some/path"]).is_err());
        assert!(parse(&["--", "some/path"]).is_err());
    }

    #[test]
    fn subject_line_is_first_line() {
        assert_eq!(subject_line("subject\n\nbody\n"), "subject");
        assert_eq!(subject_line("subject\n"), "subject");
        assert_eq!(subject_line(""), "");
    }

    #[test]
    fn trailing_newline_is_not_doubled() {
        let args = parse_ok(&["-m", "subject\n"]);
        assert_eq!(build_message(&args.messages).unwrap(), "subject\n");
    }
}

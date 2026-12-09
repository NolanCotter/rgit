//! Fast `rgit commit` implementation.
//!
//! This module owns argument parsing and the commit itself. Index access and
//! tree writing are delegated to the contracts implemented by the parallel
//! `index` and `tree` modules:
//!
//! - `crate::index::open_or_empty(repo) -> gix::index::File`
//! - `crate::tree::write_tree_from_index(repo, index) -> gix::ObjectId`
//!
//! No objects are written by shelling out to `git`; commit objects and
//! reference updates are performed through `gix`.

use anyhow::{Context, Result, anyhow, bail};
use bstr::{BString, ByteSlice};
use std::ffi::OsString;

#[derive(Debug, Default, PartialEq, Eq)]
struct Args {
    messages: Vec<String>,
    allow_empty: bool,
    all: bool,
    no_verify: bool,
    amend: bool,
    no_edit: bool,
    author: Option<String>,
    date: Option<String>,
    signoff: bool,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(args) = parse_args(args)? else {
        println!("{}", usage());
        return Ok(());
    };

    let repo = discover_repository()?;
    if repo.workdir().is_none() {
        bail!("this operation must be run in a work tree");
    }
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let head = repo.head()?;
    let is_unborn = head.is_unborn();
    if args.amend && is_unborn {
        bail!("You have nothing to amend.");
    }
    if args.amend && repo.path().join("MERGE_HEAD").exists() {
        bail!("You are in the middle of a merge -- cannot amend.");
    }
    let amended_commit = if args.amend {
        Some(crate::merge::commit_info(&repo, repo.head_id()?.detach())?)
    } else {
        None
    };
    let author_override = commit_author(&repo, amended_commit.as_ref(), &args)?;

    let merge_msg = repo.path().join("MERGE_MSG");
    let mut message = if !args.messages.is_empty() {
        build_message(&args.messages)?
    } else if let Some(commit) = &amended_commit {
        String::from_utf8(commit.message.clone()).context("amended commit message is not UTF-8")?
    } else if merge_msg.exists() {
        std::fs::read_to_string(&merge_msg).context("failed to read MERGE_MSG")?
    } else {
        build_message(&args.messages)?
    };

    if args.signoff {
        append_signoff(&repo, &mut message)?;
    }

    // `-a`/`--all` is Git's tracked-file update pass: refresh content and
    // stage deletions for paths already present in the index, without
    // adding untracked files. Reuse the `add --update` implementation so
    // filtering, executable bits, symlinks, and deletion handling match
    // the standalone update path. This happens before hooks so hooks see
    // the index that will be committed.
    if args.all {
        crate::add::run(vec![OsString::from("--update")])?;
    }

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
    let mut parents: Vec<gix::ObjectId> = if let Some(commit) = &amended_commit {
        commit.parents.clone()
    } else if is_unborn {
        Vec::new()
    } else {
        vec![repo.head_id()?.detach()]
    };
    let merging = repo.path().join("MERGE_HEAD").exists();
    if merging {
        let merge_heads = std::fs::read_to_string(repo.path().join("MERGE_HEAD"))
            .context("failed to read MERGE_HEAD")?;
        for line in merge_heads.lines().filter(|line| !line.trim().is_empty()) {
            parents.push(
                gix::ObjectId::from_hex(line.trim().as_bytes())
                    .context("invalid object id in MERGE_HEAD")?,
            );
        }
    }
    let is_root_commit = parents.is_empty();

    // Refuse a no-op commit (`HEAD` already points at the tree we would
    // commit) unless the user explicitly asked for an empty commit. For an
    // unborn HEAD, `head_tree_id_or_empty` yields the empty tree, so an
    // initial commit with nothing staged is refused the same way.
    let head_tree_id: gix::ObjectId = repo.head_tree_id_or_empty()?.detach();
    if !args.allow_empty && !args.amend && !merging && tree_id == head_tree_id {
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
    let commit_id = if let Some(commit) = amended_commit {
        let author = author_override
            .as_ref()
            .expect("amend always resolves an author");
        let id = crate::merge::create_pick_commit(
            &repo,
            author,
            message.as_bytes(),
            commit.encoding.as_deref(),
            tree_id,
            &parents,
        )?;
        crate::merge::move_head(
            &repo,
            id,
            &format!("commit (amend): {}", subject_line(&message)),
        )?;
        id
    } else if let Some(author) = author_override {
        let id = crate::merge::create_pick_commit(
            &repo,
            &author,
            message.as_bytes(),
            None,
            tree_id,
            &parents,
        )?;
        let subject = subject_line(&message);
        let kind = if merging {
            "commit (merge)"
        } else if is_root_commit {
            "commit (initial)"
        } else {
            "commit"
        };
        crate::merge::move_head(&repo, id, &format!("{kind}: {subject}"))?;
        id
    } else {
        repo.commit("HEAD", message.as_str(), tree_id, parents)?.detach()
    };

    if merging {
        for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            let _ = std::fs::remove_file(repo.path().join(name));
        }
    }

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

fn commit_author(
    repo: &gix::Repository,
    amended: Option<&crate::merge::CommitInfo>,
    args: &Args,
) -> Result<Option<gix::actor::Signature>> {
    if !args.amend && args.author.is_none() && args.date.is_none() {
        return Ok(None);
    }
    let mut author: gix::actor::Signature = if let Some(commit) = amended {
        commit.author.clone()
    } else {
        match repo.author() {
            Some(Ok(signature)) => signature.into(),
            Some(Err(err)) => return Err(err).context("invalid author identity"),
            None => bail!("Author identity is not configured"),
        }
    };
    if let Some(spec) = args.author.as_deref() {
        let (name, email) = parse_author(spec)?;
        author.name = name;
        author.email = email;
    }
    if let Some(date) = args.date.as_deref() {
        author.time = gix::date::parse(date, None)
            .map_err(|err| anyhow!("invalid date format `{date}`: {err}"))?;
    }
    Ok(Some(author))
}

fn parse_author(spec: &str) -> Result<(BString, BString)> {
    let trimmed = spec.trim();
    let Some(open) = trimmed.rfind('<') else {
        bail!("malformed --author `{spec}`: expected `Name <email>`");
    };
    if !trimmed.ends_with('>') {
        bail!("malformed --author `{spec}`: expected `Name <email>`");
    }
    let name = trimmed[..open].trim_end();
    let email = &trimmed[open + 1..trimmed.len() - 1];
    if name.is_empty() || email.is_empty() {
        bail!("malformed --author `{spec}`: expected `Name <email>`");
    }
    Ok((BString::from(name), BString::from(email)))
}

fn append_signoff(repo: &gix::Repository, message: &mut String) -> Result<()> {
    let committer = match repo.committer() {
        Some(Ok(signature)) => signature,
        Some(Err(err)) => return Err(err).context("invalid committer identity"),
        None => bail!("Committer identity is not configured"),
    };
    let line = format!(
        "Signed-off-by: {} <{}>",
        committer.name.to_str_lossy(),
        committer.email.to_str_lossy()
    );
    if message.lines().any(|existing| existing == line) {
        return Ok(());
    }
    if !message.ends_with('\n') {
        message.push('\n');
    }
    // Git appends signoff directly to an existing trailing trailer block,
    // but otherwise separates it from the message body with a blank line.
    if !ends_with_trailer_block(message) && !message.ends_with("\n\n") {
        message.push('\n');
    }
    message.push_str(&line);
    message.push('\n');
    Ok(())
}

fn ends_with_trailer_block(message: &str) -> bool {
    let lines: Vec<&str> = message.trim_end_matches('\n').lines().collect();
    let trailer_count = lines
        .iter()
        .rev()
        .take_while(|line| is_trailer_line(line))
        .count();
    if trailer_count == 0 || trailer_count == lines.len() {
        return false;
    }
    lines
        .get(lines.len() - trailer_count - 1)
        .is_some_and(|before| before.trim().is_empty())
}

fn is_trailer_line(line: &str) -> bool {
    let Some((token, value)) = line.split_once(':') else {
        return false;
    };
    !token.is_empty()
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
        && value.starts_with(' ')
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
/// - `-a` / `--all`, `--allow-empty`, `--amend`, `--no-edit`,
///   `--author`, `--date`, `-s`/`--signoff`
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
        } else if arg == "--author" || arg == "--date" {
            let Some(value) = iter.next() else {
                bail!("option `{arg}` requires a value\n\n{}", usage());
            };
            let value = raw_to_string(value)?;
            if arg == "--author" {
                parsed.author = Some(value);
            } else {
                parsed.date = Some(value);
            }
        } else if let Some(value) = arg.strip_prefix("--author=") {
            parsed.author = Some(value.to_owned());
        } else if let Some(value) = arg.strip_prefix("--date=") {
            parsed.date = Some(value.to_owned());
        } else if arg == "--signoff" {
            parsed.signoff = true;
        } else if arg == "--no-signoff" {
            parsed.signoff = false;
        } else if arg == "--allow-empty" {
            parsed.allow_empty = true;
        } else if arg == "--all" {
            parsed.all = true;
        } else if arg == "--amend" {
            parsed.amend = true;
        } else if arg == "--no-edit" {
            parsed.no_edit = true;
        } else if arg == "--edit" || arg == "-e" {
            parsed.no_edit = false;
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
                    's' => {
                        parsed.signoff = true;
                        offset += ch.len_utf8();
                    }
                    'a' => {
                        parsed.all = true;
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

    if parsed.no_edit && !parsed.amend {
        bail!("option `--no-edit` requires `--amend`

{}", usage());
    }
    if parsed.amend && parsed.messages.is_empty() {
        parsed.no_edit = true;
    }

    Ok(Some(parsed))
}

fn raw_to_string(value: OsString) -> Result<String> {
    value
        .into_string()
        .map_err(|_| anyhow!("argument is not valid UTF-8"))
}

fn usage() -> &'static str {
    "usage: rgit commit [-a] [-m <message>] [--author=<author>] [--date=<date>] [-s] [--allow-empty] [--amend [--no-edit]] [--no-verify]\n\
     \n\
     Options:\n\
     \x20 -a, --all                 Stage tracked modifications and deletions before committing\n\
     \x20 -m, --message <message>   Commit message; may be repeated, \
     paragraphs are joined with a blank line\n\
     \x20     --author <author>     Override the commit author as `Name <email>`\n\
     \x20     --date <date>         Override the author date\n\
     \x20 -s, --signoff             Append a Signed-off-by trailer\n\
     \x20     --allow-empty         Create a commit even if the tree is unchanged\n\
     \x20     --amend               Amend the tip commit using the staged tree\n\
     \x20     --no-edit             Reuse the amended commit's message\n\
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
        assert!(parse(&["--not-an-option"]).is_err());
        assert!(parse(&["-m", "x", "some/path"]).is_err());
        assert!(parse(&["--", "some/path"]).is_err());
    }

    #[test]
    fn all_flag_parses_in_long_and_clustered_short_forms() {
        let args = parse_ok(&["--all", "-m", "x"]);
        assert!(args.all);

        let args = parse_ok(&["-am", "x"]);
        assert!(args.all);
        assert_eq!(args.messages, vec!["x".to_owned()]);
    }

    #[test]
    fn amend_flags_parse() {
        let args = parse_ok(&["--amend", "--no-edit"]);
        assert!(args.amend);
        assert!(args.no_edit);

        let args = parse_ok(&["--amend", "-m", "replacement"]);
        assert!(args.amend);
        assert!(!args.no_edit);
        assert_eq!(args.messages, vec!["replacement".to_owned()]);

        assert!(parse(&["--no-edit"]).is_err());
    }

    #[test]
    fn author_date_and_signoff_parse() {
        let args = parse_ok(&[
            "--author",
            "Custom Author <custom@example.com>",
            "--date=2006-05-08T10:20:30+0200",
            "-s",
            "-m",
            "x",
        ]);
        assert_eq!(
            args.author.as_deref(),
            Some("Custom Author <custom@example.com>")
        );
        assert_eq!(args.date.as_deref(), Some("2006-05-08T10:20:30+0200"));
        assert!(args.signoff);

        let args = parse_ok(&["--author=Other <other@example.com>", "--date", "yesterday", "--signoff", "-m", "x"]);
        assert_eq!(args.author.as_deref(), Some("Other <other@example.com>"));
        assert_eq!(args.date.as_deref(), Some("yesterday"));
        assert!(args.signoff);

        let args = parse_ok(&["--signoff", "--no-signoff", "-m", "x"]);
        assert!(!args.signoff);
        assert!(parse(&["--author"]).is_err());
        assert!(parse(&["--date"]).is_err());
    }

    #[test]
    fn parses_author_name_email() {
        let (name, email) = parse_author("Custom Author <custom@example.com>").unwrap();
        assert_eq!(name.as_slice(), b"Custom Author");
        assert_eq!(email.as_slice(), b"custom@example.com");
        assert!(parse_author("missing-email").is_err());
        assert!(parse_author("<only@example.com>").is_err());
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

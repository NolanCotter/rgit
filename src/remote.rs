//! `rgit remote` - manage remote repository configuration.
//!
//! Supports listing (`remote`, `remote -v`), `add`, `rm`/`remove`,
//! `get-url`, `set-url`, `rename`, `show`, `prune`, and `set-head`.
//! Configuration is edited with the same native parser/editor as
//! `rgit config`; no system Git process is involved in any of these
//! operations. Remote-tracking refs under `refs/remotes/<name>/` are
//! removed with the remote. `rename` updates remote config, fetch
//! refspecs, branch upstream remote settings, and remote-tracking refs.
//!
//! Network use: `show` (without `-n`), `prune`, and
//! `set-head --auto` need the remote's current refs. When the remote
//! URL is a local path (or `file://` URL) naming a readable local
//! repository, those are read directly from it; for any other URL
//! they are queried live over the transport (see the `network`
//! module, which exists only in `rgit-full`, so the hot binary stays
//! small) via a ref advertisement that downloads no objects. Either
//! way the output matches Git's queried output (new/tracked/skipped/
//! stale branches, guessed HEAD branch, push states) on best effort.
//! A transport failure while querying is fatal: cached
//! remote-tracking refs are never silently presented as live state.
//! Only `-n` (`show`) / `--dry-run` semantics avoid the query, and
//! only `show -n` falls back to Git's no-query output computed from
//! configuration and local remote-tracking refs.
//!
//! `set-head <branch>` and `set-head --delete` only manipulate
//! `refs/remotes/<name>/HEAD` and the existence of
//! `refs/remotes/<name>/<branch>`, exactly like Git; they do not
//! require the remote to be configured. `--delete` succeeds even when
//! the HEAD ref is already gone. `prune` mirrors Git's stale-ref
//! computation (local refs whose fetch-refspec source no longer
//! exists on the remote), never prunes symrefs, and reproduces the
//! dangling-symref warnings.
//!
//! Known divergences from every Git version: an unconfigured remote
//! name for `show`/`prune` gets this module's usual `error: No such
//! remote '<name>'` (exit 2), where Git's queried forms treat the
//! name as a URL and its `show -n` prints an empty remote; and the
//! `set-head --auto` success line and the prune dangling warnings use
//! the terse wording of the system Git on the build host (2.43),
//! which is the parity oracle here - newer Git prints more detailed
//! variants of both.

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;

const USAGE: &str = "usage: rgit remote [-v]\n   or: rgit remote add <name> <url>\n   or: rgit remote rm <name>\n   or: rgit remote get-url <name>\n   or: rgit remote set-url <name> <url>\n   or: rgit remote rename <old> <new>\n   or: rgit remote show [-n] <name>...\n   or: rgit remote prune [-n] <name>...\n   or: rgit remote set-head <name> (-a | --auto | -d | --delete | <branch>)";
const SHOW_USAGE: &str = "usage: rgit remote show [-n] <name>...";
const PRUNE_USAGE: &str = "usage: rgit remote prune [-n] <name>...";
const SET_HEAD_USAGE: &str =
    "usage: rgit remote set-head <name> (-a | --auto | -d | --delete | <branch>)";

#[derive(Default, Clone)]
struct RemoteConfig {
    urls: Vec<String>,
    pushurls: Vec<String>,
    fetch: Vec<String>,
    push: Vec<String>,
    mirror: bool,
    follow_remote_head_always: bool,
}

impl RemoteConfig {
    fn url(&self) -> Option<&str> {
        self.urls.first().map(String::as_str)
    }

    /// Fetch URLs are `remote.<name>.url`; push URLs fall back to them
    /// when no `remote.<name>.pushurl` is configured (like Git).
    fn push_urls(&self) -> &[String] {
        if self.pushurls.is_empty() {
            &self.urls
        } else {
            &self.pushurls
        }
    }
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();

    // `-h`/`--help` anywhere prints the usage of the subcommand it
    // belongs to (the top-level usage outside a subcommand) and, like
    // the previous behaviour, does not need a repository.
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let usage = args
            .iter()
            .find(|a| !a.starts_with('-'))
            .map_or(USAGE, |sub| match sub.as_str() {
                "show" => SHOW_USAGE,
                "prune" => PRUNE_USAGE,
                "set-head" => SET_HEAD_USAGE,
                _ => USAGE,
            });
        println!("{usage}");
        return Ok(());
    }

    // Git accepts `-v` before the subcommand (`git remote -v show`).
    let (verbose, args): (bool, &[String]) = match args.first().map(String::as_str) {
        Some("-v") | Some("--verbose") => (true, &args[1..]),
        _ => (false, &args[..]),
    };

    let repo = gix::discover(".").context("fatal: not in a git directory")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    match args {
        [] => list(&repo, verbose),
        [command, name, url] if command == "add" => add(&repo, name, url),
        [command, name] if command == "rm" || command == "remove" => remove(&repo, name),
        [command, old, new] if command == "rename" => rename(&repo, old, new),
        [command, name] if command == "get-url" => get_url(&repo, name),
        [command, name, url] if command == "set-url" => set_url(&repo, name, url),
        [command, rest @ ..] if command == "show" => show(&repo, rest, verbose),
        [command, rest @ ..] if command == "prune" => prune(&repo, rest),
        [command, rest @ ..] if command == "set-head" => set_head(&repo, rest),
        _ => bail!("{USAGE}"),
    }
}

fn config_path(repo: &gix::Repository) -> std::path::PathBuf {
    repo.git_dir().join("config")
}

fn remotes(repo: &gix::Repository) -> BTreeMap<String, RemoteConfig> {
    let mut out: BTreeMap<String, RemoteConfig> = BTreeMap::new();
    for entry in crate::config::read_entries(&config_path(repo)) {
        if entry.section != "remote" {
            continue;
        }
        let Some(name) = entry.subsection else {
            continue;
        };
        let remote = out.entry(name).or_default();
        match entry.key.as_str() {
            "url" => {
                if let Some(value) = entry.value {
                    remote.urls.push(value);
                }
            }
            "pushurl" => {
                if let Some(value) = entry.value {
                    remote.pushurls.push(value);
                }
            }
            "fetch" => {
                if let Some(value) = entry.value {
                    remote.fetch.push(value);
                }
            }
            "push" => {
                if let Some(value) = entry.value {
                    remote.push.push(value);
                }
            }
            "mirror" => remote.mirror = config_bool_true(&entry.value),
            "followremotehead" => {
                remote.follow_remote_head_always = entry
                    .value
                    .as_deref()
                    .is_some_and(|v| v.eq_ignore_ascii_case("always"));
            }
            _ => {}
        }
    }
    out
}

fn config_bool_true(value: &Option<String>) -> bool {
    match value {
        None => true,
        Some(v) => {
            let lower = v.trim().to_ascii_lowercase();
            !matches!(lower.as_str(), "" | "false" | "no" | "off" | "0")
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('-')
        || name.bytes().any(|b| b.is_ascii_whitespace() || b == b'/' || b == b'\\')
    {
        bail!("invalid remote name '{name}'");
    }
    Ok(())
}

fn missing_remote(name: &str, removal: bool) -> ! {
    if removal {
        eprintln!("error: No such remote: '{name}'");
    } else {
        eprintln!("error: No such remote '{name}'");
    }
    std::process::exit(2);
}

/// Print a Git-style error line and exit with `code` (used where the
/// exact stderr text / exit code matters for parity, so the
/// `rgit: ` prefix of the top-level error handler must not appear).
fn fatal(code: i32, message: String) -> ! {
    eprintln!("{message}");
    std::process::exit(code);
}

/// Wrong-argument usage for the newer subcommands, mirroring Git's
/// exit code 129 and `usage:` line on stderr.
fn usage_fatal(usage: &str) -> ! {
    eprintln!("{usage}");
    std::process::exit(129);
}

fn list(repo: &gix::Repository, verbose: bool) -> Result<()> {
    let remotes = remotes(repo);
    let mut stdout = std::io::stdout().lock();
    for (name, remote) in remotes {
        if !verbose {
            writeln!(stdout, "{name}")?;
            continue;
        }
        for url in &remote.urls {
            writeln!(stdout, "{name}\t{url} (fetch)")?;
        }
        for url in remote.push_urls() {
            writeln!(stdout, "{name}\t{url} (push)")?;
        }
    }
    Ok(())
}

fn write_remote_key(repo: &gix::Repository, name: &str, key: &str, value: &str) -> Result<()> {
    let key = crate::config::parse_key(&format!("remote.{name}.{key}"))?;
    crate::config::edit_config_file(
        &config_path(repo),
        &key,
        Some(value),
        false,
        false,
    )?;
    Ok(())
}

fn add(repo: &gix::Repository, name: &str, url: &str) -> Result<()> {
    validate_name(name)?;
    if remotes(repo).contains_key(name) {
        bail!("error: remote {name} already exists.");
    }
    write_remote_key(repo, name, "url", url)?;
    write_remote_key(
        repo,
        name,
        "fetch",
        &format!("+refs/heads/*:refs/remotes/{name}/*"),
    )?;
    Ok(())
}

fn get_url(repo: &gix::Repository, name: &str) -> Result<()> {
    let remotes = remotes(repo);
    let Some(remote) = remotes.get(name) else {
        missing_remote(name, false);
    };
    let Some(url) = remote.url() else {
        missing_remote(name, false);
    };
    println!("{url}");
    Ok(())
}

fn set_url(repo: &gix::Repository, name: &str, url: &str) -> Result<()> {
    if !remotes(repo).contains_key(name) {
        missing_remote(name, false);
    }
    write_remote_key(repo, name, "url", url)
}

/// Object id for an iterated reference without panicking on symbolic
/// refs (gix's `Reference::id()` panics for them): symbolic refs are
/// resolved through their target, and dangling ones yield `None`.
fn reference_object_id(
    repo: &gix::Repository,
    reference: &gix::Reference,
) -> Option<gix::ObjectId> {
    match reference.target() {
        gix::refs::TargetRef::Object(oid) => Some(oid.to_owned()),
        gix::refs::TargetRef::Symbolic(target) => {
            let target = target.as_bstr().to_str_lossy();
            let target_ref = repo.find_reference(target.as_ref()).ok()?;
            match target_ref.target() {
                gix::refs::TargetRef::Object(oid) => Some(oid.to_owned()),
                gix::refs::TargetRef::Symbolic(_) => None,
            }
        }
    }
}

fn rename(repo: &gix::Repository, old: &str, new: &str) -> Result<()> {
    validate_name(new)?;
    if !remotes(repo).contains_key(old) {
        missing_remote(old, true);
    }
    if remotes(repo).contains_key(new) {
        bail!("error: remote {new} already exists.");
    }
    let path = config_path(repo);
    crate::config::rename_config_section(&path, "remote", old, new)?;

    // Update remote.fetch values and branch.<name>.remote settings that
    // refer to the old remote.
    let old_ref_prefix = format!("refs/remotes/{old}/");
    let new_fetch = format!("+refs/heads/*:refs/remotes/{new}/*");
    for entry in crate::config::read_entries(&path) {
        if entry.section == "remote"
            && entry.subsection.as_deref() == Some(new)
            && entry.key == "fetch"
            && entry.value.as_deref().is_some_and(|v| v.contains(&old_ref_prefix))
        {
            write_remote_key(repo, new, "fetch", &new_fetch)?;
        }
        if entry.section == "branch"
            && entry.key == "remote"
            && entry.value.as_deref() == Some(old)
            && let Some(branch) = entry.subsection
        {
            let key = crate::config::parse_key(&format!("branch.{branch}.remote"))?;
            crate::config::edit_config_file(&path, &key, Some(new), false, false)?;
        }
    }

    // Move refs/remotes/old/* to refs/remotes/new/*.
    let refs = repo.references()?;
    let mut iter = refs.remote_branches()?;
    let mut moves = Vec::new();
    let old_prefix = format!("refs/remotes/{old}/");
    for item in &mut iter {
        let reference = item.context("failed to read remote-tracking references")?;
        let full = reference.name().as_bstr().to_str_lossy().into_owned();
        if let Some(rest) = full.strip_prefix(&old_prefix)
            && let Some(oid) = reference_object_id(repo, &reference)
        {
            let renamed = format!("refs/remotes/{new}/{rest}");
            moves.push((full, renamed, oid));
        }
    }
    drop(iter);
    for (old_ref, new_ref, oid) in moves {
        repo.reference(
            new_ref.as_str(),
            oid,
            gix::refs::transaction::PreviousValue::MustNotExist,
            format!("remote: renamed {old_ref} to {new_ref}").as_str(),
        )?;
        let name_ref = gix::refs::FullName::try_from(old_ref.as_str())
            .with_context(|| format!("invalid reference name '{old_ref}'"))?;
        let edit = gix::refs::transaction::RefEdit::new(
            name_ref,
            gix::refs::transaction::Change::Delete {
                expected: gix::refs::transaction::PreviousValue::MustExist,
                log: gix::refs::transaction::RefLog::AndReference,
            },
        );
        repo.edit_reference(edit)?;
    }
    Ok(())
}

fn remove(repo: &gix::Repository, name: &str) -> Result<()> {
    if !remotes(repo).contains_key(name) {
        missing_remote(name, true);
    }
    let path = config_path(repo);
    let branch_sections: Vec<String> = crate::config::read_entries(&path)
        .into_iter()
        .filter(|entry| {
            entry.section == "branch"
                && entry.key == "remote"
                && entry.value.as_deref() == Some(name)
        })
        .filter_map(|entry| entry.subsection)
        .collect();
    crate::config::remove_config_section(&path, "remote", Some(name))?;
    for branch in branch_sections {
        crate::config::remove_config_section(&path, "branch", Some(&branch))?;
    }

    // Delete the remote-tracking refs belonging to this remote, mirroring
    // `git remote rm`. Missing individual refs are ignored because config and
    // refs can already be out of sync in hand-edited repositories.
    let refs = repo.references()?;
    let mut iter = refs.remote_branches()?;
    let mut names = Vec::new();
    let prefix = format!("refs/remotes/{name}/");
    for item in &mut iter {
        let reference = item.context("failed to read remote-tracking references")?;
        let full = reference.name().as_bstr().to_str_lossy().into_owned();
        if full.starts_with(&prefix) {
            names.push(full);
        }
    }
    drop(iter);
    for full in names {
        let Ok(name_ref) = gix::refs::FullName::try_from(full.as_str()) else {
            continue;
        };
        let edit = gix::refs::transaction::RefEdit::new(
            name_ref,
            gix::refs::transaction::Change::Delete {
                expected: gix::refs::transaction::PreviousValue::MustExist,
                log: gix::refs::transaction::RefLog::AndReference,
            },
        );
        let _ = repo.edit_reference(edit);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Refspec handling (the subset needed by show/prune)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Refspec {
    force: bool,
    negative: bool,
    src: String,
    dst: Option<String>,
}

impl Refspec {
    /// The `:` "matching" push refspec.
    fn is_matching(&self) -> bool {
        !self.negative && self.src.is_empty() && self.dst.is_none()
    }
}

fn parse_refspec(raw: &str) -> Refspec {
    let (force, rest) = match raw.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if let Some(neg) = rest.strip_prefix('^') {
        return Refspec {
            force,
            negative: true,
            src: neg.to_owned(),
            dst: None,
        };
    }
    match rest.split_once(':') {
        None => Refspec {
            force,
            negative: false,
            src: rest.to_owned(),
            dst: None,
        },
        Some((src, dst)) => Refspec {
            force,
            negative: false,
            src: src.to_owned(),
            dst: if dst.is_empty() {
                None
            } else {
                Some(dst.to_owned())
            },
        },
    }
}

/// If `pattern` (with at most one `*`) matches `name`, return the part
/// of `name` captured by the `*` (empty for an exact match).
fn pattern_capture(pattern: &str, name: &str) -> Option<String> {
    match pattern.find('*') {
        Some(star) => {
            let (pre, post) = (&pattern[..star], &pattern[star + 1..]);
            if name.len() >= pre.len() + post.len()
                && name.starts_with(pre)
                && name.ends_with(post)
            {
                Some(name[pre.len()..name.len() - post.len()].to_owned())
            } else {
                None
            }
        }
        None => {
            if pattern == name {
                Some(String::new())
            } else {
                None
            }
        }
    }
}

fn substitute(pattern: &str, capture: &str) -> String {
    match pattern.find('*') {
        Some(star) => format!("{}{}{}", &pattern[..star], capture, &pattern[star + 1..]),
        None => pattern.to_owned(),
    }
}

/// Map a source ref through a refspec to its destination ref name.
fn forward_map(spec: &Refspec, src_name: &str) -> Option<String> {
    if spec.negative || spec.is_matching() {
        return None;
    }
    let capture = pattern_capture(&spec.src, src_name)?;
    Some(match &spec.dst {
        Some(dst) => substitute(dst, &capture),
        None => src_name.to_owned(),
    })
}

/// Map a destination ref back through a refspec to its source ref name.
fn reverse_map(spec: &Refspec, dst_name: &str) -> Option<String> {
    if spec.negative || spec.is_matching() {
        return None;
    }
    let dst_pattern: &str = match &spec.dst {
        Some(dst) => dst.as_str(),
        None => spec.src.as_str(),
    };
    let capture = pattern_capture(dst_pattern, dst_name)?;
    Some(substitute(&spec.src, &capture))
}

fn fetch_specs(cfg: &RemoteConfig) -> Vec<Refspec> {
    cfg.fetch.iter().map(|raw| parse_refspec(raw)).collect()
}

/// Strip `refs/heads/` the way Git's `abbrev_branch` does (names not
/// under `refs/heads/` are shown in full).
fn abbrev_branch(name: &str) -> String {
    name.strip_prefix("refs/heads/").unwrap_or(name).to_owned()
}

fn abbrev_remote(name: &str) -> String {
    name.strip_prefix("refs/remotes/")
        .unwrap_or(name)
        .to_owned()
}

// ---------------------------------------------------------------------------
// Ref snapshots
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RefInfo {
    name: String,
    /// Resolved object id, or `None` for a dangling symref. Note that
    /// gix's `Reference::id()` panics on symbolic refs, so the oid is
    /// taken from the object target directly and symrefs are resolved
    /// by following the snapshot's own symref chain.
    oid: Option<gix::ObjectId>,
    sym_target: Option<String>,
}

/// Snapshot of every `refs/...` ref in `repo`. Individual unreadable
/// refs (e.g. a dangling symref the iterator cannot resolve) are
/// skipped; symref targets are preserved when known.
fn collect_refs(repo: &gix::Repository) -> Vec<RefInfo> {
    let mut out = Vec::new();
    let Ok(refs) = repo.references() else {
        return out;
    };
    let Ok(mut iter) = refs.all() else {
        return out;
    };
    for item in &mut iter {
        let Ok(reference) = item else { continue };
        let name = reference.name().as_bstr().to_str_lossy().into_owned();
        if !name.starts_with("refs/") {
            continue;
        }
        let (sym_target, oid) = match reference.target() {
            gix::refs::TargetRef::Symbolic(target) => (
                Some(target.as_bstr().to_str_lossy().into_owned()),
                None,
            ),
            gix::refs::TargetRef::Object(oid) => (None, Some(oid.to_owned())),
        };
        out.push(RefInfo {
            name,
            oid,
            sym_target,
        });
    }
    // Resolve symref oids by following chains within the snapshot.
    let by_name: BTreeMap<String, (Option<String>, Option<gix::ObjectId>)> = out
        .iter()
        .map(|r| (r.name.clone(), (r.sym_target.clone(), r.oid)))
        .collect();
    for reference in &mut out {
        if reference.oid.is_some() {
            continue;
        }
        let mut current = reference.sym_target.clone();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        while let Some(target) = current {
            if !seen.insert(target.clone()) {
                break;
            }
            match by_name.get(&target) {
                Some((Some(next), _)) => {
                    current = Some(next.clone());
                }
                Some((None, oid)) => {
                    reference.oid = *oid;
                    break;
                }
                None => break,
            }
        }
    }
    out
}

fn ref_exists(repo: &gix::Repository, full: &str) -> bool {
    repo.find_reference(full).is_ok()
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

// ---------------------------------------------------------------------------
// Remote refs: local-path remotes read directly, other URLs queried live
// ---------------------------------------------------------------------------

struct Upstream {
    refs: Vec<RefInfo>,
    by_name: BTreeMap<String, gix::ObjectId>,
    head_symref: Option<String>,
    head_oid: Option<gix::ObjectId>,
}

/// Resolve a remote URL to a local filesystem path, if it is one.
/// Relative paths resolve against the repository worktree (or the
/// current directory for a bare repository), matching Git. Returns
/// `None` for URLs that would need a transport (anything with a
/// `://` scheme other than `file://`, and scp-like `host:path`).
fn local_path_for_url(url: &str, base: &std::path::Path) -> Option<std::path::PathBuf> {
    if url.is_empty() {
        return None;
    }
    if let Some(rest) = url.strip_prefix("file://") {
        let path = if let Some(stripped) = rest.strip_prefix("localhost/") {
            format!("/{stripped}")
        } else if rest.starts_with('/') {
            rest.to_owned()
        } else {
            // `file://host/path` with a non-local host.
            return None;
        };
        let decoded = percent_decode(&path);
        return Some(join_base(base, &decoded));
    }
    if let Some(rest) = url.strip_prefix("file:") {
        return Some(join_base(base, rest));
    }
    if url.contains("://") {
        return None;
    }
    // scp-like `[user@]host:path`: a colon before any slash (other
    // than a single-letter Windows drive prefix, irrelevant here but
    // harmless to allow) means a transport URL, not a path.
    if let Some(colon) = url.find(':') {
        let before = &url[..colon];
        let windows_drive = colon == 1 && before.bytes().next().is_some_and(|b| b.is_ascii_alphabetic());
        if !before.contains('/') && !windows_drive {
            return None;
        }
    }
    if url == "~" || url.starts_with("~/") {
        let home = std::env::var_os("HOME")?;
        let mut path = std::path::PathBuf::from(home);
        if url.len() > 1 {
            path.push(&url[2..]);
        }
        return Some(path);
    }
    if url.starts_with('~') {
        // `~user/...` would need a user lookup / transport semantics.
        return None;
    }
    Some(join_base(base, url))
}

fn join_base(base: &std::path::Path, path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Base directory relative remote URLs resolve against: the worktree
/// root when there is one (Git resolves them there even when invoked
/// from a subdirectory), otherwise the current directory.
fn url_base(repo: &gix::Repository) -> std::path::PathBuf {
    if let Some(work_dir) = repo.workdir() {
        return work_dir.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// Open the repository at `candidate` and check that `candidate` really
/// is its root / git dir (so a stray subdirectory of some other
/// repository is not mistaken for the remote).
fn open_local_repo(candidate: &std::path::Path) -> Option<gix::Repository> {
    let repo = gix::discover(candidate)
        .or_else(|_| gix::open(candidate))
        .ok()?;
    let cand = candidate.canonicalize().ok()?;
    let git_dir = repo.git_dir().canonicalize().ok()?;
    if cand == git_dir {
        return Some(repo);
    }
    if let Some(work_dir) = repo.workdir()
        && let Ok(work_dir) = work_dir.canonicalize()
        && cand == work_dir
    {
        return Some(repo);
    }
    None
}

fn load_upstream(candidate: &std::path::Path) -> Option<Upstream> {
    let repo = open_local_repo(candidate)?;
    let refs = collect_refs(&repo);
    let by_name = refs
        .iter()
        .filter_map(|r| r.oid.map(|oid| (r.name.clone(), oid)))
        .collect::<BTreeMap<_, _>>();
    let head_symref = repo
        .head_name()
        .ok()
        .flatten()
        .map(|name| name.as_bstr().to_str_lossy().into_owned());
    let head_oid = repo.head_id().ok().map(|id| id.detach());
    Some(Upstream {
        refs,
        by_name,
        head_symref,
        head_oid,
    })
}

/// Load the upstream refs for `url` when it is a local path. A local
/// path that does not name a repository is a fatal error, exactly as
/// Git's transport reports it. Non-local URLs yield `None`.
fn upstream_for_url(
    repo: &gix::Repository,
    url: &str,
) -> Option<Upstream> {
    let base = url_base(repo);
    let candidate = local_path_for_url(url, &base)?;
    match load_upstream(&candidate) {
        Some(upstream) => Some(upstream),
        None => fatal(
            128,
            format!("fatal: '{url}' does not appear to be a git repository"),
        ),
    }
}

/// Build the [`Upstream`] view from a live ref advertisement queried
/// over the transport (see `crate::network::query_remote_refs`).
fn upstream_from_snapshot(snapshot: crate::network::RemoteSnapshot) -> Upstream {
    let refs: Vec<RefInfo> = snapshot
        .refs
        .into_iter()
        .map(|reference| RefInfo {
            name: reference.name,
            oid: reference.oid,
            sym_target: reference.sym_target,
        })
        .collect();
    let by_name = refs
        .iter()
        .filter_map(|r| r.oid.map(|oid| (r.name.clone(), oid)))
        .collect::<BTreeMap<_, _>>();
    Upstream {
        refs,
        by_name,
        head_symref: snapshot.head_symref,
        head_oid: snapshot.head_oid,
    }
}

/// Load the live upstream refs for a queried operation: local-path
/// URLs are read directly, any other URL is queried over the
/// transport. Transport failures are fatal (exit 128, like Git's
/// transport errors) rather than a silent fallback to cached refs.
/// Returns `None` only when the remote has no fetch URL configured
/// (callers that cannot proceed without refs use [`require_upstream`]).
fn queried_upstream(
    repo: &gix::Repository,
    remote_name: &str,
    cfg: &RemoteConfig,
) -> Option<Upstream> {
    let url = cfg.url()?;
    let base = url_base(repo);
    if local_path_for_url(url, &base).is_some() {
        return upstream_for_url(repo, url);
    }
    match crate::network::query_remote_refs(repo, remote_name) {
        Ok(snapshot) => Some(upstream_from_snapshot(snapshot)),
        Err(err) => fatal(
            128,
            format!("fatal: failed to query remote '{remote_name}' ({url}): {err:#}"),
        ),
    }
}

/// Like [`queried_upstream`] but for operations that cannot fall back
/// to no-query output: a remote without a fetch URL is a hard error.
fn require_upstream(repo: &gix::Repository, remote_name: &str, cfg: &RemoteConfig) -> Upstream {
    if cfg.url().is_none() {
        fatal(
            1,
            format!("error: remote '{remote_name}' has no URL configured"),
        );
    }
    queried_upstream(repo, remote_name, cfg).expect("fetch URL checked above")
}

/// Guess the remote HEAD branch names from the upstream refs, mirroring
/// Git's `guess_remote_head` with `REMOTE_GUESS_HEAD_ALL`: the HEAD
/// symref target when HEAD is symbolic, otherwise every
/// `refs/heads/*` ref pointing at the same commit as a detached HEAD.
fn guess_head_names(upstream: &Upstream) -> Vec<String> {
    if let Some(target) = &upstream.head_symref {
        if target.starts_with("refs/heads/") && upstream.by_name.contains_key(target) {
            return vec![abbrev_branch(target)];
        }
        return Vec::new();
    }
    let Some(head_oid) = upstream.head_oid else {
        return Vec::new();
    };
    let mut heads: Vec<String> = upstream
        .refs
        .iter()
        .filter(|r| r.name.starts_with("refs/heads/") && r.oid == Some(head_oid))
        .map(|r| abbrev_branch(&r.name))
        .collect();
    heads.sort();
    heads.dedup();
    heads
}

/// Local refs that are stale for this remote: non-symref local refs
/// matched by a fetch refspec destination whose source ref(s) do not
/// exist on the remote. Mirrors Git's `get_stale_heads`.
fn stale_refs(
    local_refs: &[RefInfo],
    specs: &[Refspec],
    upstream_names: &BTreeSet<String>,
) -> Vec<String> {
    let mut stale = Vec::new();
    for reference in local_refs {
        if reference.sym_target.is_some() {
            continue;
        }
        let sources: Vec<String> = specs
            .iter()
            .filter_map(|spec| reverse_map(spec, &reference.name))
            .collect();
        if sources.is_empty() {
            continue;
        }
        if !sources.iter().any(|src| upstream_names.contains(src)) {
            stale.push(reference.name.clone());
        }
    }
    stale.sort();
    stale.dedup();
    stale
}

// ---------------------------------------------------------------------------
// remote show
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum PushStatus {
    Create,
    Delete,
    UpToDate,
    FastForward,
    OutOfDate,
}

impl PushStatus {
    fn label(self) -> &'static str {
        match self {
            PushStatus::Create => "create",
            PushStatus::Delete => "delete",
            PushStatus::UpToDate => "up to date",
            PushStatus::FastForward => "fast-forwardable",
            PushStatus::OutOfDate => "local out of date",
        }
    }
}

struct PushEntry {
    /// Displayed source (already `(none)` for deletes).
    src: String,
    sort_src: String,
    dest: String,
    forced: bool,
    status: Option<PushStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RebaseKind {
    False,
    True,
    Interactive,
    Merges,
    Invalid,
}

impl RebaseKind {
    fn applies(self) -> bool {
        matches!(self, RebaseKind::True | RebaseKind::Interactive | RebaseKind::Merges)
    }
}

fn parse_rebase(value: &Option<String>) -> RebaseKind {
    let Some(value) = value else {
        // A bare `rebase` key means true.
        return RebaseKind::True;
    };
    let lower = value.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" | "false" | "no" | "off" | "0" => RebaseKind::False,
        "true" | "yes" | "on" => RebaseKind::True,
        "merges" | "m" => RebaseKind::Merges,
        "interactive" | "i" => RebaseKind::Interactive,
        other => match other.parse::<i64>() {
            Ok(n) if n > 0 => RebaseKind::True,
            Ok(_) => RebaseKind::False,
            Err(_) => RebaseKind::Invalid,
        },
    }
}

struct BranchPullInfo {
    name: String,
    remote: Option<String>,
    merges: Vec<String>,
    rebase: RebaseKind,
}

fn branch_pull_infos(repo: &gix::Repository, remote_name: &str) -> Vec<BranchPullInfo> {
    let mut by_branch: BTreeMap<String, BranchPullInfo> = BTreeMap::new();
    for entry in crate::config::read_entries(&config_path(repo)) {
        if entry.section != "branch" {
            continue;
        }
        let Some(branch) = &entry.subsection else {
            continue;
        };
        let info = by_branch.entry(branch.clone()).or_insert_with(|| BranchPullInfo {
            name: branch.clone(),
            remote: None,
            merges: Vec::new(),
            rebase: RebaseKind::False,
        });
        match entry.key.as_str() {
            // Last value wins, as in Git.
            "remote" => info.remote = entry.value.clone(),
            "merge" => {
                if let Some(value) = &entry.value {
                    for token in value.split_whitespace() {
                        info.merges.push(abbrev_branch(token));
                    }
                }
            }
            "rebase" => info.rebase = parse_rebase(&entry.value),
            _ => {}
        }
    }
    by_branch
        .into_values()
        .filter(|info| {
            info.remote.as_deref() == Some(remote_name) && !info.merges.is_empty()
        })
        .collect()
}

fn is_ancestor(
    repo: &gix::Repository,
    ancestor: gix::ObjectId,
    descendant: gix::ObjectId,
) -> bool {
    if ancestor == descendant {
        return true;
    }
    let Ok(walk) = repo.rev_walk([descendant]).all() else {
        return false;
    };
    for info in walk {
        let Ok(info) = info else {
            return false;
        };
        if info.id().detach() == ancestor {
            return true;
        }
    }
    false
}

fn compare_push_status(
    repo: &gix::Repository,
    local_oid: gix::ObjectId,
    remote_oid: gix::ObjectId,
) -> PushStatus {
    if local_oid == remote_oid {
        PushStatus::UpToDate
    } else if is_ancestor(repo, remote_oid, local_oid) {
        PushStatus::FastForward
    } else {
        PushStatus::OutOfDate
    }
}

/// Push entries for Git's implicit "matching" push refspec: every
/// branch that exists both locally and on the remote. Like Git's
/// `get_ref_match` for a matching refspec, tags (and anything else
/// outside `refs/heads/`) are not part of a non-mirror matching push.
fn matching_push_entries(
    repo: &gix::Repository,
    upstream: &Upstream,
    local_by_name: &BTreeMap<String, RefInfo>,
) -> Vec<PushEntry> {
    let mut out = Vec::new();
    for reference in &upstream.refs {
        if !reference.name.starts_with("refs/heads/") {
            continue;
        }
        let Some(local) = local_by_name.get(&reference.name) else {
            continue;
        };
        let (Some(local_oid), Some(remote_oid)) = (local.oid, reference.oid) else {
            continue;
        };
        out.push(PushEntry {
            src: abbrev_branch(&local.name),
            sort_src: abbrev_branch(&local.name),
            dest: abbrev_branch(&reference.name),
            forced: false,
            status: Some(compare_push_status(repo, local_oid, remote_oid)),
        });
    }
    out
}

fn queried_push_entries(
    repo: &gix::Repository,
    cfg: &RemoteConfig,
    upstream: &Upstream,
    local_refs: &[RefInfo],
    local_by_name: &BTreeMap<String, RefInfo>,
) -> Vec<PushEntry> {
    if cfg.mirror {
        return Vec::new();
    }
    let specs: Vec<Refspec> = cfg.push.iter().map(|raw| parse_refspec(raw)).collect();
    if specs.is_empty() {
        return matching_push_entries(repo, upstream, local_by_name);
    }
    let mut entries = Vec::new();
    let mut seen_dests: BTreeSet<String> = BTreeSet::new();
    for spec in &specs {
        if spec.is_matching() {
            for entry in matching_push_entries(repo, upstream, local_by_name) {
                if seen_dests.insert(entry.dest.clone()) {
                    entries.push(entry);
                }
            }
            continue;
        }
        if spec.src.is_empty() {
            if let Some(dst) = &spec.dst
                && seen_dests.insert(abbrev_branch(dst))
            {
                entries.push(PushEntry {
                    src: "(none)".to_owned(),
                    sort_src: dst.clone(),
                    dest: abbrev_branch(dst),
                    forced: spec.force,
                    status: Some(PushStatus::Delete),
                });
            }
            continue;
        }
        let matched: Vec<&RefInfo> = local_refs
            .iter()
            .filter(|r| pattern_capture(&spec.src, &r.name).is_some())
            .collect();
        if matched.is_empty() {
            if !spec.src.contains('*') {
                eprintln!("error: src refspec {} does not match any", spec.src);
            }
            continue;
        }
        for local in matched {
            let capture = pattern_capture(&spec.src, &local.name).unwrap_or_default();
            let dst_full = match &spec.dst {
                Some(dst) => substitute(dst, &capture),
                None => local.name.clone(),
            };
            let Some(local_oid) = local.oid else {
                continue;
            };
            if !seen_dests.insert(dst_full.clone()) {
                continue;
            }
            let status = match upstream.by_name.get(&dst_full) {
                None => PushStatus::Create,
                Some(remote_oid) => compare_push_status(repo, local_oid, *remote_oid),
            };
            entries.push(PushEntry {
                src: abbrev_branch(&local.name),
                sort_src: abbrev_branch(&local.name),
                dest: abbrev_branch(&dst_full),
                forced: spec.force,
                status: Some(status),
            });
        }
    }
    entries
}

/// Push entries without querying, from the configured refspecs alone
/// (Git's `get_push_ref_states_noquery`).
fn noquery_push_entries(cfg: &RemoteConfig) -> Vec<PushEntry> {
    if cfg.mirror {
        return Vec::new();
    }
    if cfg.push.is_empty() {
        return vec![PushEntry {
            src: "(matching)".to_owned(),
            sort_src: "(matching)".to_owned(),
            dest: "(matching)".to_owned(),
            forced: false,
            status: None,
        }];
    }
    cfg.push
        .iter()
        .map(|raw| {
            let spec = parse_refspec(raw);
            let src = if spec.is_matching() {
                "(matching)".to_owned()
            } else if spec.src.is_empty() {
                "(delete)".to_owned()
            } else {
                spec.src.clone()
            };
            let dest = spec.dst.clone().unwrap_or_else(|| src.clone());
            PushEntry {
                sort_src: src.clone(),
                src,
                dest,
                forced: spec.force,
                status: None,
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum RemoteBranchStatus {
    New,
    Skipped,
    Tracked,
    Stale,
    Plain,
}

fn show(repo: &gix::Repository, args: &[String], verbose_top: bool) -> Result<()> {
    let mut no_query = false;
    let mut names: Vec<String> = Vec::new();
    let mut parse_options = true;
    for arg in args {
        if parse_options && arg == "--" {
            parse_options = false;
            continue;
        }
        if parse_options && (arg == "-n" || arg == "--no-query") {
            no_query = true;
            continue;
        }
        if parse_options && arg.starts_with('-') && arg.len() > 1 {
            usage_fatal(SHOW_USAGE);
        }
        names.push(arg.clone());
    }

    if names.is_empty() {
        // `git remote show` with no name lists remotes (honouring a
        // leading `-v`, as `git remote -v show` does).
        return list(repo, verbose_top);
    }

    let all_remotes = remotes(repo);
    let local_refs = collect_refs(repo);
    let local_by_name: BTreeMap<String, RefInfo> = local_refs
        .iter()
        .map(|r| (r.name.clone(), r.clone()))
        .collect();
    let mut stdout = std::io::stdout().lock();
    for name in &names {
        let Some(cfg) = all_remotes.get(name) else {
            missing_remote(name, false);
        };
        show_one(
            repo,
            name,
            cfg,
            no_query,
            &local_refs,
            &local_by_name,
            &mut stdout,
        )?;
    }
    Ok(())
}

fn show_one(
    repo: &gix::Repository,
    name: &str,
    cfg: &RemoteConfig,
    no_query: bool,
    local_refs: &[RefInfo],
    local_by_name: &BTreeMap<String, RefInfo>,
    out: &mut dyn Write,
) -> Result<()> {
    // Queried mode reads live refs: directly from the local
    // repository for local-path remotes, over the transport for any
    // other URL. A query failure is fatal (see `queried_upstream`);
    // only `-n` produces no-query output.
    let upstream = if no_query {
        None
    } else {
        queried_upstream(repo, name, cfg)
    };
    let queried = upstream.is_some();

    writeln!(out, "* remote {name}")?;
    writeln!(out, "  Fetch URL: {}", cfg.url().unwrap_or(""))?;
    let push_urls = cfg.push_urls();
    if push_urls.is_empty() {
        writeln!(out, "  Push  URL: (no URL)")?;
    } else {
        for url in push_urls {
            writeln!(out, "  Push  URL: {url}")?;
        }
    }

    // HEAD branch line.
    if !queried {
        writeln!(out, "  HEAD branch: (not queried)")?;
    } else {
        let heads = guess_head_names(upstream.as_ref().expect("queried"));
        match heads.len() {
            0 => writeln!(out, "  HEAD branch: (unknown)")?,
            1 => writeln!(out, "  HEAD branch: {}", heads[0])?,
            _ => {
                writeln!(
                    out,
                    "  HEAD branch (remote HEAD is ambiguous, may be one of the following):"
                )?;
                for head in &heads {
                    writeln!(out, "    {head}")?;
                }
            }
        }
    }

    // Remote branches section.
    let mut display: Vec<(String, RemoteBranchStatus)> = Vec::new();
    if let Some(upstream) = &upstream {
        let specs = fetch_specs(cfg);
        let negatives: Vec<&Refspec> = specs.iter().filter(|s| s.negative).collect();
        let local_names: BTreeSet<&str> = local_refs.iter().map(|r| r.name.as_str()).collect();
        let (mut new_refs, mut skipped, mut tracked) = (
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        for reference in &upstream.refs {
            let dsts: Vec<String> = specs
                .iter()
                .filter_map(|spec| forward_map(spec, &reference.name))
                .collect();
            if dsts.is_empty() {
                continue;
            }
            let abbrev = abbrev_branch(&reference.name);
            if negatives
                .iter()
                .any(|neg| pattern_capture(&neg.src, &reference.name).is_some())
            {
                skipped.push(abbrev);
                continue;
            }
            for dst in dsts {
                if local_names.contains(dst.as_str()) {
                    tracked.push(abbrev.clone());
                } else {
                    new_refs.push(abbrev.clone());
                }
            }
        }
        new_refs.sort();
        skipped.sort();
        tracked.sort();
        let upstream_names: BTreeSet<String> =
            upstream.refs.iter().map(|r| r.name.clone()).collect();
        let stale = stale_refs(local_refs, &specs, &upstream_names);
        for (list, status) in [
            (&new_refs, RemoteBranchStatus::New),
            (&skipped, RemoteBranchStatus::Skipped),
            (&tracked, RemoteBranchStatus::Tracked),
            (&stale, RemoteBranchStatus::Stale),
        ] {
            for entry in list {
                if !display.iter().any(|(n, _)| n == entry) {
                    display.push((entry.clone(), status));
                }
            }
        }
    } else {
        let specs = fetch_specs(cfg);
        let mut tracked = Vec::new();
        for reference in local_refs {
            if reference.sym_target.is_some() {
                continue;
            }
            for spec in &specs {
                if let Some(src) = reverse_map(spec, &reference.name) {
                    tracked.push(abbrev_branch(&src));
                    break;
                }
            }
        }
        tracked.sort();
        for entry in tracked {
            display.push((entry, RemoteBranchStatus::Plain));
        }
    }

    if !display.is_empty() {
        let width = display.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
        if display.len() == 1 {
            if queried {
                writeln!(out, "  Remote branch:")?;
            } else {
                writeln!(out, "  Remote branch: (status not queried)")?;
            }
        } else if queried {
            writeln!(out, "  Remote branches:")?;
        } else {
            writeln!(out, "  Remote branches: (status not queried)")?;
        }
        for (branch, status) in &display {
            if queried {
                let suffix = match status {
                    RemoteBranchStatus::New => {
                        format!(" new (next fetch will store in remotes/{name})")
                    }
                    RemoteBranchStatus::Skipped => " skipped".to_owned(),
                    RemoteBranchStatus::Tracked => " tracked".to_owned(),
                    RemoteBranchStatus::Stale => {
                        " stale (use 'git remote prune' to remove)".to_owned()
                    }
                    RemoteBranchStatus::Plain => " ???".to_owned(),
                };
                writeln!(out, "    {branch:<width$}{suffix}")?;
            } else {
                writeln!(out, "    {branch}")?;
            }
        }
    }

    // Local branches configured for 'git pull'.
    let pull_infos = branch_pull_infos(repo, name);
    if !pull_infos.is_empty() {
        let width = pull_infos.iter().map(|i| i.name.len()).max().unwrap_or(0);
        let any_rebase = pull_infos.iter().any(|i| i.rebase.applies());
        if pull_infos.len() == 1 {
            writeln!(out, "  Local branch configured for 'git pull':")?;
        } else {
            writeln!(out, "  Local branches configured for 'git pull':")?;
        }
        for info in &pull_infos {
            if info.rebase.applies() {
                if info.merges.len() > 1 {
                    eprintln!(
                        "error: invalid branch.{}.merge; cannot rebase onto > 1 branch",
                        info.name
                    );
                    continue;
                }
                let msg = match info.rebase {
                    RebaseKind::Interactive => {
                        format!("rebases interactively onto remote {}", info.merges[0])
                    }
                    RebaseKind::Merges => format!(
                        "rebases interactively (with merges) onto remote {}",
                        info.merges[0]
                    ),
                    _ => format!("rebases onto remote {}", info.merges[0]),
                };
                writeln!(out, "    {:<width$} {}", info.name, msg)?;
            } else {
                if any_rebase {
                    writeln!(
                        out,
                        "    {:<width$}  merges with remote {}",
                        info.name, info.merges[0]
                    )?;
                } else {
                    writeln!(
                        out,
                        "    {:<width$} merges with remote {}",
                        info.name, info.merges[0]
                    )?;
                }
                let extra_width = width + 4 + usize::from(any_rebase);
                for merge in &info.merges[1..] {
                    writeln!(out, "{:extra_width$}    and with remote {}", "", merge)?;
                }
            }
        }
    }

    // Push section.
    if cfg.mirror {
        writeln!(out, "  Local refs will be mirrored by 'git push'")?;
    } else {
        let mut entries = match &upstream {
            Some(upstream) => queried_push_entries(repo, cfg, upstream, local_refs, local_by_name),
            None => noquery_push_entries(cfg),
        };
        entries.sort_by(|a, b| {
            a.sort_src
                .cmp(&b.sort_src)
                .then_with(|| a.dest.cmp(&b.dest))
        });
        if !entries.is_empty() {
            let width = entries.iter().map(|e| e.src.len()).max().unwrap_or(0);
            let width2 = entries.iter().map(|e| e.dest.len()).max().unwrap_or(0);
            let noun = if entries.len() == 1 { "ref" } else { "refs" };
            if queried {
                writeln!(out, "  Local {noun} configured for 'git push':")?;
            } else {
                writeln!(out, "  Local {noun} configured for 'git push' (status not queried):")?;
            }
            for entry in &entries {
                let verb = if entry.forced { "forces" } else { "pushes" };
                match entry.status {
                    Some(status) => writeln!(
                        out,
                        "    {:<width$} {verb} to {:<width2$} ({})",
                        entry.src,
                        entry.dest,
                        status.label()
                    )?,
                    None => writeln!(
                        out,
                        "    {:<width$} {verb} to {}",
                        entry.src, entry.dest
                    )?,
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// remote prune
// ---------------------------------------------------------------------------

fn prune(repo: &gix::Repository, args: &[String]) -> Result<()> {
    let mut dry_run = false;
    let mut names: Vec<String> = Vec::new();
    let mut parse_options = true;
    for arg in args {
        if parse_options && arg == "--" {
            parse_options = false;
            continue;
        }
        if parse_options && (arg == "-n" || arg == "--dry-run") {
            dry_run = true;
            continue;
        }
        if parse_options && arg == "--no-dry-run" {
            dry_run = false;
            continue;
        }
        if parse_options && arg.starts_with('-') && arg.len() > 1 {
            usage_fatal(PRUNE_USAGE);
        }
        names.push(arg.clone());
    }
    if names.is_empty() {
        usage_fatal(PRUNE_USAGE);
    }

    let all_remotes = remotes(repo);
    let mut stdout = std::io::stdout().lock();
    for name in &names {
        let Some(cfg) = all_remotes.get(name) else {
            missing_remote(name, false);
        };
        prune_one(repo, name, cfg, dry_run, &mut stdout)?;
    }
    Ok(())
}

fn prune_one(
    repo: &gix::Repository,
    name: &str,
    cfg: &RemoteConfig,
    dry_run: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let upstream = require_upstream(repo, name, cfg);
    let local_refs = collect_refs(repo);
    let upstream_names: BTreeSet<String> =
        upstream.refs.iter().map(|r| r.name.clone()).collect();
    let stale = stale_refs(&local_refs, &fetch_specs(cfg), &upstream_names);
    if stale.is_empty() {
        return Ok(());
    }

    writeln!(out, "Pruning {name}")?;
    writeln!(out, "URL: {}", cfg.url().unwrap_or(""))?;

    let mut first_error: Option<anyhow::Error> = None;
    if !dry_run {
        for full in &stale {
            if let Err(err) = delete_reference(repo, full) {
                first_error.get_or_insert(err);
            }
        }
    }
    let stale_set: BTreeSet<&str> = stale.iter().map(String::as_str).collect();
    for full in &stale {
        if dry_run {
            writeln!(out, " * [would prune] {}", abbrev_remote(full))?;
        } else {
            writeln!(out, " * [pruned] {}", abbrev_remote(full))?;
        }
    }

    // Warn about symrefs (typically `<remote>/HEAD`) that the deleted
    // refs leave dangling, like Git's `refs_warn_dangling_symrefs`.
    let sym_targets: BTreeMap<&str, &str> = local_refs
        .iter()
        .filter_map(|r| r.sym_target.as_deref().map(|t| (r.name.as_str(), t)))
        .collect();
    for (symref, target) in &sym_targets {
        let mut resolved: &str = target;
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        while let Some(next) = sym_targets.get(resolved) {
            if !seen.insert(resolved) {
                break;
            }
            resolved = next;
        }
        if stale_set.contains(resolved) {
            // Wording follows the system Git used as the parity oracle
            // on the build host (newer Git spells out the deleted ref).
            if dry_run {
                writeln!(out, " {symref} will become dangling!")?;
            } else {
                writeln!(out, " {symref} has become dangling!")?;
            }
        }
    }

    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// remote set-head
// ---------------------------------------------------------------------------

fn set_head(repo: &gix::Repository, args: &[String]) -> Result<()> {
    let mut auto = false;
    let mut delete = false;
    let mut operands: Vec<String> = Vec::new();
    let mut parse_options = true;
    for arg in args {
        if parse_options && arg == "--" {
            parse_options = false;
            continue;
        }
        if parse_options && arg.starts_with('-') && arg.len() > 1 && !arg.starts_with("--") {
            // Grouped short booleans, e.g. `-a`, `-d`, `-ad`.
            let mut valid = true;
            for ch in arg[1..].chars() {
                match ch {
                    'a' => auto = true,
                    'd' => delete = true,
                    _ => valid = false,
                }
            }
            if valid {
                continue;
            }
            usage_fatal(SET_HEAD_USAGE);
        }
        if parse_options && arg.starts_with("--") {
            match arg.as_str() {
                "--auto" => {
                    auto = true;
                    continue;
                }
                "--no-auto" => {
                    auto = false;
                    continue;
                }
                "--delete" => {
                    delete = true;
                    continue;
                }
                "--no-delete" => {
                    delete = false;
                    continue;
                }
                _ => usage_fatal(SET_HEAD_USAGE),
            }
        }
        operands.push(arg.clone());
    }

    let valid_arity = (auto && !delete && operands.len() == 1)
        || (delete && !auto && operands.len() == 1)
        || (!auto && !delete && operands.len() == 2);
    if !valid_arity {
        usage_fatal(SET_HEAD_USAGE);
    }
    let remote_name = operands[0].clone();
    let head_full = format!("refs/remotes/{remote_name}/HEAD");

    if delete {
        if ref_exists(repo, &head_full) && delete_reference(repo, &head_full).is_err() {
            fatal(1, format!("error: Could not delete {head_full}"));
        }
        return Ok(());
    }

    let all_remotes = remotes(repo);
    let cfg = all_remotes.get(&remote_name);

    let head_name = if auto {
        let Some(cfg) = cfg else {
            missing_remote(&remote_name, false);
        };
        let upstream = require_upstream(repo, &remote_name, cfg);
        let heads = guess_head_names(&upstream);
        match heads.len() {
            0 => fatal(1, "error: Cannot determine remote HEAD".to_owned()),
            1 => heads.into_iter().next().expect("one head"),
            _ => {
                eprintln!(
                    "error: Multiple remote HEAD branches. Please choose one explicitly with:"
                );
                for head in &heads {
                    eprintln!("  git remote set-head {remote_name} {head}");
                }
                std::process::exit(1);
            }
        }
    } else {
        operands[1].clone()
    };

    let target_full = format!("refs/remotes/{remote_name}/{head_name}");
    if !ref_exists(repo, &target_full) {
        fatal(1, format!("error: Not a valid ref: {target_full}"));
    }

    let target_name: gix::refs::FullName = target_full
        .as_str()
        .try_into()
        .unwrap_or_else(|_| fatal(1, format!("error: Could not set up {head_full}")));
    let head_name_ref: gix::refs::FullName = head_full
        .as_str()
        .try_into()
        .unwrap_or_else(|_| fatal(1, format!("error: Could not set up {head_full}")));
    let edit = gix::refs::transaction::RefEdit::new(
        head_name_ref,
        gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                mode: gix::refs::transaction::RefLog::AndReference,
                force_create_reflog: false,
                message: gix::bstr::BString::from("remote set-head"),
            },
            expected: gix::refs::transaction::PreviousValue::Any,
            new: gix::refs::Target::Symbolic(target_name),
        },
    );
    if repo.edit_reference(edit).is_err() {
        fatal(1, format!("error: Could not set up {head_full}"));
    }

    if auto {
        // Wording follows the system Git used as the parity oracle on
        // the build host (newer Git reports the previous HEAD value).
        println!("{remote_name}/HEAD set to {head_name}");
    }

    if cfg.is_some_and(|cfg| cfg.follow_remote_head_always) {
        write_remote_key(repo, &remote_name, "followremotehead", "warn")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_refspec_forms() {
        let spec = parse_refspec("+refs/heads/*:refs/remotes/origin/*");
        assert!(spec.force && !spec.negative);
        assert_eq!(
            forward_map(&spec, "refs/heads/main/topic"),
            Some("refs/remotes/origin/main/topic".to_owned())
        );
        assert_eq!(
            reverse_map(&spec, "refs/remotes/origin/main"),
            Some("refs/heads/main".to_owned())
        );
        assert_eq!(forward_map(&spec, "refs/tags/v1"), None);

        let neg = parse_refspec("^refs/heads/main");
        assert!(neg.negative);
        assert_eq!(
            pattern_capture(&neg.src, "refs/heads/main"),
            Some(String::new())
        );

        let matching = parse_refspec(":");
        assert!(matching.is_matching());
        let delete = parse_refspec(":refs/heads/old");
        assert_eq!(delete.dst.as_deref(), Some("refs/heads/old"));

        let src_only = parse_refspec("refs/heads/main");
        assert_eq!(
            forward_map(&src_only, "refs/heads/main"),
            Some("refs/heads/main".to_owned())
        );
    }

    #[test]
    fn pattern_capture_handles_prefix_and_suffix() {
        assert_eq!(
            pattern_capture("refs/heads/*-x", "refs/heads/a-x"),
            Some("a".to_owned())
        );
        assert_eq!(pattern_capture("refs/heads/*-x", "refs/heads/a-y"), None);
        assert_eq!(pattern_capture("a*c", "ac"), Some(String::new()));
        assert_eq!(pattern_capture("a*c", "ab"), None);
    }

    #[test]
    fn classifies_local_and_transport_urls() {
        let base = std::path::Path::new("/repo");
        let local = |url: &str| local_path_for_url(url, base);
        assert_eq!(
            local("../upstream"),
            Some(std::path::PathBuf::from("/repo/../upstream"))
        );
        assert_eq!(
            local("/srv/repo.git"),
            Some(std::path::PathBuf::from("/srv/repo.git"))
        );
        assert_eq!(
            local("file:///srv/repo.git"),
            Some(std::path::PathBuf::from("/srv/repo.git"))
        );
        assert_eq!(
            local("file:///srv/my%20repo"),
            Some(std::path::PathBuf::from("/srv/my repo"))
        );
        assert_eq!(local("https://example.invalid/r.git"), None);
        assert_eq!(local("ssh://git@example.invalid/r.git"), None);
        assert_eq!(local("git@example.invalid:r.git"), None);
        assert_eq!(local("example.invalid:r.git"), None);
    }

    #[test]
    fn parses_rebase_values() {
        let parse = |v: Option<&str>| parse_rebase(&v.map(str::to_owned));
        assert_eq!(parse(None), RebaseKind::True);
        assert_eq!(parse(Some("true")), RebaseKind::True);
        assert_eq!(parse(Some("false")), RebaseKind::False);
        assert_eq!(parse(Some("interactive")), RebaseKind::Interactive);
        assert_eq!(parse(Some("merges")), RebaseKind::Merges);
        assert_eq!(parse(Some("bogus")), RebaseKind::Invalid);
        assert!(parse(Some("interactive")).applies());
        assert!(!parse(Some("bogus")).applies());
    }
}

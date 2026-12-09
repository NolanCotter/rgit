//! `rgit clone`, `rgit fetch`, and `rgit push`.
//!
//! Clone and fetch are implemented natively with gitoxide's blocking
//! network client (`gix::prepare_clone`, `Remote::connect` +
//! `prepare_fetch`), which speaks protocol v2 (downgrading as needed),
//! negotiates packs, and writes objects and remote-tracking refs itself.
//! Credentials are never handled here: the transport obtains them through
//! the repository's configured credential helpers (and SSH through the
//! system `ssh` program/config, as gitoxide does).
//!
//! gitoxide 0.91 ships no push (send-pack) API, so push is implemented
//! directly on top of gix-transport's blocking transport trait: we force
//! protocol v0/v1, read the receive-pack advertisement, send ref updates
//! plus a pack we generate ourselves (non-deltified, which is always valid
//! for `git-receive-pack`), and parse the `report-status` reply. Only
//! fast-forward updates are accepted unless `--force` (or a `+` refspec)
//! is given; when the remote tip cannot be verified locally the push is
//! refused rather than guessed. HTTP(S) push goes through the same code
//! path (the HTTP transport is service-agnostic), with credentials from
//! the configured helpers via `gix_protocol::handshake`.
//!
//! This module also provides the live ref advertisement used by
//! `rgit remote show`/`prune`/`set-head --auto` for non-local remotes
//! ([`query_remote_refs`]): a handshake (protocol v0/v1 refs, or a v2
//! `ls-refs` request) that lists refs without downloading any objects.
//!
//! This module lives only in `rgit-full`, keeping the hot `rgit` binary
//! small.

use anyhow::{Context, Result, bail};
use bstr::{BStr, ByteSlice};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const CLONE_USAGE: &str = "\
usage: rgit clone [--bare] [--no-checkout] [-b <branch>] [--depth <n>] <repository> [<directory>]

Clone a repository into a new directory (native gitoxide transport).";
const FETCH_USAGE: &str = "\
usage: rgit fetch [--all] [--prune] [--dry-run] [<remote> [<refspec>...]]

Download objects and refs from a remote (native gitoxide transport).";
const PUSH_USAGE: &str = "\
usage: rgit push [--force] [--dry-run] [--delete] [--all] [--tags] [--no-follow-tags] [-u] [<remote> [<refspec>...]]

Update remote refs along with objects. Only fast-forward updates are
allowed unless --force is given.";

// ---------------------------------------------------------------- clone

struct CloneOpts {
    bare: bool,
    checkout: bool,
    branch: Option<String>,
    depth: Option<u32>,
    origin: String,
    url: String,
    dir: Option<String>,
    tags: Option<bool>,
    configs: Vec<String>,
}

pub fn clone(args: Vec<OsString>) -> Result<()> {
    let Some(opts) = parse_clone_args(&args)? else {
        println!("{CLONE_USAGE}");
        return Ok(());
    };
    run_clone(&opts)
}

fn parse_clone_args(args: &[OsString]) -> Result<Option<CloneOpts>> {
    let mut opts = CloneOpts {
        bare: false,
        checkout: true,
        branch: None,
        depth: None,
        origin: "origin".to_owned(),
        url: String::new(),
        dir: None,
        tags: None,
        configs: Vec::new(),
    };
    let mut operands: Vec<String> = Vec::new();
    let mut single_branch = false;
    let mut iter = args.iter();
    let mut parse_options = true;
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => parse_options = false,
                "--bare" => opts.bare = true,
                "-n" | "--no-checkout" => opts.checkout = false,
                "--single-branch" => single_branch = true,
                "--mirror" => bail!("`git clone --mirror` is not supported by rgit yet"),
                "--recurse-submodules"
                | "--separate-git-dir"
                | "--shared"
                | "-s"
                | "--reference"
                | "--reference-if-able"
                | "--filter"
                | "--sparse"
                | "--template"
                | "--local"
                | "-l"
                | "--no-local"
                | "--no-hardlinks"
                | "--ipv4"
                | "--ipv6" => {
                    bail!("unsupported clone option `{arg}`");
                }
                "-o" | "--origin" => {
                    let name = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("option `{arg}` requires a remote name"))?;
                    opts.origin = name.to_string_lossy().into_owned();
                }
                "-b" | "--branch" => {
                    let name = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("option `{arg}` requires a branch name"))?;
                    opts.branch = Some(name.to_string_lossy().into_owned());
                }
                "--depth" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("option `--depth` requires a number"))?;
                    opts.depth = Some(parse_depth(&value.to_string_lossy())?);
                }
                "-c" | "--config" => {
                    let value = iter.next().ok_or_else(|| {
                        anyhow::anyhow!("option `{arg}` requires a key=value pair")
                    })?;
                    opts.configs.push(value.to_string_lossy().into_owned());
                }
                "--tags" => opts.tags = Some(true),
                "--no-tags" => opts.tags = Some(false),
                _ => {
                    if let Some(rest) = arg.strip_prefix("--origin=") {
                        opts.origin = rest.to_owned();
                    } else if let Some(rest) = arg.strip_prefix("--branch=") {
                        opts.branch = Some(rest.to_owned());
                    } else if let Some(rest) = arg.strip_prefix("--depth=") {
                        opts.depth = Some(parse_depth(rest)?);
                    } else if let Some(rest) = arg.strip_prefix("--config=") {
                        opts.configs.push(rest.to_owned());
                    } else if let Some(rest) = arg.strip_prefix("-c") {
                        opts.configs.push(rest.to_owned());
                    } else if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported clone option `{arg}`\n\n{CLONE_USAGE}");
                    } else {
                        operands.push(arg.into_owned());
                    }
                }
            }
        } else {
            operands.push(arg.into_owned());
        }
    }
    match operands.len() {
        0 => bail!("you must specify a repository to clone\n\n{CLONE_USAGE}"),
        1 => opts.url = operands.remove(0),
        2 => {
            opts.url = operands.remove(0);
            opts.dir = Some(operands.remove(0));
        }
        _ => bail!("too many arguments for `rgit clone`\n\n{CLONE_USAGE}"),
    }
    if single_branch && opts.branch.is_none() && opts.depth.is_none() {
        bail!("`--single-branch` without `--branch` or `--depth` is not supported yet");
    }
    Ok(Some(opts))
}

fn parse_depth(text: &str) -> Result<u32> {
    let depth: u32 = text
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid depth '{text}'"))?;
    if depth == 0 {
        bail!("depth must be at least 1");
    }
    Ok(depth)
}

fn run_clone(opts: &CloneOpts) -> Result<()> {
    let dir = match &opts.dir {
        Some(dir) => dir.clone(),
        None => derive_dir_name(&opts.url)?,
    };
    let dest = PathBuf::from(&dir);
    if dest.exists() {
        let is_empty_dir = dest.is_dir()
            && std::fs::read_dir(&dest)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
        if !is_empty_dir {
            bail!("fatal: destination path '{dir}' already exists and is not an empty directory.");
        }
    }
    if opts.bare {
        eprintln!("Cloning into bare repository '{dir}'...");
    } else {
        eprintln!("Cloning into '{dir}'...");
    }

    let mut prep = if opts.bare {
        gix::prepare_clone_bare(opts.url.as_str(), &dest)
    } else {
        gix::prepare_clone(opts.url.as_str(), &dest)
    }
    .with_context(|| format!("failed to prepare clone of '{}'", opts.url))?;
    prep = prep.with_remote_name(opts.origin.as_str())?;
    if let Some(branch) = &opts.branch {
        prep = prep.with_ref_name(Some(branch.as_str()))?;
    }
    if let Some(depth) = opts.depth {
        prep = prep.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(
            std::num::NonZeroU32::new(depth).expect("depth != 0 checked during parsing"),
        ));
    }
    if let Some(tags) = opts.tags {
        let fetch_tags = if tags {
            gix::remote::fetch::Tags::All
        } else {
            gix::remote::fetch::Tags::None
        };
        prep = prep.configure_remote(move |remote| Ok(remote.with_fetch_tags(fetch_tags)));
    }

    let interrupt = AtomicBool::new(false);
    let repo = if opts.bare || !opts.checkout {
        let (repo, _outcome) = prep.fetch_only(gix::progress::Discard, &interrupt)?;
        repo
    } else {
        let (mut checkout, _outcome) =
            prep.fetch_then_checkout(gix::progress::Discard, &interrupt)?;
        let (repo, _outcome) = checkout.main_worktree(gix::progress::Discard, &interrupt)?;
        if interrupt.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("clone interrupted during checkout");
        }
        repo
    };

    if repo.head().map(|head| head.is_unborn()).unwrap_or(false) {
        eprintln!("warning: You appear to have cloned an empty repository.");
    }
    for cfg in &opts.configs {
        let Some((key, value)) = cfg.split_once('=') else {
            bail!("invalid config `{cfg}`: expected key=value");
        };
        let parsed = crate::config::parse_key(key)?;
        crate::config::edit_config_file(
            &repo.git_dir().join("config"),
            &parsed,
            Some(value),
            false,
            false,
        )?;
    }
    Ok(())
}

/// Derive the default clone directory from a URL/path, mirroring Git:
/// basename after the last `/` (or `:` for scp-style), sans trailing
/// slashes and a trailing `.git`.
fn derive_dir_name(url: &str) -> Result<String> {
    let trimmed = url.trim_end_matches('/');
    let after_slash = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let base = match after_slash.rfind(':') {
        Some(idx) if !trimmed.contains('/') => &after_slash[idx + 1..],
        _ => after_slash,
    };
    let mut name = base.strip_suffix(".git").unwrap_or(base);
    if name.is_empty() || name == "." {
        // e.g. `rgit clone .` — use the canonical directory name.
        if let Ok(canonical) = std::fs::canonicalize(url)
            && let Some(file_name) = canonical
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        {
            name = &file_name;
            if let Some(stripped) = name.strip_suffix(".git") {
                return Ok(stripped.to_owned());
            }
            return Ok(name.to_owned());
        }
        bail!(
            "cannot guess the directory name from '{url}': specify the clone directory explicitly"
        );
    }
    Ok(name.to_owned())
}

// ---------------------------------------------------------------- fetch

struct FetchOpts {
    remote: Option<String>,
    refspecs: Vec<String>,
    all: bool,
    prune: bool,
    dry_run: bool,
    quiet: bool,
    force: bool,
    tags: Option<bool>,
}

pub fn fetch(args: Vec<OsString>) -> Result<()> {
    let Some(opts) = parse_fetch_args(&args)? else {
        println!("{FETCH_USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("fatal: not in a git directory")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    let remotes: Vec<String> = if opts.all {
        repo.remote_names()
            .iter()
            .map(|name| name.to_str_lossy().into_owned())
            .collect()
    } else {
        match &opts.remote {
            Some(remote) => vec![remote.clone()],
            None => match repo.remote_default_name(gix::remote::Direction::Fetch) {
                Some(name) => vec![name.to_str_lossy().into_owned()],
                None => bail!("error: No configured remote"),
            },
        }
    };
    if remotes.is_empty() {
        return Ok(());
    }
    for remote in &remotes {
        fetch_one(&repo, remote, &opts)?;
    }
    Ok(())
}

fn parse_fetch_args(args: &[OsString]) -> Result<Option<FetchOpts>> {
    let mut opts = FetchOpts {
        remote: None,
        refspecs: Vec::new(),
        all: false,
        prune: false,
        dry_run: false,
        quiet: false,
        force: false,
        tags: None,
    };
    let iter = args.iter();
    let mut parse_options = true;
    for raw in iter {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => parse_options = false,
                "--all" => opts.all = true,
                "--prune" => opts.prune = true,
                "--no-prune" => opts.prune = false,
                "-n" | "--dry-run" => opts.dry_run = true,
                "-q" | "--quiet" => opts.quiet = true,
                "-f" | "--force" => opts.force = true,
                "--tags" => opts.tags = Some(true),
                "--no-tags" => opts.tags = Some(false),
                "--verbose" | "-v" | "--progress" | "--no-progress" | "--update-head-ok" | "-u" => {
                }
                "--recurse-submodules"
                | "--deepen"
                | "--depth"
                | "--shallow-since"
                | "--shallow-exclude"
                | "--negotiation-tip"
                | "--filter"
                | "--server-option"
                | "--include-tag"
                | "--prune-tags"
                | "--atomic"
                | "--ipv4"
                | "--ipv6" => {
                    bail!("unsupported fetch option `{arg}`\n\n{FETCH_USAGE}");
                }
                _ => {
                    if arg.starts_with("--depth=") || arg.starts_with("--filter=") {
                        bail!("unsupported fetch option `{arg}`\n\n{FETCH_USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported fetch argument `{arg}`\n\n{FETCH_USAGE}");
                    }
                    push_fetch_operand(&mut opts, arg.into_owned());
                }
            }
        } else {
            push_fetch_operand(&mut opts, arg.into_owned());
        }
    }
    if opts.all && opts.remote.is_some() {
        bail!("`--all` cannot be combined with a remote\n\n{FETCH_USAGE}");
    }
    Ok(Some(opts))
}

fn push_fetch_operand(opts: &mut FetchOpts, operand: String) {
    if opts.remote.is_none() && opts.refspecs.is_empty() {
        opts.remote = Some(operand);
    } else {
        opts.refspecs.push(operand);
    }
}

fn is_configured_remote(repo: &gix::Repository, name: &str) -> bool {
    repo.remote_names()
        .iter()
        .any(|remote| remote.to_str_lossy() == name)
}

/// Resolve a fetch/push remote argument to a `Remote`, reporting whether it
/// is a configured name (so tracking refs can be maintained).
fn resolve_remote<'repo>(
    repo: &'repo gix::Repository,
    arg: &str,
) -> Result<(Option<String>, gix::Remote<'repo>)> {
    if is_configured_remote(repo, arg) {
        Ok((Some(arg.to_owned()), repo.find_remote(arg)?))
    } else if looks_like_url_or_path(arg) {
        Ok((None, repo.remote_at(arg)?))
    } else {
        bail!("error: No such remote '{arg}'")
    }
}

fn looks_like_url_or_path(arg: &str) -> bool {
    arg.contains("://")
        || arg.starts_with(['/', '.', '~'])
        || (arg.contains('@') && arg.contains(':'))
        || Path::new(arg).exists()
        || arg.contains('/')
}

fn fetch_one(repo: &gix::Repository, remote_arg: &str, opts: &FetchOpts) -> Result<()> {
    let (remote_name, remote) = resolve_remote(repo, remote_arg)?;
    let mut remote = remote;
    if let Some(tags) = opts.tags {
        remote = remote.with_fetch_tags(if tags {
            gix::remote::fetch::Tags::All
        } else {
            gix::remote::fetch::Tags::None
        });
    }
    let display_url = remote
        .url(gix::remote::Direction::Fetch)
        .map(|url| url.to_bstring().to_str_lossy().into_owned())
        .unwrap_or_else(|| remote_arg.to_owned());

    let extra_refspecs: Vec<gix::refspec::RefSpec> = opts
        .refspecs
        .iter()
        .map(|spec| {
            gix::refspec::parse(
                BStr::new(spec.as_str()),
                gix::refspec::parse::Operation::Fetch,
            )
            .map(|spec| spec.to_owned())
            .with_context(|| format!("invalid fetch refspec '{spec}'"))
        })
        .collect::<Result<Vec<_>>>()?;
    if !extra_refspecs.is_empty() {
        // Explicit refspecs replace the configured ones for this fetch,
        // matching Git.
        remote.replace_refspecs(std::iter::empty::<&BStr>(), gix::remote::Direction::Fetch)?;
    } else if opts.force {
        force_refspecs(&mut remote, gix::remote::Direction::Fetch);
    }

    let before = remote_name
        .as_deref()
        .map(|name| snapshot_refs(repo, &format!("refs/remotes/{name}/")))
        .unwrap_or_default();
    let tags_before = snapshot_refs(repo, "refs/tags/");

    let refmap_options = gix::remote::ref_map::Options {
        extra_refspecs,
        ..Default::default()
    };
    let connection = remote.connect(gix::remote::Direction::Fetch)?;
    let prepare = connection.prepare_fetch(gix::progress::Discard, refmap_options)?;

    if opts.dry_run {
        if !opts.quiet {
            eprintln!("From {display_url}");
            for update in dry_run_updates(repo, &before, &tags_before, prepare.ref_map()) {
                eprintln!("{update}");
            }
        }
        return Ok(());
    }

    let interrupt = AtomicBool::new(false);
    let outcome = prepare.receive(gix::progress::Discard, &interrupt)?;
    let ref_map = outcome.ref_map.clone();

    // Prune remote-tracking refs whose remote branch disappeared.
    let mut pruned: Vec<String> = Vec::new();
    if opts.prune
        && let Some(name) = &remote_name
    {
        let advertised = advertised_remote_branches(&ref_map, name);
        let prefix = format!("refs/remotes/{name}/");
        for full_name in before.keys() {
            let short = full_name
                .strip_prefix(&prefix)
                .unwrap_or(full_name.as_str());
            if !advertised.contains(short) {
                delete_ref(repo, full_name)?;
                pruned.push(full_name.clone());
            }
        }
    }

    write_fetch_head(repo, &ref_map, &display_url);

    if !opts.quiet {
        eprintln!("From {display_url}");
        let after = remote_name
            .as_deref()
            .map(|name| snapshot_refs(repo, &format!("refs/remotes/{name}/")))
            .unwrap_or_default();
        let tags_after = snapshot_refs(repo, "refs/tags/");
        for line in diff_lines(&before, &after, "refs/remotes/") {
            eprintln!("{line}");
        }
        for line in diff_tag_lines(&tags_before, &tags_after) {
            if opts.tags != Some(false) {
                eprintln!("{line}");
            }
        }
        for full_name in &pruned {
            let short = tracking_display_name(full_name);
            eprintln!(" - [deleted]         (none) -> {short}");
        }
    }
    Ok(())
}

fn force_refspecs(remote: &mut gix::Remote<'_>, direction: gix::remote::Direction) {
    let specs: Vec<String> = remote
        .refspecs(direction)
        .iter()
        .map(|spec| {
            let text = refspec_text(spec);
            if text.starts_with('+') {
                text
            } else {
                format!("+{text}")
            }
        })
        .collect();
    let _ = remote.replace_refspecs(specs.iter().map(|spec| spec.as_str()), direction);
}

/// Snapshot all refs under `prefix`: full refname -> object id.
/// Symbolic refs (e.g. `refs/remotes/<name>/HEAD`) are skipped:
/// `Reference::id` panics on them.
fn snapshot_refs(repo: &gix::Repository, prefix: &str) -> BTreeMap<String, gix::ObjectId> {
    let mut out = BTreeMap::new();
    let Ok(refs) = repo.references() else {
        return out;
    };
    let Ok(mut iter) = refs.all() else {
        return out;
    };
    for item in &mut iter {
        let Ok(reference) = item else { continue };
        let name = reference.name().as_bstr().to_str_lossy().into_owned();
        if name.starts_with(prefix)
            && let Some(oid) = reference_object_id(&reference)
        {
            out.insert(name, oid);
        }
    }
    out
}

fn reference_object_id(reference: &gix::Reference<'_>) -> Option<gix::ObjectId> {
    match reference.target() {
        gix::refs::TargetRef::Object(id) => Some(detach_oid(id)),
        gix::refs::TargetRef::Symbolic(_) => None,
    }
}

fn delete_ref(repo: &gix::Repository, full_name: &str) -> Result<()> {
    let Ok(name_ref) = gix::refs::FullName::try_from(full_name) else {
        return Ok(());
    };
    let edit = gix::refs::transaction::RefEdit::new(
        name_ref,
        gix::refs::transaction::Change::Delete {
            expected: gix::refs::transaction::PreviousValue::MustExist,
            log: gix::refs::transaction::RefLog::AndReference,
        },
    );
    repo.edit_reference(edit)
        .with_context(|| format!("failed to delete {full_name}"))?;
    Ok(())
}

/// Branch short names the remote still advertises for this remote, derived
/// from the fetch ref-map mappings into `refs/remotes/<name>/`.
fn advertised_remote_branches(
    ref_map: &gix::remote::fetch::RefMap,
    remote_name: &str,
) -> BTreeSet<String> {
    let prefix = format!("refs/remotes/{remote_name}/");
    let mut out = BTreeSet::new();
    for mapping in &ref_map.mappings {
        let Some(local) = &mapping.local else {
            continue;
        };
        let local = local.to_str_lossy();
        if let Some(short) = local.strip_prefix(&prefix) {
            out.insert(short.to_owned());
        }
    }
    out
}

/// `refs/remotes/origin/main` -> `origin/main`; other names unchanged.
fn tracking_display_name(full_name: &str) -> String {
    full_name
        .strip_prefix("refs/remotes/")
        .unwrap_or(full_name)
        .to_owned()
}

fn diff_lines(
    before: &BTreeMap<String, gix::ObjectId>,
    after: &BTreeMap<String, gix::ObjectId>,
    _kind_prefix: &str,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, new_oid) in after {
        let display = tracking_display_name(name);
        let branch = display
            .rsplit_once('/')
            .map(|(_, short)| short.to_owned())
            .unwrap_or_else(|| display.clone());
        match before.get(name) {
            None => lines.push(format!(" * [new branch]      {branch} -> {display}")),
            Some(old_oid) if old_oid != new_oid => lines.push(format!(
                "   {}..{}  {branch} -> {display}",
                short_id(*old_oid),
                short_id(*new_oid)
            )),
            _ => {}
        }
    }
    lines
}

fn diff_tag_lines(
    before: &BTreeMap<String, gix::ObjectId>,
    after: &BTreeMap<String, gix::ObjectId>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, new_oid) in after {
        let short = name.strip_prefix("refs/tags/").unwrap_or(name);
        match before.get(name) {
            None => lines.push(format!(" * [new tag]         {short} -> {short}")),
            Some(old_oid) if old_oid != new_oid => lines.push(format!(
                "   {}..{}  {short} -> {short}",
                short_id(*old_oid),
                short_id(*new_oid)
            )),
            _ => {}
        }
    }
    lines
}

fn dry_run_updates(
    _repo: &gix::Repository,
    before: &BTreeMap<String, gix::ObjectId>,
    tags_before: &BTreeMap<String, gix::ObjectId>,
    ref_map: &gix::remote::fetch::RefMap,
) -> Vec<String> {
    let mut lines = Vec::new();
    for mapping in &ref_map.mappings {
        let (Some(remote_name), Some(local)) = (mapping.remote.as_name(), &mapping.local) else {
            continue;
        };
        let Some(new_oid) = mapping.remote.as_id().map(detach_oid) else {
            continue;
        };
        let local = local.to_str_lossy().into_owned();
        let remote_name = remote_name.to_str_lossy().into_owned();
        let (old_map, is_tag, display_dst) = if let Some(short) = local.strip_prefix("refs/tags/") {
            (tags_before, true, short.to_owned())
        } else {
            (before, false, tracking_display_name(&local))
        };
        let remote_short = remote_name
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        match old_map.get(&local) {
            None => {
                if is_tag {
                    lines.push(format!(
                        " * [new tag]         {remote_short} -> {display_dst}"
                    ));
                } else {
                    lines.push(format!(
                        " * [new branch]      {remote_short} -> {display_dst}"
                    ));
                }
            }
            Some(old_oid) if *old_oid != new_oid => {
                lines.push(format!(
                    "   {}..{}  {remote_short} -> {display_dst}",
                    short_id(*old_oid),
                    short_id(new_oid)
                ));
            }
            _ => {}
        }
    }
    lines
}

fn write_fetch_head(repo: &gix::Repository, ref_map: &gix::remote::fetch::RefMap, url: &str) {
    let mut content = String::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for mapping in &ref_map.mappings {
        let Some(remote) = mapping.remote.as_name() else {
            continue;
        };
        let Some(oid) = mapping.remote.as_id() else {
            continue;
        };
        let remote = remote.to_str_lossy();
        let description = if let Some(branch) = remote.strip_prefix("refs/heads/") {
            format!("branch '{branch}' of {url}")
        } else if let Some(tag) = remote.strip_prefix("refs/tags/") {
            format!("tag '{tag}' of {url}")
        } else {
            format!("{remote} of {url}")
        };
        let line = format!("{}\t\t{description}\n", detach_oid(oid));
        if seen.insert(line.clone()) {
            content.push_str(&line);
        }
    }
    if content.is_empty() {
        return;
    }
    let path = repo.git_dir().join("FETCH_HEAD");
    let _ = std::fs::write(path, content);
}

fn short_id(id: gix::ObjectId) -> String {
    id.to_string()[..7].to_owned()
}

/// Convert a borrowed `gix_hash::Id` into an owned `ObjectId`.
fn detach_oid(id: &gix::hash::oid) -> gix::ObjectId {
    id.to_owned()
}

/// Render a parsed refspec back into `+src:dst` text form (gitoxide's
/// `RefSpec` has no `Display`).
fn refspec_text(spec: &gix::refspec::RefSpec) -> String {
    let spec_ref = spec.to_ref();
    let mut text = String::new();
    if spec.allow_non_fast_forward() {
        text.push('+');
    }
    if let Some(src) = spec_ref.source() {
        text.push_str(&src.to_str_lossy());
    }
    if let Some(dst) = spec_ref.destination() {
        text.push(':');
        text.push_str(&dst.to_str_lossy());
    }
    text
}

// ------------------------------------------------- remote ref query

/// One ref as advertised by a remote: its full name, the object id it
/// points at (`None` for an unborn symbolic ref such as the `HEAD` of an
/// empty repository), and its symbolic target when it is a symref.
pub(crate) struct AdvertisedRef {
    pub(crate) name: String,
    pub(crate) oid: Option<gix::ObjectId>,
    pub(crate) sym_target: Option<String>,
}

/// The refs a remote advertises, plus its `HEAD` state extracted from
/// the advertisement: `head_symref` is the target of a symbolic remote
/// `HEAD` (e.g. `refs/heads/main`), `head_oid` the object id remote
/// `HEAD` resolves to (a detached `HEAD`, or the target of a symbolic
/// one). Either may be `None` when the server advertises neither.
pub(crate) struct RemoteSnapshot {
    pub(crate) refs: Vec<AdvertisedRef>,
    pub(crate) head_symref: Option<String>,
    pub(crate) head_oid: Option<gix::ObjectId>,
}

/// Query the configured fetch URL of `remote_name` for its live refs,
/// without downloading any objects. This is the `ls-remote`-equivalent
/// used by `rgit remote show` (queried), `prune`, and `set-head --auto`
/// for non-local remotes; local-path remotes never reach this function.
///
/// The connection setup mirrors the push path below (sanitized URL,
/// configured transport options and credential helpers); the protocol
/// version comes from configuration (`protocol.version`, default v2).
/// Protocol v0/v1 servers send the refs as part of the handshake,
/// v2 servers answer an additional `ls-refs` request.
pub(crate) fn query_remote_refs(
    repo: &gix::Repository,
    remote_name: &str,
) -> Result<RemoteSnapshot> {
    let remote = repo
        .find_remote(remote_name)
        .with_context(|| format!("remote '{remote_name}' is not configured"))?;
    let (connect_url, version) =
        remote.sanitized_url_and_version(gix::remote::Direction::Fetch)?;
    let ssh_options = repo.ssh_connect_options().unwrap_or_default();
    let mut transport = gix_transport::client::blocking_io::connect::connect(
        connect_url.clone(),
        gix_transport::client::blocking_io::connect::Options {
            version,
            ssh: ssh_options,
            trace: false,
        },
    )
    .with_context(|| format!("failed to connect to remote '{remote_name}'"))?;
    {
        use gix_transport::client::TransportWithoutIO as _;
        let url_bytes = transport.to_url().into_owned();
        if let Some(config) =
            repo.transport_options(url_bytes.as_bstr(), Some(BStr::new(remote_name)))?
        {
            transport.configure(&*config)?;
        }
    }
    let (mut cascade, _action, prompt_opts) = repo
        .config_snapshot()
        .credential_helpers(connect_url.clone())?;
    let authenticate = move |action| cascade.invoke(action, prompt_opts.clone());
    let mut progress = gix::progress::Discard;
    let mut handshake = gix_protocol::handshake(
        &mut transport,
        gix_transport::Service::UploadPack,
        authenticate,
        Vec::new(),
        &mut progress,
    )
    .with_context(|| format!("failed to query remote '{remote_name}' (upload-pack handshake)"))?;

    // Protocol v0/v1 already delivered the refs with the handshake; v2
    // requires an explicit `ls-refs` request, without ref prefixes so
    // that HEAD and every ref are listed, symrefs and peeled targets
    // included.
    let refs = match handshake.refs.take() {
        Some(refs) => refs,
        None => {
            let command = gix_protocol::LsRefsCommand::new(
                None,
                &handshake.capabilities,
                ("agent", Some("rgit/0.1.0".to_owned())),
            );
            command
                .invoke_blocking(&mut transport, &mut progress, false)
                .with_context(|| format!("failed to list refs of remote '{remote_name}'"))?
        }
    };
    Ok(snapshot_from_advertised_refs(refs))
}

/// Convert a handshake/`ls-refs` ref list into a [`RemoteSnapshot`]:
/// peeled tag entries are dropped (the tag ref itself carries the tag
/// object id) and the remote `HEAD` is reported out-of-band instead of
/// as a regular ref, matching how the local-path reader treats it.
fn snapshot_from_advertised_refs(refs: Vec<gix_protocol::handshake::Ref>) -> RemoteSnapshot {
    let mut snapshot = RemoteSnapshot {
        refs: Vec::new(),
        head_symref: None,
        head_oid: None,
    };
    for reference in refs {
        match reference {
            gix_protocol::handshake::Ref::Peeled { .. } => {}
            gix_protocol::handshake::Ref::Direct {
                full_ref_name,
                object,
            } => {
                let name = full_ref_name.to_str_lossy().into_owned();
                if name == "HEAD" {
                    snapshot.head_oid = Some(detach_oid(&object));
                } else {
                    snapshot.refs.push(AdvertisedRef {
                        name,
                        oid: Some(detach_oid(&object)),
                        sym_target: None,
                    });
                }
            }
            gix_protocol::handshake::Ref::Symbolic {
                full_ref_name,
                target,
                tag,
                object,
            } => {
                let name = full_ref_name.to_str_lossy().into_owned();
                let target = target.to_str_lossy().into_owned();
                let oid = tag.unwrap_or(object);
                if name == "HEAD" {
                    snapshot.head_symref = Some(target);
                    snapshot.head_oid = Some(oid);
                } else {
                    snapshot.refs.push(AdvertisedRef {
                        name,
                        oid: Some(oid),
                        sym_target: Some(target),
                    });
                }
            }
            gix_protocol::handshake::Ref::Unborn {
                full_ref_name,
                target,
            } => {
                if full_ref_name.to_str_lossy() == "HEAD" {
                    snapshot.head_symref = Some(target.to_str_lossy().into_owned());
                    snapshot.head_oid = None;
                }
            }
        }
    }
    snapshot
}

// ----------------------------------------------------------------- push

struct PushOpts {
    remote: Option<String>,
    refspecs: Vec<String>,
    force: bool,
    dry_run: bool,
    delete: bool,
    all_branches: bool,
    tags: bool,
    follow_tags: bool,
    set_upstream: bool,
}

#[derive(Clone, Debug)]
struct RefUpdate {
    /// What to print left of `->` (short branch/tag name, `HEAD`, or `(none)`).
    src_display: String,
    /// Full destination refname.
    dst: String,
    /// New value; `None` = delete.
    new: Option<gix::ObjectId>,
    /// Advertised current remote value, `None` if the ref does not exist remotely.
    old: Option<gix::ObjectId>,
    force: bool,
}

pub fn push(args: Vec<OsString>) -> Result<()> {
    let Some(opts) = parse_push_args(&args)? else {
        println!("{PUSH_USAGE}");
        return Ok(());
    };
    run_push(&opts)
}

fn parse_push_args(args: &[OsString]) -> Result<Option<PushOpts>> {
    let mut opts = PushOpts {
        remote: None,
        refspecs: Vec::new(),
        force: false,
        dry_run: false,
        delete: false,
        all_branches: false,
        tags: false,
        follow_tags: true,
        set_upstream: false,
    };
    let iter = args.iter();
    let mut parse_options = true;
    for raw in iter {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => parse_options = false,
                "-f" | "--force" => opts.force = true,
                "-n" | "--dry-run" => opts.dry_run = true,
                "-d" | "--delete" => opts.delete = true,
                "--all" => opts.all_branches = true,
                "--tags" => opts.tags = true,
                "--no-follow-tags" => opts.follow_tags = false,
                "-u" | "--set-upstream" => opts.set_upstream = true,
                "--force-with-lease"
                | "--force-if-includes"
                | "--mirror"
                | "--prune"
                | "--porcelain"
                | "--signed"
                | "--push-option"
                | "--recurse-submodules"
                | "--atomic"
                | "--ipv4"
                | "--ipv6"
                | "--no-verify"
                | "--verify" => {
                    bail!("unsupported push option `{arg}`\n\n{PUSH_USAGE}");
                }
                "--follow-tags" => opts.follow_tags = true,
                _ => {
                    if arg.starts_with("--force-with-lease=") || arg.starts_with("--push-option=") {
                        bail!("unsupported push option `{arg}`\n\n{PUSH_USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        // Combined short flags like `-uf` or `-n`.
                        if arg.starts_with("--") {
                            bail!("unsupported push argument `{arg}`\n\n{PUSH_USAGE}");
                        }
                        for ch in arg[1..].chars() {
                            match ch {
                                'f' => opts.force = true,
                                'n' => opts.dry_run = true,
                                'd' => opts.delete = true,
                                'u' => opts.set_upstream = true,
                                'v' => {}
                                _ => bail!("unsupported push flag `-{ch}`\n\n{PUSH_USAGE}"),
                            }
                        }
                    } else if opts.remote.is_none() && opts.refspecs.is_empty() {
                        opts.remote = Some(arg.into_owned());
                    } else {
                        opts.refspecs.push(arg.into_owned());
                    }
                }
            }
        } else if opts.remote.is_none() && opts.refspecs.is_empty() {
            opts.remote = Some(arg.into_owned());
        } else {
            opts.refspecs.push(arg.into_owned());
        }
    }
    Ok(Some(opts))
}

fn run_push(opts: &PushOpts) -> Result<()> {
    let repo = gix::discover(".").context("fatal: not in a git directory")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;

    // Determine the remote: explicit argument, else branch.<name>.pushRemote,
    // else remote.pushDefault / the default-naming rules of gitoxide.
    let (remote_name, remote_arg): (Option<String>, String) = match &opts.remote {
        Some(arg) => {
            if is_configured_remote(&repo, arg) {
                (Some(arg.clone()), arg.clone())
            } else {
                (None, arg.clone())
            }
        }
        None => {
            let current = crate::branch::current_branch(&repo);
            let push_remote = current.as_deref().and_then(|branch| {
                repo.config_snapshot()
                    .string(format!("branch.{branch}.pushRemote").as_str())
                    .map(|value| String::from_utf8_lossy(&value).into_owned())
            });
            let name = push_remote
                .filter(|name| is_configured_remote(&repo, name))
                .or_else(|| {
                    repo.remote_default_name(gix::remote::Direction::Push)
                        .map(|name| name.to_str_lossy().into_owned())
                });
            match name {
                Some(name) => (Some(name.clone()), name),
                None => bail!("fatal: No remote configured to push to."),
            }
        }
    };
    let remote = match &remote_name {
        Some(name) => repo.find_remote(name.as_str())?,
        None => repo.remote_at(remote_arg.as_str())?,
    };
    let (connect_url, _version) = remote.sanitized_url_and_version(gix::remote::Direction::Push)?;
    let display_url = remote
        .url(gix::remote::Direction::Push)
        .map(|url| url.to_bstring().to_str_lossy().into_owned())
        .unwrap_or_else(|| remote_arg.clone());

    // Connect + handshake (receive-pack). Credentials/configured helpers are
    // applied exactly like gitoxide's fetch path does.
    let ssh_options = repo.ssh_connect_options().unwrap_or_default();
    let mut transport = gix_transport::client::blocking_io::connect::connect(
        connect_url.clone(),
        gix_transport::client::blocking_io::connect::Options {
            version: gix_transport::Protocol::V1,
            ssh: ssh_options,
            trace: false,
        },
    )?;
    {
        use gix_transport::client::TransportWithoutIO as _;
        let url_bytes = transport.to_url().into_owned();
        if let Some(config) =
            repo.transport_options(url_bytes.as_bstr(), remote_name.as_deref().map(BStr::new))?
        {
            transport.configure(&*config)?;
        }
    }
    let (mut cascade, _action, prompt_opts) = repo
        .config_snapshot()
        .credential_helpers(connect_url.clone())?;
    let authenticate = move |action| cascade.invoke(action, prompt_opts.clone());
    let mut progress = gix::progress::Discard;
    let handshake = gix_protocol::handshake(
        &mut transport,
        gix_transport::Service::ReceivePack,
        authenticate,
        Vec::new(),
        &mut progress,
    )
    .context("failed to connect to remote (receive-pack handshake)")?;
    let capabilities = handshake.capabilities;
    let mut advertised: BTreeMap<String, gix::ObjectId> = BTreeMap::new();
    for reference in handshake.refs.unwrap_or_default() {
        if matches!(reference, gix_protocol::handshake::Ref::Peeled { .. }) {
            continue;
        }
        let (name, target, _peeled) = reference.unpack();
        if let Some(target) = target {
            advertised.insert(name.to_str_lossy().into_owned(), detach_oid(target));
        }
    }

    let mut updates = resolve_push_updates(&repo, &remote, opts, &advertised)?;
    // Fill in advertised old values (explicit-refspec resolution does not
    // know them), then drop no-op updates, like Git.
    for update in &mut updates {
        if update.old.is_none() {
            update.old = advertised.get(&update.dst).copied();
        }
        if opts.force {
            update.force = true;
        }
    }
    updates.retain(|update| match (&update.old, &update.new) {
        (Some(old), Some(new)) => old != new,
        _ => true,
    });
    if updates.is_empty() {
        eprintln!("Everything up-to-date");
        return Ok(());
    }

    // Fast-forward / tag-clobber safety, checked natively before sending
    // anything. Refused pushes must not touch the remote at all.
    for update in &updates {
        validate_update(&repo, update)?;
    }

    if opts.dry_run {
        eprintln!("To {display_url}");
        for update in &updates {
            eprintln!("{}", format_update_line(&repo, update));
        }
        return Ok(());
    }

    // Build the pack from objects reachable from the new tips that the
    // remote does not already advertise.
    let needs_pack = updates.iter().any(|update| update.new.is_some());
    let pack: Vec<u8> = if needs_pack {
        let mut include: BTreeMap<gix::ObjectId, gix::object::Kind> = BTreeMap::new();
        let new_tips: Vec<gix::ObjectId> = updates.iter().filter_map(|update| update.new).collect();
        collect_objects(&repo, &new_tips, false, &mut include)?;
        let mut exclude: BTreeMap<gix::ObjectId, gix::object::Kind> = BTreeMap::new();
        let advertised_tips: Vec<gix::ObjectId> = advertised.values().copied().collect();
        collect_objects(&repo, &advertised_tips, true, &mut exclude)?;
        include.retain(|oid, _| !exclude.contains_key(oid));
        write_pack(&repo, &include)?
    } else {
        Vec::new()
    };

    // Capability negotiation: only what the server advertised. We never
    // request side-band, so the report-status reply stays plain pkt-lines.
    let mut caps: Vec<&str> = Vec::new();
    if capabilities.contains("report-status") {
        caps.push("report-status");
    }
    if capabilities.contains("delete-refs") {
        caps.push("delete-refs");
    }
    let null = null_oid(repo.object_hash());
    use gix_transport::client::blocking_io::Transport as _;
    let mut writer = transport.request(
        gix_transport::client::WriteMode::Binary,
        gix_transport::client::MessageKind::ResponseEnd,
        false,
    )?;
    for (index, update) in updates.iter().enumerate() {
        let old = update.old.unwrap_or(null);
        let new = update.new.unwrap_or(null);
        let mut line = format!("{old} {new} {}\0", update.dst);
        if index == 0 {
            line.push_str(&caps.join(" "));
        }
        writer.write_all(line.as_bytes())?;
    }
    writer.write_message(gix_transport::client::MessageKind::Flush)?;
    let (mut raw_writer, mut reader) = writer.into_parts();
    if needs_pack {
        raw_writer.write_all(&pack)?;
    }
    drop(raw_writer);

    let mut failures: Vec<String> = Vec::new();
    let mut succeeded: BTreeSet<String> = BTreeSet::new();
    if caps.contains(&"report-status") {
        loop {
            let Some(line) = reader.readline() else { break };
            let line = line
                .map_err(anyhow::Error::new)
                .context("failed to read push report from remote")?
                .map_err(anyhow::Error::new)
                .context("failed to read push report from remote")?;
            match line {
                gix_transport::packetline::PacketLineRef::Data(data) => {
                    let text = String::from_utf8_lossy(data)
                        .trim_end_matches(['\n', '\r'])
                        .to_owned();
                    if let Some(rest) = text.strip_prefix("ok ") {
                        succeeded.insert(rest.trim().to_owned());
                    } else if let Some(rest) = text.strip_prefix("ng ") {
                        failures.push(rest.trim().to_owned());
                    } else if text == "unpack ok" {
                        // fine
                    } else if let Some(rest) = text.strip_prefix("unpack ") {
                        failures.push(format!("unpack failed: {rest}"));
                    } else if !text.is_empty() {
                        failures.push(text);
                    }
                }
                gix_transport::packetline::PacketLineRef::Flush => break,
                _ => {}
            }
        }
    }

    eprintln!("To {display_url}");
    for update in &updates {
        if failures.is_empty() || succeeded.contains(&update.dst) {
            eprintln!("{}", format_update_line(&repo, update));
        }
    }
    if !failures.is_empty() {
        bail!(
            "failed to push some refs to '{display_url}': {}",
            failures.join("; ")
        );
    }

    // Maintain remote-tracking refs and (optionally) upstream config.
    if let Some(name) = &remote_name {
        for update in &updates {
            if let Some(branch) = update.dst.strip_prefix("refs/heads/") {
                let tracking = format!("refs/remotes/{name}/{branch}");
                match update.new {
                    Some(new) => {
                        let _ = repo.reference(
                            tracking.as_str(),
                            new,
                            gix::refs::transaction::PreviousValue::Any,
                            format!("push: {display_url}").as_str(),
                        );
                    }
                    None => {
                        let _ = delete_ref(&repo, &tracking);
                    }
                }
            }
        }
        if opts.set_upstream
            && let Some(current) = crate::branch::current_branch(&repo)
        {
            set_upstream_config(&repo, &current, name);
        }
    }
    Ok(())
}

fn null_oid(kind: gix::hash::Kind) -> gix::ObjectId {
    gix::hash::ObjectId::null(kind)
}

fn format_update_line(repo: &gix::Repository, update: &RefUpdate) -> String {
    match (update.old, update.new) {
        (None, Some(_)) => {
            let label = if update.dst.starts_with("refs/tags/") {
                "[new tag]"
            } else {
                "[new branch]"
            };
            format!(
                " * {label:<18}{} -> {}",
                update.src_display,
                update.dst_short()
            )
        }
        (Some(_), None) => format!(" - [deleted]         (none) -> {}", update.dst_short()),
        (Some(old), Some(new)) => {
            if update.force && !is_ancestor(repo, old, new) {
                format!(
                    " + {}...{}  {} -> {} (forced update)",
                    short_id(old),
                    short_id(new),
                    update.src_display,
                    update.dst_short()
                )
            } else {
                format!(
                    "   {}..{}  {} -> {}",
                    short_id(old),
                    short_id(new),
                    update.src_display,
                    update.dst_short()
                )
            }
        }
        (None, None) => format!("{} -> {}", update.src_display, update.dst_short()),
    }
}

impl RefUpdate {
    fn dst_short(&self) -> String {
        self.dst
            .strip_prefix("refs/heads/")
            .or_else(|| self.dst.strip_prefix("refs/tags/"))
            .unwrap_or(&self.dst)
            .to_owned()
    }
}

fn validate_update(repo: &gix::Repository, update: &RefUpdate) -> Result<()> {
    let Some(new) = update.new else {
        if update.old.is_none() {
            bail!(
                "error: unable to delete '{}': remote ref does not exist",
                update.dst
            );
        }
        return Ok(());
    };
    if repo.find_object(new).is_err() {
        bail!("error: object {} does not exist locally", new);
    }
    let Some(old) = update.old else {
        return Ok(());
    };
    if old == new || update.force {
        return Ok(());
    }
    if update.dst.starts_with("refs/tags/") {
        bail!(
            "error: tag '{}' already exists on the remote (refusing to clobber; use --force to overwrite)",
            update.dst_short()
        );
    }
    if update.dst.starts_with("refs/heads/") && !is_ancestor(repo, old, new) {
        bail!(
            "error: {} ({}) is not a fast-forward of the remote {} ({}); refusing non-fast-forward update (use --force to overwrite)",
            update.src_display,
            short_id(new),
            update.dst_short(),
            short_id(old)
        );
    }
    Ok(())
}

/// True if `old` is an ancestor of (or equal to) `new`. Returns false when
/// either side cannot be peeled to a local commit — callers treat that as
/// "cannot prove fast-forward", which is the conservative answer.
fn is_ancestor(repo: &gix::Repository, old: gix::ObjectId, new: gix::ObjectId) -> bool {
    if old == new {
        return true;
    }
    let Ok(old_commit) = repo.find_object(old).and_then(|obj| obj.peel_to_commit()) else {
        return false;
    };
    let Ok(new_commit) = repo.find_object(new).and_then(|obj| obj.peel_to_commit()) else {
        return false;
    };
    if old_commit.id == new_commit.id {
        return true;
    }
    let Ok(walk) = repo.rev_walk([new_commit.id]).all() else {
        return false;
    };
    walk.filter_map(|info| info.ok())
        .any(|info| info.id().detach() == old_commit.id)
}

fn set_upstream_config(repo: &gix::Repository, branch: &str, remote_name: &str) {
    let path = repo.git_dir().join("config");
    if let Ok(key) = crate::config::parse_key(&format!("branch.{branch}.remote")) {
        let _ = crate::config::edit_config_file(&path, &key, Some(remote_name), false, false);
    }
    // merge ref: the same-named remote branch (what a simple push used).
    let merge = format!("refs/heads/{branch}");
    if let Ok(key) = crate::config::parse_key(&format!("branch.{branch}.merge")) {
        let _ = crate::config::edit_config_file(&path, &key, Some(&merge), false, false);
    }
}

/// Resolve the requested push into concrete ref updates.
fn resolve_push_updates(
    repo: &gix::Repository,
    remote: &gix::Remote<'_>,
    opts: &PushOpts,
    advertised: &BTreeMap<String, gix::ObjectId>,
) -> Result<Vec<RefUpdate>> {
    let mut updates: Vec<RefUpdate> = Vec::new();

    let push_one = |src_display: String,
                    dst: String,
                    new: Option<gix::ObjectId>,
                    force: bool,
                    updates: &mut Vec<RefUpdate>| {
        if updates.iter().any(|u| u.dst == dst) {
            bail!("error: multiple refspecs push to '{dst}'");
        }
        updates.push(RefUpdate {
            src_display,
            dst: dst.clone(),
            new,
            old: advertised.get(&dst).copied(),
            force: force || opts.force,
        });
        Ok::<(), anyhow::Error>(())
    };

    if opts.delete {
        for spec in &opts.refspecs {
            let dst = expand_delete_dst(repo, advertised, spec)?;
            push_one("(none)".to_owned(), dst, None, false, &mut updates)?;
        }
        if updates.is_empty() {
            bail!("--delete requires at least one ref to delete");
        }
        return Ok(updates);
    }

    if opts.all_branches {
        for (name, oid) in local_refs(repo, "refs/heads/") {
            let short = name.strip_prefix("refs/heads/").unwrap_or(&name).to_owned();
            push_one(short, name, Some(oid), false, &mut updates)?;
        }
    }
    if opts.tags {
        for (name, oid) in local_refs(repo, "refs/tags/") {
            let short = name.strip_prefix("refs/tags/").unwrap_or(&name).to_owned();
            push_one(short, name, Some(oid), false, &mut updates)?;
        }
    }

    if !opts.refspecs.is_empty() {
        for spec in &opts.refspecs {
            resolve_refspec(repo, spec, advertised, &mut updates)?;
        }
    } else if !opts.all_branches && !opts.tags {
        // No explicit refspecs: configured push refspecs win, then
        // push.default logic.
        let configured: Vec<String> = remote
            .refspecs(gix::remote::Direction::Push)
            .iter()
            .map(refspec_text)
            .collect();
        if !configured.is_empty() {
            for spec in &configured {
                resolve_refspec(repo, spec, advertised, &mut updates)?;
            }
        } else {
            resolve_default_push(repo, advertised, &mut updates)?;
        }
    }

    if opts.follow_tags && opts.refspecs.is_empty() && !opts.tags {
        add_follow_tags(repo, advertised, &mut updates)?;
    }
    Ok(updates)
}

fn expand_delete_dst(
    repo: &gix::Repository,
    advertised: &BTreeMap<String, gix::ObjectId>,
    spec: &str,
) -> Result<String> {
    let force_only = spec.strip_prefix('+').unwrap_or(spec);
    if force_only.starts_with("refs/") {
        return Ok(force_only.to_owned());
    }
    let branch = format!("refs/heads/{force_only}");
    let tag = format!("refs/tags/{force_only}");
    if advertised.contains_key(&branch) || repo.find_reference(branch.as_str()).is_ok() {
        return Ok(branch);
    }
    if advertised.contains_key(&tag) || repo.find_reference(tag.as_str()).is_ok() {
        return Ok(tag);
    }
    bail!("error: unable to delete '{spec}': remote ref does not exist");
}

fn resolve_refspec(
    repo: &gix::Repository,
    spec: &str,
    advertised: &BTreeMap<String, gix::ObjectId>,
    updates: &mut Vec<RefUpdate>,
) -> Result<()> {
    let (force, rest) = match spec.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, spec),
    };
    let (src, dst_spec) = match rest.split_once(':') {
        Some((src, dst)) => (src, Some(dst)),
        None => (rest, None),
    };
    if src.is_empty() {
        // Deletion via `:dst`.
        let dst = dst_spec.expect("colon present");
        bail_if_unknown_delete(advertised, dst)?;
        push_update(updates, "(none)".to_owned(), dst.to_owned(), None, force);
        return Ok(());
    }
    // Wildcard refspec expansion.
    if src.contains('*') {
        let dst_pattern = dst_spec.ok_or_else(|| {
            anyhow::anyhow!("invalid refspec '{spec}': wildcard source requires a destination")
        })?;
        return resolve_wildcard_refspec(repo, src, dst_pattern, force, advertised, updates);
    }
    let (oid, src_display, default_dst) = resolve_push_source(repo, src)?;
    let dst = match dst_spec {
        Some(dst) => {
            if dst.contains('*') {
                bail!("invalid refspec '{spec}': wildcard destination without wildcard source");
            }
            dst.to_owned()
        }
        None => default_dst.ok_or_else(|| {
            anyhow::anyhow!("invalid refspec '{spec}': destination refspec must be specified for a non-ref source")
        })?,
    };
    if gix::refs::FullName::try_from(dst.as_str()).is_err() {
        bail!("invalid destination refspec '{dst}'");
    }
    push_update(updates, src_display, dst.clone(), Some(oid), force);
    Ok(())
}

fn push_update(
    updates: &mut Vec<RefUpdate>,
    src_display: String,
    dst: String,
    new: Option<gix::ObjectId>,
    force: bool,
) {
    updates.retain(|u| u.dst != dst);
    updates.push(RefUpdate {
        src_display,
        dst,
        new,
        old: None, // filled by caller-side advertised lookup below
        force,
    });
}

fn bail_if_unknown_delete(advertised: &BTreeMap<String, gix::ObjectId>, dst: &str) -> Result<()> {
    if !advertised.contains_key(dst) {
        bail!("error: unable to delete '{dst}': remote ref does not exist");
    }
    Ok(())
}

fn resolve_wildcard_refspec(
    repo: &gix::Repository,
    src_pattern: &str,
    dst_pattern: &str,
    force: bool,
    advertised: &BTreeMap<String, gix::ObjectId>,
    updates: &mut Vec<RefUpdate>,
) -> Result<()> {
    let (src_pre, src_suf) = split_wildcard(src_pattern)?;
    let (dst_pre, dst_suf) = split_wildcard(dst_pattern)?;
    let mut matched = 0;
    for (name, oid) in all_local_refs(repo) {
        let Some(middle) = match_wildcard(&name, src_pre, src_suf) else {
            continue;
        };
        let dst = format!("{dst_pre}{middle}{dst_suf}");
        if updates.iter().any(|u| u.dst == dst) {
            continue;
        }
        let short = name
            .strip_prefix("refs/heads/")
            .or_else(|| name.strip_prefix("refs/tags/"))
            .unwrap_or(&name)
            .to_owned();
        updates.push(RefUpdate {
            src_display: short,
            dst: dst.clone(),
            new: Some(oid),
            old: advertised.get(&dst).copied(),
            force,
        });
        matched += 1;
    }
    if matched == 0 {
        bail!("error: no matching references for refspec '{src_pattern}:{dst_pattern}'");
    }
    Ok(())
}

fn split_wildcard(pattern: &str) -> Result<(&str, &str)> {
    let mut parts = pattern.splitn(2, '*');
    let pre = parts.next().unwrap_or(pattern);
    let suf = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("invalid wildcard refspec '{pattern}'"))?;
    if suf.contains('*') {
        bail!("invalid wildcard refspec '{pattern}': only one '*' is supported");
    }
    Ok((pre, suf))
}

fn match_wildcard(name: &str, pre: &str, suf: &str) -> Option<String> {
    let middle = name.strip_prefix(pre)?.strip_suffix(suf)?;
    (!middle.is_empty()).then(|| middle.to_owned())
}

/// Resolve a push source to (object id, display name, default destination).
fn resolve_push_source(
    repo: &gix::Repository,
    src: &str,
) -> Result<(gix::ObjectId, String, Option<String>)> {
    if src == "HEAD" {
        let oid = repo
            .rev_parse_single("HEAD")
            .map(|id| id.detach())
            .context("HEAD does not point at a commit")?;
        let default_dst =
            crate::branch::current_branch(repo).map(|branch| format!("refs/heads/{branch}"));
        return Ok((oid, "HEAD".to_owned(), default_dst));
    }
    if src.starts_with("refs/") {
        let oid = repo
            .rev_parse_single(src)
            .map(|id| id.detach())
            .with_context(|| format!("src refspec {src} does not match any"))?;
        return Ok((oid, src.to_owned(), Some(src.to_owned())));
    }
    let branch_ref = format!("refs/heads/{src}");
    if repo.find_reference(branch_ref.as_str()).is_ok() {
        let oid = repo.rev_parse_single(branch_ref.as_str())?.detach();
        return Ok((oid, src.to_owned(), Some(branch_ref)));
    }
    let tag_ref = format!("refs/tags/{src}");
    if repo.find_reference(tag_ref.as_str()).is_ok() {
        let oid = repo.rev_parse_single(tag_ref.as_str())?.detach();
        return Ok((oid, src.to_owned(), Some(tag_ref)));
    }
    // Fallback: any revision (abbreviated oid, HEAD~1, ...). Git requires
    // an explicit destination for these.
    let oid = repo
        .rev_parse_single(src)
        .map(|id| id.detach())
        .with_context(|| format!("src refspec {src} does not match any"))?;
    Ok((oid, src.to_owned(), None))
}

fn resolve_default_push(
    repo: &gix::Repository,
    advertised: &BTreeMap<String, gix::ObjectId>,
    updates: &mut Vec<RefUpdate>,
) -> Result<()> {
    let default = repo
        .config_snapshot()
        .string("push.default")
        .map(|value| String::from_utf8_lossy(&value).into_owned())
        .unwrap_or_else(|| "simple".to_owned());
    let snapshot = repo.config_snapshot();
    match default.to_ascii_lowercase().as_str() {
        "nothing" => {
            bail!("error: push.default is 'nothing' and no refspecs were provided")
        }
        "matching" => {
            for (name, oid) in local_refs(repo, "refs/heads/") {
                if advertised.contains_key(&name) {
                    let short = name.strip_prefix("refs/heads/").unwrap_or(&name).to_owned();
                    updates.push(RefUpdate {
                        src_display: short,
                        dst: name.clone(),
                        new: Some(oid),
                        old: advertised.get(&name).copied(),
                        force: false,
                    });
                }
            }
        }
        "current" | "upstream" | "simple" => {
            let current = crate::branch::current_branch(repo).ok_or_else(|| {
                anyhow::anyhow!("you are not on a branch; specify a refspec explicitly")
            })?;
            let oid = repo
                .rev_parse_single(format!("refs/heads/{current}").as_str())?
                .detach();
            let dst = match default.to_ascii_lowercase().as_str() {
                "upstream" => snapshot
                    .string(format!("branch.{current}.merge").as_str())
                    .map(|value| String::from_utf8_lossy(&value).into_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!("the current branch {current} has no upstream branch")
                    })?,
                "simple" => {
                    if let Some(merge) = snapshot.string(format!("branch.{current}.merge").as_str())
                    {
                        let merge = String::from_utf8_lossy(&merge).into_owned();
                        let merge_short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
                        if merge_short != current {
                            bail!(
                                "error: the destination you provided is not a full refspec or of form refs/heads/<src>:<dst>\n\
                                 hint: push.default is 'simple' but the current branch pushes to '{merge_short}'.\n\
                                 hint: use `push.default = current` or `upstream` to push the current branch."
                            );
                        }
                    }
                    format!("refs/heads/{current}")
                }
                _ => format!("refs/heads/{current}"),
            };
            updates.push(RefUpdate {
                src_display: current,
                dst: dst.clone(),
                new: Some(oid),
                old: advertised.get(&dst).copied(),
                force: false,
            });
        }
        other => bail!("error: unknown push.default value '{other}'"),
    }
    Ok(())
}

/// Git's default tag following: local tags not on the remote whose target
/// is reachable from a pushed tip.
fn add_follow_tags(
    repo: &gix::Repository,
    advertised: &BTreeMap<String, gix::ObjectId>,
    updates: &mut Vec<RefUpdate>,
) -> Result<()> {
    let tips: Vec<gix::ObjectId> = updates.iter().filter_map(|u| u.new).collect();
    if tips.is_empty() {
        return Ok(());
    }
    for (name, oid) in local_refs(repo, "refs/tags/") {
        if advertised.contains_key(&name) || updates.iter().any(|u| u.dst == name) {
            continue;
        }
        let reachable = tips.iter().any(|tip| is_ancestor(repo, oid, *tip));
        if reachable {
            let short = name.strip_prefix("refs/tags/").unwrap_or(&name).to_owned();
            updates.push(RefUpdate {
                src_display: short,
                dst: name,
                new: Some(oid),
                old: None,
                force: false,
            });
        }
    }
    Ok(())
}

fn local_refs(repo: &gix::Repository, prefix: &str) -> Vec<(String, gix::ObjectId)> {
    all_local_refs(repo)
        .into_iter()
        .filter(|(name, _)| name.starts_with(prefix))
        .collect()
}

fn all_local_refs(repo: &gix::Repository) -> Vec<(String, gix::ObjectId)> {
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
        if name == "HEAD" {
            continue;
        }
        let Some(oid) = reference_object_id(&reference) else {
            continue;
        };
        out.push((name, oid));
    }
    out
}

/// Collect every object reachable from `tips` (commits, trees, blobs,
/// tags), skipping gitlinks. With `tolerate_missing`, tips/subtrees that
/// are not present locally are skipped (used for remote-side excludes).
fn collect_objects(
    repo: &gix::Repository,
    tips: &[gix::ObjectId],
    tolerate_missing: bool,
    out: &mut BTreeMap<gix::ObjectId, gix::object::Kind>,
) -> Result<()> {
    let mut stack: Vec<gix::ObjectId> = tips.to_vec();
    while let Some(id) = stack.pop() {
        if id.is_null() || out.contains_key(&id) {
            continue;
        }
        let object = match repo.find_object(id) {
            Ok(object) => object,
            Err(err) => {
                if tolerate_missing {
                    continue;
                }
                return Err(err).context(format!("object {id} is missing locally"));
            }
        };
        out.insert(id, object.kind);
        match object.kind {
            gix::object::Kind::Commit => {
                let commit = repo.find_commit(id)?;
                stack.push(commit.tree_id()?.detach());
                for parent in commit.parent_ids() {
                    stack.push(parent.detach());
                }
            }
            gix::object::Kind::Tree => {
                let tree = repo.find_tree(id)?;
                for entry in tree.iter() {
                    let entry = entry?;
                    if !entry.inner.mode.is_commit() {
                        stack.push(detach_oid(entry.inner.oid));
                    }
                }
            }
            gix::object::Kind::Tag => {
                let tag = repo.find_tag(id)?;
                stack.push(tag.target_id()?.detach());
            }
            gix::object::Kind::Blob => {}
        }
    }
    Ok(())
}

/// Write a (non-deltified) pack containing exactly `objects`. Non-deltified
/// packs are larger but always accepted by `git-receive-pack`, and delta
/// bases outside the pack (thin packs) are impossible by construction.
fn write_pack(
    repo: &gix::Repository,
    objects: &BTreeMap<gix::ObjectId, gix::object::Kind>,
) -> Result<Vec<u8>> {
    let mut pack: Vec<u8> = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(objects.len() as u32).to_be_bytes());
    for (id, kind) in objects {
        let object = repo.find_object(*id)?;
        let mut header: Vec<u8> = Vec::new();
        write_entry_header(*kind, object.data.len() as u64, &mut header);
        pack.extend_from_slice(&header);
        let mut deflater =
            gix_zlib::stream::deflate::Write::new(&mut pack, gix_zlib::Compression::BEST_SPEED);
        deflater.write_all(&object.data)?;
        deflater.flush()?;
        drop(deflater);
    }
    let mut hasher = gix_hash::hasher(repo.object_hash());
    hasher.update(&pack);
    let digest = hasher.try_finalize().context("failed to hash pack")?;
    pack.extend_from_slice(digest.as_slice());
    Ok(pack)
}

fn write_entry_header(kind: gix::object::Kind, size: u64, out: &mut Vec<u8>) {
    use gix::object::Kind;
    let ty: u8 = match kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    };
    let mut size = size;
    let mut first = (ty << 4) | ((size & 0x0f) as u8);
    size >>= 4;
    if size > 0 {
        first |= 0x80;
    }
    out.push(first);
    while size > 0 {
        let mut byte = (size & 0x7f) as u8;
        size >>= 7;
        if size > 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

// ------------------------------------------------------------- utilities

#[cfg(test)]
fn wants_help(args: &[OsString]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn help_is_detected() {
        assert!(wants_help(&args(&["--help"])));
        assert!(!wants_help(&args(&["origin"])));
    }

    #[test]
    fn clone_dir_name_derivation() {
        assert_eq!(
            derive_dir_name("https://github.com/org/repo.git").unwrap(),
            "repo"
        );
        assert_eq!(
            derive_dir_name("https://github.com/org/repo").unwrap(),
            "repo"
        );
        assert_eq!(
            derive_dir_name("https://github.com/org/repo.git/").unwrap(),
            "repo"
        );
        assert_eq!(
            derive_dir_name("git@github.com:org/repo.git").unwrap(),
            "repo"
        );
        assert_eq!(derive_dir_name("/tmp/src.git").unwrap(), "src");
        assert_eq!(derive_dir_name("../relative/path").unwrap(), "path");
    }

    #[test]
    fn clone_args_parse() {
        let opts = parse_clone_args(&args(&[
            "--bare", "-b", "main", "--depth", "3", "url", "dir",
        ]))
        .unwrap()
        .expect("opts");
        assert!(opts.bare);
        assert_eq!(opts.branch.as_deref(), Some("main"));
        assert_eq!(opts.depth, Some(3));
        assert_eq!(opts.url, "url");
        assert_eq!(opts.dir.as_deref(), Some("dir"));
        assert!(parse_clone_args(&args(&["--depth=0", "url"])).is_err());
        assert!(parse_clone_args(&args(&["--bogus", "url"])).is_err());
    }

    #[test]
    fn fetch_args_parse() {
        let opts = parse_fetch_args(&args(&["--prune", "origin", "main:refs/heads/main"]))
            .unwrap()
            .expect("opts");
        assert!(opts.prune);
        assert_eq!(opts.remote.as_deref(), Some("origin"));
        assert_eq!(opts.refspecs, ["main:refs/heads/main"]);
        assert!(parse_fetch_args(&args(&["--bogus"])).is_err());
    }

    #[test]
    fn push_args_parse() {
        let opts = parse_push_args(&args(&["-f", "-n", "origin", "main"]))
            .unwrap()
            .expect("opts");
        assert!(opts.force && opts.dry_run);
        assert_eq!(opts.remote.as_deref(), Some("origin"));
        assert_eq!(opts.refspecs, ["main"]);
        let opts = parse_push_args(&args(&["origin", "--delete", "old"]))
            .unwrap()
            .expect("opts");
        assert!(opts.delete);
        assert!(parse_push_args(&args(&["--mirror", "origin"])).is_err());
    }

    #[test]
    fn pack_header_encoding() {
        let mut out = Vec::new();
        write_entry_header(gix::object::Kind::Blob, 5, &mut out);
        assert_eq!(out, [0x35]);
        let mut out = Vec::new();
        write_entry_header(gix::object::Kind::Commit, 300, &mut out);
        // type 1, size 300 = 0b100101100: low 4 bits 1100 | type<<4 | cont = 0x9c, rest 0x12
        assert_eq!(out, [0x9c, 0x12]);
        let mut out = Vec::new();
        write_entry_header(gix::object::Kind::Tree, 0, &mut out);
        assert_eq!(out, [0x20]);
    }

    #[test]
    fn wildcard_matching() {
        assert_eq!(
            match_wildcard("refs/heads/feat/x", "refs/heads/", ""),
            Some("feat/x".into())
        );
        assert_eq!(match_wildcard("refs/heads/main", "refs/heads/fe", ""), None);
        assert_eq!(split_wildcard("refs/heads/*").unwrap(), ("refs/heads/", ""));
    }
}

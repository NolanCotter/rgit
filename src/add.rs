//! Fast `rgit add`.
//!
//! # Supported surface
//!
//! * Explicit files and symlinks (the link itself, never its target).
//! * Explicit directories, `.`, and recursion below them.
//! * `-A` / `--all`: scan the whole worktree (or, when pathspecs are also
//!   given, those paths) and stage deletions of tracked files that are
//!   missing from disk. With no pathspec the scope is the worktree root.
//! * `-u` / `--update`: like `-A`'s update half — only already-tracked
//!   files are refreshed and deletions staged; untracked files are not
//!   added. With no pathspec the scope is the whole worktree.
//! * `-f` / `--force`: add files even when an exclude pattern matches.
//! * `-v` / `--verbose`, `-q` / `--quiet`, `-n` / `--dry-run`.
//! * `--` terminates option parsing; paths may be non-UTF-8 byte strings
//!   on Unix (handled as raw `OsString` bytes end to end).
//!
//! # Semantics and limitations (deliberate, not parity claims)
//!
//! * Index access goes through the shared [`crate::index`] contract
//!   (`open_or_empty`, `upsert_entry`, `remove_entry`, `write_index`).
//!   The index is written only when every input succeeded and something
//!   actually changed; on error the on-disk index is left untouched
//!   (already-written blobs may become orphans, exactly as with C Git).
//! * Regular-file blobs go through gix's Git-compatible clean-filter
//!   pipeline, including text/EOL conversion, `ident`, working-tree
//!   encodings, and configured external clean filters. Missing or failing
//!   filter programs are errors rather than silent raw-byte fallbacks.
//!   Symlinks are stored as their raw target bytes without filtering.
//! * Modes: `100644` regular, `100755` when any owner-execute bit is set,
//!   `120000` symlink. Stat data comes from a single
//!   `gix_index::fs::Metadata::from_path_no_follow` per file, converted
//!   with `Stat::from_fs` — semantically the same call the shared
//!   `crate::index::stat_for_path` helper wraps, but stat-ing once gives
//!   us type, execute bit, and index stat together (stat-efficient).
//! * Unchanged tracked files are recognised by an exact stat match plus
//!   a non-racy check (`mtime.secs >= index timestamp` means racy, the
//!   same rule as `Stat::is_racy` with default options) and are not
//!   re-hashed. This makes `add -A` on a clean tree O(stat) only.
//! * Ignore and attribute handling use a shared gix attribute stack
//!   (`.gitignore`, `.gitattributes`, `$GIT_DIR/info/exclude` and
//!   `$GIT_COMMON_DIR/info/attributes`, plus configured global files).
//!   Tracked files are never
//!   treated as ignored. Explicitly named files that are ignored are an
//!   error unless `-f` is given (C Git behaviour); ignored files found
//!   by directory recursion / `-A` are skipped silently. If the exclude
//!   stack cannot be built or a path cannot be queried (e.g. it passes
//!   through a symlinked directory), the path is treated as *not*
//!   excluded and a warning is emitted once — this is a documented
//!   deviation, not full parity.
//! * `.git` components are always skipped (or rejected when named
//!   explicitly). Symlinked directories are not descended during scans;
//!   a symlink *leaf* is added as a symlink. Explicit paths that pass
//!   through a symlinked directory are canonicalised (parent-resolved)
//!   and are rejected when the result escapes the worktree.
//! * Embedded repositories / submodules are not turned into gitlinks:
//!   scans skip directories containing `.git`, and naming one explicitly
//!   is an error. Tracked gitlink entries are never deleted by `-A`.
//! * An explicit pathspec for a tracked file that no longer exists stages
//!   its removal (like `git add --update` for that path); an explicit
//!   pathspec matching nothing on disk and nothing tracked is an error.
//! * Directory scans do not follow symlinks, special files (fifo/socket/
//!   device) are skipped in scans and rejected when named explicitly,
//!   and candidate processing is sequential and sorted by relative path:
//!   `gix::Repository` handles are thread-local, so blob writing stays on
//!   one thread (hashing is the bottleneck anyway), while the walk uses
//!   `DirEntry::file_type` (d_type) to classify entries stat-free.

use anyhow::{Context, Result, bail};
use gix::bstr::{BStr, BString};
use gix_index::entry::{Mode, Stat};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};

const USAGE: &str = "usage: rgit add [-A|--all] [-u|--update] [-f|--force] [-v|--verbose] [-n|--dry-run] [--] [<path>...]";

#[derive(Debug, Default)]
struct Opts {
    all: bool,
    update_only: bool,
    force: bool,
    verbose: bool,
    quiet: bool,
    dry_run: bool,
    help: bool,
    paths: Vec<OsString>,
}

fn parse_args(args: Vec<OsString>) -> Result<Opts> {
    let mut opts = Opts::default();
    let mut end_of_opts = false;
    for arg in args {
        if end_of_opts {
            opts.paths.push(arg);
            continue;
        }
        let lossy = arg.to_string_lossy();
        if lossy == "--" {
            end_of_opts = true;
            continue;
        }
        if lossy == "-h" || lossy == "--help" {
            opts.help = true;
            continue;
        }
        // Long options. Exact byte comparison is fine: an option-looking
        // non-UTF-8 arg falls through to being treated as a path below
        // only when it does not start with '-'; a non-UTF-8 arg starting
        // with '-' is rejected as unknown, matching other CLIs.
        match lossy.as_ref() {
            "--all" => opts.all = true,
            "--update" => opts.update_only = true,
            "--force" => opts.force = true,
            "--verbose" => {
                opts.verbose = true;
                opts.quiet = false;
            }
            "--quiet" => {
                opts.quiet = true;
                opts.verbose = false;
            }
            "--dry-run" => opts.dry_run = true,
            _ => {
                if lossy.starts_with('-') && lossy.len() > 1 && arg_is_ascii(&arg) {
                    // Combined short options, e.g. `-Afv`.
                    let mut ok = true;
                    for ch in lossy[1..].chars() {
                        match ch {
                            'A' => opts.all = true,
                            'u' => opts.update_only = true,
                            'f' => opts.force = true,
                            'v' => {
                                opts.verbose = true;
                                opts.quiet = false;
                            }
                            'q' => {
                                opts.quiet = true;
                                opts.verbose = false;
                            }
                            'n' => opts.dry_run = true,
                            'h' => opts.help = true,
                            _ => ok = false,
                        }
                    }
                    if !ok {
                        bail!("unknown option `{lossy}`\n{USAGE}");
                    }
                } else {
                    opts.paths.push(arg);
                }
            }
        }
    }
    Ok(opts)
}

fn arg_is_ascii(arg: &OsString) -> bool {
    arg.to_string_lossy()
        .as_bytes()
        .iter()
        .all(|b| b.is_ascii())
}

/// Raw bytes of an OS string / path segment. On Unix this is lossless for
/// arbitrary filename bytes; elsewhere it falls back to lossy UTF-8.
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

/// Build a native path from raw relative-path bytes (`/`-separated on Unix).
fn path_from_rel_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        PathBuf::from(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn bstring(bytes: &[u8]) -> BString {
    BStr::new(bytes).to_owned()
}

/// Lexically normalise `path` (made absolute against `cwd`) without
/// touching the filesystem: `.` is dropped, `..` pops one component.
fn normalize_absolute(path: &Path, cwd: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::Prefix(_) => {}
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

/// Join a relative prefix and one name with `/` (byte-level; names come
/// from `read_dir` and may be non-UTF-8).
fn join_rel(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        let mut v = Vec::with_capacity(prefix.len() + 1 + name.len());
        v.extend_from_slice(prefix);
        v.push(b'/');
        v.extend_from_slice(name);
        v
    }
}

/// Convert the `path` produced by stripping a prefix into the
/// repository-relative slash-separated byte form used by the index.
fn rel_bytes_from_path(path: &Path) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(name) => {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(&os_bytes(name));
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                // Should not happen for canonicalised/stripped paths; keep
                // it visible so `validate_rel` rejects it.
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(b"..");
            }
        }
    }
    out
}

/// Validate a repository-relative path about to enter the index.
fn validate_rel(rel: &[u8]) -> Result<()> {
    if rel.is_empty() {
        return Ok(()); // the worktree root prefix
    }
    if rel.first() == Some(&b'/') {
        bail!("absolute path is not allowed in the index");
    }
    if rel.contains(&0) {
        bail!("path contains a NUL byte");
    }
    for comp in rel.split(|b| *b == b'/') {
        if comp.is_empty() || comp == b"." || comp == b".." {
            bail!("path contains an empty, `.` or `..` component");
        }
        if comp == b".git" {
            bail!("path contains a `.git` component");
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Tracked {
    id: gix::ObjectId,
    mode: Mode,
    stat: Stat,
    stage_raw: u32,
}

struct Candidate {
    /// Repository-relative slash-separated bytes.
    rel: Vec<u8>,
    abs: PathBuf,
}

struct Worker<'repo> {
    repo: &'repo gix::Repository,
    workdir_real: PathBuf,
    workdir_lex: PathBuf,
    opts: Opts,
    excludes: Option<gix::AttributeStack<'repo>>,
    excludes_warned: bool,
    tracked: HashMap<BString, Tracked>,
    tracked_dirs: HashSet<BString>,
    present: HashSet<BString>,
    candidates: Vec<Candidate>,
    saw_attributes: bool,
    scopes: Vec<Vec<u8>>,
    explicit_missing: Vec<Vec<u8>>,
    errors: Vec<String>,
}

impl<'repo> Worker<'repo> {
    fn is_tracked(&self, rel: &[u8]) -> bool {
        self.tracked.contains_key(&bstring(rel))
    }

    fn is_excluded(&mut self, rel: &[u8], mode: Mode) -> bool {
        let Some(stack) = self.excludes.as_mut() else {
            return false;
        };
        let rel_path = path_from_rel_bytes(rel);
        match stack.at_path(rel_path.as_path(), Some(mode)) {
            Ok(platform) => platform.is_excluded(),
            Err(_) => {
                if !self.excludes_warned {
                    self.excludes_warned = true;
                    eprintln!(
                        "warning: could not query excludes for `{}`; treating it as not excluded",
                        String::from_utf8_lossy(rel)
                    );
                }
                false
            }
        }
    }

    /// Recursively collect candidates below `abs_dir` (whose
    /// repository-relative prefix is `rel_prefix`, empty for the root).
    /// Returns `false` if any error occurred in this scope (its deletion
    /// scope is then not staged, conservatively).
    fn collect_dir(&mut self, abs_dir: &Path, rel_prefix: &[u8]) -> bool {
        let mut scope_ok = true;
        let mut stack: Vec<(PathBuf, Vec<u8>)> = vec![(abs_dir.to_path_buf(), rel_prefix.to_vec())];
        while let Some((dir, prefix)) = stack.pop() {
            let read = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                Err(err) => {
                    scope_ok = false;
                    self.errors.push(format!("{}: {err}", dir.display()));
                    continue;
                }
            };
            let mut entries: Vec<_> = Vec::new();
            for entry in read {
                match entry {
                    Ok(e) => entries.push(e),
                    Err(err) => {
                        scope_ok = false;
                        self.errors.push(format!("{}: {err}", dir.display()));
                    }
                }
            }
            // Deterministic order; also keeps the exclude stack's
            // directory cache hot.
            entries.sort_by_key(|e| os_bytes(&e.file_name()));

            for entry in entries {
                let name = os_bytes(&entry.file_name());
                if name == b".git" {
                    continue;
                }
                if name == b".gitattributes" {
                    self.saw_attributes = true;
                }
                let rel = join_rel(&prefix, &name);
                let ft = match entry.file_type() {
                    Ok(ft) => ft,
                    Err(err) => {
                        scope_ok = false;
                        self.errors
                            .push(format!("{}: {err}", entry.path().display()));
                        continue;
                    }
                };
                if ft.is_dir() {
                    let abs = entry.path();
                    // Embedded repository / submodule: never descend,
                    // never fabricate a gitlink (documented limitation).
                    if abs.join(".git").symlink_metadata().is_ok() {
                        self.present.insert(bstring(&rel));
                        continue;
                    }
                    if !self.opts.force
                        && !self.tracked_dirs.contains(&bstring(&rel))
                        && self.is_excluded(&rel, Mode::DIR)
                    {
                        continue;
                    }
                    stack.push((abs, rel));
                } else if ft.is_symlink() || ft.is_file() {
                    self.present.insert(bstring(&rel.clone()));
                    if self.opts.update_only && !self.is_tracked(&rel) {
                        continue;
                    }
                    let mode = if ft.is_symlink() {
                        Mode::SYMLINK
                    } else {
                        Mode::FILE
                    };
                    if !self.opts.force && !self.is_tracked(&rel) && self.is_excluded(&rel, mode) {
                        continue;
                    }
                    self.candidates.push(Candidate {
                        rel,
                        abs: entry.path(),
                    });
                } else {
                    // fifo/socket/device: record presence (so a tracked
                    // path replaced by one is not silently deleted),
                    // but never add it.
                    self.present.insert(bstring(&rel));
                }
            }
        }
        scope_ok
    }

    /// Relative byte path for an existing leaf (file/symlink), resolving
    /// the *parent* directory (the leaf itself may be a symlink whose
    /// target must not be resolved). Rejects worktree escapes.
    fn rel_for_existing_leaf(&self, abs_lex: &Path) -> Result<Vec<u8>> {
        let file_name = abs_lex
            .file_name()
            .context("path has no file name")?
            .to_owned();
        let parent = abs_lex.parent().context("path has no parent")?;
        let canon_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("cannot resolve parent of `{}`", abs_lex.display()))?;
        let canon = canon_parent.join(&file_name);
        if let Ok(stripped) = canon.strip_prefix(&self.workdir_real) {
            return Ok(rel_bytes_from_path(stripped));
        }
        // Fall back to the lexical location (e.g. workdir itself reached
        // through a symlinked cwd) before declaring an escape.
        if let Ok(stripped) = abs_lex.strip_prefix(&self.workdir_lex) {
            return Ok(rel_bytes_from_path(stripped));
        }
        bail!("path `{}` is outside the worktree", abs_lex.display())
    }

    /// Relative byte prefix for an existing directory (empty for the
    /// worktree root itself).
    fn rel_for_existing_dir(&self, abs_lex: &Path) -> Result<Vec<u8>> {
        let canon = std::fs::canonicalize(abs_lex)
            .with_context(|| format!("cannot resolve `{}`", abs_lex.display()))?;
        if canon == self.workdir_real {
            return Ok(Vec::new());
        }
        if let Ok(stripped) = canon.strip_prefix(&self.workdir_real) {
            return Ok(rel_bytes_from_path(stripped));
        }
        if let Ok(stripped) = abs_lex.strip_prefix(&self.workdir_lex) {
            return Ok(rel_bytes_from_path(stripped));
        }
        bail!("path `{}` is outside the worktree", abs_lex.display())
    }

    /// Lexical relative path for a nonexistent path, if it lies inside
    /// the worktree lexically or canonically.
    fn rel_for_missing(&self, abs_lex: &Path) -> Option<Vec<u8>> {
        if let Ok(stripped) = abs_lex.strip_prefix(&self.workdir_lex) {
            return Some(rel_bytes_from_path(stripped));
        }
        if let Ok(stripped) = abs_lex.strip_prefix(&self.workdir_real) {
            return Some(rel_bytes_from_path(stripped));
        }
        None
    }

    fn handle_input(&mut self, input: &OsString, cwd: &Path) {
        let abs_lex = normalize_absolute(Path::new(input), cwd);
        let shown = abs_lex.display().to_string();
        let lstat = std::fs::symlink_metadata(&abs_lex);
        let md = match lstat {
            Ok(md) => md,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(rel) = self.rel_for_missing(&abs_lex) else {
                    self.errors
                        .push(format!("pathspec `{shown}` is outside the worktree"));
                    return;
                };
                if rel.is_empty() {
                    self.errors
                        .push(format!("pathspec `{shown}` did not match any files"));
                    return;
                }
                if let Err(e) = validate_rel(&rel) {
                    self.errors.push(format!("{shown}: {e}"));
                    return;
                }
                if self.is_tracked(&rel) {
                    // Tracked file deleted from disk: stage its removal.
                    self.explicit_missing.push(rel);
                } else if self
                    .tracked
                    .keys()
                    .any(|k| k[..].starts_with(&join_rel(&rel, b"")))
                {
                    // A whole tracked directory is gone: stage removals
                    // under this prefix in the deletion phase.
                    self.scopes.push(rel);
                } else {
                    self.errors.push(format!(
                        "pathspec `{}` did not match any files",
                        String::from_utf8_lossy(&rel)
                    ));
                }
                return;
            }
            Err(err) => {
                self.errors.push(format!("{shown}: {err}"));
                return;
            }
        };

        if md.file_type().is_symlink() || md.is_file() {
            let rel = match self.rel_for_existing_leaf(&abs_lex) {
                Ok(r) => r,
                Err(e) => {
                    self.errors.push(format!("{shown}: {e:#}"));
                    return;
                }
            };
            if rel.is_empty() {
                self.errors
                    .push(format!("pathspec `{shown}` did not match any files"));
                return;
            }
            if let Err(e) = validate_rel(&rel) {
                self.errors.push(format!("{shown}: {e}"));
                return;
            }
            if rel == b".gitattributes" || rel.ends_with(b"/.gitattributes") {
                self.saw_attributes = true;
            }
            self.present.insert(bstring(&rel.clone()));
            if self.opts.update_only && !self.is_tracked(&rel) {
                self.errors.push(format!(
                    "{}: not tracked (cannot use -u to add untracked files)",
                    String::from_utf8_lossy(&rel)
                ));
                return;
            }
            let mode = if md.file_type().is_symlink() {
                Mode::SYMLINK
            } else {
                Mode::FILE
            };
            if !self.opts.force && !self.is_tracked(&rel) && self.is_excluded(&rel, mode) {
                self.errors.push(format!(
                    "{}: ignored by .gitignore (use -f to add it)",
                    String::from_utf8_lossy(&rel)
                ));
                return;
            }
            self.candidates.push(Candidate { rel, abs: abs_lex });
        } else if md.is_dir() {
            let rel = match self.rel_for_existing_dir(&abs_lex) {
                Ok(r) => r,
                Err(e) => {
                    self.errors.push(format!("{shown}: {e:#}"));
                    return;
                }
            };
            if validate_rel(&rel).is_err() && !rel.is_empty() {
                self.errors
                    .push(format!("{shown}: path contains a `.git` component"));
                return;
            }
            if !rel.is_empty() && std::fs::symlink_metadata(abs_lex.join(".git")).is_ok() {
                self.errors.push(format!(
                    "{shown}: embedded repositories (gitlinks) are not supported"
                ));
                return;
            }
            if self.collect_dir(&abs_lex, &rel) {
                self.scopes.push(rel);
            }
        } else {
            self.errors.push(format!("{shown}: unsupported file type"));
        }
    }
}

/// Whether an attributes file can apply to any candidate. Directory scans
/// already set `saw_attributes`; this additionally covers explicitly named
/// files and attributes that exist only in the index.
fn attributes_could_apply(worker: &Worker<'_>, candidates: &[Candidate], workdir: &Path) -> bool {
    if worker.saw_attributes
        || worker
            .tracked
            .keys()
            .any(|path| path.as_slice() == b".gitattributes" || path.ends_with(b"/.gitattributes"))
    {
        return true;
    }
    let mut checked_dirs = HashSet::new();
    for candidate in candidates {
        let mut dir = Vec::new();
        let mut components = candidate.rel.split(|byte| *byte == b'/').peekable();
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                break;
            }
            if !dir.is_empty() {
                dir.push(b'/');
            }
            dir.extend_from_slice(component);
            if checked_dirs.insert(dir.clone()) {
                let attributes = workdir
                    .join(path_from_rel_bytes(&dir))
                    .join(".gitattributes");
                if attributes.symlink_metadata().is_ok() {
                    return true;
                }
            }
        }
        if checked_dirs.insert(Vec::new())
            && workdir.join(".gitattributes").symlink_metadata().is_ok()
        {
            return true;
        }
    }
    false
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let opts = parse_args(args)?;
    if opts.help {
        println!("{USAGE}");
        return Ok(());
    }
    if !opts.all && !opts.update_only && opts.paths.is_empty() {
        bail!("nothing specified, nothing added\n{USAGE}");
    }

    let cwd = std::env::current_dir().context("cannot determine current directory")?;
    let repo = gix::discover(&cwd).map_err(|e| {
        anyhow::anyhow!("not a git repository (or any parent up to mount point): {e}")
    })?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| anyhow::anyhow!("cannot add files in a bare repository"))?
        .to_owned();
    let workdir_lex = normalize_absolute(&workdir, &cwd);
    let workdir_real = std::fs::canonicalize(&workdir_lex)
        .with_context(|| format!("cannot resolve worktree `{}`", workdir.display()))?;

    crate::repo_safety::ensure_supported_repository(&repo)?;
    let mut index = crate::index::open_or_empty(&repo).context("cannot open index")?;
    crate::repo_safety::ensure_supported_index(&index)?;

    // Snapshot tracked state before any mutation.
    let mut tracked: HashMap<BString, Tracked> = HashMap::new();
    let mut tracked_dirs: HashSet<BString> = HashSet::new();
    for entry in index.entries() {
        let path = entry.path(&index).to_owned();
        tracked.insert(
            path.clone(),
            Tracked {
                id: entry.id,
                mode: entry.mode,
                stat: entry.stat,
                stage_raw: entry.stage_raw(),
            },
        );
        let mut prefix: Vec<u8> = Vec::new();
        for comp in path[..].split(|b| *b == b'/') {
            if !prefix.is_empty() {
                tracked_dirs.insert(bstring(&prefix));
            }
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(comp);
        }
    }
    let index_ts_secs = index.timestamp().unix_seconds();

    let excludes = match repo.attributes(
        &index,
        gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
        gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        None,
    ) {
        Ok(stack) => Some(stack),
        Err(err) => {
            eprintln!(
                "warning: could not set up attributes/excludes ({err}); ignoring .gitignore and attributes"
            );
            None
        }
    };

    let mut worker = Worker {
        repo: &repo,
        workdir_real,
        workdir_lex,
        opts,
        excludes,
        excludes_warned: false,
        tracked,
        tracked_dirs,
        present: HashSet::new(),
        candidates: Vec::new(),
        saw_attributes: false,
        scopes: Vec::new(),
        explicit_missing: Vec::new(),
        errors: Vec::new(),
    };

    if worker.opts.paths.is_empty() {
        // `-A` / `-u` with no pathspec: whole-worktree scope.
        if worker.collect_dir(&worker.workdir_real.clone(), b"") {
            worker.scopes.push(Vec::new());
        }
    } else {
        let paths = std::mem::take(&mut worker.opts.paths);
        for input in &paths {
            worker.handle_input(input, &cwd);
        }
    }

    // ---- Blob phase (sequential; Repository handles are thread-local).
    let mut candidates = std::mem::take(&mut worker.candidates);
    candidates.sort_by(|a, b| a.rel.cmp(&b.rel));
    candidates.dedup_by(|a, b| a.rel == b.rel);

    // When no attributes or conversion configuration can affect file contents,
    // hash and write independent blobs in parallel. This is the dominant cost
    // of large adds. The full gix filter pipeline below remains the fallback
    // whenever conversion may apply or the repository uses a nonstandard object
    // directory layout.
    let normal_git_dir = std::fs::canonicalize(repo.path()).ok()
        == std::fs::canonicalize(worker.workdir_real.join(".git")).ok();
    let parallel_raw = candidates.len() >= 16
        && normal_git_dir
        && crate::fastblob::raw_clean_is_safe(
            repo.path(),
            attributes_could_apply(&worker, &candidates, &worker.workdir_real),
        );
    let mut prehashed: HashMap<BString, Result<gix::ObjectId, String>> = HashMap::new();
    if parallel_raw {
        let mut jobs = Vec::with_capacity(candidates.len());
        for cand in &candidates {
            if let Ok(md) = std::fs::symlink_metadata(&cand.abs)
                && (md.is_file() || md.file_type().is_symlink())
            {
                jobs.push(crate::fastblob::HashJob {
                    rel: cand.rel.clone(),
                    abs: cand.abs.clone(),
                    symlink: md.file_type().is_symlink(),
                });
            }
        }
        for outcome in crate::fastblob::write_blobs_parallel(&repo.path().join("objects"), &jobs) {
            prehashed.insert(bstring(&outcome.rel), outcome.result);
        }
    }

    // Reuse the attribute/ignore stack from the scan as the attribute cache of
    // Git's real clean-filter pipeline. This applies text/eol/ident/filter and
    // working-tree-encoding conversions instead of storing raw bytes blindly.
    let filter_stack = worker.excludes.take().map(gix::AttributeStack::detach);
    let mut filters = filter_stack
        .map(|stack| gix::filter::Pipeline::new(&repo, stack))
        .transpose()
        .context("cannot initialize the clean-filter pipeline")?;

    let mut dirty = false;
    let mut seen_processed: HashSet<BString> = HashSet::new();
    for cand in &candidates {
        let rel_key = bstring(&cand.rel);
        if !seen_processed.insert(rel_key.clone()) {
            continue;
        }
        let old = worker.tracked.get(&rel_key).copied();
        let md = match gix_index::fs::Metadata::from_path_no_follow(&cand.abs) {
            Ok(md) => md,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Deleted between scan and hashing (race): the deletion
                // phase stages it if tracked; nothing to hash now.
                continue;
            }
            Err(err) => {
                worker
                    .errors
                    .push(format!("{}: {err}", String::from_utf8_lossy(&cand.rel)));
                continue;
            }
        };
        let stat = match Stat::from_fs(&md) {
            Ok(s) => s,
            Err(err) => {
                worker
                    .errors
                    .push(format!("{}: {err}", String::from_utf8_lossy(&cand.rel)));
                continue;
            }
        };
        let mode = if md.is_symlink() {
            Mode::SYMLINK
        } else if md.is_file() {
            if md.is_executable() {
                Mode::FILE_EXECUTABLE
            } else {
                Mode::FILE
            }
        } else if md.is_dir() {
            if let Some(old) = old.filter(|o| o.mode == Mode::COMMIT) {
                let _ = old;
                continue; // submodule placeholder; not rewritten here
            }
            worker.errors.push(format!(
                "{}: file type changed to directory",
                String::from_utf8_lossy(&cand.rel)
            ));
            continue;
        } else {
            worker.errors.push(format!(
                "{}: unsupported file type",
                String::from_utf8_lossy(&cand.rel)
            ));
            continue;
        };

        // Racy-clean fast path: exact stat match and not racy.
        let racy = i64::from(stat.mtime.secs) >= index_ts_secs;
        if let Some(old) = old
            && old.stage_raw == 0
            && old.mode == mode
            && old.stat == stat
            && !racy
        {
            continue;
        }

        if worker.opts.dry_run {
            if worker.opts.verbose || !worker.opts.quiet {
                println!("add '{}'", String::from_utf8_lossy(&cand.rel));
            }
            continue;
        }

        let prehash = prehashed.get(&rel_key).cloned();
        let id = if let Some(result) = prehash {
            match result {
                Ok(id) => id,
                Err(err) => {
                    worker
                        .errors
                        .push(format!("{}: {err}", String::from_utf8_lossy(&cand.rel)));
                    continue;
                }
            }
        } else if md.is_symlink() {
            match std::fs::read_link(&cand.abs)
                .with_context(|| format!("cannot read symlink `{}`", cand.abs.display()))
                .and_then(|target| {
                    let bytes = os_bytes(target.as_os_str());
                    worker
                        .repo
                        .write_blob(&bytes)
                        .map(|id| id.detach())
                        .map_err(anyhow::Error::from)
                }) {
                Ok(id) => id,
                Err(err) => {
                    worker
                        .errors
                        .push(format!("{}: {err:#}", String::from_utf8_lossy(&cand.rel)));
                    continue;
                }
            }
        } else {
            let Some(filters) = filters.as_mut() else {
                worker.errors.push(format!(
                    "{}: cannot add regular files without an attribute/filter pipeline",
                    String::from_utf8_lossy(&cand.rel)
                ));
                continue;
            };
            match filters.worktree_file_to_object(BStr::new(&cand.rel), &index) {
                Ok(Some((id, kind, _metadata))) => {
                    let pipeline_mode = match kind {
                        gix_object::tree::EntryKind::Blob => Mode::FILE,
                        gix_object::tree::EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
                        gix_object::tree::EntryKind::Link => Mode::SYMLINK,
                        gix_object::tree::EntryKind::Commit => Mode::COMMIT,
                        gix_object::tree::EntryKind::Tree => Mode::DIR,
                    };
                    if pipeline_mode != mode {
                        worker.errors.push(format!(
                            "{}: file type changed while reading it",
                            String::from_utf8_lossy(&cand.rel)
                        ));
                        continue;
                    }
                    id
                }
                Ok(None) => {
                    worker.errors.push(format!(
                        "{}: file disappeared or became untracked while reading it",
                        String::from_utf8_lossy(&cand.rel)
                    ));
                    continue;
                }
                Err(err) => {
                    worker
                        .errors
                        .push(format!("{}: {err:#}", String::from_utf8_lossy(&cand.rel)));
                    continue;
                }
            }
        };

        let changed = match old {
            Some(old) => old.id != id || old.mode != mode || old.stat != stat || old.stage_raw != 0,
            None => true,
        };
        if changed {
            crate::index::upsert_entry(&mut index, BStr::new(&cand.rel), id, mode, stat);
            dirty = true;
            if worker.opts.verbose {
                println!("add '{}'", String::from_utf8_lossy(&cand.rel));
            }
        }
    }

    // ---- Deletion phase.
    let mut removals: Vec<Vec<u8>> = Vec::new();
    let mut removal_set: HashSet<BString> = HashSet::new();
    let mut push_removal = |rel: Vec<u8>| {
        if removal_set.insert(bstring(&rel)) {
            removals.push(rel);
        }
    };
    for rel in &worker.explicit_missing {
        push_removal(rel.clone());
    }
    for scope in &worker.scopes {
        for (rel, info) in worker.tracked.iter() {
            if info.mode == Mode::COMMIT {
                continue;
            }
            let rel_bytes: &[u8] = &rel[..];
            let in_scope = scope.is_empty()
                || rel_bytes == scope.as_slice()
                || (rel_bytes.starts_with(scope.as_slice())
                    && rel_bytes.get(scope.len()) == Some(&b'/'));
            if in_scope && !worker.present.contains(rel) {
                push_removal(rel_bytes.to_vec());
            }
        }
    }
    for rel in &removals {
        let abs = worker.workdir_real.join(path_from_rel_bytes(rel));
        if std::fs::symlink_metadata(&abs).is_ok() {
            continue; // raced back into existence; leave the entry alone
        }
        if worker.opts.dry_run {
            if worker.opts.verbose || !worker.opts.quiet {
                println!("remove '{}'", String::from_utf8_lossy(rel));
            }
            continue;
        }
        if crate::index::remove_entry(&mut index, BStr::new(rel)) {
            dirty = true;
            if worker.opts.verbose {
                println!("remove '{}'", String::from_utf8_lossy(rel));
            }
        }
    }

    if !worker.errors.is_empty() {
        bail!("{}", worker.errors.join("\n"));
    }

    if dirty && !worker.opts.dry_run {
        crate::index::write_index(&mut index).context("cannot write index")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_resolves_dot_and_dotdot() {
        let cwd = Path::new("/repo/sub");
        assert_eq!(
            normalize_absolute(Path::new("../x.txt"), cwd),
            PathBuf::from("/repo/x.txt")
        );
        assert_eq!(
            normalize_absolute(Path::new("./a/./b"), cwd),
            PathBuf::from("/repo/sub/a/b")
        );
        assert_eq!(
            normalize_absolute(Path::new("/a/b/../../c"), cwd),
            PathBuf::from("/c")
        );
        assert_eq!(
            normalize_absolute(Path::new(".."), Path::new("/repo")),
            PathBuf::from("/")
        );
    }

    #[test]
    fn validate_rel_rejects_git_and_dotdot() {
        assert!(validate_rel(b"a/b.txt").is_ok());
        assert!(validate_rel(b"").is_ok());
        assert!(validate_rel(b"a/.git/config").is_err());
        assert!(validate_rel(b"../escape").is_err());
        assert!(validate_rel(b"/absolute").is_err());
        assert!(validate_rel(b"a//b").is_err());
    }

    #[test]
    fn join_rel_builds_slash_paths() {
        assert_eq!(join_rel(b"", b"f"), b"f".to_vec());
        assert_eq!(join_rel(b"a/b", b"c"), b"a/b/c".to_vec());
    }

    #[test]
    fn parse_combined_and_terminator() {
        let opts = parse_args(vec![
            OsString::from("-Af"),
            OsString::from("--"),
            OsString::from("-weird-name"),
        ])
        .unwrap();
        assert!(opts.all && opts.force);
        assert_eq!(opts.paths, vec![OsString::from("-weird-name")]);
        assert!(parse_args(vec![OsString::from("--bogus")]).is_err());
    }
}

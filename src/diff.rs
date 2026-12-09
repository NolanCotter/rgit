//! `rgit diff` - show changes between the worktree, index, and commits.
//!
//! Supports worktree-vs-index (default), `--staged` (index vs a tree-ish),
//! one tree-ish vs the worktree, and tree-vs-tree comparisons, with unified
//! patch output, `--stat`, `--name-only` and `--name-status`. Rename
//! detection follows Git's default behaviour: exact matches first, then a
//! basename pre-pass (75% minimum), then the inexact similarity matrix
//! (50% minimum, at most four candidates per destination), scoring pairs
//! with a faithful replica of Git's `diffcore-delta` span-hash estimate.
//!
//! The `-M`/`--find-renames`, `-C`/`--find-copies`,
//! `--find-copies-harder`, `--no-renames`, `-B`/`--break-rewrites` and
//! `-l` options are honoured with Git's semantics, including the shared
//! rename/copy score (the last of `-M`/`-C` wins), the
//! `diff.renames`/`diff.renameLimit` configuration defaults, the
//! `-C -C`/`--find-copies-harder` exemption for unmodified copy sources
//! and the rename-limit warning on stderr. Copy detection considers
//! deletion and modification sources (their pre-image content) by
//! default; unmodified files join the source set only with
//! `--find-copies-harder`, exactly as in Git. Break detection only
//! splits regular-file in-place edits (Git also breaks regular<->other
//! type changes, and `--no-rename-empty` is not implemented).
//!
//! Limitations: Git's directory rename guess for non-unique basenames
//! is not implemented. External diff drivers, textconv, and
//! `diff.<driver>` attributes are not implemented. Binary detection uses
//! the first 8000 bytes, matching Git.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

const USAGE: &str = "usage: rgit diff [--staged] [--stat|--name-only|--name-status] [-U<n>] [-M[<n>]|-C[<n>]|-B[<n>[/<m>]]|--no-renames] [<tree-ish> [<tree-ish>]] [-- <path>...]";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Output {
    Patch,
    Stat,
    NameOnly,
    NameStatus,
}

struct Options {
    staged: bool,
    output: Output,
    context: u32,
    rename_ops: Vec<RenameOp>,
    revs: Vec<String>,
    paths: Vec<Vec<u8>>,
}

/// Which of Git's `DIFF_DETECT_*` detection modes is in effect.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DetectRename {
    Off,
    Rename,
    Copy,
}

/// One command-line rename/copy/break/limit option, recorded in order so
/// it can be replayed onto the configuration-provided defaults exactly
/// the way Git's option callbacks mutate `diff_options` (e.g. a second
/// `-C` flips `find_copies_harder` on only when detection is already in
/// copy mode, `-M` after `-C` turns copies back off, and both share the
/// single `rename_score`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenameOp {
    FindRenames(u32),
    FindCopies(u32),
    NoRenames,
    FindCopiesHarder(bool),
    BreakRewrites(u32, u32),
    RenameLimit(i64),
}

/// Fully resolved rename/copy detection settings for one command.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResolvedRenameOptions {
    pub(crate) detect: DetectRename,
    score: u32,
    find_copies_harder: bool,
    break_opt: Option<(u32, u32)>,
    rename_limit: i64,
}

impl ResolvedRenameOptions {
    fn minimum_score(&self) -> u32 {
        if self.score == 0 {
            DEFAULT_RENAME_SCORE
        } else {
            self.score
        }
    }

    fn want_copies(&self) -> bool {
        self.detect == DetectRename::Copy
    }

    pub(crate) fn include_unmodified_sources(&self) -> bool {
        self.want_copies() && self.find_copies_harder
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SideKind {
    Tree,
    Index,
    Worktree,
}

#[derive(Clone)]
pub(crate) struct SideEntry {
    pub(crate) present: bool,
    pub(crate) mode: u32,
    pub(crate) oid: Option<gix::ObjectId>,
    pub(crate) content: Option<Vec<u8>>,
}

impl SideEntry {
    fn absent() -> Self {
        SideEntry {
            present: false,
            mode: 0,
            oid: None,
            content: None,
        }
    }
}

pub(crate) struct Change {
    pub(crate) path: Vec<u8>,
    pub(crate) old_path: Option<Vec<u8>>, // Some for renames (paired deletion)
    /// Some for copies: the source path the destination was copied from.
    /// `before` then holds the source entry, as for a rename.
    pub(crate) copy_from: Option<Vec<u8>>,
    /// Git rename/copy score in `0..=60000` units (`MAX_SCORE`), set
    /// whenever `old_path` or `copy_from` is set; `MAX_SCORE` means an
    /// exact-content match.
    pub(crate) rename_score: Option<u32>,
    /// Dissimilarity score (`0..=60000` units) of a merged-back broken
    /// rewrite; displayed as `dissimilarity index` / `M<percent>`.
    pub(crate) broken_score: Option<u32>,
    /// Internal detection state for one half of a broken rewrite.
    broken: Option<BrokenHalf>,
    /// Synthetic unmodified pair used only as a `--find-copies-harder`
    /// source; never emitted.
    synthetic: bool,
    pub(crate) before: SideEntry,
    pub(crate) after: SideEntry,
}

#[derive(Clone, Copy)]
struct BrokenHalf {
    /// Score stored on the broken pair: the deletion fraction, zeroed
    /// when it is below the merge threshold.
    stored_score: u32,
    is_delete_half: bool,
}

pub fn run(args: Vec<OsString>) -> Result<()> {
    let Some(options) = parse_args(&args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let repo = gix::discover(".").context("failed to discover a Git repository")?;
    crate::repo_safety::ensure_supported_repository(&repo)?;
    let workdir = repo
        .workdir()
        .map(|p| p.to_owned())
        .ok_or_else(|| anyhow::anyhow!("this operation must be run in a work tree"))?;
    let prefix = crate::index::current_prefix(&repo);
    let rename_options = resolve_rename_options(&repo, &options.rename_ops)?;

    let index = crate::index::open_or_empty(&repo)?;
    let index_map = crate::index::index_entry_map(&index);

    // Split leading operands into tree-ish revisions vs pathspecs: an
    // operand is a revision when it resolves and peels to a tree.
    let mut revs: Vec<String> = Vec::new();
    let mut operand_paths: Vec<Vec<u8>> = Vec::new();
    for operand in &options.revs {
        if revs.len() < 2 && operand_paths.is_empty() && treeish_resolves(&repo, operand) {
            revs.push(operand.clone());
        } else {
            operand_paths.push(operand.replace('\\', "/").into_bytes());
        }
    }
    let pathspecs: Vec<Vec<u8>> = operand_paths
        .iter()
        .chain(options.paths.iter())
        .map(|p| {
            if prefix.is_empty() || p.is_empty() {
                p.clone()
            } else {
                let mut next = prefix.clone();
                next.extend_from_slice(p);
                next
            }
        })
        .collect();
    let options_revs = &revs;

    let (left_kind, right_kind) = match options_revs.len() {
        0 if options.staged => (SideKind::Tree, SideKind::Index),
        0 => (SideKind::Index, SideKind::Worktree),
        1 if options.staged => (SideKind::Tree, SideKind::Index),
        1 => (SideKind::Tree, SideKind::Worktree),
        _ => (SideKind::Tree, SideKind::Tree),
    };
    let left_rev = options_revs.first();
    let right_rev = options_revs.get(1);

    let left_tree_map = match left_kind {
        SideKind::Tree => {
            let spec = left_rev.map(String::as_str).unwrap_or("HEAD");
            tree_map_for_spec(&repo, spec)?
        }
        _ => BTreeMap::new(),
    };
    let right_tree_map = match right_kind {
        SideKind::Tree => {
            let spec = right_rev.expect("two revs for tree-vs-tree");
            tree_map_for_spec(&repo, spec)?
        }
        _ => BTreeMap::new(),
    };

    let mut all_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    for map in [&left_tree_map, &right_tree_map] {
        all_paths.extend(map.keys().cloned());
    }
    if left_kind == SideKind::Index || right_kind == SideKind::Index || right_kind == SideKind::Worktree
    {
        all_paths.extend(index_map.keys().cloned());
    }
    if left_kind == SideKind::Tree && right_kind == SideKind::Worktree {
        all_paths.extend(left_tree_map.keys().cloned());
    }

    let load = |kind: SideKind,
                is_right: bool,
                path: &[u8]|
     -> Result<SideEntry> {
        match kind {
            SideKind::Tree => {
                let map = if is_right { &right_tree_map } else { &left_tree_map };
                entry_from_map(&repo, map, path)
            }
            SideKind::Index => entry_from_map(&repo, &index_map, path),
            SideKind::Worktree => Ok(worktree_entry(&workdir, path, &index_map, repo.object_hash())),
        }
    };

    let mut changes: Vec<Change> = Vec::new();
    for path in &all_paths {
        if !pathspecs.is_empty() && !pathspecs.iter().any(|s| path_matches(path, s)) {
            continue;
        }
        let before = load(left_kind, false, path)?;
        let after = load(right_kind, true, path)?;
        if entries_equal(&before, &after) {
            // Unmodified files are copy sources only under
            // --find-copies-harder; keep them as synthetic pairs that
            // detection uses as sources and then drops.
            if before.present && rename_options.include_unmodified_sources() {
                let source = before.clone();
                changes.push(Change {
                    path: path.clone(),
                    old_path: None,
                    copy_from: None,
                    rename_score: None,
                    broken_score: None,
                    broken: None,
                    synthetic: true,
                    before: source,
                    after,
                });
            }
            continue;
        }
        if !before.present && !after.present {
            continue;
        }
        changes.push(Change {
            path: path.clone(),
            old_path: None,
            copy_from: None,
            rename_score: None,
            broken_score: None,
            broken: None,
            synthetic: false,
            before,
            after,
        });
    }
    let warning = apply_detection(&mut changes, &rename_options);

    let mut stdout = std::io::stdout().lock();
    match options.output {
        Output::Patch => {
            for change in &changes {
                write_patch(&repo, change, options.context, &mut stdout)?;
            }
        }
        Output::NameOnly => write_name_output(&changes, false, &mut stdout)?,
        Output::NameStatus => write_name_output(&changes, true, &mut stdout)?,
        Output::Stat => write_stat(&changes, &mut stdout)?,
    }
    drop(stdout);
    if let Some(warning) = warning {
        eprint!("{warning}");
    }
    Ok(())
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        staged: false,
        output: Output::Patch,
        context: 3,
        rename_ops: Vec::new(),
        revs: Vec::new(),
        paths: Vec::new(),
    };
    let mut parse_options = true;
    let mut operands: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        if parse_options {
            match arg.as_ref() {
                "-h" | "--help" => return Ok(None),
                "--" => {
                    parse_options = false;
                    continue;
                }
                "--staged" | "--cached" => {
                    options.staged = true;
                    continue;
                }
                "--stat" => options.output = Output::Stat,
                "--name-only" => options.output = Output::NameOnly,
                "--name-status" => options.output = Output::NameStatus,
                "-p" | "--patch" => options.output = Output::Patch,
                _ => {
                    if let Some(rest) = arg.strip_prefix("--unified=") {
                        options.context = parse_context(rest)?;
                        continue;
                    }
                    if let Some(result) = parse_rename_long_option(&arg, &mut options.rename_ops) {
                        result?;
                        continue;
                    }
                    if arg.starts_with("--") {
                        bail!("unsupported diff argument `{arg}`\n\n{USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        // Short options may be clustered (`-pM90`); the
                        // optional-argument options -M/-C/-B and -U/-l
                        // consume the rest of the token as their value.
                        let token = &arg[1..];
                        let chars = token.char_indices();
                        let mut consumed = false;
                        for (pos, ch) in chars {
                            let rest = &token[pos + ch.len_utf8()..];
                            match ch {
                                'h' => return Ok(None),
                                'p' => options.output = Output::Patch,
                                'U' => {
                                    options.context = parse_context(rest)?;
                                    consumed = true;
                                    break;
                                }
                                'M' => {
                                    options.rename_ops.push(find_renames_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'C' => {
                                    options.rename_ops.push(find_copies_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'B' => {
                                    options.rename_ops.push(break_rewrites_op(rest)?);
                                    consumed = true;
                                    break;
                                }
                                'l' => {
                                    let value = if rest.is_empty() {
                                        iter.next()
                                            .map(|v| v.to_string_lossy().into_owned())
                                            .ok_or_else(|| {
                                                anyhow!("option `l` requires a value")
                                            })?
                                    } else {
                                        rest.to_owned()
                                    };
                                    options.rename_ops.push(RenameOp::RenameLimit(
                                        parse_rename_limit(&value)?,
                                    ));
                                    consumed = true;
                                    break;
                                }
                                _ => {
                                    bail!("unsupported diff flag `{arg}`\n\n{USAGE}");
                                }
                            }
                        }
                        if !consumed && token.is_empty() {
                            operands.push(arg.into_owned());
                        }
                        continue;
                    }
                    operands.push(arg.into_owned());
                }
            }
        } else {
            options.paths.push(arg.replace('\\', "/").into_bytes());
        }
    }
    // Classify operands: leading operands that resolve as tree-ishes (when a
    // repository is available) are revisions; the rest are pathspecs. Without
    // repository access here we defer: try rev-parse in run() order by
    // keeping operands in revs first, then let classification happen lazily
    // through `revs`/`paths` split in `classify_operands` at call time.
    options.revs = operands;
    Ok(Some(options))
}

fn parse_context(value: &str) -> Result<u32> {
    value
        .parse::<u32>()
        .map_err(|_| anyhow!("invalid context size `{value}`"))
}

fn parse_rename_limit(value: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .map_err(|_| anyhow!("invalid rename limit `{value}`"))
}

/// Replica of `parse_rename_score` in `diff.c`: parses a leading
/// decimal number (optionally with one `.` and/or a trailing `%`) and
/// returns the score in `MAX_SCORE` units plus the number of bytes
/// consumed. Note the scale quirk this preserves: `50` and `5` both
/// mean 50%, bare `100` means 10%, and only `100%` reaches `MAX_SCORE`.
pub(crate) fn parse_rename_score(value: &str) -> (u32, usize) {
    let bytes = value.as_bytes();
    let (mut num, mut scale, mut dot) = (0u64, 1u64, false);
    let mut idx = 0;
    while idx < bytes.len() {
        let ch = bytes[idx];
        if !dot && ch == b'.' {
            scale = 1;
            dot = true;
        } else if ch == b'%' {
            scale = if dot { scale * 100 } else { 100 };
            idx += 1;
            break;
        } else if ch.is_ascii_digit() {
            if scale < 100_000 {
                scale *= 10;
                num = num * 10 + u64::from(ch - b'0');
            }
        } else {
            break;
        }
        idx += 1;
    }
    let score = if num >= scale {
        MAX_SCORE
    } else {
        (u128::from(MAX_SCORE) * u128::from(num) / u128::from(scale)) as u32
    };
    (score, idx)
}

pub(crate) fn find_renames_op(arg: &str) -> Result<RenameOp> {
    let (score, used) = parse_rename_score(arg);
    if used != arg.len() {
        bail!("invalid argument to find-renames");
    }
    Ok(RenameOp::FindRenames(score))
}

pub(crate) fn find_copies_op(arg: &str) -> Result<RenameOp> {
    let (score, used) = parse_rename_score(arg);
    if used != arg.len() {
        bail!("invalid argument to find-copies");
    }
    Ok(RenameOp::FindCopies(score))
}

pub(crate) fn break_rewrites_op(arg: &str) -> Result<RenameOp> {
    let (opt1, used) = parse_rename_score(arg);
    let rest = &arg[used..];
    let opt2 = if rest.is_empty() {
        0
    } else if let Some(second) = rest.strip_prefix('/') {
        let (score, used2) = parse_rename_score(second);
        if used2 != second.len() {
            bail!("break-rewrites expects <n>/<m> form");
        }
        score
    } else {
        bail!("break-rewrites expects <n>/<m> form");
    };
    Ok(RenameOp::BreakRewrites(opt1, opt2))
}

/// Handle the rename/copy/break long options shared by `diff`, `show`
/// and `stash show`. Returns `None` when `arg` is not one of them; the
/// optional score argument is only accepted in `=<n>` form, as in Git.
pub(crate) fn parse_rename_long_option(
    arg: &str,
    ops: &mut Vec<RenameOp>,
) -> Option<Result<()>> {
    let (name, value) = match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    };
    let no_argument = |flag: &str| -> Result<()> {
        if value.is_some() {
            bail!("option `{flag}` doesn't allow an argument");
        }
        Ok(())
    };
    match name {
        "--find-renames" => Some(find_renames_op(value.unwrap_or("")).map(|op| ops.push(op))),
        "--find-copies" => Some(find_copies_op(value.unwrap_or("")).map(|op| ops.push(op))),
        "--find-copies-harder" => Some(no_argument("find-copies-harder").map(|()| {
            ops.push(RenameOp::FindCopiesHarder(true))
        })),
        "--no-find-copies-harder" => Some(no_argument("no-find-copies-harder").map(|()| {
            ops.push(RenameOp::FindCopiesHarder(false))
        })),
        "--no-renames" => Some(no_argument("no-renames").map(|()| ops.push(RenameOp::NoRenames))),
        "--break-rewrites" => {
            Some(break_rewrites_op(value.unwrap_or("")).map(|op| ops.push(op)))
        }
        _ => None,
    }
}

/// Resolve the effective detection settings: `diff.renames` /
/// `diff.renameLimit` provide the defaults, then the recorded
/// command-line operations are replayed in order, mirroring Git's
/// `diff_opt_find_renames`/`diff_opt_find_copies` callbacks and
/// `diff_setup_done` forcing copy mode when copies-harder is set.
pub(crate) fn resolve_rename_options(
    repo: &gix::Repository,
    ops: &[RenameOp],
) -> Result<ResolvedRenameOptions> {
    let config = repo.config_snapshot();
    let mut detect = config_detect_rename(&config)?;
    let mut rename_limit = config_rename_limit(&config)?;
    let (mut score, mut find_copies_harder, mut break_opt) = (0, false, None);
    for op in ops {
        match *op {
            RenameOp::FindRenames(value) => {
                score = value;
                detect = DetectRename::Rename;
            }
            RenameOp::FindCopies(value) => {
                score = value;
                if detect == DetectRename::Copy {
                    find_copies_harder = true;
                } else {
                    detect = DetectRename::Copy;
                }
            }
            RenameOp::NoRenames => detect = DetectRename::Off,
            RenameOp::FindCopiesHarder(value) => find_copies_harder = value,
            RenameOp::BreakRewrites(break_score, merge_score) => {
                break_opt = Some((break_score, merge_score));
            }
            RenameOp::RenameLimit(value) => rename_limit = value,
        }
    }
    if find_copies_harder {
        detect = DetectRename::Copy;
    }
    Ok(ResolvedRenameOptions {
        detect,
        score,
        find_copies_harder,
        break_opt,
        rename_limit,
    })
}

fn config_detect_rename(config: &impl RenameConfig) -> Result<DetectRename> {
    match config.value_state("diff.renames") {
        // Missing key (UI default) or a valueless key (`git_config_rename`
        // treats both as plain rename detection).
        None | Some(None) => Ok(DetectRename::Rename),
        Some(Some(value)) => {
            if value.eq_ignore_ascii_case("copies") || value.eq_ignore_ascii_case("copy") {
                return Ok(DetectRename::Copy);
            }
            match git_maybe_bool(&value) {
                Some(true) => Ok(DetectRename::Rename),
                Some(false) => Ok(DetectRename::Off),
                None => bail!("bad boolean config value '{value}' for 'diff.renames'"),
            }
        }
    }
}

fn config_rename_limit(config: &impl RenameConfig) -> Result<i64> {
    match config.value_state("diff.renameLimit") {
        None | Some(None) => Ok(RENAME_LIMIT_DEFAULT),
        Some(Some(value)) => value
            .trim()
            .parse::<i64>()
            .map_err(|_| anyhow!("bad numeric config value '{value}' for 'diff.renameLimit'")),
    }
}

/// The config queries resolution needs, abstracted only so the snapshot
/// type does not leak into signatures. `value_state` distinguishes a
/// missing key (`None`) from a valueless key (`Some(None)`), which
/// `string()`/`boolean()` alone cannot.
pub(crate) trait RenameConfig {
    fn value_state(&self, key: &str) -> Option<Option<String>>;
}

impl RenameConfig for gix::config::Snapshot<'_> {
    fn value_state(&self, key: &str) -> Option<Option<String>> {
        let (section_name, value_name) = key.split_once('.')?;
        // Walk every matching section/entry in order and keep the last
        // occurrence, mirroring single-value query precedence. A key
        // present without `= value` yields `Some(None)` here, unlike
        // `string()` which reports it as an empty string.
        let mut state: Option<Option<String>> = None;
        if let Some(sections) = self.plumbing().sections_by_name(section_name) {
            for section in sections {
                for name in section.value_names() {
                    if name.eq_ignore_ascii_case(value_name) {
                        state = Some(
                            section
                                .value(&name)
                                .map(|value| String::from_utf8_lossy(value.as_ref()).into_owned()),
                        );
                    }
                }
            }
        }
        state
    }
}

/// Replica of `git_parse_maybe_bool` (text forms plus integers).
fn git_maybe_bool(value: &str) -> Option<bool> {
    if value.is_empty() {
        return Some(false);
    }
    if value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("yes")
        || value.eq_ignore_ascii_case("on")
    {
        return Some(true);
    }
    if value.eq_ignore_ascii_case("false")
        || value.eq_ignore_ascii_case("no")
        || value.eq_ignore_ascii_case("off")
    {
        return Some(false);
    }
    value.trim().parse::<i64>().ok().map(|n| n != 0)
}

const RENAME_LIMIT_DEFAULT: i64 = 1000;

fn path_matches(path: &[u8], spec: &[u8]) -> bool {
    spec.is_empty()
        || path == spec
        || (path.len() > spec.len() && &path[..spec.len()] == spec && path[spec.len()] == b'/')
}

fn treeish_resolves(repo: &gix::Repository, spec: &str) -> bool {
    let Ok(id) = repo.rev_parse_single(spec) else {
        return false;
    };
    let Ok(object) = repo.find_object(id.detach()) else {
        return false;
    };
    object.peel_to_tree().is_ok()
}

pub(crate) fn tree_map_for_spec(
    repo: &gix::Repository,
    spec: &str,
) -> Result<BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>> {
    let id = repo
        .rev_parse_single(spec)
        .map(|id| id.detach())
        .with_context(|| format!("invalid revision '{spec}'"))?;
    let object = repo.find_object(id)?;
    let tree = object
        .peel_to_tree()
        .with_context(|| format!("'{spec}' has no tree"))?;
    match repo.index_from_tree(&tree.id) {
        Ok(index) => Ok(crate::index::index_entry_map(&index)),
        Err(err) => Err(err.into()),
    }
}

fn mode_value(mode: gix::index::entry::Mode) -> u32 {
    match mode {
        gix::index::entry::Mode::FILE => 0o100644,
        gix::index::entry::Mode::FILE_EXECUTABLE => 0o100755,
        gix::index::entry::Mode::SYMLINK => 0o120000,
        gix::index::entry::Mode::COMMIT => 0o160000,
        _ => 0o100644,
    }
}

fn entry_from_map(
    repo: &gix::Repository,
    map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    path: &[u8],
) -> Result<SideEntry> {
    let Some((oid, mode)) = map.get(path) else {
        return Ok(SideEntry::absent());
    };
    let mode = mode_value(*mode);
    if mode == 0o160000 {
        return Ok(SideEntry {
            present: true,
            mode,
            oid: Some(*oid),
            content: None,
        });
    }
    let object = repo.find_object(*oid)?;
    Ok(SideEntry {
        present: true,
        mode,
        oid: Some(*oid),
        content: Some(object.data.clone()),
    })
}

fn worktree_entry(
    workdir: &Path,
    path: &[u8],
    index_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    object_hash: gix::hash::Kind,
) -> SideEntry {
    let full = workdir.join(String::from_utf8_lossy(path).into_owned());
    let metadata = match full.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return SideEntry::absent(),
    };
    if metadata.is_dir() {
        // Submodule directory (or a directory where a file is expected).
        let oid = index_map.get(path).map(|(id, _)| *id);
        return SideEntry {
            present: true,
            mode: 0o160000,
            oid,
            content: None,
        };
    }
    if metadata.file_type().is_symlink() {
        use std::os::unix::ffi::OsStrExt;
        let target = std::fs::read_link(&full)
            .map(|t| t.as_os_str().as_bytes().to_vec())
            .unwrap_or_default();
        let oid = crate::index::blob_object_id(&target, object_hash);
        return SideEntry {
            present: true,
            mode: 0o120000,
            oid: Some(oid),
            content: Some(target),
        };
    }
    let content = std::fs::read(&full).unwrap_or_default();
    let oid = crate::index::blob_object_id(&content, object_hash);
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    SideEntry {
        present: true,
        mode: if executable { 0o100755 } else { 0o100644 },
        oid: Some(oid),
        content: Some(content),
    }
}

fn entries_equal(a: &SideEntry, b: &SideEntry) -> bool {
    if a.present != b.present {
        return false;
    }
    if !a.present {
        return true;
    }
    a.mode == b.mode && a.oid == b.oid
}

fn is_binary(content: &[u8]) -> bool {
    let limit = content.len().min(8000);
    content[..limit].contains(&0)
}

fn category(mode: u32) -> u32 {
    match mode {
        0o160000 => 0o160000,
        0o120000 => 0o120000,
        _ => 0o100000,
    }
}

fn status_letter(change: &Change) -> char {
    if change.copy_from.is_some() {
        return 'C';
    }
    if change.old_path.is_some() {
        return 'R';
    }
    if !change.before.present {
        'A'
    } else if !change.after.present {
        'D'
    } else if category(change.before.mode) != category(change.after.mode) {
        'T'
    } else {
        'M'
    }
}

/// Git's `MAX_SCORE` in `diffcore-rename.c`.
const MAX_SCORE: u32 = 60000;
/// Git's `DEFAULT_RENAME_SCORE`: a 50% similarity minimum.
const DEFAULT_RENAME_SCORE: u32 = 30000;
/// Git's `DEFAULT_BREAK_SCORE`: a 50% minimum edit fraction to break.
const DEFAULT_BREAK_SCORE: u32 = 30000;
/// Git's `DEFAULT_MERGE_SCORE`: broken pairs deleted by at most this
/// fraction keep a zero stored score (no dissimilarity shown).
const DEFAULT_MERGE_SCORE: u32 = 36000;
/// Git's `MINIMUM_BREAK_SIZE`: never break a smaller file pair.
const MINIMUM_BREAK_SIZE: usize = 400;

fn similarity_percent(score: u32) -> u32 {
    score * 100 / MAX_SCORE
}

fn is_regular_mode(mode: u32) -> bool {
    category(mode) == 0o100000
}

fn basename_of(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&b| b == b'/') {
        Some(idx) => &path[idx + 1..],
        None => path,
    }
}

/// Port of `basename_same` in `diffcore-rename.c`.
fn basename_same(src: &[u8], dst: &[u8]) -> bool {
    let (mut src_len, mut dst_len) = (src.len(), dst.len());
    while src_len > 0 && dst_len > 0 {
        src_len -= 1;
        dst_len -= 1;
        let (c1, c2) = (src[src_len], dst[dst_len]);
        if c1 != c2 {
            return false;
        }
        if c1 == b'/' {
            return true;
        }
    }
    (src_len == 0 || src[src_len - 1] == b'/') && (dst_len == 0 || dst[dst_len - 1] == b'/')
}

/// Replica of `hash_chars`/`diffcore_count_changes` in `diffcore-delta.c`:
/// the content is cut into chunks delimited by LF or 64 bytes (ignoring a
/// CR immediately before an LF in text), each chunk contributes its byte
/// length to a `hashval`-keyed bucket.
fn span_hash(content: &[u8]) -> BTreeMap<u32, u64> {
    const HASHBASE: u32 = 107927;
    let is_text = !is_binary(content);
    let mut counts: BTreeMap<u32, u64> = BTreeMap::new();
    let (mut accum1, mut accum2, mut n) = (0u32, 0u32, 0u32);
    for (idx, &c) in content.iter().enumerate() {
        if is_text && c == b'\r' && idx + 1 < content.len() && content[idx + 1] == b'\n' {
            continue;
        }
        let old_1 = accum1;
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old_1 >> 25);
        accum1 = accum1.wrapping_add(u32::from(c));
        n += 1;
        if n < 64 && c != b'\n' {
            continue;
        }
        let hashval = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hashval).or_insert(0) += u64::from(n);
        n = 0;
        accum1 = 0;
        accum2 = 0;
    }
    if n > 0 {
        let hashval = accum1.wrapping_add(accum2.wrapping_mul(0x61)) % HASHBASE;
        *counts.entry(hashval).or_insert(0) += u64::from(n);
    }
    counts
}

/// Replica of `estimate_similarity` in `diffcore-rename.c`, for two
/// regular files whose span hashes have already been computed. `minimum`
/// is the caller's score threshold, used by Git's size pre-filter.
fn estimate_similarity(
    src_counts: &BTreeMap<u32, u64>,
    dst_counts: &BTreeMap<u32, u64>,
    src_size: usize,
    dst_size: usize,
    minimum: u32,
) -> u32 {
    let max_size = src_size.max(dst_size) as u128;
    let delta_size = max_size - src_size.min(dst_size) as u128;
    if max_size == 0
        || max_size * u128::from(MAX_SCORE - minimum) < delta_size * u128::from(MAX_SCORE)
    {
        return 0;
    }
    if dst_size == 0 {
        return 0;
    }
    let src_copied: u64 = src_counts
        .iter()
        .map(|(hashval, count)| (*count).min(dst_counts.get(hashval).copied().unwrap_or(0)))
        .sum();
    (u128::from(src_copied) * u128::from(MAX_SCORE) / max_size) as u32
}

fn record_pairing(
    pairings: &mut BTreeMap<usize, (usize, u32)>,
    src_use: &mut [u32],
    src_pos_of: &BTreeMap<usize, usize>,
    dest: usize,
    src: usize,
    score: u32,
) {
    pairings.insert(dest, (src, score));
    if let Some(&pos) = src_pos_of.get(&src) {
        src_use[pos] += 1;
    }
}

/// Port of `should_break` in `diffcore-break.c` for regular files:
/// returns the stored broken-pair score when the in-place edit should
/// be broken into a delete/create pair, else `None`.
fn should_break(
    before: &SideEntry,
    after: &SideEntry,
    break_score: u32,
    merge_threshold: u32,
) -> Option<u32> {
    if before.oid == after.oid {
        return None;
    }
    let (src, dst) = (side_content(before), side_content(after));
    let max_size = src.len().max(dst.len());
    if max_size < MINIMUM_BREAK_SIZE || src.is_empty() {
        return None;
    }
    let (src_counts, dst_counts) = (span_hash(src), span_hash(dst));
    let mut src_copied: usize = src_counts
        .iter()
        .map(|(hashval, count)| {
            (*count).min(dst_counts.get(hashval).copied().unwrap_or(0)) as usize
        })
        .sum();
    src_copied = src_copied.min(src.len());
    let mut literal_added = dst.len().saturating_sub(src_copied);
    if dst.len() < literal_added + src_copied {
        literal_added = if src_copied < dst.len() {
            dst.len() - src_copied
        } else {
            0
        };
    }
    let src_removed = src.len() - src_copied;
    let merge_score = ((src_removed as u128) * u128::from(MAX_SCORE) / (src.len() as u128)) as u32;
    let do_break = if merge_score > break_score {
        true
    } else {
        let delta = (src_removed + literal_added) as u128 * u128::from(MAX_SCORE)
            / (max_size as u128);
        if delta < u128::from(break_score) {
            false
        } else {
            !((src.len() as u128) * u128::from(break_score)
                < (src_removed as u128) * u128::from(MAX_SCORE)
                && literal_added * 20 < src_removed
                && literal_added * 20 < src_copied)
        }
    };
    if do_break {
        Some(if merge_score < merge_threshold {
            0
        } else {
            merge_score
        })
    } else {
        None
    }
}

/// Apply Git's break -> rename/copy pipeline to `changes` in place,
/// following `diffcore-break.c` and `diffcore-rename.c`: exact matches,
/// the basename pre-pass (rename mode only, and only without breaks),
/// then the inexact similarity matrix (at most four candidates per
/// destination). Pairings are first recorded against sources, then
/// resolved to renames or copies by source use counts exactly as
/// `diff_resolve_rename_copy` does. Returns the rename-limit warning
/// text for stderr, if the inexact matrix was skipped or degraded.
pub(crate) fn apply_detection(
    changes: &mut Vec<Change>,
    options: &ResolvedRenameOptions,
) -> Option<String> {
    // Break complete rewrites into delete/create halves first; the
    // merge-back step after detection may recombine surviving halves.
    let mut any_broken = false;
    if let Some((raw_break, raw_merge)) = options.break_opt {
        let break_score = if raw_break == 0 {
            DEFAULT_BREAK_SCORE
        } else {
            raw_break
        };
        let merge_threshold = if raw_merge == 0 {
            DEFAULT_MERGE_SCORE
        } else {
            raw_merge
        };
        let mut expanded: Vec<Change> = Vec::with_capacity(changes.len());
        for change in std::mem::take(changes).into_iter() {
            let stored = if change.before.present
                && change.after.present
                && is_regular_mode(change.before.mode)
                && is_regular_mode(change.after.mode)
            {
                should_break(&change.before, &change.after, break_score, merge_threshold)
            } else {
                None
            };
            match stored {
                Some(stored_score) => {
                    any_broken = true;
                    expanded.push(Change {
                        path: change.path.clone(),
                        old_path: None,
                        copy_from: None,
                        rename_score: None,
                        broken_score: None,
                        broken: Some(BrokenHalf {
                            stored_score,
                            is_delete_half: true,
                        }),
                        synthetic: false,
                        before: change.before.clone(),
                        after: SideEntry::absent(),
                    });
                    expanded.push(Change {
                        path: change.path,
                        old_path: None,
                        copy_from: None,
                        rename_score: None,
                        broken_score: None,
                        broken: Some(BrokenHalf {
                            stored_score,
                            is_delete_half: false,
                        }),
                        synthetic: false,
                        before: SideEntry::absent(),
                        after: change.after,
                    });
                }
                None => expanded.push(change),
            }
        }
        *changes = expanded;
    }

    let detect = options.detect;
    let mut sources: Vec<(usize, u32, bool)> = Vec::new(); // (change idx, initial use, synthetic)
    let mut dests: Vec<usize> = Vec::new();
    if detect != DetectRename::Off {
        for (idx, change) in changes.iter().enumerate() {
            if change.synthetic {
                if options.include_unmodified_sources() {
                    sources.push((idx, 1, true));
                }
                continue;
            }
            if !change.before.present && change.after.present {
                dests.push(idx);
            } else if change.before.present && !change.after.present {
                let initial_used = match change.broken {
                    Some(half) if half.is_delete_half && half.stored_score == 0 => 1,
                    _ => 0,
                };
                sources.push((idx, initial_used, false));
            } else if change.before.present && change.after.present && options.want_copies() {
                sources.push((idx, 1, false));
            }
        }
    }
    let src_pos_of: BTreeMap<usize, usize> = sources
        .iter()
        .enumerate()
        .map(|(pos, &(idx, _, _))| (idx, pos))
        .collect();
    let mut src_use: Vec<u32> = sources.iter().map(|&(_, used, _)| used).collect();
    let mut pairings: BTreeMap<usize, (usize, u32)> = BTreeMap::new();
    let mut warning: Option<String> = None;

    if detect != DetectRename::Off {
        // Phase 1: exact matches. Each destination picks its best
        // identical source (unused sources and basename matches score
        // higher, as in find_identical_files); in copy mode a source
        // may serve several destinations.
        for &dest in &dests {
            let dst_mode = changes[dest].after.mode;
            if dst_mode == 0o160000 {
                continue;
            }
            let Some(dst_oid) = changes[dest].after.oid else {
                continue;
            };
            let mut best: Option<(usize, i32)> = None;
            for &(src, _, _) in &sources {
                let entry = &changes[src].before;
                if entry.mode == 0o160000 || entry.oid != Some(dst_oid) {
                    continue;
                }
                if !((is_regular_mode(entry.mode) && is_regular_mode(dst_mode))
                    || entry.mode == dst_mode)
                {
                    continue;
                }
                let pos = src_pos_of[&src];
                if src_use[pos] > 0 && !options.want_copies() {
                    continue;
                }
                let rank = i32::from(src_use[pos] == 0)
                    + i32::from(basename_same(&changes[src].path, &changes[dest].path));
                if best.is_none_or(|(_, rank_best)| rank > rank_best) {
                    best = Some((src, rank));
                }
            }
            if let Some((src, _)) = best {
                record_pairing(&mut pairings, &mut src_use, &src_pos_of, dest, src, MAX_SCORE);
            }
        }

        // Span hashes for the remaining phases, shared by all sources
        // and destinations (copy sources stay available after use).
        let mut hashes: Vec<Option<BTreeMap<u32, u64>>> =
            (0..changes.len()).map(|_| None).collect();
        for &(src, _, _) in &sources {
            if is_regular_mode(changes[src].before.mode) {
                hashes[src] = Some(span_hash(side_content(&changes[src].before)));
            }
        }
        for &dest in &dests {
            if is_regular_mode(changes[dest].after.mode) {
                hashes[dest] = Some(span_hash(side_content(&changes[dest].after)));
            }
        }

        let minimum = options.minimum_score();

        // Phase 2: unique-basename matches at a raised threshold.
        // Skipped in copy mode and whenever break detection is active,
        // as in Git.
        if detect == DetectRename::Rename && !any_broken && minimum != MAX_SCORE {
            let min_basename_score = minimum + (MAX_SCORE - minimum) / 2;
            let mut src_by_base: BTreeMap<Vec<u8>, Option<usize>> = BTreeMap::new();
            for &(src, _, _) in &sources {
                if src_use[src_pos_of[&src]] > 0 {
                    continue;
                }
                let base = basename_of(&changes[src].path).to_vec();
                match src_by_base.get_mut(&base) {
                    None => {
                        src_by_base.insert(base, Some(src));
                    }
                    Some(slot) => *slot = None,
                }
            }
            let mut dst_by_base: BTreeMap<Vec<u8>, Option<usize>> = BTreeMap::new();
            for &dest in &dests {
                if pairings.contains_key(&dest) {
                    continue;
                }
                let base = basename_of(&changes[dest].path).to_vec();
                match dst_by_base.get_mut(&base) {
                    None => {
                        dst_by_base.insert(base, Some(dest));
                    }
                    Some(slot) => *slot = None,
                }
            }
            for &(src, _, _) in &sources {
                if src_use[src_pos_of[&src]] > 0
                    || !is_regular_mode(changes[src].before.mode)
                {
                    continue;
                }
                if src_by_base.get(basename_of(&changes[src].path)) != Some(&Some(src)) {
                    continue;
                }
                let Some(Some(dest)) = dst_by_base.get(basename_of(&changes[src].path)) else {
                    continue;
                };
                let dest = *dest;
                if pairings.contains_key(&dest) || !is_regular_mode(changes[dest].after.mode) {
                    continue;
                }
                let (Some(src_hash), Some(dst_hash)) = (&hashes[src], &hashes[dest]) else {
                    continue;
                };
                let score = estimate_similarity(
                    src_hash,
                    dst_hash,
                    side_content(&changes[src].before).len(),
                    side_content(&changes[dest].after).len(),
                    min_basename_score,
                );
                if score >= min_basename_score {
                    record_pairing(
                        &mut pairings,
                        &mut src_use,
                        &src_pos_of,
                        dest,
                        src,
                        score,
                    );
                }
            }
        }

        // Phase 3: the inexact similarity matrix. Git keeps only the
        // four best candidates per destination, sorts all of them by
        // score (then basename match) descending, and assigns greedily
        // (renames from unused sources first, then copies from any
        // source). Detection is skipped past the rename limit, with a
        // degraded retries-without-unmodified-sources mode for
        // --find-copies-harder.
        if minimum != MAX_SCORE {
            let remaining_dests: Vec<usize> = dests
                .iter()
                .copied()
                .filter(|dest| !pairings.contains_key(dest))
                .collect();
            let mut matrix_src: Vec<usize> = (0..sources.len()).collect();
            if !options.want_copies() && !any_broken {
                matrix_src.retain(|&pos| src_use[pos] == 0);
            }
            let mut skip_matrix = false;
            if options.rename_limit > 0 {
                let limit = u128::from(options.rename_limit as u64);
                let over = u128::from(remaining_dests.len() as u64)
                    * u128::from(matrix_src.len() as u64)
                    > limit * limit;
                if over {
                    let needed = remaining_dests.len().max(matrix_src.len());
                    let limited: Vec<usize> = matrix_src
                        .iter()
                        .copied()
                        .filter(|&pos| !sources[pos].2)
                        .collect();
                    let limited_over = u128::from(remaining_dests.len() as u64)
                        * u128::from(limited.len() as u64)
                        > limit * limit;
                    if options.find_copies_harder && !limited_over {
                        matrix_src = limited;
                        warning = Some(format!(
                            "warning: only found copies from modified paths due to too many files.\n\
                             warning: you may want to set your diff.renameLimit variable to at least {needed} and retry the command.\n"
                        ));
                    } else {
                        skip_matrix = true;
                        warning = Some(format!(
                            "warning: exhaustive rename detection was skipped due to too many files.\n\
                             warning: you may want to set your diff.renameLimit variable to at least {needed} and retry the command.\n"
                        ));
                    }
                }
            }
            if !skip_matrix && !remaining_dests.is_empty() && !matrix_src.is_empty() {
                #[derive(Clone, Copy)]
                struct Candidate {
                    score: u32,
                    name_same: bool,
                    src_pos: usize,
                    src: usize,
                    add: usize,
                }
                const NUM_CANDIDATE_PER_DST: usize = 4;
                let mut candidates: Vec<Candidate> = Vec::new();
                for &add in &remaining_dests {
                    if !is_regular_mode(changes[add].after.mode) {
                        continue;
                    }
                    let Some(dst_hash) = &hashes[add] else {
                        continue;
                    };
                    let dst_size = side_content(&changes[add].after).len();
                    let mut per_dst: Vec<Candidate> = Vec::new();
                    for &pos in &matrix_src {
                        let src = sources[pos].0;
                        if !is_regular_mode(changes[src].before.mode) {
                            continue;
                        }
                        let Some(src_hash) = &hashes[src] else {
                            continue;
                        };
                        let score = estimate_similarity(
                            src_hash,
                            dst_hash,
                            side_content(&changes[src].before).len(),
                            dst_size,
                            minimum,
                        );
                        if score >= minimum {
                            per_dst.push(Candidate {
                                score,
                                name_same: basename_same(&changes[src].path, &changes[add].path),
                                src_pos: pos,
                                src,
                                add,
                            });
                        }
                    }
                    per_dst.sort_by(|a, b| {
                        b.score
                            .cmp(&a.score)
                            .then_with(|| b.name_same.cmp(&a.name_same))
                            .then_with(|| a.src.cmp(&b.src))
                    });
                    per_dst.truncate(NUM_CANDIDATE_PER_DST);
                    candidates.extend(per_dst);
                }
                candidates.sort_by(|a, b| {
                    b.score
                        .cmp(&a.score)
                        .then_with(|| b.name_same.cmp(&a.name_same))
                });
                for candidate in &candidates {
                    if !pairings.contains_key(&candidate.add)
                        && src_use[candidate.src_pos] == 0
                    {
                        record_pairing(
                            &mut pairings,
                            &mut src_use,
                            &src_pos_of,
                            candidate.add,
                            candidate.src,
                            candidate.score,
                        );
                    }
                }
                if options.want_copies() {
                    for candidate in &candidates {
                        if !pairings.contains_key(&candidate.add) {
                            record_pairing(
                                &mut pairings,
                                &mut src_use,
                                &src_pos_of,
                                candidate.add,
                                candidate.src,
                                candidate.score,
                            );
                        }
                    }
                }
            }
        }
    }

    // Merge surviving broken halves back into in-place modifications.
    // A create half paired from any source other than its delete twin
    // stays paired (and the delete half vanishes); otherwise the pair
    // recombines, the delete source gains a use (turning other
    // destinations paired from it into copies), and the stored score
    // becomes the pair's dissimilarity.
    let mut remove_set: BTreeSet<usize> = BTreeSet::new();
    if any_broken {
        let mut halves: BTreeMap<Vec<u8>, (usize, usize)> = BTreeMap::new();
        for (idx, change) in changes.iter().enumerate() {
            if let Some(half) = change.broken {
                let entry = halves.entry(change.path.clone()).or_insert((usize::MAX, usize::MAX));
                if half.is_delete_half {
                    entry.0 = idx;
                } else {
                    entry.1 = idx;
                }
            }
        }
        for (del_idx, create_idx) in halves.values() {
            let (del_idx, create_idx) = (*del_idx, *create_idx);
            let stored_score = changes[del_idx]
                .broken
                .map(|half| half.stored_score)
                .unwrap_or(0);
            let paired_from_other = match pairings.get(&create_idx) {
                Some((src, _)) => *src != del_idx,
                None => false,
            };
            if paired_from_other {
                changes[create_idx].broken = None;
            } else {
                pairings.remove(&create_idx);
                if let Some(&pos) = src_pos_of.get(&del_idx) {
                    src_use[pos] += 1;
                }
                let del_before = changes[del_idx].before.clone();
                let create = &mut changes[create_idx];
                create.before = del_before;
                create.broken = None;
                if stored_score > 0 {
                    create.broken_score = Some(stored_score);
                }
            }
            changes[del_idx].broken = None;
            remove_set.insert(del_idx);
        }
    }

    // Resolve pairings to renames or copies by source use counts, in
    // destination order, as diff_resolve_rename_copy does.
    if !pairings.is_empty() {
        let mut remaining_use = src_use.clone();
        let ordered: Vec<(usize, usize, u32)> = pairings
            .iter()
            .map(|(&dest, &(src, score))| (dest, src, score))
            .collect();
        for (dest, src, score) in ordered {
            let is_copy = match src_pos_of.get(&src) {
                Some(&pos) => {
                    remaining_use[pos] = remaining_use[pos].saturating_sub(1);
                    remaining_use[pos] > 0
                }
                None => false,
            };
            if changes[src].before.present
                && !changes[src].after.present
                && !changes[src].synthetic
            {
                remove_set.insert(src);
            }
            let src_path = changes[src].path.clone();
            let src_before = changes[src].before.clone();
            let change = &mut changes[dest];
            change.before = src_before;
            change.rename_score = Some(score);
            if is_copy {
                change.copy_from = Some(src_path);
            } else {
                change.old_path = Some(src_path);
            }
        }
    }

    for (idx, change) in changes.iter_mut().enumerate() {
        change.broken = None;
        if change.synthetic {
            remove_set.insert(idx);
        }
    }
    let mut idx = 0;
    changes.retain(|_| {
        let keep = !remove_set.contains(&idx);
        idx += 1;
        keep
    });
    warning
}

pub(crate) fn abbreviate(repo: &gix::Repository, id: gix::ObjectId) -> String {
    let hex = id.to_string();
    // Worktree-side ids may not exist in the odb yet; if the full id does not
    // resolve either, the 7-char prefix is as good as it gets.
    if repo.rev_parse_single(hex.as_str()).is_err() {
        return hex[..7].to_string();
    }
    let hex_len = hex.len();
    let mut len = 7;
    while len < hex_len {
        match repo.rev_parse_single(&hex[..len]) {
            Ok(found) if found.detach() == id => break,
            _ => len += 1,
        }
    }
    hex[..len.min(hex_len)].to_string()
}

fn oid_abbrev(repo: &gix::Repository, entry: &SideEntry) -> String {
    match entry.oid {
        Some(id) => abbreviate(repo, id),
        None => "0000000".to_owned(),
    }
}

fn side_content(entry: &SideEntry) -> &[u8] {
    entry.content.as_deref().unwrap_or(&[])
}

pub(crate) fn write_patch(
    repo: &gix::Repository,
    change: &Change,
    context: u32,
    out: &mut dyn Write,
) -> Result<()> {
    let before = &change.before;
    let after = &change.after;
    if change.old_path.is_none()
        && change.copy_from.is_none()
        && before.present
        && after.present
        && before.mode == after.mode
        && before.oid == after.oid
    {
        return Ok(());
    }
    let old_disp = String::from_utf8_lossy(before_path(change)).into_owned();
    let new_disp = String::from_utf8_lossy(&change.path).into_owned();
    writeln!(out, "diff --git a/{old_disp} b/{new_disp}")?;

    // Git emits mode changes before the similarity/rename headers, and
    // the `index` line (emitted below) after them.
    let renamed = change.old_path.is_some() || change.copy_from.is_some();
    match (before.present, after.present) {
        (false, true) => writeln!(out, "new file mode {:06o}", after.mode)?,
        (true, false) => writeln!(out, "deleted file mode {:06o}", before.mode)?,
        (true, true) => {
            if before.mode != after.mode {
                writeln!(out, "old mode {:06o}", before.mode)?;
                writeln!(out, "new mode {:06o}", after.mode)?;
            }
        }
        (false, false) => {}
    }

    if renamed {
        let percent = similarity_percent(change.rename_score.unwrap_or(MAX_SCORE));
        let (word, source) = match (&change.old_path, &change.copy_from) {
            (_, Some(source)) => ("copy", source),
            (Some(source), None) => ("rename", source),
            (None, None) => unreachable!("renamed requires a paired source"),
        };
        let source = String::from_utf8_lossy(source).into_owned();
        writeln!(out, "similarity index {percent}%")?;
        writeln!(out, "{word} from {source}")?;
        writeln!(out, "{word} to {new_disp}")?;
    } else if let Some(score) = change.broken_score.filter(|score| *score > 0) {
        writeln!(out, "dissimilarity index {}%", similarity_percent(score))?;
    }

    let content_changed = before.oid != after.oid;
    if renamed && !content_changed {
        // Exact-content rename/copy: Git prints no index line or hunks.
        return Ok(());
    }
    if content_changed {
        let old_ab = oid_abbrev(repo, before);
        let new_ab = oid_abbrev(repo, after);
        if before.present && after.present && before.mode != after.mode {
            writeln!(out, "index {old_ab}..{new_ab}")?;
        } else if before.present && after.present {
            writeln!(out, "index {old_ab}..{new_ab} {:06o}", after.mode)?;
        } else {
            writeln!(out, "index {old_ab}..{new_ab}")?;
        }
    }

    if before.mode == 0o160000 || after.mode == 0o160000 {
        // Submodule pointer change.
        writeln!(out, "--- a/{old_disp}")?;
        writeln!(out, "+++ b/{new_disp}")?;
        if let Some(id) = before.oid {
            writeln!(out, "-Subproject commit {id}")?;
        }
        if let Some(id) = after.oid {
            writeln!(out, "+Subproject commit {id}")?;
        }
        return Ok(());
    }

    let binary = (before.present && is_binary(side_content(before)))
        || (after.present && is_binary(side_content(after)));
    if binary {
        let old_name = if before.present { format!("a/{old_disp}") } else { "/dev/null".to_owned() };
        let new_name = if after.present { format!("b/{new_disp}") } else { "/dev/null".to_owned() };
        writeln!(out, "Binary files {old_name} and {new_name} differ")?;
        return Ok(());
    }

    if !content_changed {
        return Ok(());
    }
    if before.present {
        writeln!(out, "--- a/{old_disp}")?;
    } else {
        writeln!(out, "--- /dev/null")?;
    }
    if after.present {
        writeln!(out, "+++ b/{new_disp}")?;
    } else {
        writeln!(out, "+++ /dev/null")?;
    }
    let hunks = unified_hunks(side_content(before), side_content(after), context);
    out.write_all(&hunks)?;
    Ok(())
}

/// Render `--name-only` (status=false) or `--name-status` (status=true).
pub(crate) fn write_name_output(changes: &[Change], status: bool, out: &mut dyn Write) -> Result<()> {
    for change in changes {
        if !status {
            out.write_all(&change.path)?;
            out.write_all(b"\n")?;
            continue;
        }
        let letter = status_letter(change);
        let paired_source = change.copy_from.as_deref().or(change.old_path.as_deref());
        match paired_source {
            Some(old) => {
                let percent = similarity_percent(change.rename_score.unwrap_or(MAX_SCORE));
                write!(out, "{letter}{percent:03}\t")?;
                out.write_all(old)?;
                out.write_all(b"\t")?;
                out.write_all(&change.path)?;
                out.write_all(b"\n")?;
            }
            None => {
                match change.broken_score.filter(|score| *score > 0) {
                    Some(score) => {
                        write!(out, "{letter}{:03}\t", similarity_percent(score))?;
                    }
                    None => write!(out, "{letter}\t")?,
                }
                out.write_all(&change.path)?;
                out.write_all(b"\n")?;
            }
        }
    }
    Ok(())
}

/// Compute the change list between two entry maps (tree-to-tree), with
/// rename detection resolved from configuration. Pathspecs are applied
/// to each side's path before rename detection, matching Git: a rename
/// whose old and new paths do not both match the pathspecs shows up as
/// a separate deletion and addition instead.
pub(crate) fn changes_between_maps(
    repo: &gix::Repository,
    before_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    after_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    pathspecs: &[Vec<u8>],
) -> Result<Vec<Change>> {
    let options = resolve_rename_options(repo, &[])?;
    let (changes, warning) =
        changes_between_maps_with_options(repo, before_map, after_map, pathspecs, &options)?;
    if let Some(warning) = warning {
        eprint!("{warning}");
    }
    Ok(changes)
}

/// Like [`changes_between_maps`] with explicit detection options; also
/// returns the rename-limit warning for the caller to print on stderr
/// after its own output.
pub(crate) fn changes_between_maps_with_options(
    repo: &gix::Repository,
    before_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    after_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    pathspecs: &[Vec<u8>],
    options: &ResolvedRenameOptions,
) -> Result<(Vec<Change>, Option<String>)> {
    let mut all_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    all_paths.extend(before_map.keys().cloned());
    all_paths.extend(after_map.keys().cloned());
    let mut changes = Vec::new();
    for path in &all_paths {
        if !pathspecs.is_empty() && !pathspecs.iter().any(|s| path_matches(path, s)) {
            continue;
        }
        let before = entry_from_map(repo, before_map, path)?;
        let after = entry_from_map(repo, after_map, path)?;
        if entries_equal(&before, &after) {
            if before.present && options.include_unmodified_sources() {
                let source = before.clone();
                changes.push(Change {
                    path: path.clone(),
                    old_path: None,
                    copy_from: None,
                    rename_score: None,
                    broken_score: None,
                    broken: None,
                    synthetic: true,
                    before: source,
                    after,
                });
            }
            continue;
        }
        if !before.present && !after.present {
            continue;
        }
        changes.push(Change {
            path: path.clone(),
            old_path: None,
            copy_from: None,
            rename_score: None,
            broken_score: None,
            broken: None,
            synthetic: false,
            before,
            after,
        });
    }
    let warning = apply_detection(&mut changes, options);
    Ok((changes, warning))
}

fn before_path(change: &Change) -> &[u8] {
    change
        .copy_from
        .as_deref()
        .or(change.old_path.as_deref())
        .unwrap_or(change.path.as_slice())
}

struct Collector {
    buf: Vec<u8>,
    before: Vec<u8>,
}

fn funcname_context(before: &[u8], header: gix::diff::blob::unified_diff::HunkHeader) -> Option<Vec<u8>> {
    // Lines before the hunk (1-based start, so start-1 preceding lines).
    let preceding = (header.before_hunk_start.saturating_sub(1)) as usize;
    if preceding == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(before);
    let mut lines: Vec<&str> = text.lines().collect();
    lines.truncate(preceding);
    for line in lines.iter().rev() {
        let Some(first) = line.bytes().next() else {
            continue;
        };
        if first.is_ascii_alphanumeric() || first == b'_' || first == b'$' {
            let truncated: String = line.chars().take(80).collect();
            return Some(truncated.into_bytes());
        }
    }
    None
}

impl gix::diff::blob::unified_diff::ConsumeHunk for Collector {
    type Out = Self;

    fn consume_hunk(
        &mut self,
        header: gix::diff::blob::unified_diff::HunkHeader,
        lines: &[(gix::diff::blob::unified_diff::DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        // Git omits ",1" for single-line ranges and uses start-1 for empty
        // ranges; format the header ourselves instead of using Display.
        fn range(start: u32, len: u32) -> String {
            if len == 1 {
                format!("{start}")
            } else if len == 0 {
                format!("{},0", start.saturating_sub(1))
            } else {
                format!("{start},{len}")
            }
        }
        let mut head = format!(
            "@@ -{} +{} @@",
            range(header.before_hunk_start, header.before_hunk_len),
            range(header.after_hunk_start, header.after_hunk_len),
        );
        if let Some(funcname) = funcname_context(&self.before, header) {
            head.push(' ');
            self.buf.extend_from_slice(head.as_bytes());
            self.buf.extend_from_slice(&funcname);
            self.buf.push(b'\n');
        } else {
            head.push('\n');
            self.buf.extend_from_slice(head.as_bytes());
        }
        for (kind, content) in lines {
            self.buf.push(kind.to_prefix() as u8);
            self.buf.extend_from_slice(content);
            if !content.ends_with(b"\n") {
                self.buf.extend_from_slice(b"\n\\ No newline at end of file\n");
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {
        self
    }
}

fn unified_hunks(before: &[u8], after: &[u8], context: u32) -> Vec<u8> {
    use gix::diff::blob::unified_diff::ContextSize;
    use gix::diff::blob::UnifiedDiff;
    let input = gix::diff::blob::InternedInput::new(before, after);
    let diff = gix::diff::blob::diff_with_slider_heuristics(
        gix::diff::blob::Algorithm::Myers,
        &input,
    );
    let collector = Collector {
        buf: Vec::new(),
        before: before.to_vec(),
    };
    let unified = UnifiedDiff::new(
        &diff,
        &input,
        collector,
        ContextSize::symmetrical(context),
    );
    match unified.consume() {
        Ok(done) => done.buf,
        Err(_) => Vec::new(),
    }
}

fn line_stats(before: &[u8], after: &[u8]) -> (usize, usize) {
    let input = gix::diff::blob::InternedInput::new(before, after);
    let diff = gix::diff::blob::diff_with_slider_heuristics(
        gix::diff::blob::Algorithm::Myers,
        &input,
    );
    (diff.count_additions() as usize, diff.count_removals() as usize)
}

/// Port of `pprint_rename` in `diff.c`: compacts a rename to
/// `pfx{mid-a => mid-b}sfx` using the common directory prefix and the
/// common suffix from its last slash. Paths Git would C-style quote
/// fall back to the uncompacted form (quoting is not implemented).
fn pprint_rename(a: &[u8], b: &[u8]) -> String {
    if a.iter()
        .chain(b.iter())
        .any(|&c| c < 0x20 || c == b'"' || c == b'\\')
    {
        return format!(
            "{} => {}",
            String::from_utf8_lossy(a),
            String::from_utf8_lossy(b)
        );
    }
    let (len_a, len_b) = (a.len() as i64, b.len() as i64);
    let mut pfx_length: i64 = 0;
    let mut idx = 0usize;
    while idx < a.len() && idx < b.len() && a[idx] == b[idx] {
        if a[idx] == b'/' {
            pfx_length = idx as i64 + 1;
        }
        idx += 1;
    }
    let char_at = |s: &[u8], pos: i64| -> u8 {
        if pos >= 0 && (pos as usize) < s.len() {
            s[pos as usize]
        } else {
            0
        }
    };
    let (mut old_pos, mut new_pos) = (len_a, len_b);
    let bound = pfx_length - if pfx_length > 0 { 1 } else { 0 };
    let mut sfx_length: i64 = 0;
    while bound <= old_pos && bound <= new_pos {
        let (c1, c2) = (char_at(a, old_pos), char_at(b, new_pos));
        if c1 != c2 {
            break;
        }
        if c1 == b'/' {
            sfx_length = len_a - old_pos;
        }
        old_pos -= 1;
        new_pos -= 1;
    }
    let a_midlen = (len_a - pfx_length - sfx_length).max(0) as usize;
    let b_midlen = (len_b - pfx_length - sfx_length).max(0) as usize;
    let pfx = pfx_length as usize;
    let mut out: Vec<u8> = Vec::new();
    if pfx_length + sfx_length > 0 {
        out.extend_from_slice(&a[..pfx]);
        out.push(b'{');
    }
    out.extend_from_slice(&a[pfx..pfx + a_midlen]);
    out.extend_from_slice(b" => ");
    out.extend_from_slice(&b[pfx..pfx + b_midlen]);
    if pfx_length + sfx_length > 0 {
        out.push(b'}');
        out.extend_from_slice(&a[(len_a - sfx_length) as usize..]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct StatRow {
    name: String,
    ins: usize,
    del: usize,
    binary: bool,
    bin_ins: usize,
    bin_del: usize,
}

pub(crate) fn write_stat(changes: &[Change], stdout: &mut dyn Write) -> Result<()> {
    let mut rows: Vec<StatRow> = Vec::new();
    for change in changes {
        let name = match &change.old_path {
            Some(old) => pprint_rename(old, &change.path),
            None => String::from_utf8_lossy(&change.path).into_owned(),
        };
        let name = match change.copy_from.as_deref() {
            Some(source) => pprint_rename(source, &change.path),
            None => name,
        };
        let binary = (change.before.present && is_binary(side_content(&change.before)))
            || (change.after.present && is_binary(side_content(&change.after)));
        if binary {
            // Git reports byte sizes instead of line counts, and only
            // when the content actually changed.
            let changed = change.before.oid != change.after.oid;
            rows.push(StatRow {
                name,
                ins: 0,
                del: 0,
                binary: true,
                bin_ins: if changed && change.after.present {
                    side_content(&change.after).len()
                } else {
                    0
                },
                bin_del: if changed && change.before.present {
                    side_content(&change.before).len()
                } else {
                    0
                },
            });
            continue;
        }
        let (ins, del) = line_stats(side_content(&change.before), side_content(&change.after));
        rows.push(StatRow {
            name,
            ins,
            del,
            binary: false,
            bin_ins: 0,
            bin_del: 0,
        });
    }
    if rows.is_empty() {
        return Ok(());
    }
    let name_width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0);
    let mut count_width = rows
        .iter()
        .filter(|r| !r.binary)
        .map(|r| format!("{}", r.ins + r.del).len())
        .max()
        .unwrap_or(1);
    if rows.iter().any(|r| r.binary) {
        count_width = count_width.max(3);
    }
    let (graph_width, max_change) = stat_graph_width(&rows, name_width, count_width);
    for row in &rows {
        if row.binary {
            if row.bin_ins == 0 && row.bin_del == 0 {
                writeln!(
                    stdout,
                    " {:<name_width$} | {:>count_width$}",
                    row.name,
                    "Bin",
                    name_width = name_width,
                    count_width = count_width,
                )?;
            } else {
                writeln!(
                    stdout,
                    " {:<name_width$} | {:>count_width$} {} -> {} bytes",
                    row.name,
                    "Bin",
                    row.bin_del,
                    row.bin_ins,
                    name_width = name_width,
                    count_width = count_width,
                )?;
            }
            continue;
        }
        let total = row.ins + row.del;
        let graph = stat_graph(row.ins, row.del, graph_width, max_change);
        if graph.is_empty() {
            writeln!(
                stdout,
                " {:<name_width$} | {:>count_width$}",
                row.name,
                total,
                name_width = name_width,
                count_width = count_width,
            )?;
        } else {
            writeln!(
                stdout,
                " {:<name_width$} | {:>count_width$} {}",
                row.name,
                total,
                graph,
                name_width = name_width,
                count_width = count_width,
            )?;
        }
    }
    write_summary_line(changes, stdout)
}

/// Print only the summary lines of [`write_stat`] (the
/// "N files changed, ..." line and create/delete/mode lines), matching
/// what `git commit` and `git cherry-pick` print after the subject line.
pub(crate) fn write_stat_summary(changes: &[Change], stdout: &mut dyn Write) -> Result<()> {
    write_summary_line(changes, stdout)?;
    write_mode_lines(changes, stdout)
}

fn write_summary_line(changes: &[Change], stdout: &mut dyn Write) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut total_ins = 0usize;
    let mut total_del = 0usize;
    for change in changes {
        let binary = (change.before.present && is_binary(side_content(&change.before)))
            || (change.after.present && is_binary(side_content(&change.after)));
        if binary {
            continue;
        }
        let (ins, del) = line_stats(side_content(&change.before), side_content(&change.after));
        total_ins += ins;
        total_del += del;
    }
    let files = changes.len();
    let mut summary = format!(
        " {} file{} changed",
        files,
        if files == 1 { "" } else { "s" }
    );
    let both_zero = total_ins == 0 && total_del == 0;
    if total_ins > 0 || both_zero {
        summary.push_str(&format!(
            ", {} insertion{}(+)",
            total_ins,
            if total_ins == 1 { "" } else { "s" }
        ));
    }
    if total_del > 0 || both_zero {
        summary.push_str(&format!(
            ", {} deletion{}(-)",
            total_del,
            if total_del == 1 { "" } else { "s" }
        ));
    }
    writeln!(stdout, "{summary}")?;
    Ok(())
}

/// Print the create/delete/mode-change lines Git prints after a commit
/// summary (but not after `diff --stat` / `show --stat` output).
pub(crate) fn write_mode_lines(changes: &[Change], stdout: &mut dyn Write) -> Result<()> {
    for change in changes {
        let path = String::from_utf8_lossy(&change.path);
        match (change.before.present, change.after.present) {
            (false, true) => writeln!(stdout, " create mode {:06o} {}", change.after.mode, path)?,
            (true, false) => writeln!(stdout, " delete mode {:06o} {}", change.before.mode, path)?,
            (true, true) if change.before.mode != change.after.mode => writeln!(
                stdout,
                " mode change {:06o} => {:06o} {}",
                change.before.mode,
                change.after.mode,
                path
            )?,
            _ => {}
        }
    }
    Ok(())
}

fn decimal_width(mut n: usize) -> usize {
    let mut width = 1;
    while n >= 10 {
        n /= 10;
        width += 1;
    }
    width
}

/// Port of the width computation in Git's `show_stats` for the default
/// (80-column, non-terminal) case: returns the graph width and the
/// largest change count used for scaling. Long names are not truncated
/// the way Git truncates them; only the graph width follows Git.
fn stat_graph_width(rows: &[StatRow], name_width: usize, number_width: usize) -> (usize, usize) {
    let max_change = rows
        .iter()
        .filter(|row| !row.binary)
        .map(|row| row.ins + row.del)
        .max()
        .unwrap_or(0);
    let bin_width = rows
        .iter()
        .filter(|row| row.binary)
        .map(|row| 14 + decimal_width(row.bin_ins) + decimal_width(row.bin_del))
        .max()
        .unwrap_or(0);
    let width = 80i64;
    let number = number_width as i64;
    let mut graph_width = if max_change + 4 > bin_width {
        max_change as i64
    } else {
        (bin_width - 4) as i64
    };
    let name = name_width as i64;
    if name + number + 6 + graph_width > width {
        if graph_width > width * 3 / 8 - number - 6 {
            graph_width = (width * 3 / 8 - number - 6).max(6);
        }
        if name <= width - number - 6 - graph_width {
            graph_width = width - number - 6 - name;
        }
    }
    (graph_width.max(0) as usize, max_change)
}

fn scale_linear(it: usize, width: usize, max_change: usize) -> usize {
    if it == 0 {
        0
    } else {
        1 + it * (width.saturating_sub(1)) / max_change
    }
}

fn stat_graph(ins: usize, del: usize, graph_width: usize, max_change: usize) -> String {
    if ins + del == 0 || max_change == 0 {
        return String::new();
    }
    let (i, d) = if graph_width <= max_change {
        let mut total = scale_linear(ins + del, graph_width, max_change);
        if total < 2 && ins > 0 && del > 0 {
            total = 2;
        }
        if ins < del {
            let add = scale_linear(ins, graph_width, max_change);
            (add, total.saturating_sub(add))
        } else {
            let del_scaled = scale_linear(del, graph_width, max_change);
            (total.saturating_sub(del_scaled), del_scaled)
        }
    } else {
        (ins, del)
    };
    format!("{}{}", "+".repeat(i), "-".repeat(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_diff_forms() {
        let opts = parse_args(&args(&["--staged"])).unwrap().expect("opts");
        assert!(opts.staged);
        assert_eq!(opts.output, Output::Patch);

        let opts = parse_args(&args(&["--stat", "HEAD~1", "HEAD", "--", "a.txt"]))
            .unwrap()
            .expect("opts");
        assert_eq!(opts.output, Output::Stat);
        assert_eq!(opts.revs, ["HEAD~1", "HEAD"]);
        assert_eq!(opts.paths, [b"a.txt".to_vec()]);

        let opts = parse_args(&args(&["-U5"])).unwrap().expect("opts");
        assert_eq!(opts.context, 5);

        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert!(parse_args(&args(&["-Uabc"])).is_err());
        assert!(parse_args(&args(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn rename_score_parsing_matches_git() {
        // parse_rename_score quirk: bare numbers are scaled by digit
        // count, so `5`, `50` and `50%` are all 50%, bare `100` is 10%
        // and only `100%` is the maximum.
        for (input, percent) in [
            ("", 0),
            ("0", 0),
            ("5", 50),
            ("50", 50),
            ("50%", 50),
            ("90", 90),
            ("9", 90),
            ("100", 10),
            ("100%", 100),
            (".5", 50),
            ("50.5%", 50),
        ] {
            let (score, used) = parse_rename_score(input);
            assert_eq!(used, input.len(), "{input}");
            assert_eq!(similarity_percent(score), percent, "{input} -> {score}");
        }
        let (score, used) = parse_rename_score("50.5%");
        assert_eq!((score, used), (30300, 5));
        let (score, used) = parse_rename_score("50x");
        assert_eq!(used, 2);
        assert_eq!(similarity_percent(score), 50);
    }

    #[test]
    fn parses_rename_option_forms() {
        let opts = parse_args(&args(&["-M90"])).unwrap().expect("opts");
        assert_eq!(opts.rename_ops, [RenameOp::FindRenames(54000)]);

        let opts = parse_args(&args(&["--find-renames=88", "-C", "--no-renames"]))
            .unwrap()
            .expect("opts");
        assert_eq!(
            opts.rename_ops,
            [
                RenameOp::FindRenames(52800),
                RenameOp::FindCopies(0),
                RenameOp::NoRenames,
            ]
        );

        let opts = parse_args(&args(&["-pM50", "-B40/70", "-l", "7"]))
            .unwrap()
            .expect("opts");
        assert_eq!(opts.output, Output::Patch);
        assert_eq!(
            opts.rename_ops,
            [
                RenameOp::FindRenames(30000),
                RenameOp::BreakRewrites(24000, 42000),
                RenameOp::RenameLimit(7),
            ]
        );

        let opts = parse_args(&args(&["--find-copies-harder", "--break-rewrites"]))
            .unwrap()
            .expect("opts");
        assert_eq!(
            opts.rename_ops,
            [
                RenameOp::FindCopiesHarder(true),
                RenameOp::BreakRewrites(0, 0),
            ]
        );

        assert!(parse_args(&args(&["-Mabc"])).is_err());
        assert!(parse_args(&args(&["--find-copies=50x"])).is_err());
        assert!(parse_args(&args(&["-B50x"])).is_err());
        assert!(parse_args(&args(&["-l"])).is_err());
    }

    #[test]
    fn detects_binary_content() {
        assert!(is_binary(b"a\x00b"));
        assert!(!is_binary(b"plain text\n"));
    }

    #[test]
    fn similarity_scores_match_git_delta_estimate() {
        // Percentages verified against system git's similarity index.
        let line_files = |changed: (&str, &str)| {
            let src: String = (0..20).map(|i| format!("line {i}\n")).collect();
            (src.clone(), src.replace(changed.0, changed.1))
        };
        let (src, dst) = line_files(("line 5\n", "line five changed\n"));
        let score = estimate_similarity(
            &span_hash(src.as_bytes()),
            &span_hash(dst.as_bytes()),
            src.len(),
            dst.len(),
            DEFAULT_RENAME_SCORE,
        );
        assert_eq!(similarity_percent(score), 88, "{score}");

        let src: String = (0..10).map(|i| format!("m{i}\n")).collect();
        let dst = src.replace("m3\n", "m3x\n");
        let score = estimate_similarity(
            &span_hash(src.as_bytes()),
            &span_hash(dst.as_bytes()),
            src.len(),
            dst.len(),
            DEFAULT_RENAME_SCORE,
        );
        assert_eq!(similarity_percent(score), 87, "{score}");

        // Far below the 50% floor: no rename candidate.
        let score = estimate_similarity(
            &span_hash(b"keep\n"),
            &span_hash(b"completely different content that shares no lines at all\n"),
            5,
            55,
            DEFAULT_RENAME_SCORE,
        );
        assert_eq!(score, 0);
    }

    #[test]
    fn basename_prepass_threshold_is_stricter() {
        // The 62% subdir case passes the 50% matrix threshold but is
        // rejected at the 75% basename threshold, whose stricter size
        // pre-filter alone already returns 0 for this pair.
        let src: String = (0..10).map(|i| format!("x{i}\n")).collect();
        let dst = src.replace("x3\n", "x3 changed long\n");
        let hashes = (span_hash(src.as_bytes()), span_hash(dst.as_bytes()));
        let score = estimate_similarity(
            &hashes.0,
            &hashes.1,
            src.len(),
            dst.len(),
            DEFAULT_RENAME_SCORE,
        );
        assert_eq!(similarity_percent(score), 62, "{score}");
        let strict = estimate_similarity(
            &hashes.0,
            &hashes.1,
            src.len(),
            dst.len(),
            DEFAULT_RENAME_SCORE + (MAX_SCORE - DEFAULT_RENAME_SCORE) / 2,
        );
        assert_eq!(strict, 0);
    }

    #[test]
    fn pprint_rename_compacts_like_git() {
        assert_eq!(pprint_rename(b"old.txt", b"new.txt"), "old.txt => new.txt");
        assert_eq!(
            pprint_rename(b"dir/old.txt", b"dir/new.txt"),
            "dir/{old.txt => new.txt}"
        );
        assert_eq!(
            pprint_rename(b"sub_old/x.txt", b"sub_new/x.txt"),
            "{sub_old => sub_new}/x.txt"
        );
        assert_eq!(
            pprint_rename(b"a/b/c.txt", b"a/x/c.txt"),
            "a/{b => x}/c.txt"
        );
        assert!(basename_same(b"sub/old.txt", b"other/old.txt"));
        assert!(!basename_same(b"sub/old.txt", b"other/new.txt"));
    }
}

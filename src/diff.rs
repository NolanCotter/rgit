//! `rgit diff` - show changes between the worktree, index, and commits.
//!
//! Supports worktree-vs-index (default), `--staged` (index vs a tree-ish),
//! one tree-ish vs the worktree, and tree-vs-tree comparisons, with unified
//! patch output, `--stat`, `--name-only` and `--name-status`. Exact
//! (100%-similarity) rename detection is included.
//!
//! Limitations: similarity-based rename detection for modified files,
//! external diff drivers, textconv, and `diff.<driver>` attributes are not
//! implemented. Binary detection uses the first 8000 bytes, matching Git.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;

const USAGE: &str = "usage: rgit diff [--staged] [--stat|--name-only|--name-status] [-U<n>] [<tree-ish> [<tree-ish>]] [-- <path>...]";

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
    revs: Vec<String>,
    paths: Vec<Vec<u8>>,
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
    pub(crate) old_path: Option<Vec<u8>>, // Some for renames (exact-content pairing)
    pub(crate) before: SideEntry,
    pub(crate) after: SideEntry,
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
            SideKind::Worktree => Ok(worktree_entry(&workdir, path, &index_map)),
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
            continue;
        }
        if !before.present && !after.present {
            continue;
        }
        changes.push(Change {
            path: path.clone(),
            old_path: None,
            before,
            after,
        });
    }
    detect_exact_renames(&mut changes);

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
    Ok(())
}

fn parse_args(args: &[OsString]) -> Result<Option<Options>> {
    let mut options = Options {
        staged: false,
        output: Output::Patch,
        context: 3,
        revs: Vec::new(),
        paths: Vec::new(),
    };
    let mut parse_options = true;
    let mut operands: Vec<String> = Vec::new();
    for raw in args {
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
                    if let Some(rest) = arg.strip_prefix("-U") {
                        options.context = parse_context(rest)?;
                        continue;
                    }
                    if arg.starts_with("--") {
                        bail!("unsupported diff argument `{arg}`\n\n{USAGE}");
                    }
                    if arg.starts_with('-') && arg.len() > 1 {
                        bail!("unsupported diff flag `{arg}`\n\n{USAGE}");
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
        let oid = crate::index::blob_object_id(&target);
        return SideEntry {
            present: true,
            mode: 0o120000,
            oid: Some(oid),
            content: Some(target),
        };
    }
    let content = std::fs::read(&full).unwrap_or_default();
    let oid = crate::index::blob_object_id(&content);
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

fn detect_exact_renames(changes: &mut Vec<Change>) {
    let mut additions: Vec<usize> = Vec::new();
    let mut deletions: Vec<usize> = Vec::new();
    for (idx, change) in changes.iter().enumerate() {
        if !change.before.present && change.after.present {
            additions.push(idx);
        } else if change.before.present && !change.after.present {
            deletions.push(idx);
        }
    }
    let mut consumed_add: BTreeSet<usize> = BTreeSet::new();
    let mut consumed_del: BTreeSet<usize> = BTreeSet::new();
    for &del in &deletions {
        let del_oid = changes[del].before.oid;
        if del_oid.is_none() || changes[del].before.mode == 0o160000 {
            continue;
        }
        if let Some(&add) = additions
            .iter()
            .find(|&&add| {
                !consumed_add.contains(&add)
                    && changes[add].after.mode == changes[del].before.mode
                    && changes[add].after.oid == del_oid
            })
        {
            consumed_add.insert(add);
            consumed_del.insert(del);
            changes[add].old_path = Some(changes[del].path.clone());
            changes[add].before = changes[del].before.clone();
        }
    }
    let mut idx = 0;
    changes.retain(|_| {
        let keep = !consumed_del.contains(&idx);
        idx += 1;
        keep
    });
}

pub(crate) fn abbreviate(repo: &gix::Repository, id: gix::ObjectId) -> String {
    let hex = id.to_string();
    // Worktree-side ids may not exist in the odb yet; if the full id does not
    // resolve either, the 7-char prefix is as good as it gets.
    if repo.rev_parse_single(hex.as_str()).is_err() {
        return hex[..7].to_string();
    }
    let mut len = 7;
    while len < 40 {
        match repo.rev_parse_single(&hex[..len]) {
            Ok(found) if found.detach() == id => break,
            _ => len += 1,
        }
    }
    hex[..len].to_string()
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
    if change.old_path.is_none() && before.present && after.present && before.mode == after.mode
        && before.oid == after.oid
    {
        return Ok(());
    }
    let old_disp = String::from_utf8_lossy(before_path(change)).into_owned();
    let new_disp = String::from_utf8_lossy(&change.path).into_owned();
    writeln!(out, "diff --git a/{old_disp} b/{new_disp}")?;

    let renamed = change.old_path.is_some();
    if renamed {
        writeln!(out, "similarity index 100%")?;
        let old_path = String::from_utf8_lossy(change.old_path.as_ref().expect("rename")).into_owned();
        writeln!(out, "rename from {old_path}")?;
        writeln!(out, "rename to {new_disp}")?;
        return Ok(());
    }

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

    let content_changed = before.oid != after.oid;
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
        match &change.old_path {
            Some(old) => {
                write!(out, "{letter}100\t")?;
                out.write_all(old)?;
                out.write_all(b"\t")?;
                out.write_all(&change.path)?;
                out.write_all(b"\n")?;
            }
            None => {
                write!(out, "{letter}\t")?;
                out.write_all(&change.path)?;
                out.write_all(b"\n")?;
            }
        }
    }
    Ok(())
}

/// Compute the change list between two entry maps (tree-to-tree), with
/// exact-rename detection applied.
pub(crate) fn changes_between_maps(
    repo: &gix::Repository,
    before_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
    after_map: &BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>,
) -> Result<Vec<Change>> {
    let mut all_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    all_paths.extend(before_map.keys().cloned());
    all_paths.extend(after_map.keys().cloned());
    let mut changes = Vec::new();
    for path in &all_paths {
        let before = entry_from_map(repo, before_map, path)?;
        let after = entry_from_map(repo, after_map, path)?;
        if entries_equal(&before, &after) || (!before.present && !after.present) {
            continue;
        }
        changes.push(Change {
            path: path.clone(),
            old_path: None,
            before,
            after,
        });
    }
    detect_exact_renames(&mut changes);
    Ok(changes)
}

fn before_path(change: &Change) -> &[u8] {
    change
        .old_path
        .as_deref()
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

pub(crate) fn write_stat(changes: &[Change], stdout: &mut dyn Write) -> Result<()> {
    let mut rows: Vec<(String, usize, usize)> = Vec::new();
    let mut total_ins = 0usize;
    let mut total_del = 0usize;
    for change in changes {
        let name = match &change.old_path {
            Some(old) => format!(
                "{} => {}",
                String::from_utf8_lossy(old),
                String::from_utf8_lossy(&change.path)
            ),
            None => String::from_utf8_lossy(&change.path).into_owned(),
        };
        let (ins, del) = if change.old_path.is_some() {
            (0, 0)
        } else {
            line_stats(side_content(&change.before), side_content(&change.after))
        };
        total_ins += ins;
        total_del += del;
        rows.push((name, ins, del));
    }
    if rows.is_empty() {
        return Ok(());
    }
    let name_width = rows.iter().map(|(n, _, _)| n.len()).max().unwrap_or(0);
    let count_width = rows
        .iter()
        .map(|(_, i, d)| format!("{}", i + d).len())
        .max()
        .unwrap_or(1);
    for (name, ins, del) in &rows {
        let total = ins + del;
        let graph = stat_graph(*ins, *del);
        if graph.is_empty() {
            writeln!(
                stdout,
                " {:<name_width$} | {:>count_width$}",
                name,
                total,
                name_width = name_width,
                count_width = count_width,
            )?;
        } else {
            writeln!(
                stdout,
                " {:<name_width$} | {:>count_width$} {}",
                name,
                total,
                graph,
                name_width = name_width,
                count_width = count_width,
            )?;
        }
    }
    let files = rows.len();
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

fn stat_graph(ins: usize, del: usize) -> String {
    // Git scales the graph to fit the terminal; with a non-terminal the
    // default width leaves room for a generous graph, so only very large
    // changes are scaled.
    const MAX: usize = 60;
    let total = ins + del;
    if total == 0 {
        return String::new();
    }
    let (i, d) = if total > MAX {
        let scale = |n: usize| if n == 0 { 0 } else { ((n * MAX) / total).max(1) };
        (scale(ins), scale(del))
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
    fn detects_binary_content() {
        assert!(is_binary(b"a\x00b"));
        assert!(!is_binary(b"plain text\n"));
    }
}

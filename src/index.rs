//! Robust Git index helpers built on `gix-index` 0.59 / `gix` 0.91.
//!
//! # Public API (exact signatures)
//!
//! ```ignore
//! pub fn open_or_empty(repo: &gix::Repository) -> anyhow::Result<gix::index::File>;
//! pub fn upsert_entry(
//!     index: &mut gix::index::File,
//!     path: &gix::bstr::BStr,
//!     id: gix::ObjectId,
//!     mode: gix::index::entry::Mode,
//!     stat: gix::index::entry::Stat,
//! );
//! pub fn remove_entry(index: &mut gix::index::File, path: &gix::bstr::BStr) -> bool;
//! pub fn write_index(index: &mut gix::index::File) -> anyhow::Result<()>;
//! pub fn stat_for_path(path: &std::path::Path) -> anyhow::Result<gix::index::entry::Stat>;
//! ```
//!
//! # Semantics
//!
//! * [`open_or_empty`] opens the persisted index at `repo.index_path()`, or — if no index
//!   file exists yet (new or unborn repository) — returns an empty in-memory index that is
//!   still associated with that path, so [`write_index`] can create the file. It does *not*
//!   synthesise an index from `HEAD`; a missing index file means "empty index", matching
//!   Git's own treatment.
//! * [`upsert_entry`] stages a single stage-0 entry. It replaces any existing entry at the
//!   same path (all stages, so staging a resolved path clears its conflict stages), removes
//!   file/directory-conflicting entries (staging `a` drops `a/b`, and vice versa), keeps
//!   entries sorted by path then stage, and preserves valid modes (`FILE`,
//!   `FILE_EXECUTABLE`, `SYMLINK`, `COMMIT` gitlinks). Any other mode value (including the
//!   sparse-directory mode `DIR` and bit-flag combinations) is normalised to `FILE`;
//!   sparse-directory entries are intentionally not created by this helper.
//! * [`remove_entry`] removes every stage for exactly `path` and reports whether anything
//!   was removed.
//! * [`write_index`] sorts entries and writes through `gix_index::File::write`, which
//!   acquires the `index.lock` lock file and only replaces the index on success (atomic
//!   via the lock/commit path, never a partial in-place overwrite). The partially invalidated tree cache is written as-is; the untracked cache is
//!   omitted because rgit does not yet maintain it.
//! * Every mutation ([`upsert_entry`], and [`remove_entry`] when it removes something)
//!   also invalidates the affected path in the in-memory tree-cache (TREE) and drops
//!   resolve-undo (REUC), preserving unaffected cached directories without risking
//!   stale cache data.
//! * [`stat_for_path`] uses `lstat`-equivalent metadata (no symlink following) and the
//!   `gix-index` Unix `ctime` semantics, mirroring what Git stores in the index.
//!
//! Out of scope for these helpers: intent-to-add entries, sparse-index expansion,
//! split-index handling, and per-stage conflict creation (read those via `gix-index`
//! directly if needed).
//!
//! # Path format and panics
//!
//! `path` arguments must be repository-relative byte strings with `/` separators: non-empty,
//! no leading/trailing `/`, no `\` or NUL bytes, and no empty, `.`, `..`, or `.git`
//! components. [`upsert_entry`] also requires a non-null object id. Violations are
//! programmer errors that would corrupt the index, so they panic; validate user-supplied
//! paths before calling.

#![allow(
    dead_code,
    reason = "helpers are consumed by add/commit/status workers once integrated"
)]

use anyhow::Context as _;

/// Open the persisted index for `repo`, or return an empty index attached to the index
/// path if no index file exists yet (e.g. a freshly initialised or unborn repository).
///
/// The checksum is always verified (`skip_hash = false`). Errors other than "file not
/// found" — corruption, permission problems — are propagated.
pub fn open_or_empty(repo: &gix::Repository) -> anyhow::Result<gix::index::File> {
    let index_path = repo.index_path();
    let index = gix::index::File::at_or_default(
        index_path.clone(),
        repo.object_hash(),
        false,
        gix::index::decode::Options::default(),
    )
    .with_context(|| format!("could not open index at {}", index_path.display()))?;
    Ok(index)
}

/// Stage `path` at stage 0 with the given object id, mode and stat data.
///
/// Replaces any existing entries for `path` in all stages (including conflict stages
/// 1–3) and removes file/directory conflicts, then keeps the index sorted. Valid modes
/// are preserved; invalid/sparse modes normalise to `FILE`. Invalidates the affected tree-cache path and drops resolve-undo data so no
/// stale cache survives the change.
///
/// # Panics
///
/// Panics if `path` is not a valid repository-relative index path or `id` is null;
/// see the module documentation.
pub fn upsert_entry(
    index: &mut gix::index::File,
    path: &gix::bstr::BStr,
    id: gix::ObjectId,
    mode: gix::index::entry::Mode,
    stat: gix::index::entry::Stat,
) {
    validate_path(path);
    assert!(
        !id.is_null(),
        "null object id cannot be staged for index path {path:?}"
    );
    let mode = sanitize_mode(mode);
    let target: &[u8] = path;
    index.remove_entries(|_idx, entry_path, _entry| {
        let candidate: &[u8] = entry_path;
        candidate == target || is_beneath(candidate, target) || is_beneath(target, candidate)
    });
    invalidate_caches(index, path);
    index.dangerously_push_entry(stat, id, gix::index::entry::Flags::empty(), mode, path);
    index.sort_entries();
}

/// Remove every stage of `path` from the index.
///
/// Returns `true` if at least one entry was removed. On removal the affected tree-cache path is invalidated and resolve-undo data
/// is dropped (see [`upsert_entry`]).
///
/// # Panics
///
/// Panics if `path` is not a valid repository-relative index path; see the module
/// documentation.
pub fn remove_entry(index: &mut gix::index::File, path: &gix::bstr::BStr) -> bool {
    validate_path(path);
    let target: &[u8] = path;
    let mut removed = false;
    index.remove_entries(|_idx, entry_path, _entry| {
        let candidate: &[u8] = entry_path;
        let remove = candidate == target;
        removed |= remove;
        remove
    });
    if removed {
        invalidate_caches(index, path);
    }
    removed
}

/// Write `index` back to the path it was opened from (or attached to by
/// [`open_or_empty`]).
///
/// Entries are sorted first. Writing goes through `gix_index::File::write`, which
/// holds the `index.lock` lock and commits atomically; the tree/untracked caches are
/// invalidated on disk by the default extension policy, and the trailing checksum is
/// always computed. The file is created with umask permissions
/// (`core.sharedRepository` group-sharing is not consulted here since no repository
/// handle is available to this helper).
pub fn write_index(index: &mut gix::index::File) -> anyhow::Result<()> {
    index.sort_entries();
    index
        .write(
            gix::index::write::Options {
                extensions: gix::index::write::Extensions::Given {
                    tree_cache: true,
                    untracked_cache: false,
                    end_of_index_entry: false,
                },
                skip_hash: false,
            },
            gix_fs::SharedPermissions::Umask,
        )
        .with_context(|| format!("could not write index at {}", index.path().display()))?;
    Ok(())
}

/// Write `index` atomically while installing a freshly computed TREE cache.
///
/// `gix-index` 0.59 can read and preserve TREE extensions but has no public
/// setter for a newly computed root cache. Serialize the entry portion through
/// the crate, append the cache extension before the trailing index checksum,
/// and commit the result through the same lock-file mechanism used by
/// `File::write`.
pub fn write_index_with_tree(
    index: &mut gix::index::File,
    tree: &gix::index::extension::Tree,
) -> anyhow::Result<()> {
    index.sort_entries();
    let object_hash = index.object_hash();
    let hash_len = object_hash.len_in_bytes();
    let mut bytes = Vec::new();
    index
        .write_to(
            &mut bytes,
            gix::index::write::Options {
                extensions: gix::index::write::Extensions::None,
                skip_hash: false,
            },
        )
        .context("could not serialize index entries")?;
    if bytes.len() < hash_len {
        anyhow::bail!("serialized index is shorter than its checksum");
    }
    bytes.truncate(bytes.len() - hash_len);
    tree.write_to(&mut bytes)
        .context("could not serialize TREE cache extension")?;

    let mut hasher = gix_hash::hasher(object_hash);
    hasher.update(&bytes);
    let digest = hasher
        .try_finalize()
        .context("could not hash rewritten index")?;
    bytes.extend_from_slice(digest.as_slice());

    let mut lock = std::io::BufWriter::with_capacity(
        64 * 1024,
        gix::lock::File::acquire(
            index.path(),
            gix::lock::acquire::Fail::Immediately,
            None,
            gix_fs::SharedPermissions::Umask,
            None,
        )
        .context("could not acquire lock for index file")?,
    );
    use std::io::Write as _;
    lock.write_all(&bytes)
        .context("could not write index with TREE cache")?;
    match lock.into_inner() {
        Ok(lock) => {
            lock.commit()
                .context("could not commit index lock for TREE cache")?;
        }
        Err(err) => return Err(anyhow::Error::new(err.into_error())),
    }
    Ok(())
}

/// Collect index `Stat` data for the filesystem object at `path`.
///
/// Uses `lstat` semantics (symlinks are not followed, matching Git) and `gix-index`'s
/// Unix metadata translation, so the result can be passed straight to [`upsert_entry`].
pub fn stat_for_path(path: &std::path::Path) -> anyhow::Result<gix::index::entry::Stat> {
    let metadata = gix::index::fs::Metadata::from_path_no_follow(path)
        .with_context(|| format!("could not stat {}", path.display()))?;
    let stat = gix::index::entry::Stat::from_fs(&metadata).with_context(|| {
        format!(
            "stat data for {} is out of range for an index entry",
            path.display()
        )
    })?;
    Ok(stat)
}

/// Compute the blob object id for `contents` using the repository object hash.
pub(crate) fn blob_object_id(contents: &[u8], kind: gix::hash::Kind) -> gix::ObjectId {
    let mut hasher = gix::hash::hasher(kind);
    hasher.update(format!("blob {}\0", contents.len()).as_bytes());
    hasher.update(contents);
    let digest = hasher
        .try_finalize()
        .expect("hashing blob contents cannot fail");
    gix::hash::ObjectId::from_bytes_or_panic(digest.as_slice())
}

/// Repository-relative prefix of the current working directory (empty at the
/// worktree root, otherwise ending in `/`). Used to interpret pathspec
/// arguments given from subdirectories.
pub(crate) fn current_prefix(repo: &gix::Repository) -> Vec<u8> {
    let Some(workdir) = repo.workdir() else {
        return Vec::new();
    };
    let Ok(cwd) = std::env::current_dir() else {
        return Vec::new();
    };
    let workdir = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_owned());
    let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    match cwd.strip_prefix(&workdir) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let text = rel.to_string_lossy().replace('\\', "/");
            format!("{text}/").into_bytes()
        }
        _ => Vec::new(),
    }
}

/// Map of path -> (object id, mode) for all unconflicted entries in `index`.
pub(crate) fn index_entry_map(
    index: &gix::index::File,
) -> std::collections::BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)> {
    let mut map = std::collections::BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        let path: &[u8] = entry.path(index);
        map.insert(path.to_vec(), (entry.id, entry.mode));
    }
    map
}

/// Map of path -> (object id, mode) for the tree HEAD points at (empty when
/// HEAD is unborn).
pub(crate) fn head_entry_map(
    repo: &gix::Repository,
) -> anyhow::Result<std::collections::BTreeMap<Vec<u8>, (gix::ObjectId, gix::index::entry::Mode)>>
{
    match repo.head_tree_id() {
        Ok(tree_id) => {
            let tree_oid = tree_id.detach();
            Ok(index_entry_map(&repo.index_from_tree(&tree_oid)?))
        }
        Err(_) => Ok(std::collections::BTreeMap::new()),
    }
}

/// True when the worktree file at `workdir/path` has the same content (and
/// executable bit) as the blob `id`. Raw-content comparison: clean filters
/// and CRLF conversion are not applied.
pub(crate) fn worktree_entry_matches(
    workdir: &std::path::Path,
    path: &[u8],
    id: gix::ObjectId,
    mode: gix::index::entry::Mode,
) -> bool {
    let full = workdir.join(String::from_utf8_lossy(path).into_owned());
    let metadata = match full.symlink_metadata() {
        Ok(m) => m,
        Err(_) => return false,
    };
    if mode == gix::index::entry::Mode::COMMIT {
        return metadata.is_dir();
    }
    if mode == gix::index::entry::Mode::SYMLINK {
        if !metadata.file_type().is_symlink() {
            return false;
        }
        use std::os::unix::ffi::OsStrExt;
        return match std::fs::read_link(&full) {
            Ok(target) => blob_object_id(target.as_os_str().as_bytes(), id.kind()) == id,
            Err(_) => false,
        };
    }
    if metadata.is_dir() || metadata.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let executable = metadata.permissions().mode() & 0o111 != 0;
        if executable != (mode == gix::index::entry::Mode::FILE_EXECUTABLE) {
            return false;
        }
    }
    match std::fs::read(&full) {
        Ok(bytes) => blob_object_id(&bytes, id.kind()) == id,
        Err(_) => false,
    }
}

/// Drop extensions that would be stale after an entry change: the tree cache (TREE) and
/// resolve-undo records (REUC). The untracked cache and fsmonitor data have no removal
/// API in `gix-index`; they are handled by [`write_index`]'s extension policy (the
/// untracked cache is invalidated on disk and fsmonitor data is not written at all).
fn invalidate_caches(index: &mut gix::index::File, path: &gix::bstr::BStr) {
    if let Some(tree) = index.tree_mut() {
        invalidate_tree_path(tree, path);
    }
    let _ = index.remove_resolve_undo();
}

/// Invalidate exactly `path` in a TREE cache while preserving unaffected
/// sibling directories. This mirrors git's cache-tree invalidation: every
/// ancestor becomes invalid, and a final component is removed when it names a
/// cached directory.
fn invalidate_tree_path(tree: &mut gix::index::extension::Tree, path: &[u8]) {
    tree.num_entries = None;
    let (component, rest) = match path.iter().position(|byte| *byte == b'/') {
        Some(slash) => (&path[..slash], Some(&path[slash + 1..])),
        None => (path, None),
    };
    if let Ok(position) = tree
        .children
        .binary_search_by(|child| child.name.as_slice().cmp(component))
    {
        match rest {
            Some(rest) => invalidate_tree_path(&mut tree.children[position], rest),
            None => {
                tree.children.remove(position);
            }
        }
    }
}

/// Preserve recognised single modes; normalise anything else (sparse `DIR`, empty, or
/// bit-flag combinations) to a regular file.
fn sanitize_mode(mode: gix::index::entry::Mode) -> gix::index::entry::Mode {
    use gix::index::entry::Mode;
    match mode {
        Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK | Mode::COMMIT => mode,
        _ => Mode::FILE,
    }
}

/// `true` if `path` lies strictly beneath `prefix` at a component boundary.
fn is_beneath(path: &[u8], prefix: &[u8]) -> bool {
    path.len() > prefix.len() && &path[..prefix.len()] == prefix && path[prefix.len()] == b'/'
}

fn validate_path(path: &gix::bstr::BStr) {
    let bytes: &[u8] = path;
    let valid = !bytes.is_empty()
        && !bytes.contains(&0)
        && bytes.first() != Some(&b'/')
        && bytes.last() != Some(&b'/')
        && !bytes.contains(&b'\\')
        && bytes.split(|&b| b == b'/').all(|component| {
            !component.is_empty()
                && component != &b"."[..]
                && component != &b".."[..]
                && component != &b".git"[..]
        });
    assert!(
        valid,
        "invalid index path {path:?}: expected a non-empty repository-relative path \
         with '/' separators and no empty, `.` or `..` components"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::index::entry::{Flags, Mode, Stage};

    fn oid(fill: u8) -> gix::ObjectId {
        gix::hash::ObjectId::from_bytes_or_panic(&[fill; 20])
    }

    fn empty_index_at(path: std::path::PathBuf) -> gix::index::File {
        gix::index::File::from_state(gix::index::State::new(gix::hash::Kind::Sha1), path)
    }

    fn entry_paths(index: &gix::index::File) -> Vec<String> {
        index
            .entries()
            .iter()
            .map(|entry| {
                let path: &[u8] = entry.path(index);
                String::from_utf8_lossy(path).into_owned()
            })
            .collect()
    }

    fn normalized(path: &str) -> &gix::bstr::BStr {
        gix::bstr::BStr::new(path)
    }

    #[test]
    fn upsert_inserts_stage0_and_replaces_same_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));

        upsert_entry(
            &mut index,
            normalized("hello.txt"),
            oid(1),
            Mode::FILE,
            Default::default(),
        );
        assert_eq!(index.entries().len(), 1);
        assert_eq!(index.entries()[0].stage(), Stage::Unconflicted);
        assert_eq!(index.entries()[0].id, oid(1));

        upsert_entry(
            &mut index,
            normalized("hello.txt"),
            oid(2),
            Mode::FILE_EXECUTABLE,
            Default::default(),
        );
        assert_eq!(
            index.entries().len(),
            1,
            "same path must replace, not duplicate"
        );
        assert_eq!(index.entries()[0].id, oid(2));
        assert_eq!(index.entries()[0].mode, Mode::FILE_EXECUTABLE);
    }

    #[test]
    fn upsert_removes_conflict_stages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        for stage in [Stage::Base, Stage::Ours, Stage::Theirs] {
            index.dangerously_push_entry(
                Default::default(),
                oid(stage as u8),
                Flags::from_stage(stage),
                Mode::FILE,
                normalized("conflicted.txt"),
            );
        }
        index.sort_entries();
        assert_eq!(index.entries().len(), 3);

        upsert_entry(
            &mut index,
            normalized("conflicted.txt"),
            oid(9),
            Mode::FILE,
            Default::default(),
        );
        assert_eq!(index.entries().len(), 1);
        assert_eq!(index.entries()[0].stage(), Stage::Unconflicted);
        assert_eq!(index.entries()[0].id, oid(9));
    }

    #[test]
    fn upsert_removes_file_dir_conflicts_both_directions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));

        upsert_entry(
            &mut index,
            normalized("dir/file.txt"),
            oid(1),
            Mode::FILE,
            Default::default(),
        );
        upsert_entry(
            &mut index,
            normalized("dir/other.txt"),
            oid(2),
            Mode::FILE,
            Default::default(),
        );
        // Staging a file where a directory of entries exists replaces them.
        upsert_entry(
            &mut index,
            normalized("dir"),
            oid(3),
            Mode::FILE,
            Default::default(),
        );
        assert_eq!(entry_paths(&index), ["dir"]);

        // And staging beneath a file replaces that file.
        upsert_entry(
            &mut index,
            normalized("dir/file.txt"),
            oid(4),
            Mode::FILE,
            Default::default(),
        );
        assert_eq!(entry_paths(&index), ["dir/file.txt"]);
    }

    #[test]
    fn upsert_keeps_entries_sorted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        for (n, path) in ["z.txt", "ab", "a.txt", "a-b", "m"].into_iter().enumerate() {
            upsert_entry(
                &mut index,
                normalized(path),
                oid(n as u8 + 1),
                Mode::FILE,
                Default::default(),
            );
        }
        assert_eq!(
            entry_paths(&index),
            ["a-b", "a.txt", "ab", "m", "z.txt"],
            "entries must stay in Git index order after every upsert"
        );
    }

    #[test]
    fn upsert_preserves_valid_modes_and_normalizes_invalid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        let cases = [
            ("exec", Mode::FILE_EXECUTABLE, Mode::FILE_EXECUTABLE),
            ("link", Mode::SYMLINK, Mode::SYMLINK),
            ("submodule", Mode::COMMIT, Mode::COMMIT),
            ("plain", Mode::FILE, Mode::FILE),
            ("sparse-dir", Mode::DIR, Mode::FILE),
            ("empty-mode", Mode::empty(), Mode::FILE),
            ("combo", Mode::FILE | Mode::SYMLINK, Mode::FILE),
        ];
        for (n, (path, given, _expected)) in cases.iter().enumerate() {
            upsert_entry(
                &mut index,
                normalized(path),
                oid(n as u8 + 1),
                *given,
                Default::default(),
            );
        }
        for (path, _given, expected) in cases {
            let entry = index
                .entry_by_path_and_stage(normalized(path), Stage::Unconflicted)
                .expect("entry present");
            assert_eq!(entry.mode, expected, "mode for {path}");
        }
    }

    #[test]
    fn remove_entry_absent_present_and_conflicts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));

        assert!(!remove_entry(&mut index, normalized("missing.txt")));

        upsert_entry(
            &mut index,
            normalized("gone.txt"),
            oid(1),
            Mode::FILE,
            Default::default(),
        );
        assert!(remove_entry(&mut index, normalized("gone.txt")));
        assert!(index.entries().is_empty());
        assert!(!remove_entry(&mut index, normalized("gone.txt")));

        for stage in [Stage::Base, Stage::Ours, Stage::Theirs] {
            index.dangerously_push_entry(
                Default::default(),
                oid(stage as u8),
                Flags::from_stage(stage),
                Mode::FILE,
                normalized("conflicted.txt"),
            );
        }
        assert!(remove_entry(&mut index, normalized("conflicted.txt")));
        assert!(
            index.entries().is_empty(),
            "removal must clear all conflict stages"
        );
    }

    #[test]
    fn write_and_reopen_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("index");
        let mut index = empty_index_at(index_path.clone());
        upsert_entry(
            &mut index,
            normalized("hello.txt"),
            oid(7),
            Mode::FILE_EXECUTABLE,
            Default::default(),
        );

        write_index(&mut index).expect("write_index");
        assert!(index_path.is_file());
        assert!(
            !dir.path().join("index.lock").exists(),
            "lock file must be committed, not left behind"
        );

        let reopened = gix::index::File::at(
            index_path,
            gix::hash::Kind::Sha1,
            false,
            gix::index::decode::Options::default(),
        )
        .expect("reopen written index");
        assert_eq!(entry_paths(&reopened), ["hello.txt"]);
        assert_eq!(reopened.entries()[0].id, oid(7));
        assert_eq!(reopened.entries()[0].mode, Mode::FILE_EXECUTABLE);
        assert_eq!(reopened.entries()[0].stage(), Stage::Unconflicted);
    }

    #[test]
    fn write_index_sorts_entries_pushed_out_of_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let index_path = dir.path().join("index");
        let mut index = empty_index_at(index_path.clone());
        index.dangerously_push_entry(
            Default::default(),
            oid(1),
            Flags::empty(),
            Mode::FILE,
            normalized("z.txt"),
        );
        index.dangerously_push_entry(
            Default::default(),
            oid(2),
            Flags::empty(),
            Mode::FILE,
            normalized("a.txt"),
        );

        write_index(&mut index).expect("write_index sorts before writing");
        let reopened = gix::index::File::at(
            index_path,
            gix::hash::Kind::Sha1,
            false,
            gix::index::decode::Options::default(),
        )
        .expect("reopen written index");
        assert_eq!(entry_paths(&reopened), ["a.txt", "z.txt"]);
    }

    #[test]
    fn stat_for_path_reports_size_and_errors_for_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("hello.txt");
        std::fs::write(&file, b"hello").expect("write fixture");

        let stat = stat_for_path(&file).expect("stat fixture");
        assert_eq!(stat.size, 5);
        assert_ne!(stat.mtime.secs, 0, "mtime must be populated");

        assert!(stat_for_path(&dir.path().join("missing")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stat_for_path_symlink_uses_lstat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::write(&target, [b'x'; 100]).expect("write target");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("target", &link).expect("create symlink");

        let stat = stat_for_path(&link).expect("stat symlink");
        assert_eq!(
            stat.size, 6,
            "size must describe the symlink itself (\"target\"), not its target"
        );
    }

    #[test]
    fn open_or_empty_unborn_repo_then_write_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = gix::init(dir.path()).expect("init repo");
        assert!(
            repo.head().expect("head of fresh repo").is_unborn(),
            "fixture repo must start unborn"
        );

        let mut index = open_or_empty(&repo).expect("open_or_empty on unborn repo");
        assert!(index.entries().is_empty());
        assert_eq!(index.path(), repo.index_path().as_path());

        upsert_entry(
            &mut index,
            normalized("hello.txt"),
            oid(3),
            Mode::FILE,
            Default::default(),
        );
        write_index(&mut index).expect("write into unborn repo");
        assert!(repo.index_path().is_file());

        let reopened = open_or_empty(&repo).expect("reopen persisted index");
        assert_eq!(entry_paths(&reopened), ["hello.txt"]);
        assert_eq!(reopened.entries()[0].id, oid(3));
    }

    #[test]
    #[should_panic(expected = "invalid index path")]
    fn upsert_rejects_absolute_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        upsert_entry(
            &mut index,
            normalized("/etc/passwd"),
            oid(1),
            Mode::FILE,
            Default::default(),
        );
    }

    #[test]
    #[should_panic(expected = "invalid index path")]
    fn upsert_rejects_parent_component() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        upsert_entry(
            &mut index,
            normalized("../escape.txt"),
            oid(1),
            Mode::FILE,
            Default::default(),
        );
    }

    #[test]
    #[should_panic(expected = "null object id")]
    fn upsert_rejects_null_object_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = empty_index_at(dir.path().join("index"));
        upsert_entry(
            &mut index,
            normalized("hello.txt"),
            gix::hash::ObjectId::null(gix::hash::Kind::Sha1),
            Mode::FILE,
            Default::default(),
        );
    }
}

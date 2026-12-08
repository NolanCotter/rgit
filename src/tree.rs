//! Direct index-to-tree writer.
//!
//! [`write_tree_from_index`] converts a sorted `gix-index` into nested Git
//! tree objects in a single streaming pass. It never reads existing tree
//! objects from the object database and never shells out to `git`.
//!
//! # Algorithm
//!
//! Index entries arrive sorted by path. A stack of frames holds one frame
//! per currently-open directory (root first). For each entry, frames past
//! the directory prefix shared with the previous entry are finalized —
//! written via `Repository::write_object` and inserted as a tree entry into
//! the parent frame — new frames are pushed for deeper components, and the
//! leaf entry is appended to the innermost frame. Because entries are
//! path-sorted, entries complete in canonical tree order
//! ([`gix_object::tree::name_order`]); a final `sort()` per tree (adaptive,
//! linear on already-sorted input) is kept as a safety net. The stack is
//! explicit, so path depth does not consume call-stack frames.
//!
//! Complexity: O(total path bytes + total serialized tree bytes) for the
//! streaming pass, plus an O(log k) binary-search duplicate/conflict probe
//! per directory component in a directory with k entries. Memory is
//! proportional to the entries held by the frames on the stack, O(n) worst
//! case for a flat directory, with O(depth) frames.
//!
//! # Errors
//!
//! - Any entry with a nonzero stage (conflicted index) is rejected.
//! - Entries must be strictly sorted by path with no duplicates.
//! - Paths must be non-empty, contain no NUL byte, and every `/`-separated
//!   component must be non-empty and neither `.` nor `..`.
//! - File/directory conflicts (a leaf `a` plus entries under `a/`) are
//!   rejected, as are sparse-directory (`Mode::DIR`) entries, entries whose
//!   object id kind differs from the repository hash, and null object ids.
//! - Entries flagged `Flags::REMOVE` are skipped.
//! - An empty (or all-skipped) index writes the canonical empty tree object
//!   and yields its id for the repository hash kind.

// Not yet wired into the CLI in this scaffold crate; dead-code warnings
// would otherwise fire until the parent integration lands.
#![allow(dead_code)]

use anyhow::{Context, Result, bail};
use gix_object::tree::{self, EntryKind, name_order};

/// One directory currently being built by the streaming pass.
struct Frame<'a> {
    /// Component name within the parent directory; empty for the root.
    name: &'a [u8],
    /// Full repository-relative directory path; empty for the root.
    path: Vec<u8>,
    /// Entries collected so far, in canonical tree order.
    entries: Vec<tree::Entry>,
    /// Number of index entries below this directory, recursively.
    entry_count: u32,
    /// Valid cache nodes for already-closed child directories.
    cache_children: Vec<gix::index::extension::Tree>,
}

/// The root tree id plus a valid TREE cache representation for the index.
pub struct WrittenTree {
    pub id: gix::ObjectId,
    pub cache_tree: gix::index::extension::Tree,
}

/// Write nested tree objects for `index` into `repo` and return the root
/// tree object id. See the module documentation for preconditions and
/// error cases.
pub fn write_tree_from_index(
    repo: &gix::Repository,
    index: &gix::index::File,
) -> anyhow::Result<gix::ObjectId> {
    write_tree_from_index_with_cache(repo, index).map(|written| written.id)
}

/// Write nested tree objects, reusing valid cache-tree subtrees where
/// possible, and return both the root id and a refreshed cache tree.
pub fn write_tree_from_index_with_cache(
    repo: &gix::Repository,
    index: &gix::index::File,
) -> anyhow::Result<WrittenTree> {
    let repo_hash = repo.object_hash();
    let cache_root = index.tree().cloned();
    let mut stack: Vec<Frame<'_>> = vec![Frame {
        name: b"",
        path: Vec::new(),
        entries: Vec::new(),
        entry_count: 0,
        cache_children: Vec::new(),
    }];
    let mut components: Vec<&[u8]> = Vec::new();
    let mut prev_path: Option<&[u8]> = None;

    for entry in index.entries() {
        if entry.flags.contains(gix::index::entry::Flags::REMOVE) {
            continue;
        }
        let path: &[u8] = entry.path_in(index.path_backing());
        let display_path = String::from_utf8_lossy(path);

        if entry.stage_raw() != 0 {
            bail!(
                "refusing to write tree from conflicted index entry `{display_path}` \
                 at stage {}: resolve conflicts first",
                entry.stage_raw()
            );
        }
        if let Some(prev) = prev_path
            && gix::index::Entry::cmp_filepaths(bstr::BStr::new(prev), bstr::BStr::new(path))
                != std::cmp::Ordering::Less
        {
            bail!(
                "index entries are not strictly sorted (duplicate or out-of-order path \
                 `{display_path}`); sort the index before writing a tree"
            );
        }
        prev_path = Some(path);

        if entry.id.kind() != repo_hash {
            bail!(
                "index entry `{display_path}` has object id kind {:?}, \
                 but the repository uses {repo_hash:?}",
                entry.id.kind()
            );
        }
        if entry.id.is_null() {
            bail!(
                "index entry `{display_path}` has a null object id and cannot be \
                 placed in a tree"
            );
        }
        let Some(tree_mode) = entry.mode.to_tree_entry_mode() else {
            bail!(
                "index entry `{display_path}` has unsupported mode {:?}",
                entry.mode
            );
        };
        let tree_mode = tree_mode.normalized();
        if tree_mode.is_tree() {
            bail!(
                "index entry `{display_path}` is a sparse directory entry and cannot \
                 be written as a tree entry"
            );
        }

        components.clear();
        parse_components(path, &mut components)
            .with_context(|| format!("invalid path for index entry `{display_path}`"))?;
        let (dir_components, leaf) = components.split_at(components.len() - 1);
        let leaf = leaf[0];

        // Length of the directory prefix shared with the frames currently
        // open. Frame `i + 1` corresponds to directory component `i`.
        let mut common = 0usize;
        while common < dir_components.len()
            && common + 1 < stack.len()
            && stack[common + 1].name == dir_components[common]
        {
            common += 1;
        }

        // Finalize frames deeper than the shared prefix.
        while stack.len() > common + 1 {
            close_frame_into_parent(repo, &mut stack, cache_root.as_ref(), &display_path)?;
        }

        // Open frames for the remaining directory components.
        while common < dir_components.len() {
            let name = dir_components[common];
            if contains_name(
                &stack.last().expect("root frame exists").entries,
                name,
                true,
            ) {
                bail!(
                    "file/directory conflict at `{}`: path is both a leaf entry and a \
                     directory (while processing `{display_path}`)",
                    String::from_utf8_lossy(name)
                );
            }
            let mut full_path = stack.last().expect("root frame exists").path.clone();
            if !full_path.is_empty() {
                full_path.push(b'/');
            }
            full_path.extend_from_slice(name);
            stack.push(Frame {
                name,
                path: full_path,
                entries: Vec::new(),
                entry_count: 0,
                cache_children: Vec::new(),
            });
            common += 1;
        }

        // Insert the leaf entry into the innermost frame.
        let frame = stack.last_mut().expect("root frame exists");
        if contains_name(&frame.entries, leaf, false) {
            bail!("duplicate or conflicting entry for `{display_path}` while writing tree");
        }
        frame.entries.push(tree::Entry {
            mode: tree_mode,
            filename: leaf.to_vec().into(),
            oid: entry.id,
        });
        frame.entry_count = frame
            .entry_count
            .checked_add(1)
            .context("too many index entries for a TREE cache")?;
    }

    // Finalize every remaining frame down to the root.
    while stack.len() > 1 {
        close_frame_into_parent(repo, &mut stack, cache_root.as_ref(), "<root>")?;
    }
    let root = stack.pop().expect("root frame exists");
    if root.entries.is_empty() {
        let tree = gix_object::Tree {
            entries: root.entries.clone(),
        };
        let id = repo
            .write_object(tree)
            .context("failed to write the empty tree object")?
            .detach();
        return Ok(WrittenTree {
            id,
            cache_tree: cache_node(&root, id),
        });
    }
    finalize_frame(repo, root, cache_root.as_ref())
}

fn close_frame_into_parent(
    repo: &gix::Repository,
    stack: &mut Vec<Frame<'_>>,
    cache_root: Option<&gix::index::extension::Tree>,
    display_path: &str,
) -> Result<()> {
    let frame = stack.pop().expect("a non-root frame exists");
    let name = frame.name.to_vec();
    let finished = finalize_frame(repo, frame, cache_root)?;
    let parent = stack.last_mut().expect("root frame remains");
    if contains_name(&parent.entries, &name, true) {
        bail!(
            "duplicate entry `{}` while writing tree for `{display_path}`",
            String::from_utf8_lossy(&name)
        );
    }
    parent.entries.push(tree::Entry {
        mode: EntryKind::Tree.into(),
        filename: name.into(),
        oid: finished.id,
    });
    parent.entry_count = parent
        .entry_count
        .checked_add(finished.cache_tree.num_entries.unwrap_or(0))
        .context("too many index entries for a TREE cache")?;
    parent.cache_children.push(finished.cache_tree);
    Ok(())
}

/// Split `path` on `/`, validating every component, pushing components into
/// `out`. Rejects empty paths/components, NUL bytes, and `.`/`..`.
fn parse_components<'a>(path: &'a [u8], out: &mut Vec<&'a [u8]>) -> Result<()> {
    if path.is_empty() {
        bail!("path is empty");
    }
    if path.contains(&0) {
        bail!(
            "path `{}` contains a NUL byte",
            String::from_utf8_lossy(path)
        );
    }
    for component in path.split(|byte| *byte == b'/') {
        if component.is_empty() {
            bail!(
                "path `{}` has an empty component",
                String::from_utf8_lossy(path)
            );
        }
        if component == b".".as_slice() {
            bail!(
                "path `{}` has a `.` component",
                String::from_utf8_lossy(path)
            );
        }
        if component == b"..".as_slice() {
            bail!(
                "path `{}` has a `..` component",
                String::from_utf8_lossy(path)
            );
        }
        out.push(component);
    }
    Ok(())
}

/// Whether `entries` (in canonical tree order) already contains `name`,
/// regardless of entry kind. `is_tree` describes the searched-for kind.
fn contains_name(entries: &[tree::Entry], name: &[u8], is_tree: bool) -> bool {
    match entries
        .binary_search_by(|entry| name_order(&entry.filename, entry.mode.is_tree(), name, is_tree))
    {
        Ok(_) => true,
        Err(pos) => {
            // An entry with the same filename but the other kind sorts
            // immediately before or after the insertion point.
            entries
                .get(pos)
                .is_some_and(|entry| entry.filename.as_slice() == name)
                || pos > 0 && entries[pos - 1].filename.as_slice() == name
        }
    }
}

/// Sort entries, reject duplicates, reuse a valid cache node when possible,
/// otherwise serialize the tree object through `repo.write_object`.
fn finalize_frame(
    repo: &gix::Repository,
    mut frame: Frame<'_>,
    cache_root: Option<&gix::index::extension::Tree>,
) -> Result<WrittenTree> {
    if frame.entries.is_empty() {
        bail!(
            "internal error: refusing to write empty tree for directory `{}`",
            String::from_utf8_lossy(frame.name)
        );
    }
    frame.entries.sort();
    if let Some(dup) = frame
        .entries
        .windows(2)
        .find(|pair| pair[0].filename == pair[1].filename)
    {
        bail!(
            "duplicate entry `{}` in tree for directory `{}`",
            String::from_utf8_lossy(&dup[0].filename),
            String::from_utf8_lossy(frame.name)
        );
    }
    frame
        .cache_children
        .sort_by(|a, b| a.name.as_slice().cmp(b.name.as_slice()));

    let display_name = if frame.name.is_empty() {
        "<root>".to_owned()
    } else {
        String::from_utf8_lossy(frame.name).into_owned()
    };
    let cached = find_cache_node(cache_root, &frame.path)
        .filter(|node| cache_node_reusable(repo, node, &frame.entries, frame.entry_count));
    let id = if let Some(node) = cached {
        node.id
    } else {
        let tree = gix_object::Tree {
            entries: frame.entries.clone(),
        };
        repo.write_object(tree)
            .with_context(|| format!("failed to write tree object for directory `{display_name}`"))?
            .detach()
    };
    Ok(WrittenTree {
        id,
        cache_tree: cache_node(&frame, id),
    })
}

fn cache_node(frame: &Frame<'_>, id: gix::ObjectId) -> gix::index::extension::Tree {
    let mut node = gix::index::extension::Tree {
        name: Default::default(),
        id,
        num_entries: Some(frame.entry_count),
        children: frame.cache_children.clone(),
    };
    node.name.extend_from_slice(frame.name);
    node
}

fn find_cache_node<'a>(
    root: Option<&'a gix::index::extension::Tree>,
    path: &[u8],
) -> Option<&'a gix::index::extension::Tree> {
    let mut node = root?;
    if path.is_empty() {
        return Some(node);
    }
    for component in path.split(|byte| *byte == b'/') {
        let position = node
            .children
            .binary_search_by(|child| child.name.as_slice().cmp(component))
            .ok()?;
        node = &node.children[position];
    }
    Some(node)
}

fn cache_node_reusable(
    repo: &gix::Repository,
    node: &gix::index::extension::Tree,
    entries: &[tree::Entry],
    entry_count: u32,
) -> bool {
    if node.num_entries != Some(entry_count) || node.id.is_null() || !cache_subtree_valid(node) {
        return false;
    }

    let child_trees: Vec<_> = entries
        .iter()
        .filter(|entry| entry.mode.is_tree())
        .collect();
    if child_trees.len() != node.children.len() {
        return false;
    }
    let mut recursive_entries = 0u64;
    for child_entry in child_trees {
        let Ok(position) = node
            .children
            .binary_search_by(|child| child.name.as_slice().cmp(child_entry.filename.as_slice()))
        else {
            return false;
        };
        let child = &node.children[position];
        if child.id != child_entry.oid {
            // A valid cache must name the same child object the index would produce.
            // If it does not, the conservative answer is to rewrite this directory.
            return false;
        }
        recursive_entries += u64::from(child.num_entries.unwrap_or(0));
    }
    let direct_entries = entries.iter().filter(|entry| !entry.mode.is_tree()).count() as u64;
    if direct_entries + recursive_entries != u64::from(entry_count) {
        return false;
    }

    // Existence is enough here: TREE entries are object ids of trees by
    // construction/invalidation, and checking full object kind would read and
    // inflate every cached tree on the commit hot path.
    repo.has_object(node.id)
}

fn cache_subtree_valid(node: &gix::index::extension::Tree) -> bool {
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if node.num_entries.is_none() || node.id.is_null() {
            return false;
        }
        stack.extend(node.children.iter());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use gix::index::entry::{Flags, Mode, Stage};

    type Spec<'a> = (&'a [u8], Mode, gix::ObjectId);

    fn bare_repo() -> (tempfile::TempDir, gix::Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = gix::init_bare(dir.path()).unwrap();
        (dir, repo)
    }

    fn blob(repo: &gix::Repository, data: &[u8]) -> gix::ObjectId {
        repo.write_blob(data).unwrap().detach()
    }

    fn make_index(specs: &[Spec<'_>], flags: &[Flags], sort: bool) -> gix::index::File {
        let mut state = gix::index::State::new(repo_hash_kind());
        for (idx, (path, mode, id)) in specs.iter().enumerate() {
            let entry_flags = flags.get(idx).copied().unwrap_or(Flags::empty());
            state.dangerously_push_entry(
                Default::default(),
                *id,
                entry_flags,
                *mode,
                bstr::BStr::new(path),
            );
        }
        if sort {
            state.sort_entries();
        }
        gix::index::File::from_state(state, "index")
    }

    fn repo_hash_kind() -> gix_hash::Kind {
        gix_hash::Kind::Sha1
    }

    fn flat_index(specs: &[Spec<'_>]) -> gix::index::File {
        make_index(specs, &[], true)
    }

    /// Decoded `(filename, kind, oid)` triples of the tree at `id`, in
    /// stored order.
    fn tree_entries(
        repo: &gix::Repository,
        id: gix::ObjectId,
    ) -> Vec<(Vec<u8>, EntryKind, gix::ObjectId)> {
        repo.find_tree(id)
            .unwrap()
            .iter()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.inner.filename.to_vec(),
                    entry.inner.mode.kind(),
                    entry.inner.oid.to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn empty_index_returns_empty_tree_id() {
        let (_dir, repo) = bare_repo();
        let index = flat_index(&[]);
        let oid = write_tree_from_index(&repo, &index).unwrap();
        assert_eq!(oid, gix::ObjectId::empty_tree(repo_hash_kind()));
        assert!(oid.is_empty_tree());
        repo.find_object(oid)
            .expect("the empty tree object is present in the object database");
    }

    #[test]
    fn flat_entries_preserve_modes_and_ids() {
        let (_dir, repo) = bare_repo();
        let file = blob(&repo, b"file");
        let exe = blob(&repo, b"exe");
        let link = blob(&repo, b"target");
        let gitlink = blob(&repo, b"submodule-head");
        let specs: [Spec<'_>; 4] = [
            (b"a-exe", Mode::FILE_EXECUTABLE, exe),
            (b"b-file", Mode::FILE, file),
            (b"c-link", Mode::SYMLINK, link),
            (b"d-sub", Mode::COMMIT, gitlink),
        ];
        let index = flat_index(&specs);
        let root = write_tree_from_index(&repo, &index).unwrap();
        assert_eq!(
            tree_entries(&repo, root),
            vec![
                (b"a-exe".to_vec(), EntryKind::BlobExecutable, exe),
                (b"b-file".to_vec(), EntryKind::Blob, file),
                (b"c-link".to_vec(), EntryKind::Link, link),
                (b"d-sub".to_vec(), EntryKind::Commit, gitlink),
            ]
        );
    }

    #[test]
    fn nested_entries_use_canonical_tree_order() {
        let (_dir, repo) = bare_repo();
        let id = |data: &[u8]| blob(&repo, data);
        let specs: [Spec<'_>; 6] = [
            (b"foo-", Mode::FILE, id(b"dash")),
            (b"foo.txt", Mode::FILE, id(b"txt")),
            (b"foo/x", Mode::FILE, id(b"x")),
            (b"foo0", Mode::FILE, id(b"zero")),
            (b"dir/sub/deep", Mode::FILE, id(b"deep")),
            (b"dir/a", Mode::FILE, id(b"a")),
        ];
        let index = flat_index(&specs);
        let root = write_tree_from_index(&repo, &index).unwrap();
        let root_entries = tree_entries(&repo, root);
        let names: Vec<&[u8]> = root_entries.iter().map(|(n, _, _)| n.as_slice()).collect();
        // Canonical order: '-' (45) and '.' (46) sort before the '/' (47)
        // that a tree name effectively carries; '0' (48) sorts after it.
        assert_eq!(
            names,
            vec![
                b"dir".as_slice(),
                b"foo-".as_slice(),
                b"foo.txt".as_slice(),
                b"foo".as_slice(),
                b"foo0".as_slice(),
            ]
        );
        assert_eq!(root_entries[0].1, EntryKind::Tree);
        assert_eq!(root_entries[3].1, EntryKind::Tree);

        let foo_entries = tree_entries(&repo, root_entries[3].2);
        assert_eq!(foo_entries.len(), 1);
        assert_eq!(foo_entries[0].0, b"x");

        let dir_entries = tree_entries(&repo, root_entries[0].2);
        let dir_names: Vec<&[u8]> = dir_entries.iter().map(|(n, _, _)| n.as_slice()).collect();
        assert_eq!(dir_names, vec![b"a".as_slice(), b"sub".as_slice()]);
        assert_eq!(dir_entries[1].1, EntryKind::Tree);

        let sub_entries = tree_entries(&repo, dir_entries[1].2);
        assert_eq!(sub_entries.len(), 1);
        assert_eq!(sub_entries[0].0, b"deep");
    }

    #[test]
    fn non_utf8_filename_is_preserved() {
        let (_dir, repo) = bare_repo();
        let specs: [Spec<'_>; 1] = [(b"bad\xffname", Mode::FILE, blob(&repo, b"data"))];
        let index = flat_index(&specs);
        let root = write_tree_from_index(&repo, &index).unwrap();
        let entries = tree_entries(&repo, root);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, b"bad\xffname");
    }

    #[test]
    fn deeply_nested_path_is_handled_iteratively() {
        let (_dir, repo) = bare_repo();
        let mut path = Vec::new();
        for _ in 0..64 {
            path.extend_from_slice(b"a/");
        }
        path.extend_from_slice(b"leaf");
        let specs: Vec<Spec<'_>> = vec![(path.as_slice(), Mode::FILE, blob(&repo, b"leaf"))];
        let index = flat_index(&specs);
        let root = write_tree_from_index(&repo, &index).unwrap();
        let mut current = root;
        for _ in 0..64 {
            let entries = tree_entries(&repo, current);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, b"a");
            assert_eq!(entries[0].1, EntryKind::Tree);
            current = entries[0].2;
        }
        let leaf = tree_entries(&repo, current);
        assert_eq!(leaf.len(), 1);
        assert_eq!(leaf[0].0, b"leaf");
    }

    #[test]
    fn conflicted_stage_is_rejected() {
        let (_dir, repo) = bare_repo();
        let specs: [Spec<'_>; 1] = [(b"file", Mode::FILE, blob(&repo, b"data"))];
        let index = make_index(&specs, &[Flags::from_stage(Stage::Ours)], true);
        let err = write_tree_from_index(&repo, &index).unwrap_err();
        assert!(
            err.to_string().contains("stage"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn invalid_paths_are_rejected() {
        let (_dir, repo) = bare_repo();
        let id = blob(&repo, b"data");
        let cases: [&[u8]; 10] = [
            b"",
            b"/absolute",
            b"a//b",
            b"a/",
            b"a/./b",
            b"a/../b",
            b"../escape",
            b".",
            b"..",
            b"a\0b",
        ];
        for path in cases {
            let index = flat_index(&[(path, Mode::FILE, id)]);
            let err = write_tree_from_index(&repo, &index).unwrap_err();
            assert!(
                err.to_string().contains("path") || format!("{err:#}").contains("path"),
                "path {path:?} should fail with a path error, got: {err:#}"
            );
        }
    }

    #[test]
    fn file_directory_conflict_is_rejected() {
        let (_dir, repo) = bare_repo();
        let id = blob(&repo, b"data");
        let specs: [Spec<'_>; 2] = [(b"a", Mode::FILE, id), (b"a/b", Mode::FILE, id)];
        let index = flat_index(&specs);
        let err = write_tree_from_index(&repo, &index).unwrap_err();
        assert!(
            format!("{err:#}").contains("conflict"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn duplicate_and_unsorted_entries_are_rejected() {
        let (_dir, repo) = bare_repo();
        let id = blob(&repo, b"data");

        let dupes: [Spec<'_>; 2] = [(b"a", Mode::FILE, id), (b"a", Mode::FILE, id)];
        let index = flat_index(&dupes);
        let err = write_tree_from_index(&repo, &index).unwrap_err();
        assert!(
            format!("{err:#}").contains("sorted"),
            "unexpected error: {err:#}"
        );

        let unsorted: [Spec<'_>; 2] = [(b"b", Mode::FILE, id), (b"a", Mode::FILE, id)];
        let index = make_index(&unsorted, &[], false);
        let err = write_tree_from_index(&repo, &index).unwrap_err();
        assert!(
            format!("{err:#}").contains("sorted"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn sparse_directory_entry_is_rejected() {
        let (_dir, repo) = bare_repo();
        let specs: [Spec<'_>; 1] = [(b"sparse-dir", Mode::DIR, blob(&repo, b"data"))];
        let index = flat_index(&specs);
        let err = write_tree_from_index(&repo, &index).unwrap_err();
        assert!(
            format!("{err:#}").contains("sparse"),
            "unexpected error: {err:#}"
        );
    }
}

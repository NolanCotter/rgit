//! Conservative repository feature gates.
//!
//! rgit must never silently mutate a repository whose storage format it does
//! not understand. Unsupported formats fail loudly before any index or object
//! write is attempted.

use anyhow::{Context, Result, bail};
use bstr::ByteSlice;

/// Reject repository-level formats and extensions that rgit cannot safely
/// operate on. This check is appropriate before reading or writing local state.
pub fn ensure_supported_repository(repo: &gix::Repository) -> Result<()> {
    if repo.object_hash() != gix::hash::Kind::Sha1 {
        bail!(
            "unsupported repository object format {:?}: only SHA-1 repositories are supported",
            repo.object_hash()
        );
    }

    let config = repo.config_snapshot();
    if let Some(ref_storage) = config.string("extensions.refStorage")
        && !ref_storage.eq_ignore_ascii_case(b"files")
    {
        bail!(
            "unsupported reference storage `{}`: only the files backend is supported",
            ref_storage.to_str_lossy()
        );
    }
    if config.string("extensions.partialClone").is_some() {
        bail!("unsupported partial clone repository: promisor/object-filtering is not supported");
    }
    if config.boolean("core.sparseCheckout").unwrap_or(false) {
        bail!("unsupported sparse checkout repository: sparse worktrees are not supported");
    }

    if let Some(sections) = config.plumbing().sections_by_name("extensions") {
        for section in sections {
            for name in section.value_names() {
                let normalized = name.to_ascii_lowercase();
                let supported = matches!(
                    normalized.as_str(),
                    "noop" | "preciousobjects" | "worktreeconfig" | "relativeworktrees"
                ) || (normalized == "objectformat"
                    && section
                        .value(&name)
                        .is_some_and(|value| value.eq_ignore_ascii_case(b"sha1")))
                    || (normalized == "refstorage"
                        && section
                            .value(&name)
                            .is_some_and(|value| value.eq_ignore_ascii_case(b"files")));
                if !supported && normalized != "partialclone" {
                    bail!(
                        "unsupported repository extension `{normalized}`: refusing to mutate this repository"
                    );
                }
            }
        }
    }

    Ok(())
}

/// Reject index formats that cannot be round-tripped safely by rgit's writer.
pub fn ensure_supported_index(index: &gix::index::File) -> Result<()> {
    if index.link().is_some() || raw_index_has_link_extension(index)? {
        bail!("unsupported split index: refusing to rewrite or discard split-index state");
    }
    if index.is_sparse() {
        bail!("unsupported sparse index: refusing to expand or rewrite sparse directory entries");
    }
    if index.version() == gix::index::Version::V4 {
        bail!("unsupported index version 4: refusing to rewrite path-compressed index data");
    }
    Ok(())
}

/// Inspect the on-disk index extension list for the mandatory `link`
/// extension. `gix-index` deliberately dissolves split-index data while
/// opening it, so the decoded in-memory index no longer reveals that the file
/// was split. Only index v2/v3 need parsing here; v4 is rejected before this
/// function is called.
fn raw_index_has_link_extension(index: &gix::index::File) -> Result<bool> {
    let path = index.path();
    if !path.is_file() {
        return Ok(false);
    }
    let data = std::fs::read(path)
        .with_context(|| format!("failed to inspect index extensions at {}", path.display()))?;
    let hash_len = repo_hash_len(index);
    if data.len() < 12 + hash_len || &data[..4] != b"DIRC" {
        return Ok(false);
    }
    let version = u32::from_be_bytes(data[4..8].try_into().expect("version bytes"));
    if !matches!(version, 2 | 3) {
        return Ok(false);
    }
    let entries = u32::from_be_bytes(data[8..12].try_into().expect("entry count bytes")) as usize;
    let mut offset = 12usize;
    for _ in 0..entries {
        if offset + 62 > data.len() {
            bail!("could not inspect index entries while checking for split-index state");
        }
        let flags = u16::from_be_bytes(data[offset + 60..offset + 62].try_into().expect("flags"));
        let fixed_len = if flags & 0x4000 != 0 { 64 } else { 62 };
        let path_start = offset + fixed_len;
        let Some(path_len) = data[path_start..].iter().position(|byte| *byte == 0) else {
            bail!("could not inspect index paths while checking for split-index state");
        };
        // Entries are padded with NUL bytes to a multiple of eight bytes.
        offset += (fixed_len + path_len + 8) & !7;
    }

    let extensions_end = data.len() - hash_len;
    while offset + 8 <= extensions_end {
        let signature = &data[offset..offset + 4];
        let size = u32::from_be_bytes(
            data[offset + 4..offset + 8]
                .try_into()
                .expect("extension size"),
        ) as usize;
        if signature == b"link" {
            return Ok(true);
        }
        offset = offset
            .checked_add(8)
            .and_then(|value| value.checked_add(size))
            .filter(|value| *value <= extensions_end)
            .context("could not inspect index extensions while checking for split-index state")?;
    }
    Ok(false)
}

fn repo_hash_len(index: &gix::index::File) -> usize {
    index
        .entries()
        .first()
        .map(|entry| entry.id.kind().len_in_bytes())
        .unwrap_or_else(|| gix::hash::Kind::Sha1.len_in_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_repository_and_empty_index_are_supported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = gix::init(dir.path()).expect("init");
        ensure_supported_repository(&repo).expect("ordinary repository");
        let index = crate::index::open_or_empty(&repo).expect("index");
        ensure_supported_index(&index).expect("ordinary index");
    }
}

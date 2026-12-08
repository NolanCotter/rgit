//! Small object-writing fast path used by parallel `add`.
//!
//! This deliberately writes ordinary loose objects directly instead of going
//! through gix's general-purpose object/filter stack. It is used only when the
//! repository is known not to require clean-filter or EOL conversion. The
//! produced objects are normal zlib-compressed loose Git objects.

use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Write a loose object and return its object id. Existing objects are not
/// rewritten; concurrent writers of the same object write identical bytes, so
/// a rename race is benign on POSIX.
pub fn write_loose_object(objects_dir: &Path, kind: &str, data: &[u8]) -> Result<gix::ObjectId> {
    let header = format!("{} {}\0", kind, data.len());
    let mut hasher = gix_hash::hasher(gix_hash::Kind::Sha1);
    hasher.update(header.as_bytes());
    hasher.update(data);
    let digest = hasher.try_finalize().context("SHA-1 finalization failed")?;
    let id = gix::ObjectId::from_bytes_or_panic(digest.as_slice());
    let hex = id.to_string();
    let dir = objects_dir.join(&hex[..2]);
    let final_path = dir.join(&hex[2..]);
    if final_path.symlink_metadata().is_ok() {
        return Ok(id);
    }

    let mut plain = Vec::with_capacity(header.len() + data.len());
    plain.extend_from_slice(header.as_bytes());
    plain.extend_from_slice(data);
    let compressed = zlib_compress(&plain)?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create object directory {}", dir.display()))?;

    let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = final_path.with_file_name(format!("tmp_obj_{}_{}", std::process::id(), serial));
    let write_result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o444);
        }
        let mut file = options
            .open(&temp)
            .with_context(|| format!("cannot create temporary object {}", temp.display()))?;
        file.write_all(&compressed)
            .with_context(|| format!("cannot write temporary object {}", temp.display()))?;
        drop(file);
        std::fs::rename(&temp, &final_path).with_context(|| {
            format!(
                "cannot install loose object {} as {}",
                temp.display(),
                final_path.display()
            )
        })?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_result?;
    Ok(id)
}

fn zlib_compress(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    {
        let mut compressor =
            gix_zlib::stream::deflate::Write::new(&mut out, gix_zlib::Compression::BEST_SPEED);
        compressor
            .write_all(input)
            .context("zlib compression failed")?;
        compressor
            .flush()
            .context("failed to finish zlib compression")?;
    }
    Ok(out)
}

pub struct HashJob {
    pub rel: Vec<u8>,
    pub abs: PathBuf,
    pub symlink: bool,
}

pub struct HashOutcome {
    pub rel: Vec<u8>,
    pub result: Result<gix::ObjectId, String>,
}

/// Hash and write blob objects on a bounded set of worker threads. Object
/// writes are independent because their names are content-derived.
pub fn write_blobs_parallel(objects_dir: &Path, jobs: &[HashJob]) -> Vec<HashOutcome> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let configured = std::env::var("RGIT_ADD_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0);
    let threads = configured
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(8)
        })
        .min(jobs.len());
    if threads <= 1 {
        return jobs
            .iter()
            .map(|job| HashOutcome {
                rel: job.rel.clone(),
                result: write_one(objects_dir, job).map_err(|err| format!("{err:#}")),
            })
            .collect();
    }

    let chunk_len = jobs.len().div_ceil(threads);
    let mut outcomes = Vec::with_capacity(jobs.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in jobs.chunks(chunk_len) {
            handles.push(scope.spawn(move || {
                chunk
                    .iter()
                    .map(|job| HashOutcome {
                        rel: job.rel.clone(),
                        result: write_one(objects_dir, job).map_err(|err| format!("{err:#}")),
                    })
                    .collect::<Vec<_>>()
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(mut part) => outcomes.append(&mut part),
                Err(_) => outcomes.push(HashOutcome {
                    rel: Vec::new(),
                    result: Err("blob worker thread panicked".to_owned()),
                }),
            }
        }
    });
    outcomes
}

fn write_one(objects_dir: &Path, job: &HashJob) -> Result<gix::ObjectId> {
    let data = if job.symlink {
        os_bytes(std::fs::read_link(&job.abs)?.as_os_str())
    } else {
        std::fs::read(&job.abs)?
    };
    write_loose_object(objects_dir, "blob", &data)
}

#[cfg(unix)]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    value.to_string_lossy().into_owned().into_bytes()
}

/// Conservative configuration scan. Returns true only when no local/global
/// attributes file or conversion-enabling config is visible. If detection is
/// uncertain the caller must use the full gix filter pipeline instead.
pub fn raw_clean_is_safe(git_dir: &Path, workdir_has_attributes: bool) -> bool {
    if workdir_has_attributes || git_dir.join("info/attributes").exists() {
        return false;
    }
    let mut config_files = vec![git_dir.join("config")];
    if let Ok(path) = std::env::var("GIT_CONFIG_GLOBAL") {
        if !path.is_empty() && path != "/dev/null" {
            config_files.push(PathBuf::from(path));
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        config_files.push(PathBuf::from(home).join(".gitconfig"));
    }
    if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        config_files.push(PathBuf::from("/etc/gitconfig"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if PathBuf::from(&xdg).join("git/attributes").exists() {
            return false;
        }
    } else if let Some(home) = std::env::var_os("HOME")
        && PathBuf::from(home).join(".config/git/attributes").exists()
    {
        return false;
    }

    for file in config_files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        if config_enables_conversion(&text) {
            return false;
        }
    }
    true
}

fn config_enables_conversion(text: &str) -> bool {
    let mut section = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            section = line.to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().trim_matches('"').to_ascii_lowercase();
        if section == "[core]" && key == "autocrlf" && value != "false" {
            return true;
        }
        if section.starts_with("[filter") && key == "clean" && !value.is_empty() {
            return true;
        }
        if section == "[core]" && key == "attributesfile" && !value.is_empty() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_config_is_detected() {
        assert!(config_enables_conversion("[core]\nautocrlf = input\n"));
        assert!(config_enables_conversion("[filter \"x\"]\nclean = cat\n"));
        assert!(!config_enables_conversion("[core]\nautocrlf = false\n"));
    }
}

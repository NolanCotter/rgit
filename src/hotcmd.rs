//! Conservative dependency-free implementations of the init/add/commit hot
//! paths. Any repository shape or option outside this deliberately small
//! subset asks the caller to fall back to `rgit-full` before mutating state.

use crate::hotcore::{
    IndexEntry, Oid, PackTmp, PreparedBlob, hex_oid, install_pack_tmp, parse_hex_oid, prepare_blob,
    prepare_object, read_index, read_object, write_index, write_index_with_extension, write_object,
    write_object_pack, write_object_pack_tmp,
};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString, c_void};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub enum Action {
    Done(i32),
    Fallback,
}

type HotResult = Result<Action, String>;

fn fallback() -> HotResult {
    Ok(Action::Fallback)
}

pub fn init(args: &[OsString]) -> HotResult {
    if args.len() > 1
        || args
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with('-'))
    {
        return fallback();
    }
    let target = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&target).map_err(|err| format!("create {}: {err}", target.display()))?;
    let target = target
        .canonicalize()
        .map_err(|err| format!("canonicalize {}: {err}", target.display()))?;
    let git_dir = target.join(".git");
    for dir in [
        git_dir.clone(),
        git_dir.join("objects/info"),
        git_dir.join("objects/pack"),
        git_dir.join("refs/heads"),
        git_dir.join("refs/tags"),
        git_dir.join("hooks"),
        git_dir.join("info"),
        git_dir.join("branches"),
    ] {
        fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
    }
    write_file(&git_dir.join("HEAD"), b"ref: refs/heads/master\n")?;
    write_file(
        &git_dir.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n",
    )?;
    write_file(
        &git_dir.join("description"),
        b"Unnamed repository; edit this file 'description' to name the repository.\n",
    )?;
    write_file(
        &git_dir.join("info/exclude"),
        b"# git ls-files --others --exclude-from=.git/info/exclude\n# Lines that start with '#' are comments.\n",
    )?;
    println!("Initialized empty Git repository in {}/", git_dir.display());
    Ok(Action::Done(0))
}

struct Repo {
    workdir: PathBuf,
    gitdir: PathBuf,
}

fn discover_repo() -> Result<Option<Repo>, String> {
    let mut dir = std::env::current_dir().map_err(|err| format!("current directory: {err}"))?;
    loop {
        let dotgit = dir.join(".git");
        match fs::symlink_metadata(&dotgit) {
            Ok(md) if md.is_dir() => {
                let workdir = dir
                    .canonicalize()
                    .map_err(|err| format!("canonicalize {}: {err}", dir.display()))?;
                let gitdir = dotgit
                    .canonicalize()
                    .map_err(|err| format!("canonicalize {}: {err}", dotgit.display()))?;
                return Ok(Some(Repo { workdir, gitdir }));
            }
            Ok(_) => {
                return Err("gitfile/worktree repositories are outside the hot path".to_owned());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("inspect {}: {err}", dotgit.display())),
        }
        if !dir.pop() {
            return Ok(None);
        }
    }
}

fn repository_is_simple(repo: &Repo) -> Result<(), String> {
    let config = repo.gitdir.join("config");
    let config_text = fs::read_to_string(&config).unwrap_or_default();
    let config_lower = config_text.to_ascii_lowercase();
    if config_lower.contains("objectformat")
        || config_lower.contains("[extensions]")
        || config_lower.contains("partialclone")
        || config_lower.contains("sparsecheckout")
        || config_lower.contains("worktreeconfig")
        || config_lower.contains("hookspath")
    {
        return Err("repository extensions are outside the hot path".to_owned());
    }
    for name in ["shallow", "commondir", "gitdir"] {
        if repo.gitdir.join(name).symlink_metadata().is_ok() {
            return Err(format!("repository uses {name}, outside the hot path"));
        }
    }
    if repo
        .gitdir
        .join("objects/info/alternates")
        .symlink_metadata()
        .is_ok()
    {
        return Err("object alternates are outside the hot path".to_owned());
    }
    Ok(())
}

fn conversion_could_apply(repo: &Repo, index: &[IndexEntry]) -> bool {
    if index
        .iter()
        .any(|entry| entry.path == b".gitattributes" || entry.path.ends_with(b"/.gitattributes"))
    {
        return true;
    }
    if excludes_have_rules(&repo.gitdir.join("info/exclude")) {
        return true;
    }
    for path in config_paths(repo) {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let lower = text.to_ascii_lowercase();
        for needle in [
            "autocrlf = true",
            "autocrlf=true",
            "autocrlf = input",
            "autocrlf=input",
            "eol = crlf",
            "eol=crlf",
            "eol = lf",
            "eol=lf",
        ] {
            if lower.contains(needle) {
                return true;
            }
        }
    }
    false
}

fn config_paths(repo: &Repo) -> Vec<PathBuf> {
    let mut out = vec![repo.gitdir.join("config")];
    if let Some(home) = std::env::var_os("HOME") {
        out.push(PathBuf::from(&home).join(".gitconfig"));
        out.push(PathBuf::from(&home).join(".config/git/config"));
    }
    if let Some(path) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        out.push(PathBuf::from(path));
    }
    out
}

fn excludes_have_rules(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    text.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#')
    })
}

#[cfg(unix)]
fn os_bytes(value: &OsStr) -> Vec<u8> {
    value.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(value: &OsStr) -> Vec<u8> {
    value.to_string_lossy().as_bytes().to_vec()
}

fn path_from_rel(root: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(Path::new(OsStr::from_bytes(rel)))
    }
    #[cfg(not(unix))]
    {
        root.join(String::from_utf8_lossy(rel).as_ref())
    }
}

struct Candidate {
    rel: Vec<u8>,
    abs: PathBuf,
    md: fs::Metadata,
}

fn scan_dir(root: &Path, prefix: &[u8], out: &mut Vec<Candidate>) -> Result<(), String> {
    let entries = fs::read_dir(root)
        .map_err(|err| format!("read directory {}: {err}", root.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("read directory {}: {err}", root.display()))?;
    for entry in entries {
        let name_bytes = os_bytes(&entry.file_name());
        if name_bytes == b".git" {
            continue;
        }
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name_bytes);
        let abs = entry.path();
        let md =
            fs::symlink_metadata(&abs).map_err(|err| format!("stat {}: {err}", abs.display()))?;
        if md.is_dir() {
            scan_dir(&abs, &rel, out)?;
        } else if md.is_file() || md.file_type().is_symlink() {
            out.push(Candidate { rel, abs, md });
        }
    }
    Ok(())
}

type StartRoutine = extern "C" fn(*mut c_void) -> *mut c_void;

fn run_pthread_boxes<T>(jobs: Vec<Box<T>>, start: StartRoutine) -> Result<Vec<Box<T>>, String> {
    unsafe extern "C" {
        fn pthread_create(
            thread: *mut usize,
            attr: *const c_void,
            start: StartRoutine,
            arg: *mut c_void,
        ) -> i32;
        fn pthread_join(thread: usize, result: *mut *mut c_void) -> i32;
    }

    let mut threads = Vec::with_capacity(jobs.len());
    let mut create_error = None;
    for job in &jobs {
        let mut thread = 0usize;
        let arg = (&**job as *const T).cast_mut().cast::<c_void>();
        let rc = unsafe { pthread_create(&mut thread, std::ptr::null(), start, arg) };
        if rc == 0 {
            threads.push(thread);
        } else {
            create_error = Some(format!("pthread_create failed with status {rc}"));
            break;
        }
    }
    for thread in threads {
        let mut result = std::ptr::null_mut();
        unsafe {
            pthread_join(thread, &mut result);
        }
    }
    match create_error {
        Some(err) => Err(err),
        None => Ok(jobs),
    }
}

fn worker_count() -> usize {
    unsafe extern "C" {
        fn sysconf(name: i32) -> isize;
    }
    const _SC_NPROCESSORS_ONLN: i32 = 84;
    let cpus = unsafe { sysconf(_SC_NPROCESSORS_ONLN) };
    usize::try_from(cpus).unwrap_or(1).clamp(1, 8)
}

fn control_file_could_apply(repo: &Repo, candidates: &[Candidate], name: &[u8]) -> bool {
    let name = OsStr::new(std::str::from_utf8(name).unwrap_or(".gitattributes"));
    let exists_in = |dir: &[u8]| {
        let mut path = repo.workdir.clone();
        if !dir.is_empty() {
            path = path.join(path_from_rel(Path::new(""), dir));
        }
        path.join(name).symlink_metadata().is_ok()
    };
    if exists_in(b"") {
        return true;
    }
    for cand in candidates {
        let mut dir = Vec::new();
        let mut components = cand.rel.split(|byte| *byte == b'/').peekable();
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                break;
            }
            if !dir.is_empty() {
                dir.push(b'/');
            }
            dir.extend_from_slice(component);
            if exists_in(&dir) {
                return true;
            }
        }
    }
    false
}

fn scan_root_parallel(root: &Path) -> Result<Vec<Candidate>, String> {
    // The transactional batch importer has a lazily-stated parallel scan. The
    // compatibility one-shot command uses this simpler recursive scan; keeping
    // a second pthread directory walker here costs several kilobytes in the
    // size-constrained hot binary.
    let mut out = Vec::new();
    scan_dir(root, b"", &mut out)?;
    Ok(out)
}

fn read_candidate_bytes(cand: &Candidate) -> Result<Vec<u8>, String> {
    if cand.md.file_type().is_symlink() {
        Ok(os_bytes(
            fs::read_link(&cand.abs)
                .map_err(|err| format!("readlink {}: {err}", cand.abs.display()))?
                .as_os_str(),
        ))
    } else {
        // `fs::read` performs an extra file stat and then probes for EOF with a
        // second read. The index scan already owns trustworthy stat data, and
        // hot-add latency is dominated by per-file syscalls on small files, so
        // read exactly the observed length. A concurrent size change still
        // cannot produce a consistent index entry; short reads are errors and
        // extra bytes belong to the next stat generation.
        let len = usize::try_from(cand.md.len())
            .map_err(|_| format!("{} is too large for the hot path", cand.abs.display()))?;
        let mut data = vec![0u8; len];
        let mut file = fs::File::open(&cand.abs)
            .map_err(|err| format!("open {}: {err}", cand.abs.display()))?;
        let mut pos = 0usize;
        while pos < len {
            let count = file
                .read(&mut data[pos..])
                .map_err(|err| format!("read {}: {err}", cand.abs.display()))?;
            if count == 0 {
                return Err(format!(
                    "{} changed size while being read",
                    cand.abs.display()
                ));
            }
            pos += count;
        }
        Ok(data)
    }
}

fn read_regular_into(cand: &Candidate, data: &mut Vec<u8>) -> Result<(), String> {
    let len = usize::try_from(cand.md.len())
        .map_err(|_| format!("{} is too large for the hot path", cand.abs.display()))?;
    data.clear();
    data.resize(len, 0);
    let mut file =
        fs::File::open(&cand.abs).map_err(|err| format!("open {}: {err}", cand.abs.display()))?;
    let mut pos = 0usize;
    while pos < len {
        let count = file
            .read(&mut data[pos..])
            .map_err(|err| format!("read {}: {err}", cand.abs.display()))?;
        if count == 0 {
            return Err(format!(
                "{} changed size while being read",
                cand.abs.display()
            ));
        }
        pos += count;
    }
    Ok(())
}

fn prepare_one(cand: &Candidate) -> Result<PreparedBlob, String> {
    prepare_blob(&read_candidate_bytes(cand)?)
}

struct UnstatedCandidate {
    rel: Vec<u8>,
    abs: PathBuf,
    symlink: bool,
}

enum EntryKind {
    Dir,
    File { symlink: bool },
}

fn classify_entry(abs: &Path, kind: fs::FileType) -> Result<Option<EntryKind>, String> {
    if kind.is_dir() {
        Ok(Some(EntryKind::Dir))
    } else if kind.is_file() || kind.is_symlink() {
        Ok(Some(EntryKind::File {
            symlink: kind.is_symlink(),
        }))
    } else {
        // Some filesystems report DT_UNKNOWN. Resolve that minority case
        // rather than silently omitting the entry.
        let md =
            fs::symlink_metadata(abs).map_err(|err| format!("stat {}: {err}", abs.display()))?;
        if md.is_dir() {
            Ok(Some(EntryKind::Dir))
        } else if md.is_file() || md.file_type().is_symlink() {
            Ok(Some(EntryKind::File {
                symlink: md.file_type().is_symlink(),
            }))
        } else {
            Ok(None)
        }
    }
}

fn scan_paths_dir(
    root: &Path,
    prefix: &[u8],
    out: &mut Vec<UnstatedCandidate>,
) -> Result<(), String> {
    let entries = fs::read_dir(root)
        .map_err(|err| format!("read directory {}: {err}", root.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("read directory {}: {err}", root.display()))?;
    for entry in entries {
        let name_bytes = os_bytes(&entry.file_name());
        if name_bytes == b".git" {
            continue;
        }
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name_bytes);
        let abs = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| format!("file type {}: {err}", abs.display()))?;
        match classify_entry(&abs, kind)? {
            Some(EntryKind::Dir) => scan_paths_dir(&abs, &rel, out)?,
            Some(EntryKind::File { symlink }) => {
                out.push(UnstatedCandidate { rel, abs, symlink });
            }
            None => {}
        }
    }
    Ok(())
}

enum FusedAbort {
    Fallback,
    Io(String),
}

type FusedResult = Result<Vec<(IndexEntry, PreparedBlob)>, FusedAbort>;

fn fused_scan_loop(state: &FusedState) -> Result<(), FusedAbort> {
    loop {
        let index = state.next.fetch_add(1, AtomicOrdering::Relaxed);
        if index >= state.scan_jobs.len() {
            break;
        }
        let (slot, rel, abs) = &state.scan_jobs[index];
        let mut cands: Vec<UnstatedCandidate> = Vec::new();
        scan_paths_dir(abs, rel, &mut cands).map_err(FusedAbort::Io)?;
        // SAFETY: each fetch_add index is unique, so this slot write is
        // the only one for this job in phase 1.
        unsafe {
            *state.slots[*slot].get() = cands;
        }
    }
    Ok(())
}

fn fused_prep_loop(state: &FusedState, prefix: &[usize]) -> FusedResult {
    let mut scratch = Vec::new();
    let mut out: Vec<(IndexEntry, PreparedBlob)> = Vec::new();
    let total = prefix.last().copied().unwrap_or(0);
    loop {
        let start = state.next.fetch_add(16, AtomicOrdering::Relaxed);
        if start >= total {
            break;
        }
        let end = (start + 16).min(total);
        for global in start..end {
            let dir = prefix.partition_point(|&o| o <= global) - 1;
            // SAFETY: slots are fully written and joined before phase 2;
            // concurrent reads of distinct candidates are safe.
            let slot = unsafe { &*state.slots[dir].get() };
            let cand = &slot[global - prefix[dir]];
            match prepare_unstated(cand, &mut scratch) {
                Ok((md, blob)) => {
                    let entry = IndexEntry::from_metadata_owned(cand.rel.clone(), blob.id, &md);
                    out.push((entry, blob));
                }
                Err(_) => return Err(FusedAbort::Fallback),
            }
        }
    }
    Ok(out)
}

struct FusedState {
    scan_jobs: Vec<(usize, Vec<u8>, PathBuf)>,
    slots: Box<[std::cell::UnsafeCell<Vec<UnstatedCandidate>>]>,
    next: AtomicUsize,
}

// SAFETY: phase-1 workers write disjoint slots via fetch_add indices;
// phase 2 reads slots only after pthread_join establishes happens-before,
// and the prefix slice is immutable while prep workers run.
unsafe impl Sync for FusedState {}

struct ScanWorkerBox<'a> {
    state: &'a FusedState,
    result: Option<Result<(), FusedAbort>>,
}

extern "C" fn scan_trampoline(ptr: *mut c_void) -> *mut c_void {
    let job = unsafe { &mut *ptr.cast::<ScanWorkerBox>() };
    job.result = Some(fused_scan_loop(job.state));
    ptr
}

struct PrepWorkerBox<'a> {
    state: &'a FusedState,
    prefix: &'a [usize],
    result: Option<FusedResult>,
}

extern "C" fn prep_trampoline(ptr: *mut c_void) -> *mut c_void {
    let job = unsafe { &mut *ptr.cast::<PrepWorkerBox>() };
    job.result = Some(fused_prep_loop(job.state, job.prefix));
    ptr
}

/// Fused bulk root import: partition the top level, then each worker scans
/// one subtree and prepares its files immediately, so scanning overlaps
/// preparation instead of preceding it. Returns `Ok(None)` for shapes the
/// literal command loop must own (control files anywhere in the tree, or
/// any preparation failure); nothing is published on that path.
fn prepare_root_fused(root: &Path) -> Result<Option<Vec<(IndexEntry, PreparedBlob)>>, String> {
    // Partition the top level, then scan each subtree in parallel into
    // per-directory candidate slots. Preparation then grabs 16-file
    // chunks from the flattened candidate list, so no worker sits idle
    // at the tail while one large directory finishes.
    let entries = fs::read_dir(root)
        .map_err(|err| format!("read directory {}: {err}", root.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("read directory {}: {err}", root.display()))?;
    let mut dirs: Vec<(Vec<u8>, PathBuf)> = Vec::new();
    let mut top_files: Vec<UnstatedCandidate> = Vec::new();
    for entry in entries {
        let rel = os_bytes(&entry.file_name());
        if rel == b".git" {
            continue;
        }
        if rel == b".gitattributes" || rel == b".gitignore" {
            return Ok(None);
        }
        let abs = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| format!("file type {}: {err}", abs.display()))?;
        match classify_entry(&abs, kind)? {
            Some(EntryKind::Dir) => dirs.push((rel, abs)),
            Some(EntryKind::File { symlink }) => {
                top_files.push(UnstatedCandidate { rel, abs, symlink });
            }
            None => {}
        }
    }
    let mut slot_vecs: Vec<Vec<UnstatedCandidate>> = Vec::with_capacity(dirs.len() + 1);
    slot_vecs.push(top_files);
    slot_vecs.resize_with(dirs.len() + 1, Vec::new);
    let slots: Box<[std::cell::UnsafeCell<Vec<UnstatedCandidate>>]> = slot_vecs
        .into_iter()
        .map(std::cell::UnsafeCell::new)
        .collect();
    let scan_jobs: Vec<(usize, Vec<u8>, PathBuf)> = dirs
        .into_iter()
        .enumerate()
        .map(|(i, (rel, abs))| (i + 1, rel, abs))
        .collect();
    let state = FusedState {
        scan_jobs,
        slots,
        next: AtomicUsize::new(0),
    };
    let workers = worker_count();
    // Phase 1: parallel scan into slots.
    if workers <= 1 || state.scan_jobs.is_empty() {
        match fused_scan_loop(&state) {
            Ok(()) => {}
            Err(FusedAbort::Fallback) => return Ok(None),
            Err(FusedAbort::Io(err)) => return Err(err),
        }
    } else {
        let boxes: Vec<Box<ScanWorkerBox>> = (0..workers.min(state.scan_jobs.len()))
            .map(|_| {
                Box::new(ScanWorkerBox {
                    state: &state,
                    result: None,
                })
            })
            .collect();
        for job in run_pthread_boxes(boxes, scan_trampoline)? {
            match job.result {
                Some(Ok(())) => {}
                Some(Err(FusedAbort::Fallback)) => return Ok(None),
                Some(Err(FusedAbort::Io(err))) => return Err(err),
                None => return Err("parallel scan worker did not finish".to_owned()),
            }
        }
    }
    // Control files anywhere in the tree belong to the literal loop.
    for slot in state.slots.iter() {
        let cands = unsafe { &*slot.get() };
        for cand in cands {
            if cand
                .rel
                .split(|byte| *byte == b'/')
                .any(|component| component == b".gitattributes" || component == b".gitignore")
            {
                return Ok(None);
            }
        }
    }
    // Flattened candidate offsets for the prepare phase.
    let mut prefix: Vec<usize> = vec![0];
    for slot in state.slots.iter() {
        let len = unsafe { &*slot.get() }.len();
        let next = prefix.last().copied().unwrap_or(0) + len;
        prefix.push(next);
    }
    let total = prefix.last().copied().unwrap_or(0);
    if total == 0 {
        return Ok(Some(Vec::new()));
    }
    state.next.store(0, AtomicOrdering::Relaxed);
    let mut all: Vec<(IndexEntry, PreparedBlob)> = Vec::new();
    let prep_workers = workers.min(total.div_ceil(16));
    if prep_workers <= 1 {
        match fused_prep_loop(&state, &prefix) {
            Ok(mut items) => all.append(&mut items),
            Err(FusedAbort::Fallback) => return Ok(None),
            Err(FusedAbort::Io(err)) => return Err(err),
        }
    } else {
        let boxes: Vec<Box<PrepWorkerBox>> = (0..prep_workers)
            .map(|_| {
                Box::new(PrepWorkerBox {
                    state: &state,
                    prefix: &prefix,
                    result: None,
                })
            })
            .collect();
        for job in run_pthread_boxes(boxes, prep_trampoline)? {
            match job.result {
                Some(Ok(mut items)) => all.append(&mut items),
                Some(Err(FusedAbort::Fallback)) => return Ok(None),
                Some(Err(FusedAbort::Io(err))) => return Err(err),
                None => return Err("parallel import worker did not finish".to_owned()),
            }
        }
    }
    all.sort_unstable_by(|a, b| a.0.path.cmp(&b.0.path));
    Ok(Some(all))
}

/// Linux `O_NOATIME` (01000000 octal): bulk reads must not dirty atime
/// metadata on every file. Falls back to a plain open where unsupported.
#[cfg(unix)]
const O_NOATIME: i32 = 0o1000000;

fn prepare_unstated(
    cand: &UnstatedCandidate,
    scratch: &mut Vec<u8>,
) -> Result<(fs::Metadata, PreparedBlob), String> {
    if cand.symlink {
        let md = fs::symlink_metadata(&cand.abs)
            .map_err(|err| format!("stat {}: {err}", cand.abs.display()))?;
        if !md.file_type().is_symlink() {
            return Err(format!(
                "{} changed type while being read",
                cand.abs.display()
            ));
        }
        let target = fs::read_link(&cand.abs)
            .map_err(|err| format!("readlink {}: {err}", cand.abs.display()))?;
        let data = os_bytes(target.as_os_str());
        return Ok((md, prepare_blob(&data)?));
    }

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOATIME)
            .open(&cand.abs)
            .or_else(|_| fs::File::open(&cand.abs))
            .map_err(|err| format!("open {}: {err}", cand.abs.display()))?
    };
    #[cfg(not(unix))]
    let mut file =
        fs::File::open(&cand.abs).map_err(|err| format!("open {}: {err}", cand.abs.display()))?;
    let md = file
        .metadata()
        .map_err(|err| format!("stat {}: {err}", cand.abs.display()))?;
    if !md.is_file() {
        return Err(format!("{} is not a regular file", cand.abs.display()));
    }
    let len = usize::try_from(md.len())
        .map_err(|_| format!("{} is too large for the hot path", cand.abs.display()))?;
    scratch.clear();
    scratch.resize(len, 0);
    let mut pos = 0usize;
    while pos < len {
        let count = file
            .read(&mut scratch[pos..])
            .map_err(|err| format!("read {}: {err}", cand.abs.display()))?;
        if count == 0 {
            return Err(format!(
                "{} changed size while being read",
                cand.abs.display()
            ));
        }
        pos += count;
    }
    Ok((md, prepare_blob(scratch)?))
}

fn hash_candidates(repo_gitdir: &Path, candidates: &[&Candidate]) -> Vec<Result<Oid, String>> {
    // Large adds dominate the loose-object filesystem path: every loose object
    // normally costs a create/write/rename in a shared journaling filesystem.
    // Prepare sequentially, then batch them into one ordinary Git pack
    // instead. (Bulk imports use the fused parallel path in batch mode;
    // keeping a second parallel preparer here cost more binary size than
    // the one-shot speedup was worth.)
    if candidates.len() >= 32 {
        let mut scratch = Vec::new();
        let mut prepared: Vec<Result<PreparedBlob, String>> = Vec::with_capacity(candidates.len());
        for cand in candidates {
            let prepared_one = if cand.md.is_file() {
                read_regular_into(cand, &mut scratch).and_then(|()| prepare_blob(&scratch))
            } else {
                prepare_one(cand)
            };
            prepared.push(prepared_one);
        }
        if prepared.iter().any(|result| result.is_err()) {
            return prepared
                .into_iter()
                .map(|result| result.map(|blob| blob.id))
                .collect();
        }
        let blobs: Vec<PreparedBlob> = prepared
            .into_iter()
            .map(|result| result.expect("checked for errors"))
            .collect();
        let ids = blobs.iter().map(|blob| Ok(blob.id)).collect();
        if let Err(err) = write_object_pack(repo_gitdir, &blobs) {
            return vec![Err(err); candidates.len()];
        }
        // This binary exits immediately after the add. Avoid thousands of
        // small malloc teardown calls; the kernel reclaims the whole arena
        // more cheaply at process exit. This is intentionally limited to the
        // object-writing success path of the short-lived CLI.
        std::mem::forget(blobs);
        return ids;
    }

    // Small updates remain ordinary loose objects. Precreate fanout
    // directories once so the writer does not retry mkdir for every object.
    if candidates.len() > 1 {
        for fanout in 0..256 {
            let _ = fs::create_dir(repo_gitdir.join("objects").join(format!("{fanout:02x}")));
        }
    }
    candidates
        .iter()
        .map(|cand| {
            let data = read_candidate_bytes(cand)?;
            write_object(repo_gitdir, "blob", &data)
        })
        .collect()
}

fn normalize_rel(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.is_empty() || bytes[0] == b'/' {
        return None;
    }
    let mut rel = bytes.to_vec();
    while rel.starts_with(b"./") {
        rel.drain(..2);
    }
    if rel.is_empty() {
        return Some(b".".to_vec());
    }
    if rel == b"." {
        return Some(rel);
    }
    for component in rel.split(|byte| *byte == b'/') {
        if component.is_empty() || component == b"." || component == b".." {
            return None;
        }
    }
    Some(rel)
}

fn scope_contains(scope: &[u8], path: &[u8]) -> bool {
    scope == b"."
        || path == scope
        || (path.len() > scope.len() && path.starts_with(scope) && path[scope.len()] == b'/')
}

enum FastBatchOp {
    Add(Vec<u8>),
    Commit {
        messages: Vec<String>,
        allow_empty: bool,
    },
}

fn parse_fast_batch_ops(commands: &[Vec<OsString>]) -> Option<Vec<FastBatchOp>> {
    let mut ops = Vec::new();
    for command in commands {
        let name = command.first()?.to_string_lossy();
        let rest = &command[1..];
        if name == "add" && rest.len() == 1 {
            let rel = normalize_rel(&os_bytes(rest[0].as_os_str()))?;
            if rel != b"."
                && rel
                    .split(|byte| *byte == b'/')
                    .any(|component| component == b".gitattributes" || component == b".gitignore")
            {
                return None;
            }
            ops.push(FastBatchOp::Add(rel));
            continue;
        }
        if name == "commit" {
            let mut messages = Vec::new();
            let mut allow_empty = false;
            let mut index = 0usize;
            while index < rest.len() {
                let arg = rest[index].to_string_lossy();
                if arg == "-m" || arg == "--message" {
                    index += 1;
                    messages.push(rest.get(index)?.to_string_lossy().into_owned());
                } else if let Some(message) = arg.strip_prefix("--message=") {
                    messages.push(message.to_owned());
                } else if arg == "--allow-empty" {
                    allow_empty = true;
                } else if arg == "--no-verify" {
                    // Hook presence is rejected below before the fast path starts.
                } else {
                    return None;
                }
                index += 1;
            }
            if messages.is_empty() {
                return None;
            }
            ops.push(FastBatchOp::Commit {
                messages,
                allow_empty,
            });
        }
    }
    if ops.is_empty() || !matches!(ops.last(), Some(FastBatchOp::Commit { .. })) {
        return None;
    }
    Some(ops)
}

fn append_reflog_batch(repo: &Repo, refname: Option<&str>, lines: &[String]) -> Result<(), String> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut paths = vec![repo.gitdir.join("logs/HEAD")];
    if let Some(name) = refname {
        paths.push(repo.gitdir.join("logs").join(name));
    }
    let mut data = String::new();
    for line in lines {
        data.push_str(line);
    }
    for path in paths {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| format!("open {}: {err}", path.display()))?;
        file.write_all(data.as_bytes())
            .map_err(|err| format!("write {}: {err}", path.display()))?;
    }
    Ok(())
}

/// Background pack preparation for bulk-import blobs. The pack bytes are
/// built and written to temporary files on a thread while the main thread
/// builds trees and commits; the temporaries are renamed to their final
/// content-addressed names only at publish time. The guard joins and
/// deletes the temporaries on every non-publishing exit path, so a
/// fallback or failure publishes nothing. Uses raw pthreads like the
/// rest of the hot binary: std::thread would pull in runtime machinery
/// costing far more than this feature is worth.
struct BulkPack {
    thread: usize,
    job: *mut BulkJob,
    tmp: Option<PackTmp>,
    joined: bool,
}

struct BulkJob {
    git_dir: PathBuf,
    blobs: Vec<PreparedBlob>,
    result: Option<Result<PackTmp, String>>,
}

extern "C" fn bulk_pack_trampoline(ptr: *mut c_void) -> *mut c_void {
    let job = unsafe { &mut *ptr.cast::<BulkJob>() };
    job.result = Some(write_object_pack_tmp(&job.git_dir, &job.blobs, "_bulk"));
    ptr
}

impl BulkPack {
    fn spawn(git_dir: PathBuf, blobs: Vec<PreparedBlob>) -> Result<BulkPack, String> {
        unsafe extern "C" {
            fn pthread_create(
                thread: *mut usize,
                attr: *const c_void,
                start: extern "C" fn(*mut c_void) -> *mut c_void,
                arg: *mut c_void,
            ) -> i32;
        }
        let boxed = Box::new(BulkJob {
            git_dir,
            blobs,
            result: None,
        });
        let ptr = Box::into_raw(boxed);
        let mut thread: usize = 0;
        let rc = unsafe {
            pthread_create(
                &mut thread,
                std::ptr::null(),
                bulk_pack_trampoline,
                ptr.cast::<c_void>(),
            )
        };
        if rc != 0 {
            unsafe { drop(Box::from_raw(ptr)) };
            return Err(format!("spawn pack thread failed with status {rc}"));
        }
        Ok(BulkPack {
            thread,
            job: ptr,
            tmp: None,
            joined: false,
        })
    }

    fn finish(&mut self) -> Result<(), String> {
        if self.joined {
            return Ok(());
        }
        unsafe extern "C" {
            fn pthread_join(thread: usize, result: *mut *mut c_void) -> i32;
        }
        let mut ret: *mut c_void = std::ptr::null_mut();
        let rc = unsafe { pthread_join(self.thread, &mut ret) };
        self.joined = true;
        let boxed = unsafe { Box::from_raw(self.job) };
        if rc != 0 {
            return Err(format!("join pack thread failed with status {rc}"));
        }
        match boxed.result {
            Some(Ok(tmp)) => {
                self.tmp = Some(tmp);
                Ok(())
            }
            Some(Err(err)) => Err(err),
            None => Err("bulk pack thread produced no result".to_owned()),
        }
    }

    fn install(&mut self) -> Result<(), String> {
        self.finish()?;
        match &self.tmp {
            Some(tmp) => install_pack_tmp(tmp),
            None => Ok(()),
        }
    }

    fn cleanup(&mut self) {
        let _ = self.finish();
        if let Some(tmp) = self.tmp.take() {
            if let Some(path) = &tmp.tmp_pack {
                let _ = fs::remove_file(path);
            }
            if let Some(path) = &tmp.tmp_idx {
                let _ = fs::remove_file(path);
            }
        }
    }
}

struct BulkGuard {
    pack: Option<BulkPack>,
    installed: bool,
}

impl Drop for BulkGuard {
    fn drop(&mut self) {
        if !self.installed
            && let Some(pack) = self.pack.as_mut()
        {
            pack.cleanup();
        }
    }
}

/// Transactional file-per-commit batch import. Unlike the literal command
/// loop, this keeps the index and object graph in memory and publishes one
/// final object pack, index, ref, and reflog. The final repository is the
/// same for the supported input shape, but intermediate states are not made
/// visible to concurrent readers while the batch is running.
fn fast_batch(ops: &[FastBatchOp]) -> Result<bool, String> {
    let Some(repo) = discover_repo()? else {
        return Err("not inside a git repository".to_owned());
    };
    if repository_is_simple(&repo).is_err() || hooks_could_run(&repo) {
        return Ok(false);
    }
    let cwd = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|err| format!("current directory: {err}"))?;
    if cwd != repo.workdir {
        return Ok(false);
    }
    let index_path = repo.gitdir.join("index");
    let mut entries = match read_index(&index_path) {
        Ok(Some(entries)) => entries,
        Ok(None) => Vec::new(),
        Err(_) => return Ok(false),
    };
    if conversion_could_apply(&repo, &entries) {
        return Ok(false);
    }
    let head = match read_head(&repo) {
        Ok(Some(head)) => head,
        _ => return Ok(false),
    };

    let mut candidates = Vec::new();
    for op in ops {
        let FastBatchOp::Add(rel) = op else {
            continue;
        };
        if rel == b"." {
            continue;
        }
        let abs = path_from_rel(&repo.workdir, rel);
        let md = match fs::symlink_metadata(&abs) {
            Ok(md) if md.is_file() || md.file_type().is_symlink() => md,
            _ => return Ok(false),
        };
        candidates.push(Candidate {
            rel: rel.clone(),
            abs,
            md,
        });
    }
    if control_file_could_apply(&repo, &candidates, b".gitattributes")
        || control_file_could_apply(&repo, &candidates, b".gitignore")
    {
        return Ok(false);
    }

    let (author_name, author_email) = identity("author", &repo)?;
    let (committer_name, committer_email) = identity("committer", &repo)?;
    let mut objects = Vec::new();
    // Tree cache of the last commit plus the paths changed since, so each
    // commit only re-hashes the subtrees it actually touched.
    let mut tree_state: Option<CacheNode> = None;
    let mut dirty_paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut reflog_lines = Vec::new();
    let mut output_lines = Vec::new();
    let mut head_commit = head.commit;
    let mut parent_tree = None;
    if let Some(parent) = head_commit {
        match read_object(&repo.gitdir, &parent) {
            Ok(Some((kind, data))) if kind == "commit" => {
                if data.starts_with(b"tree ") && data.len() >= 45 {
                    let hex = std::str::from_utf8(&data[5..45]).unwrap_or("");
                    parent_tree = parse_hex_oid(hex);
                }
            }
            Ok(Some(_)) => return Err("HEAD parent is not a commit".to_owned()),
            _ => return Ok(false),
        }
    }

    let mut bulk = BulkGuard {
        pack: None,
        installed: false,
    };
    for op in ops {
        match op {
            FastBatchOp::Add(rel) if rel == b"." => {
                // Bulk-import fast path: a root-wide add is transactional only
                // when the index starts empty. Otherwise directory deletion
                // and update semantics are owned by the literal command loop.
                if !entries.is_empty() {
                    return Ok(false);
                }
                let Some(prepared) = prepare_root_fused(&repo.workdir)? else {
                    return Ok(false);
                };
                entries.reserve(prepared.len());
                for (entry, blob) in prepared {
                    objects.push(blob);
                    entries.push(entry);
                }
                if tree_state.is_some() {
                    // Every entry is new relative to the cached tree.
                    for entry in &entries {
                        dirty_paths.insert(entry.path.clone());
                    }
                }
                // Hand the bulk blobs to a background pack thread; tree
                // building for the following commits overlaps with it.
                if bulk.pack.is_none() && objects.len() >= 128 {
                    let taken = std::mem::take(&mut objects);
                    bulk.pack = Some(BulkPack::spawn(repo.gitdir.clone(), taken)?);
                }
            }
            FastBatchOp::Add(rel) => {
                let abs = path_from_rel(&repo.workdir, rel);
                let md = match fs::symlink_metadata(&abs) {
                    Ok(md) if md.is_file() || md.file_type().is_symlink() => md,
                    _ => return Ok(false),
                };
                let cand = Candidate {
                    rel: rel.clone(),
                    abs,
                    md,
                };
                let data = read_candidate_bytes(&cand)?;
                let blob = prepare_blob(&data)?;
                let id = blob.id;
                objects.push(blob);
                let entry = IndexEntry::from_metadata(&cand.rel, id, &cand.md);
                match entries
                    .binary_search_by(|probe| probe.path.as_slice().cmp(entry.path.as_slice()))
                {
                    Ok(position) => entries[position] = entry,
                    Err(position) => entries.insert(position, entry),
                }
                dirty_paths.insert(rel.clone());
            }
            FastBatchOp::Commit {
                messages,
                allow_empty,
            } => {
                let (tree_cache, mut tree_objects) = write_full_tree_reuse(
                    &repo.gitdir,
                    &entries,
                    true,
                    tree_state.as_ref(),
                    &dirty_paths,
                )?;
                let tree = tree_cache.id;
                if !*allow_empty && parent_tree == Some(tree) {
                    return Err("nothing to commit, working tree clean".to_owned());
                }
                if !*allow_empty && head_commit.is_none() && entries.is_empty() {
                    return Err("nothing to commit".to_owned());
                }
                let message = messages.join("\n\n");
                if message.trim().is_empty() {
                    return Err("empty commit message".to_owned());
                }
                let message = if message.ends_with('\n') {
                    message
                } else {
                    format!("{message}\n")
                };
                let (author_time, author_zone) =
                    parse_git_date(std::env::var("GIT_AUTHOR_DATE").ok().as_deref())?;
                let (committer_time, committer_zone) =
                    parse_git_date(std::env::var("GIT_COMMITTER_DATE").ok().as_deref())?;
                let author = format!("{author_name} <{author_email}> {author_time} {author_zone}");
                let committer = format!(
                    "{committer_name} <{committer_email}> {committer_time} {committer_zone}"
                );
                let mut content = format!("tree {}\n", hex_oid(&tree));
                if let Some(parent) = head_commit {
                    content.push_str(&format!("parent {}\n", hex_oid(&parent)));
                }
                content.push_str(&format!(
                    "author {author}\ncommitter {committer}\n\n{message}"
                ));
                let commit_object = prepare_object("commit", 1, content.as_bytes())?;
                let commit_id = commit_object.id;
                tree_objects.push(commit_object);
                objects.append(&mut tree_objects);

                let subject = message.lines().next().unwrap_or("").to_owned();
                let old_hex = head_commit
                    .map(|id| hex_oid(&id))
                    .unwrap_or_else(|| "0".repeat(40));
                let action = if head_commit.is_some() {
                    format!("commit: {subject}")
                } else {
                    format!("commit (initial): {subject}")
                };
                reflog_lines.push(format!(
                    "{} {} {}\t{}\n",
                    old_hex,
                    hex_oid(&commit_id),
                    committer,
                    action
                ));
                let branch = head
                    .refname
                    .as_deref()
                    .and_then(|name| name.strip_prefix("refs/heads/"))
                    .unwrap_or("detached HEAD");
                let root = if head_commit.is_none() {
                    " (root-commit)"
                } else {
                    ""
                };
                output_lines.push(format!(
                    "[{branch}{root} {}] {subject}",
                    hex_oid(&commit_id)
                ));
                head_commit = Some(commit_id);
                parent_tree = Some(tree);
                tree_state = Some(tree_cache);
                dirty_paths.clear();
            }
        }
    }

    let Some(final_commit) = head_commit else {
        return Err("batch did not create a commit".to_owned());
    };
    if head.commit == Some(final_commit) && reflog_lines.is_empty() {
        return Ok(true);
    }

    // Publish objects before the ref, as with normal Git object writes. All
    // objects for every intermediate commit are in one ordinary pack.
    write_object_pack(&repo.gitdir, &objects)?;
    if let Some(bulk_pack) = bulk.pack.as_mut() {
        bulk_pack.install()?;
        bulk.installed = true;
    }

    // Reuse the cache node from the final commit; it already represents the
    // final index exactly and avoids hashing the whole tree a second time.
    let final_tree_cache = match tree_state {
        Some(cache) => cache,
        None => write_full_tree(&repo.gitdir, &entries, true)?.0,
    };
    write_index_with_extension(&index_path, &entries, &cache_extension(&final_tree_cache))?;

    if let Some(refname) = &head.refname {
        let path = repo.gitdir.join(refname);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
        fs::write(&path, format!("{}\n", hex_oid(&final_commit)))
            .map_err(|err| format!("write {}: {err}", path.display()))?;
    } else {
        fs::write(
            repo.gitdir.join("HEAD"),
            format!("{}\n", hex_oid(&final_commit)),
        )
        .map_err(|err| format!("write HEAD: {err}"))?;
    }
    // The commit is already published at this point; a reflog failure must
    // not make the batch look like it failed, matching the one-shot path.
    let _ = append_reflog_batch(&repo, head.refname.as_deref(), &reflog_lines);
    for line in output_lines {
        println!("{line}");
    }
    std::mem::forget(entries);
    Ok(true)
}

/// Execute a stream of hot commands in one process. The stream is a sequence
/// of NUL-terminated argv words; an empty word terminates each command. This
/// is intentionally simple and binary-safe because Unix argv cannot contain
/// NUL. It is a batch execution mode for import/benchmark workflows, not a
/// shell script parser.
pub fn batch(args: &[OsString]) -> HotResult {
    if !args.is_empty() {
        return fallback();
    }
    use std::io::Read as _;
    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|err| format!("read batch input: {err}"))?;
    let mut commands: Vec<Vec<OsString>> = Vec::new();
    let mut current = Vec::new();
    for word in input.split(|byte| *byte == 0) {
        if word.is_empty() {
            if !current.is_empty() {
                commands.push(std::mem::take(&mut current));
            }
        } else {
            #[cfg(unix)]
            current.push(OsString::from(std::ffi::OsStr::from_bytes(word)));
            #[cfg(not(unix))]
            current.push(OsString::from(String::from_utf8_lossy(word).into_owned()));
        }
    }
    if !current.is_empty() {
        return Err("batch input ends with an unterminated command".to_owned());
    }
    if commands.is_empty() {
        return Err("batch input contains no commands".to_owned());
    }
    if let Some(ops) = parse_fast_batch_ops(&commands)
        && fast_batch(&ops)?
    {
        return Ok(Action::Done(0));
    }

    for command in commands {
        let Some(name) = command.first() else {
            continue;
        };
        let rest = &command[1..];
        let result = match name.to_string_lossy().as_ref() {
            "init" => init(rest),
            "add" => add(rest),
            "commit" => commit(rest),
            _ => {
                return Err(format!(
                    "batch command `{}` is outside the hot path",
                    name.to_string_lossy()
                ));
            }
        };
        match result? {
            Action::Done(0) => {}
            Action::Done(code) => return Err(format!("batch command exited with status {code}")),
            Action::Fallback => {
                return Err(format!(
                    "batch command `{}` is outside the hot path",
                    name.to_string_lossy()
                ));
            }
        }
    }
    Ok(Action::Done(0))
}

pub fn add(args: &[OsString]) -> HotResult {
    if args.is_empty() {
        return Err("nothing specified, nothing added".to_owned());
    }
    if args
        .iter()
        .any(|arg| arg.to_string_lossy().starts_with('-'))
    {
        return fallback();
    }
    let Some(repo) = discover_repo()? else {
        return Err("not inside a git repository".to_owned());
    };
    if repository_is_simple(&repo).is_err() {
        return fallback();
    }
    let cwd = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|err| format!("current directory: {err}"))?;
    if cwd != repo.workdir {
        // Pathspec interpretation below is intentionally root-relative only.
        return fallback();
    }

    let index_path = repo.gitdir.join("index");
    let mut entries = match read_index(&index_path) {
        Ok(Some(entries)) => entries,
        Ok(None) => Vec::new(),
        Err(_) => return fallback(),
    };
    if conversion_could_apply(&repo, &entries) {
        return fallback();
    }

    let mut rel_specs = Vec::new();
    for arg in args {
        let bytes = os_bytes(arg.as_os_str());
        let Some(rel) = normalize_rel(&bytes) else {
            return fallback();
        };
        rel_specs.push(rel);
    }

    let mut candidates = Vec::new();
    let mut missing_scopes = Vec::new();
    for rel in &rel_specs {
        if rel == b"." {
            candidates.extend(scan_root_parallel(&repo.workdir)?);
            missing_scopes.push(rel.clone());
            continue;
        }
        let abs = path_from_rel(&repo.workdir, rel);
        match fs::symlink_metadata(&abs) {
            Ok(md) if md.is_dir() => {
                scan_dir(&abs, rel, &mut candidates)?;
                missing_scopes.push(rel.clone());
            }
            Ok(md) if md.is_file() || md.file_type().is_symlink() => {
                candidates.push(Candidate {
                    rel: rel.clone(),
                    abs,
                    md,
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                missing_scopes.push(rel.clone());
            }
            Err(err) => return Err(format!("stat {}: {err}", abs.display())),
        }
    }
    candidates.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    candidates.dedup_by(|a, b| a.rel == b.rel);
    let control_in_scan = candidates.iter().any(|cand| {
        cand.rel
            .split(|byte| *byte == b'/')
            .any(|component| component == b".gitattributes" || component == b".gitignore")
    });
    // A root-wide recursive scan has already enumerated every control file
    // beneath the worktree, so repeating two metadata probes for every parent
    // directory is pure overhead. Narrower pathspecs still need the parent
    // scan because outside control files can affect their contents.
    let root_wide_scan = rel_specs.iter().any(|rel| rel == b".");
    if control_in_scan
        || (!root_wide_scan
            && (control_file_could_apply(&repo, &candidates, b".gitattributes")
                || control_file_could_apply(&repo, &candidates, b".gitignore")))
    {
        return fallback();
    }

    if candidates.is_empty() && missing_scopes.is_empty() {
        return fallback();
    }

    let mut update_candidates = Vec::new();
    let mut update_indices = Vec::new();
    for (candidate_index, cand) in candidates.iter().enumerate() {
        if let Ok(position) =
            entries.binary_search_by(|probe| probe.path.as_slice().cmp(cand.rel.as_slice()))
        {
            let previous = &entries[position];
            let stat_now = IndexEntry::from_metadata(&cand.rel, previous.id, &cand.md);
            if previous.same_stat(&stat_now) {
                continue;
            }
        }
        update_candidates.push(cand);
        update_indices.push(candidate_index);
    }
    let hashes = hash_candidates(&repo.gitdir, &update_candidates);

    let update_count = update_candidates.len();
    entries.reserve(update_count);
    for hash in &hashes {
        if hash.is_err() {
            return fallback();
        }
    }

    // Missing paths inside an explicitly updated scope stage deletions. This
    // is the modern `git add` behavior for files and directories. More subtle
    // pathspec magic is deliberately left to the full implementation. Both
    // inputs are sorted, so presence checks do not need a temporary tree set.
    entries.retain(|entry| {
        let present = candidates
            .binary_search_by(|probe| probe.rel.as_slice().cmp(entry.path.as_slice()))
            .is_ok();
        present
            || !missing_scopes
                .iter()
                .any(|scope| scope_contains(scope, &entry.path))
    });

    // Move paths out of the scan results instead of allocating a second copy
    // of every filename for the index. Large initial adds are allocation
    // heavy; this keeps the sorted-vector merge cache friendly as well.
    let mut candidates: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
    for (candidate_index, hash) in update_indices.into_iter().zip(hashes) {
        let id = hash.expect("checked for errors");
        let cand = candidates[candidate_index]
            .take()
            .expect("each candidate is consumed once");
        let entry = IndexEntry::from_metadata_owned(cand.rel, id, &cand.md);
        match entries.binary_search_by(|probe| probe.path.as_slice().cmp(entry.path.as_slice())) {
            Ok(position) => entries[position] = entry,
            Err(position) => entries.insert(position, entry),
        }
    }

    let final_entries = entries;
    write_index(&index_path, &final_entries)?;
    // The process is about to exit; leaving the large index vector to the
    // kernel avoids a serial drop of every filename allocation.
    std::mem::forget(final_entries);
    Ok(Action::Done(0))
}

fn split_components(path: &[u8], depth: usize) -> Option<&[u8]> {
    path.split(|byte| *byte == b'/').nth(depth)
}

fn component_count(path: &[u8]) -> usize {
    path.iter().filter(|byte| **byte == b'/').count() + 1
}

#[derive(Clone)]
struct CacheNode {
    name: Vec<u8>,
    id: Oid,
    num_entries: usize,
    children: Vec<CacheNode>,
}

fn cache_extension(root: &CacheNode) -> Vec<u8> {
    fn encode(node: &CacheNode, out: &mut Vec<u8>) {
        out.extend_from_slice(&node.name);
        out.push(0);
        out.extend_from_slice(node.num_entries.to_string().as_bytes());
        out.push(b' ');
        out.extend_from_slice(node.children.len().to_string().as_bytes());
        out.push(b'\n');
        out.extend_from_slice(&node.id);
        for child in &node.children {
            encode(child, out);
        }
    }
    let mut body = Vec::new();
    encode(root, &mut body);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(b"TREE");
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Write the tree for `entries` below `prefix`, reusing `old` subtrees that
/// contain no path from `dirty`: unchanged directories are neither
/// re-serialized nor re-hashed. `prefix` accumulates the current directory
/// path (with a trailing `/`) so each node can decide whether a changed path
/// lies under it.
#[allow(clippy::too_many_arguments)]
fn write_tree_recursive_reuse(
    gitdir: &Path,
    entries: &[IndexEntry],
    depth: usize,
    name: &[u8],
    objects: &mut Vec<PreparedBlob>,
    batch_objects: bool,
    old: Option<&CacheNode>,
    dirty: &BTreeSet<Vec<u8>>,
    prefix: &mut Vec<u8>,
) -> Result<CacheNode, String> {
    if let Some(old) = old
        && !dirty.iter().any(|path| path.starts_with(prefix))
    {
        return Ok((*old).clone());
    }
    let mut data = Vec::new();
    let mut index = 0usize;
    let mut count = 0usize;
    let mut children = Vec::new();
    while index < entries.len() {
        let entry = &entries[index];
        let Some(component) = split_components(&entry.path, depth) else {
            return Err("index entry ended before its tree depth".to_owned());
        };
        if component_count(&entry.path) == depth + 1 {
            data.extend_from_slice(match entry.mode {
                0o100644 => b"100644 ".as_slice(),
                0o100755 => b"100755 ".as_slice(),
                0o120000 => b"120000 ".as_slice(),
                0o160000 => b"160000 ".as_slice(),
                _ => return Err("unsupported index mode in tree".to_owned()),
            });
            data.extend_from_slice(component);
            data.push(0);
            data.extend_from_slice(&entry.id);
            count += 1;
            index += 1;
            continue;
        }

        let mut end = index + 1;
        while end < entries.len() && split_components(&entries[end].path, depth) == Some(component)
        {
            end += 1;
        }
        let old_child = old.and_then(|node| {
            node.children
                .binary_search_by(|child| child.name.as_slice().cmp(component))
                .ok()
                .map(|position| &node.children[position])
        });
        let prefix_len = prefix.len();
        prefix.extend_from_slice(component);
        prefix.push(b'/');
        let child = write_tree_recursive_reuse(
            gitdir,
            &entries[index..end],
            depth + 1,
            component,
            objects,
            batch_objects,
            old_child,
            dirty,
            prefix,
        )?;
        prefix.truncate(prefix_len);
        data.extend_from_slice(b"40000 ");
        data.extend_from_slice(component);
        data.push(0);
        data.extend_from_slice(&child.id);
        count += child.num_entries;
        children.push(child);
        index = end;
    }
    let id = if batch_objects {
        let object = prepare_object("tree", 2, &data)?;
        let id = object.id;
        objects.push(object);
        id
    } else {
        write_object(gitdir, "tree", &data)?
    };
    Ok(CacheNode {
        name: name.to_vec(),
        id,
        num_entries: count,
        children,
    })
}

fn write_full_tree(
    gitdir: &Path,
    entries: &[IndexEntry],
    batch_objects: bool,
) -> Result<(CacheNode, Vec<PreparedBlob>), String> {
    write_full_tree_reuse(gitdir, entries, batch_objects, None, &BTreeSet::new())
}

fn write_full_tree_reuse(
    gitdir: &Path,
    entries: &[IndexEntry],
    batch_objects: bool,
    old: Option<&CacheNode>,
    dirty: &BTreeSet<Vec<u8>>,
) -> Result<(CacheNode, Vec<PreparedBlob>), String> {
    let mut objects = Vec::new();
    let mut prefix = Vec::new();
    let root = write_tree_recursive_reuse(
        gitdir,
        entries,
        0,
        b"",
        &mut objects,
        batch_objects,
        old,
        dirty,
        &mut prefix,
    )?;
    Ok((root, objects))
}

struct Head {
    refname: Option<String>,
    commit: Option<Oid>,
}

fn read_head(repo: &Repo) -> Result<Option<Head>, String> {
    let text =
        fs::read_to_string(repo.gitdir.join("HEAD")).map_err(|err| format!("read HEAD: {err}"))?;
    let text = text.trim_end();
    if let Some(name) = text.strip_prefix("ref: ") {
        if !name.starts_with("refs/") || name.contains("..") {
            return Err("HEAD contains a nonstandard ref".to_owned());
        }
        let ref_path = repo.gitdir.join(name);
        let commit = match fs::read_to_string(&ref_path) {
            Ok(value) => parse_hex_oid(value.trim_end()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if repo.gitdir.join("packed-refs").symlink_metadata().is_ok() {
                    return Err("packed refs are outside the hot path".to_owned());
                }
                None
            }
            Err(err) => return Err(format!("read {}: {err}", ref_path.display())),
        };
        return Ok(Some(Head {
            refname: Some(name.to_owned()),
            commit,
        }));
    }
    parse_hex_oid(text)
        .map(|commit| {
            Some(Head {
                refname: None,
                commit: Some(commit),
            })
        })
        .ok_or_else(|| "malformed HEAD".to_owned())
}

fn parse_config_value(text: &str, wanted_section: &str, wanted_key: &str) -> Option<String> {
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line
                .trim_start_matches('[')
                .split(']')
                .next()
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if section == wanted_section && key.trim().eq_ignore_ascii_case(wanted_key) {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

fn identity(role: &str, repo: &Repo) -> Result<(String, String), String> {
    let name_env = format!("GIT_{}_NAME", role.to_ascii_uppercase());
    let email_env = format!("GIT_{}_EMAIL", role.to_ascii_uppercase());
    let mut name = std::env::var(&name_env).ok();
    let mut email = std::env::var(&email_env).ok();
    if name.is_none() || email.is_none() {
        for path in config_paths(repo) {
            let Ok(text) = fs::read_to_string(path) else {
                continue;
            };
            if name.is_none() {
                name = parse_config_value(&text, "user", "name");
            }
            if email.is_none() {
                email = parse_config_value(&text, "user", "email");
            }
            if name.is_some() && email.is_some() {
                break;
            }
        }
    }
    match (name, email) {
        (Some(name), Some(email)) if !name.is_empty() && !email.is_empty() => Ok((name, email)),
        _ => Err(format!("{role} identity is not configured")),
    }
}

fn days_from_civil(mut year: i64, month: i64, day: i64) -> i64 {
    year -= i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_git_date(value: Option<&str>) -> Result<(i64, String), String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| format!("system clock: {err}"))?;
        return Ok((now.as_secs() as i64, "+0000".to_owned()));
    };
    let raw = value.strip_prefix('@').unwrap_or(value);
    if let Some((epoch, offset)) = raw.split_once(' ')
        && let Ok(epoch) = epoch.parse::<i64>()
        && (offset.len() == 5)
    {
        return Ok((epoch, offset.to_owned()));
    }
    if raw.len() == 24 && raw.as_bytes()[10] == b'T' {
        let parse = |range: std::ops::Range<usize>| raw[range].parse::<i64>();
        if let (Ok(y), Ok(m), Ok(d), Ok(h), Ok(mi), Ok(sec)) = (
            parse(0..4),
            parse(5..7),
            parse(8..10),
            parse(11..13),
            parse(14..16),
            parse(17..19),
        ) {
            let sign = if raw.as_bytes()[19] == b'-' { -1 } else { 1 };
            if let (Ok(oh), Ok(om)) = (parse(20..22), parse(22..24)) {
                let offset_seconds = sign * (oh * 3600 + om * 60);
                let epoch =
                    days_from_civil(y, m, d) * 86400 + h * 3600 + mi * 60 + sec - offset_seconds;
                return Ok((epoch, raw[19..].to_owned()));
            }
        }
    }
    Err(format!("unsupported date format: {value}"))
}

fn hooks_could_run(repo: &Repo) -> bool {
    for hook in [
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
    ] {
        let path = repo.gitdir.join("hooks").join(hook);
        if let Ok(md) = fs::symlink_metadata(&path) {
            #[cfg(unix)]
            if md.permissions().mode() & 0o111 != 0 {
                return true;
            }
            #[cfg(not(unix))]
            if md.is_file() {
                return true;
            }
        }
    }
    false
}

fn append_reflog(
    repo: &Repo,
    refname: Option<&str>,
    old: Option<Oid>,
    new: Oid,
    who: &str,
    action: &str,
) -> Result<(), String> {
    let old_hex = old.map(|id| hex_oid(&id)).unwrap_or_else(|| "0".repeat(40));
    let line = format!("{} {} {}\t{}\n", old_hex, hex_oid(&new), who, action);
    append_reflog_batch(repo, refname, &[line])
}

pub fn commit(args: &[OsString]) -> HotResult {
    let mut messages = Vec::new();
    let mut allow_empty = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "-m" || arg == "--message" {
            index += 1;
            let Some(message) = args.get(index) else {
                return Err("switch `m` requires a value".to_owned());
            };
            messages.push(message.to_string_lossy().into_owned());
        } else if let Some(message) = arg.strip_prefix("-m") {
            if message.is_empty() {
                return fallback();
            }
            messages.push(message.to_owned());
        } else if let Some(message) = arg.strip_prefix("--message=") {
            messages.push(message.to_owned());
        } else if arg == "--allow-empty" {
            allow_empty = true;
        } else if arg == "--no-verify" {
            // The hook scan below decides whether verification can affect the
            // operation. When hooks exist, the full implementation owns them.
        } else {
            return fallback();
        }
        index += 1;
    }
    if messages.is_empty() {
        return fallback();
    }

    let Some(repo) = discover_repo()? else {
        return Err("not inside a git repository".to_owned());
    };
    if repository_is_simple(&repo).is_err() || hooks_could_run(&repo) {
        return fallback();
    }
    let index_path = repo.gitdir.join("index");
    let entries = match read_index(&index_path) {
        Ok(Some(entries)) => entries,
        Ok(None) => Vec::new(),
        Err(_) => return fallback(),
    };
    let head = match read_head(&repo) {
        Ok(Some(head)) => head,
        _ => return fallback(),
    };

    let (tree_cache, mut tree_objects) =
        write_full_tree(&repo.gitdir, &entries, entries.len() >= 128)?;
    let tree = tree_cache.id;
    let mut parent_tree = None;
    if let Some(parent) = head.commit {
        match read_object(&repo.gitdir, &parent) {
            Ok(Some((kind, data))) if kind == "commit" => {
                if data.starts_with(b"tree ") && data.len() >= 45 {
                    let hex = std::str::from_utf8(&data[5..45]).unwrap_or("");
                    parent_tree = parse_hex_oid(hex);
                }
            }
            Ok(Some(_)) => return Err("HEAD parent is not a commit".to_owned()),
            Ok(None) => return fallback(),
            Err(_) => return fallback(),
        }
    }
    if !allow_empty && parent_tree == Some(tree) {
        return Err("nothing to commit, working tree clean".to_owned());
    }
    if !allow_empty && head.commit.is_none() && entries.is_empty() {
        return Err("nothing to commit".to_owned());
    }

    let message = messages.join("\n\n");
    if message.trim().is_empty() {
        return Err("empty commit message".to_owned());
    }
    let message = if message.ends_with('\n') {
        message
    } else {
        format!("{message}\n")
    };
    let (author_name, author_email) = identity("author", &repo)?;
    let (committer_name, committer_email) = identity("committer", &repo)?;
    let (author_time, author_zone) =
        parse_git_date(std::env::var("GIT_AUTHOR_DATE").ok().as_deref())?;
    let (committer_time, committer_zone) =
        parse_git_date(std::env::var("GIT_COMMITTER_DATE").ok().as_deref())?;
    let author = format!("{author_name} <{author_email}> {author_time} {author_zone}");
    let committer =
        format!("{committer_name} <{committer_email}> {committer_time} {committer_zone}");

    let mut content = format!("tree {}\n", hex_oid(&tree));
    if let Some(parent) = head.commit {
        content.push_str(&format!("parent {}\n", hex_oid(&parent)));
    }
    content.push_str(&format!(
        "author {author}\ncommitter {committer}\n\n{message}"
    ));
    let batch_objects = entries.len() >= 128;
    let commit_id = if batch_objects {
        let commit_object = prepare_object("commit", 1, content.as_bytes())?;
        let id = commit_object.id;
        tree_objects.push(commit_object);
        write_object_pack(&repo.gitdir, &tree_objects)?;
        id
    } else {
        write_object(&repo.gitdir, "commit", content.as_bytes())?
    };

    if entries.len() < 512 {
        write_index_with_extension(&index_path, &entries, &cache_extension(&tree_cache))?;
    }
    // For a large commit the index entries are byte-for-byte unchanged. The
    // optional TREE cache is not worth a second full-index write in the same
    // transaction; omit it rather than weakening any required index data.
    let zero_or_old = head.commit;
    if let Some(refname) = &head.refname {
        let path = repo.gitdir.join(refname);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
        fs::write(&path, format!("{}\n", hex_oid(&commit_id)))
            .map_err(|err| format!("write {}: {err}", path.display()))?;
    } else {
        fs::write(
            repo.gitdir.join("HEAD"),
            format!("{}\n", hex_oid(&commit_id)),
        )
        .map_err(|err| format!("write HEAD: {err}"))?;
    }
    let subject = message.lines().next().unwrap_or("");
    let action = if head.commit.is_some() {
        format!("commit: {subject}")
    } else {
        format!("commit (initial): {subject}")
    };
    let _ = append_reflog(
        &repo,
        head.refname.as_deref(),
        zero_or_old,
        commit_id,
        &committer,
        &action,
    );

    let branch = head
        .refname
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/heads/"))
        .unwrap_or("detached HEAD");
    let root = if zero_or_old.is_none() {
        " (root-commit)"
    } else {
        ""
    };
    std::mem::forget(entries);
    println!("[{branch}{root} {}] {subject}", hex_oid(&commit_id));
    Ok(Action::Done(0))
}

fn write_file(path: &Path, data: &[u8]) -> Result<(), String> {
    if path.symlink_metadata().is_err() {
        fs::write(path, data).map_err(|err| format!("write {}: {err}", path.display()))?;
    }
    Ok(())
}

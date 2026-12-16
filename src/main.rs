//! DevDriveDedup: finds identical files under a directory and makes them share disk clusters
//! (ReFS block cloning, the copy-on-write feature of a Windows Dev Drive).
//!
//! Pipeline: one walker thread groups files by size -> N hash threads (BLAKE3) -> one cloner thread.
//! Files stay separate files: writing to one later does not change the other.
//!
//! Limits found by testing on ReFS 3.14:
//! - only whole clusters can be shared, so a file smaller than one cluster is never touched and the
//!   last partial cluster of every file stays private;
//! - the clone call needs cluster-aligned ranges;
//! - both files need the same integrity-stream setting.
//!
//! Exit status: 0 done, 1 could not start, 2 bad arguments, 3 done but some files failed.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsString, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};
use std::thread::Builder;
use std::time::{Duration, Instant};

type Handle = *mut c_void;

// Hand-written declarations of the few kernel32 calls used, to avoid a dependency. They follow the Win32
// headers (fileapi.h, winbase.h, ioapiset.h); the sizes of the structures passed are asserted below.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(h: Handle, code: u32, input: *const c_void, input_len: u32, output: *mut c_void, output_len: u32, returned: *mut u32, overlapped: *mut c_void) -> i32;
    fn SetFileTime(h: Handle, creation: *const u64, access: *const u64, write: *const u64) -> i32;
    fn GetVolumeInformationByHandleW(
        h: Handle,
        name: *mut u16,
        name_len: u32,
        serial: *mut u32,
        max_component: *mut u32,
        flags: *mut u32,
        fs_name: *mut u16,
        fs_name_len: u32,
    ) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, class: u32, info: *mut c_void, info_len: u32) -> i32;
    fn SetFileInformationByHandle(h: Handle, class: u32, info: *const c_void, info_len: u32) -> i32;
    fn GetFinalPathNameByHandleW(h: Handle, path: *mut u16, path_len: u32, flags: u32) -> u32;
    fn GetDiskFreeSpaceW(dir: *const u16, sectors_per_cluster: *mut u32, bytes_per_sector: *mut u32, free_clusters: *mut u32, total_clusters: *mut u32) -> i32;
    fn ReOpenFile(h: Handle, access: u32, share: u32, flags: u32) -> Handle;
}

const FSCTL_DUPLICATE_EXTENTS_TO_FILE: u32 = 0x0009_8344;
const FSCTL_GET_RETRIEVAL_POINTERS: u32 = 0x0009_0073;
const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_DELETE: u32 = 4;
/// Read, write and delete: a handle opened like this never stops another program from opening the file.
const FILE_SHARE_ALL: u32 = 7;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_INTEGRITY_STREAM: u32 = 0x8000;
/// What SetFileInformationByHandle accepts: read-only, hidden, system, archive, normal, temporary, not indexed.
const SETTABLE_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x80 | 0x100 | 0x2000;
/// sparse | reparse point (junction, symlink, cloud file) | compressed | offline | encrypted
const SKIP_ATTRIBUTES: u32 = 0x200 | 0x400 | 0x800 | 0x1000 | 0x4000;
const FILE_BASIC_INFO: u32 = 0;
const FILE_ID_INFO: u32 = 18;
const ERROR_MORE_DATA: i32 = 234;
/// A cluster reached its limit of references (about 8175).
const ERROR_BLOCK_TOO_MANY_REFERENCES: i32 = 347;
/// One clone call takes less than 4 GiB.
const CLONE_CHUNK: u64 = 1 << 30;
const MAX_THREADS: u64 = 256;
/// Upper limit for all read buffers together: one per hashing thread and two for comparing.
const MAX_BUFFER_TOTAL: u64 = 4 << 30;

#[repr(C)]
struct DuplicateExtentsData {
    source: Handle,
    source_offset: i64,
    target_offset: i64,
    byte_count: i64,
}

#[repr(C)]
struct FileBasicInfo {
    /// Creation, last access, last write, change. Zero leaves a time as it is.
    times: [i64; 4],
    attributes: u32,
}

const _: () = assert!(size_of::<DuplicateExtentsData>() == 32 && size_of::<FileBasicInfo>() == 40);

/// Volume serial number and 128-bit file id (FILE_ID_INFO): equal for two hard links to one file.
type FileId = [u64; 3];
/// A stretch of a file's cluster map: (first cluster in the file, first cluster on disk, length).
type Run = (u64, u64, u64);
/// Files can share clusters when they have the same size, the same content and the same integrity setting.
type Key = (u64, [u8; 32], bool);

/// A file as it was when it was hashed. Every later open is checked against this before anything is changed.
struct Job {
    path: PathBuf,
    size: u64,
    /// Last write time (FILETIME).
    mtime: u64,
    id: FileId,
}

struct Config {
    dry_run: bool,
    include_read_only: bool,
    threads: usize,
    buffer: usize,
    min_size: u64,
    cluster: u64,
}

#[derive(Default)]
struct Stats {
    found: AtomicU64,
    found_bytes: AtomicU64,
    /// Under the minimum size: never read.
    small: AtomicU64,
    small_bytes: AtomicU64,
    /// Same size as another file: sent to be hashed.
    candidates: AtomicU64,
    candidate_bytes: AtomicU64,
    hashed: AtomicU64,
    hashed_bytes: AtomicU64,
    /// Files with the same content as an earlier file, and the number of different contents they have.
    duplicates: AtomicU64,
    sets: AtomicU64,
    /// Duplicates deduplicated by this run (or that would be), and the bytes that stopped being a private copy.
    cloned: AtomicU64,
    saved: AtomicU64,
    /// Duplicates that shared all their whole clusters before this run.
    shared: AtomicU64,
    /// Bytes duplicates already shared before this run.
    saved_before: AtomicU64,
    hard_links: AtomicU64,
    read_only: AtomicU64,
    over_limit: AtomicU64,
    /// Everything that failed; decides the exit status.
    failed: AtomicU64,
    /// The part of `failed` that are duplicates that could not be deduplicated.
    duplicates_failed: AtomicU64,
    /// "what failed: why" -> (count, one example path)
    errors: Mutex<HashMap<String, (u64, PathBuf)>>,
}

impl Stats {
    fn fail(&self, what: &str, err: &io::Error, path: &Path) {
        self.failed.fetch_add(1, Relaxed);
        let mut errors = self.errors.lock().unwrap();
        errors.entry(format!("{what}: {err}")).or_insert_with(|| (0, path.to_path_buf())).0 += 1;
    }
}

const USAGE: &str = "usage: devdrivededup <path> [--dry-run] [--include-read-only] [--threads N] [--buffer-mb N] [--large] [--min-size BYTES]
  --dry-run            report what would be deduplicated and saved, change nothing
  --include-read-only  also share read-only files (git objects, Go module cache). Their read-only
                       attribute is lifted for a moment to open them; if the program is killed in
                       that moment the file stays writable. Without this option they are skipped.
  --threads N          hashing threads, 1 to 256 (default: cores, at most 16)
  --buffer-mb N        read buffer per hashing thread, 1 to 1024 (default 1)
  --large              preset for big files: 16 MiB buffers, 4 threads
  --min-size B         ignore smaller files (default and minimum: one cluster)
  --version            print the version and exit
All buffers together, (threads + 2) x buffer, may not exceed 4 GiB.

exit status: 0 done, 1 could not start, 2 bad arguments, 3 done but some files failed (see the summary)";

/// The release version, set by the release build; a local build reports the version in Cargo.toml.
const VERSION: &str = match option_env!("DEVDRIVEDEDUP_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

fn main() -> ExitCode {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--version") {
        println!("devdrivededup {VERSION}");
        return ExitCode::SUCCESS;
    }
    let (root, mut cfg) = match parse_args(std::env::args_os().skip(1)) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let volume = fs::canonicalize(&root).map_err(|e| format!("{}: {e}", root.display())).and_then(|root| Ok((cluster_size(&root)?, root)));
    let (cluster, root) = match volume {
        Ok(volume) => volume,
        Err(msg) => {
            eprintln!("error: {msg}");
            return ExitCode::from(1);
        }
    };
    cfg.cluster = cluster;
    cfg.min_size = cfg.min_size.max(cluster);

    let stats = Stats::default();
    let done = AtomicBool::new(false);
    let started = Instant::now();
    // Bounded queues: the walker waits for the hashers, the hashers wait for the cloner.
    let (job_tx, job_rx) = mpsc::sync_channel::<(PathBuf, u64)>(65536);
    let (hash_tx, hash_rx) = mpsc::sync_channel::<(Key, Job)>(65536);
    let job_rx = Mutex::new(job_rx);

    let broken = std::thread::scope(|s| {
        // The channel ends live in this closure: returning early drops them, which lets started workers finish.
        let (job_tx, hash_tx, hash_rx) = (job_tx, hash_tx, hash_rx);
        for _ in 0..cfg.threads {
            let hash_tx = hash_tx.clone();
            if let Err(e) = Builder::new().spawn_scoped(s, || hash_worker(&job_rx, hash_tx, &cfg, &stats)) {
                return Some(format!("cannot start a hashing thread: {e}"));
            }
        }
        drop(hash_tx);
        let cloner = match Builder::new().spawn_scoped(s, || clone_worker(hash_rx, &cfg, &stats)) {
            Ok(cloner) => cloner,
            Err(e) => return Some(format!("cannot start the cloning thread: {e}")),
        };
        // Without this thread there is no progress line; the work itself is not affected.
        let progress = Builder::new().spawn_scoped(s, || {
            while !done.load(Relaxed) {
                eprint!("\r{}", progress_line(&stats, &cfg));
                std::thread::park_timeout(Duration::from_millis(500));
            }
        });
        walk(root, job_tx, &cfg, &stats);
        let cloned = cloner.join();
        done.store(true, Relaxed);
        if let Ok(progress) = progress {
            progress.thread().unpark();
            let _ = progress.join();
        }
        cloned.err().map(|_| "the cloning thread stopped unexpectedly".to_string())
    });
    eprint!("\r{:110}\r", "");
    if let Some(msg) = broken {
        eprintln!("error: {msg}");
        return ExitCode::from(1);
    }

    summary(&stats, &cfg, started.elapsed());
    if stats.failed.load(Relaxed) > 0 { ExitCode::from(3) } else { ExitCode::SUCCESS }
}

/// The report at the end. The two breakdowns add up: scanned files into what happened to them when listed,
/// duplicates into what happened to each.
fn summary(stats: &Stats, cfg: &Config, elapsed: Duration) {
    let n = |v: &AtomicU64| v.load(Relaxed);
    let dry = cfg.dry_run;
    let row = |label: &str, files: u64, size: Option<u64>, note: &str| {
        println!("  {label:<36}{:>11} {:<5} {:>11}  {note}", count(files), if files == 1 { "file" } else { "files" }, size.map(bytes).unwrap_or_default());
    };
    let unique = n(&stats.found) - n(&stats.small) - n(&stats.candidates);
    let unique_bytes = n(&stats.found_bytes) - n(&stats.small_bytes) - n(&stats.candidate_bytes);
    println!("Scanned {} files ({}) in {:.1} s", count(n(&stats.found)), bytes(n(&stats.found_bytes)), elapsed.as_secs_f64());
    row(&format!("too small to share, under {}:", bytes(cfg.min_size)), n(&stats.small), Some(n(&stats.small_bytes)), "");
    row("no other file of the same size:", unique, Some(unique_bytes), "not read");
    row("read and compared:", n(&stats.hashed), Some(n(&stats.hashed_bytes)), "");
    let unread = n(&stats.failed) - n(&stats.duplicates_failed);
    row("could not be read:", unread, None, if unread > 0 { "files or folders, listed below" } else { "" });

    println!("\nDuplicates: {} files in {} sets (copies of another file; each set also has one original)", count(n(&stats.duplicates)), count(n(&stats.sets)));
    row(if dry { "would be deduplicated:" } else { "deduplicated by this run:" }, n(&stats.cloned), Some(n(&stats.saved)), if dry { "would be saved" } else { "saved" });
    row("already deduplicated:", n(&stats.shared), Some(n(&stats.saved_before)), "saved by earlier runs");
    row("skipped, read-only:", n(&stats.read_only), None, if cfg.include_read_only { "" } else { "--include-read-only shares them too" });
    if n(&stats.over_limit) > 0 {
        row("kept as an extra original:", n(&stats.over_limit), None, "a cluster can be shared about 8,175 times");
    }
    row("failed:", n(&stats.duplicates_failed), None, if n(&stats.duplicates_failed) > 0 { "left as they were, listed below" } else { "" });
    if n(&stats.hard_links) > 0 {
        println!("Hard links: {} more of the names found belong to files counted above; nothing to save there", count(n(&stats.hard_links)));
    }

    let mut errors: Vec<_> = stats.errors.lock().unwrap().iter().map(|(what, (times, example))| (*times, what.clone(), example.clone())).collect();
    errors.sort_by_key(|(times, ..)| std::cmp::Reverse(*times));
    if !errors.is_empty() {
        println!("\nProblems:");
    }
    for (times, what, example) in errors.iter().take(10) {
        println!("  {} x {what}\n      e.g. {}", count(*times), example.display());
    }

    println!();
    if dry {
        println!("A real run would save:  {} by deduplicating {} file(s)", bytes(n(&stats.saved)), count(n(&stats.cloned)));
        println!("Saved here so far:      {}", bytes(n(&stats.saved_before)));
    } else {
        println!("Saved by this run:      {} by deduplicating {} file(s)", bytes(n(&stats.saved)), count(n(&stats.cloned)));
        println!("Saved here in total:    {}, earlier runs included", bytes(n(&stats.saved) + n(&stats.saved_before)));
    }
    println!("Sizes come from the files' cluster maps (whole clusters of {}); the volume's free space was not measured.", bytes(cfg.cluster));
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<(PathBuf, Config), String> {
    let (mut dry_run, mut include_read_only, mut large) = (false, false, false);
    let (mut threads, mut buffer_mb, mut min_size, mut root) = (None, None, 0, None);
    while let Some(arg) = args.next() {
        let mut number = |name: &str, max: u64| -> Result<u64, String> {
            let value = args.next().ok_or(format!("{name} needs a number"))?;
            let parsed = value.to_str().and_then(|v| v.parse().ok()).filter(|n| (1..=max).contains(n));
            parsed.ok_or(format!("{name}: expected a number from 1 to {max}, got {}", value.to_string_lossy()))
        };
        match arg.to_str() {
            Some("--dry-run") => dry_run = true,
            Some("--include-read-only") => include_read_only = true,
            Some("--large") => large = true,
            Some("--threads") => threads = Some(number("--threads", MAX_THREADS)? as usize),
            Some("--buffer-mb") => buffer_mb = Some(number("--buffer-mb", 1024)? as usize),
            Some("--min-size") => min_size = number("--min-size", u64::MAX)?,
            Some(option) if option.starts_with("--") => return Err(format!("unknown option: {option}")),
            _ if root.is_none() => root = Some(PathBuf::from(arg)),
            _ => return Err(format!("unexpected argument: {}", arg.to_string_lossy())),
        }
    }
    // Resolved after the loop, so `--large` does not depend on where it stands among the other options.
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let threads = threads.unwrap_or(if large { 4 } else { cores.min(16) });
    let buffer = buffer_mb.unwrap_or(if large { 16 } else { 1 }) << 20;
    let total = (threads as u64 + 2) * buffer as u64;
    if total > MAX_BUFFER_TOTAL {
        return Err(format!("{threads} threads with {} buffers need {} of memory; the limit is {}", bytes(buffer as u64), bytes(total), bytes(MAX_BUFFER_TOTAL)));
    }
    let cfg = Config { dry_run, include_read_only, threads, buffer, min_size, cluster: 0 };
    Ok((root.ok_or("missing <path>")?, cfg))
}

/// Cluster size of the volume holding `dir`; an error if the volume cannot share clusters between files.
fn cluster_size(dir: &Path) -> Result<u64, String> {
    let handle = OpenOptions::new().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut flags = 0u32;
    let ok = unsafe { GetVolumeInformationByHandleW(handle.as_raw_handle(), null_mut(), 0, null_mut(), null_mut(), &mut flags, null_mut(), 0) };
    if ok == 0 {
        return Err(format!("cannot read volume information: {}", io::Error::last_os_error()));
    }
    if flags & FILE_SUPPORTS_BLOCK_REFCOUNTING == 0 {
        return Err(format!("{} is not on a volume with block cloning (ReFS / Dev Drive)", dir.display()));
    }
    let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    wide.extend([b'\\' as u16, 0]);
    let (mut sectors, mut sector_bytes, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    if unsafe { GetDiskFreeSpaceW(wide.as_ptr(), &mut sectors, &mut sector_bytes, &mut free, &mut total) } == 0 {
        return Err(format!("cannot read cluster size: {}", io::Error::last_os_error()));
    }
    Ok(sectors as u64 * sector_bytes as u64)
}

/// Lists every file and sends on only those whose size matches another file: a unique size cannot be a duplicate.
fn walk(root: PathBuf, jobs: mpsc::SyncSender<(PathBuf, u64)>, cfg: &Config, stats: &Stats) {
    // size -> the first file of that size, held back until a second one shows up (then None).
    let mut by_size: HashMap<u64, Option<PathBuf>> = HashMap::new();
    let send = |path: PathBuf, size: u64| {
        stats.candidates.fetch_add(1, Relaxed);
        stats.candidate_bytes.fetch_add(size, Relaxed);
        let _ = jobs.send((path, size));
    };
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                stats.fail("list directory", &e, &dir);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    stats.fail("list directory", &e, &dir);
                    break;
                }
            };
            // On Windows this metadata comes with the directory listing: no extra call per file.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    stats.fail("read metadata", &e, &entry.path());
                    continue;
                }
            };
            if meta.file_attributes() & SKIP_ATTRIBUTES != 0 {
                continue;
            }
            if meta.is_dir() {
                dirs.push(entry.path());
                continue;
            }
            let size = meta.len();
            stats.found.fetch_add(1, Relaxed);
            stats.found_bytes.fetch_add(size, Relaxed);
            if size < cfg.min_size {
                stats.small.fetch_add(1, Relaxed);
                stats.small_bytes.fetch_add(size, Relaxed);
                continue;
            }
            match by_size.get_mut(&size) {
                None => {
                    by_size.insert(size, Some(entry.path()));
                }
                Some(first) => {
                    if let Some(first) = first.take() {
                        send(first, size);
                    }
                    send(entry.path(), size);
                }
            }
        }
    }
}

fn hash_worker(jobs: &Mutex<mpsc::Receiver<(PathBuf, u64)>>, hashes: mpsc::SyncSender<(Key, Job)>, cfg: &Config, stats: &Stats) {
    let mut buffer = vec![0u8; cfg.buffer];
    let mut name = vec![0u16; 32768];
    loop {
        let Ok((path, size)) = jobs.lock().unwrap().recv() else { return };
        match hash_file(&path, size, &mut buffer, &mut name) {
            Ok(key) => {
                stats.hashed.fetch_add(1, Relaxed);
                stats.hashed_bytes.fetch_add(size, Relaxed);
                let _ = hashes.send(key);
            }
            Err(e) => stats.fail("read", &e, &path),
        }
    }
}

/// Reads the file's identity and content through one handle. BLAKE3 picks SSE4.1 / AVX2 / AVX-512 at run time.
/// A file that fits the buffer takes one read call.
fn hash_file(path: &Path, size: u64, buffer: &mut [u8], name: &mut [u16]) -> io::Result<(Key, Job)> {
    let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(path)?;
    // The listing is a moment old: check again on the open file that it is what the walker meant to pick.
    let meta = file.metadata()?;
    let attributes = meta.file_attributes();
    if attributes & SKIP_ATTRIBUTES != 0 {
        return Err(io::Error::other("no longer eligible: sparse, reparse point, compressed, offline or encrypted"));
    }
    if meta.len() != size {
        return Err(io::Error::other("size differs from the directory listing"));
    }
    // A folder on the way may have become a junction since it was listed: the file must be where its path says.
    let len = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), name.as_mut_ptr(), name.len() as u32, 0) } as usize;
    if len == 0 || len >= name.len() || !path.as_os_str().encode_wide().eq(name[..len].iter().copied()) {
        return Err(io::Error::other("the path now leads somewhere else (a link on the way)"));
    }
    let id = file_id(&file)?;

    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    while total < size {
        let n = file.read(buffer)?;
        if n == 0 {
            return Err(io::Error::other("file shrank while it was read"));
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
    let key = (size, *hasher.finalize().as_bytes(), attributes & FILE_ATTRIBUTE_INTEGRITY_STREAM != 0);
    Ok((key, Job { path: path.to_path_buf(), size, mtime: meta.last_write_time(), id }))
}

/// A file that later copies are cloned from: the first file seen with a given content.
struct Keeper {
    job: Job,
    /// Its cluster map when last read. It can be out of date: used only to count, never to decide what is written.
    map: Option<Vec<Run>>,
}

/// Almost always one keeper. More only after a keeper's clusters reached their limit of references.
struct Group {
    first: Keeper,
    more: Vec<Keeper>,
    /// A duplicate has turned up, so this content counts as a set of duplicates.
    counted: bool,
}

enum Outcome {
    /// Every whole cluster already shared with a keeper (the bytes that share).
    AlreadyShared(u64),
    /// Cloned, or would be in a dry run: the bytes that had a private copy before, and those that shared already.
    Shared { new: u64, already: u64 },
    /// Read-only and `--include-read-only` was not given.
    ReadOnly,
}

struct Failure {
    what: &'static str,
    error: io::Error,
    /// The keeper cannot serve as a source any more: later copies should share with this file instead.
    new_keeper: bool,
    /// Bytes newly shared by the chunks that completed before the failure.
    shared: u64,
}

impl Failure {
    fn duplicate(what: &'static str, error: io::Error) -> Self {
        Failure { what, error, new_keeper: false, shared: 0 }
    }

    fn keeper(what: &'static str, error: io::Error) -> Self {
        Failure { what, error, new_keeper: true, shared: 0 }
    }
}

/// The only thread that changes files.
fn clone_worker(hashes: mpsc::Receiver<(Key, Job)>, cfg: &Config, stats: &Stats) {
    let mut groups: HashMap<Key, Group> = HashMap::new();
    // Files already handled, so one with several names (hard links) counts once.
    let mut seen: HashSet<FileId> = HashSet::new();
    let mut cloner = Cloner { cfg, compare: [Vec::new(), Vec::new()], scratch: vec![0u64; 8192] };
    for (key, job) in hashes {
        if !seen.insert(job.id) {
            stats.hard_links.fetch_add(1, Relaxed);
            continue;
        }
        let Some(group) = groups.get_mut(&key) else {
            groups.insert(key, Group { first: Keeper { job, map: None }, more: Vec::new(), counted: false });
            continue;
        };
        stats.duplicates.fetch_add(1, Relaxed);
        if !group.counted {
            group.counted = true;
            stats.sets.fetch_add(1, Relaxed);
        }
        match cloner.share(group, &job) {
            Ok(Outcome::Shared { new, already }) => {
                stats.cloned.fetch_add(1, Relaxed);
                stats.saved.fetch_add(new, Relaxed);
                stats.saved_before.fetch_add(already, Relaxed);
            }
            Ok(Outcome::AlreadyShared(bytes)) => {
                stats.shared.fetch_add(1, Relaxed);
                stats.saved_before.fetch_add(bytes, Relaxed);
            }
            Ok(Outcome::ReadOnly) => {
                stats.read_only.fetch_add(1, Relaxed);
            }
            Err(failure) => {
                stats.saved.fetch_add(failure.shared, Relaxed);
                // Expected with thousands of copies, so not a failure.
                if failure.error.raw_os_error() == Some(ERROR_BLOCK_TOO_MANY_REFERENCES) {
                    stats.over_limit.fetch_add(1, Relaxed);
                } else {
                    stats.duplicates_failed.fetch_add(1, Relaxed);
                    stats.fail(failure.what, &failure.error, &job.path);
                }
                if failure.new_keeper {
                    group.more.push(Keeper { job, map: None });
                }
            }
        }
    }
}

struct Cloner<'a> {
    cfg: &'a Config,
    /// Two buffers for the byte-for-byte comparison, allocated at the first real clone.
    compare: [Vec<u8>; 2],
    /// Reused output buffer for cluster map queries.
    scratch: Vec<u64>,
}

impl Cloner<'_> {
    /// Decides what to do with `dup`, the same way in a dry run and a real one, and does it in a real one.
    fn share(&mut self, group: &mut Group, dup: &Job) -> Result<Outcome, Failure> {
        let clusters = dup.size / self.cfg.cluster;
        // Looking shares everything: it never stops another program from opening the file.
        let probe = open(&dup.path, FILE_SHARE_ALL).map_err(|e| Failure::duplicate("open duplicate", e))?;
        let attributes = validate(&probe, dup).map_err(|e| Failure::duplicate("duplicate", e))?;
        let dup_map = extents(&probe, clusters, &mut self.scratch);

        // Sharing every whole cluster with any keeper counts; only the newest keeper is cloned from.
        let newest = group.more.len();
        let mut already = 0;
        for (i, keeper) in std::iter::once(&mut group.first).chain(&mut group.more).enumerate() {
            if keeper.map.is_none() {
                let source = open(&keeper.job.path, FILE_SHARE_ALL).and_then(|source| validate(&source, &keeper.job).map(|_| source));
                // An unreadable keeper gets an empty map: it shares nothing and is not tried again.
                keeper.map = Some(source.as_ref().map_or(Vec::new(), |source| extents(source, clusters, &mut self.scratch)));
                if let (Err(e), true) = (source, i == newest) {
                    return Err(Failure::keeper("keeper", e));
                }
            }
            already = shared_clusters(keeper.map.as_deref().unwrap_or_default(), &dup_map, 0, clusters);
            if already == clusters {
                return Ok(Outcome::AlreadyShared(clusters * self.cfg.cluster));
            }
        }
        if attributes & FILE_ATTRIBUTE_READONLY != 0 && !self.cfg.include_read_only {
            return Ok(Outcome::ReadOnly);
        }
        if self.cfg.dry_run {
            return Ok(Outcome::Shared { new: (clusters - already) * self.cfg.cluster, already: already * self.cfg.cluster });
        }
        let keeper = group.more.last_mut().unwrap_or(&mut group.first);
        self.clone(keeper, dup, &probe, attributes)
    }

    /// Clones the keeper's whole clusters over `dup`. `probe` is an open, checked handle to `dup`.
    fn clone(&mut self, keeper: &mut Keeper, dup: &Job, probe: &File, attributes: u32) -> Result<Outcome, Failure> {
        let cluster = self.cfg.cluster;
        let clusters = dup.size / cluster;
        // From here until both handles close, no other program can open either file for writing.
        // A file that is open for writing elsewhere fails here and is skipped.
        let source = open(&keeper.job.path, FILE_SHARE_READ | FILE_SHARE_DELETE).map_err(|e| Failure::keeper("open keeper", e))?;
        validate(&source, &keeper.job).map_err(|e| Failure::keeper("keeper", e))?;
        let target = writable(probe, attributes, &dup.path).map_err(|e| Failure::duplicate("open duplicate for writing", e))?;
        // Keep the timestamps: build tools (cargo, make) rebuild when the modification time moves.
        // 0xFFFFFFFF_FFFFFFFF tells Windows not to update these times for writes through this handle.
        let keep = u64::MAX;
        if unsafe { SetFileTime(target.as_raw_handle(), null(), &keep, &keep) } == 0 {
            return Err(Failure::duplicate("keep timestamps", io::Error::last_os_error()));
        }
        validate(&target, dup).map_err(|e| Failure::duplicate("duplicate", e))?;
        // The hashes are from earlier, and size + time do not prove the bytes are still the same (a write through
        // a memory map leaves the time alone). Both files are now closed to writers: compare them byte for byte.
        if self.compare[0].is_empty() {
            self.compare.iter_mut().for_each(|buffer| buffer.resize(self.cfg.buffer, 0));
        }
        same_content(&source, &target, dup.size, &mut self.compare).map_err(|e| Failure::duplicate("verify", e))?;

        let map = keeper.map.insert(extents(&source, clusters, &mut self.scratch));
        let before = extents(&target, clusters, &mut self.scratch);
        // Only whole clusters can be shared; the partial last cluster is already identical, leave it alone.
        let (mut offset, mut shared) = (0, 0);
        while offset < clusters * cluster {
            let count = CLONE_CHUNK.min(clusters * cluster - offset);
            let request = DuplicateExtentsData { source: source.as_raw_handle(), source_offset: offset as i64, target_offset: offset as i64, byte_count: count as i64 };
            let mut returned = 0u32;
            let ok = unsafe {
                DeviceIoControl(
                    target.as_raw_handle(),
                    FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    &request as *const _ as *const c_void,
                    size_of::<DuplicateExtentsData>() as u32,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
            if ok == 0 {
                // Both files hold the same bytes, so a clone that stops half way leaves the content intact.
                // Only a full keeper calls for another keeper; any other failure is about this file and must
                // not make it the source for later copies.
                let error = io::Error::last_os_error();
                let new_keeper = error.raw_os_error() == Some(ERROR_BLOCK_TOO_MANY_REFERENCES);
                return Err(Failure { what: "clone", error, new_keeper, shared });
            }
            // A finished chunk shares all its clusters; those that already were do not count as new.
            let (from, to) = (offset / cluster, (offset + count) / cluster);
            shared += (to - from - shared_clusters(map, &before, from, to)) * cluster;
            offset += count;
        }
        Ok(Outcome::Shared { new: shared, already: clusters * cluster - shared })
    }
}

fn open(path: &Path, share: u32) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(share).open(path)
}

/// Another handle to the very file `file` is open on, whatever has happened to its path since.
fn reopen(file: &File, access: u32, share: u32) -> io::Result<File> {
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), access, share, 0) };
    if handle as isize == -1 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_handle(handle) }) }
}

/// A read-write handle to the file behind `probe` that lets others read but not write.
/// For a read-only file the attribute is lifted just long enough to open it: Windows decides write access
/// at open time. Both changes go through a handle to the checked file, so they cannot land on another file.
fn writable(probe: &File, attributes: u32, path: &Path) -> io::Result<File> {
    if attributes & FILE_ATTRIBUTE_READONLY == 0 {
        return reopen(probe, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ);
    }
    let handle = reopen(probe, FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, FILE_SHARE_ALL)?;
    set_attributes(&handle, attributes & !FILE_ATTRIBUTE_READONLY)?;
    let target = reopen(probe, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ);
    // Put it back whether or not the open worked. If the program is killed between the two calls the file
    // stays writable; nothing here can prevent that.
    if let Err(e) = set_attributes(&handle, attributes) {
        eprintln!("\nWARNING: {} was read-only and is now writable; putting the attribute back failed: {e}", path.display());
        return Err(io::Error::other(format!("the read-only attribute could not be put back, the file is left writable: {e}")));
    }
    target
}

/// Sets the file's attributes, touching nothing else. Only the settable ones are passed on.
fn set_attributes(file: &File, attributes: u32) -> io::Result<()> {
    let attributes = match attributes & SETTABLE_ATTRIBUTES {
        0 => FILE_ATTRIBUTE_NORMAL, // zero would mean "leave the attributes alone"
        settable => settable,
    };
    let info = FileBasicInfo { times: [0; 4], attributes };
    let ok = unsafe { SetFileInformationByHandle(file.as_raw_handle(), FILE_BASIC_INFO, &info as *const _ as *const c_void, size_of::<FileBasicInfo>() as u32) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Checks an open file against what was recorded when it was hashed: the same file (not another one that
/// took its name), still of a kind the walker accepts, same size and write time. Returns its attributes.
fn validate(file: &File, job: &Job) -> io::Result<u32> {
    let meta = file.metadata()?;
    let attributes = meta.file_attributes();
    if file_id(file)? != job.id {
        return Err(io::Error::other("replaced by another file since it was hashed"));
    }
    if attributes & SKIP_ATTRIBUTES != 0 {
        return Err(io::Error::other("no longer eligible: sparse, reparse point, compressed, offline or encrypted"));
    }
    if meta.len() != job.size || meta.last_write_time() != job.mtime {
        return Err(io::Error::other("changed since it was hashed"));
    }
    Ok(attributes)
}

fn file_id(file: &File) -> io::Result<FileId> {
    let mut id = [0u64; 3];
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), FILE_ID_INFO, id.as_mut_ptr() as *mut c_void, 24) };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(id) }
}

/// Both handles must be at the start of their file.
fn same_content(mut a: &File, mut b: &File, size: u64, buffers: &mut [Vec<u8>; 2]) -> io::Result<()> {
    let [x, y] = buffers;
    let mut offset = 0;
    while offset < size {
        let n = x.len().min((size - offset).try_into().unwrap_or(usize::MAX));
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Err(io::Error::other("content differs from the keeper: a file changed after it was hashed"));
        }
        offset += n as u64;
    }
    Ok(())
}

/// Where the first `clusters` clusters of a file live on disk, as merged runs in file order.
/// Clusters with no known place are left out, so they never count as shared: data not written to disk yet,
/// or everything after a failed query.
fn extents(file: &File, clusters: u64, scratch: &mut [u64]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut start = 0i64;
    loop {
        // RETRIEVAL_POINTERS_BUFFER: extent count (u32 + padding), starting VCN, then (next VCN, LCN) pairs.
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_GET_RETRIEVAL_POINTERS,
                &start as *const _ as *const c_void,
                8,
                scratch.as_mut_ptr() as *mut c_void,
                (scratch.len() * 8) as u32,
                &mut returned,
                null_mut(),
            )
        };
        // "More data": the buffer is full and the map continues after its last extent.
        let more = ok == 0 && io::Error::last_os_error().raw_os_error() == Some(ERROR_MORE_DATA);
        if ok == 0 && !more {
            return runs;
        }
        let count = (scratch[0] as u32 as usize).min((scratch.len() - 2) / 2);
        let mut vcn = scratch[1];
        for &[next, lcn] in scratch[2..].as_chunks::<2>().0.iter().take(count) {
            let end = next.min(clusters);
            if vcn >= end {
                return runs;
            }
            if lcn != u64::MAX {
                match runs.last_mut() {
                    Some(last) if last.0 + last.2 == vcn && last.1 + last.2 == lcn => last.2 += end - vcn,
                    _ => runs.push((vcn, lcn, end - vcn)),
                }
            }
            vcn = next;
        }
        if !more || count == 0 {
            return runs;
        }
        start = vcn as i64;
    }
}

/// How many clusters in the file range `from..to` sit at the same place on disk in both maps.
fn shared_clusters(a: &[Run], b: &[Run], from: u64, to: u64) -> u64 {
    let (mut i, mut j, mut shared) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        let start = x.0.max(y.0).max(from);
        let end = (x.0 + x.2).min(y.0 + y.2).min(to);
        if start < end && x.1 + (start - x.0) == y.1 + (start - y.0) {
            shared += end - start;
        }
        if x.0 + x.2 <= y.0 + y.2 {
            i += 1;
        } else {
            j += 1;
        }
    }
    shared
}

fn progress_line(stats: &Stats, cfg: &Config) -> String {
    let n = |v: &AtomicU64| v.load(Relaxed);
    let line = format!(
        "scanned {} ({}) | compared {}/{} | duplicates {} | {} {} | {} {} | failed {}",
        count(n(&stats.found)),
        bytes(n(&stats.found_bytes)),
        count(n(&stats.hashed)),
        count(n(&stats.candidates)),
        count(n(&stats.duplicates)),
        if cfg.dry_run { "to deduplicate" } else { "deduplicated" },
        count(n(&stats.cloned)),
        if cfg.dry_run { "would save" } else { "saved" },
        bytes(n(&stats.saved)),
        count(n(&stats.failed))
    );
    format!("{line:110}")
}

/// 1234567 -> "1,234,567"
fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{n} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_clusters_compares_disk_places_at_the_same_file_offset() {
        let whole = [(0, 100, 3)];
        assert_eq!(shared_clusters(&whole, &whole, 0, 3), 3);
        // The first cluster was rewritten and moved; the other two still share (bugs.md finding 03).
        assert_eq!(shared_clusters(&whole, &[(0, 500, 1), (1, 101, 2)], 0, 3), 2);
        assert_eq!(shared_clusters(&whole, &[(0, 900, 3)], 0, 3), 0);
        // Same places, cut into runs at different points.
        assert_eq!(shared_clusters(&[(0, 100, 4)], &[(0, 100, 1), (1, 101, 1), (2, 102, 2)], 0, 4), 4);
        // The same disk clusters at different file offsets are not shared content.
        assert_eq!(shared_clusters(&[(0, 100, 2)], &[(0, 101, 1), (1, 100, 1)], 0, 2), 0);
        // Only the asked range counts.
        assert_eq!(shared_clusters(&whole, &whole, 1, 3), 2);
        assert_eq!(shared_clusters(&[(0, 100, 8)], &[(0, 100, 8)], 2, 5), 3);
        // A cluster with no known place (left out of the map) is never shared.
        assert_eq!(shared_clusters(&[(0, 100, 1), (2, 102, 1)], &whole, 0, 3), 2);
        assert_eq!(shared_clusters(&[], &whole, 0, 3), 0);
    }

    #[test]
    fn counts_and_sizes_are_readable() {
        assert_eq!([count(0), count(999), count(1000), count(1234567)], ["0", "999", "1,000", "1,234,567"]);
        assert_eq!([bytes(0), bytes(1023), bytes(4096), bytes(5 << 30)], ["0 B", "1023 B", "4.0 KiB", "5.0 GiB"]);
    }

    fn config(args: &[&str]) -> Result<Config, String> {
        parse_args(args.iter().map(OsString::from)).map(|(_, cfg)| cfg)
    }

    #[test]
    fn arguments_are_bounded_and_order_independent() {
        let cfg = config(&["dir"]).unwrap();
        assert!(!cfg.dry_run && !cfg.include_read_only && cfg.buffer == 1 << 20 && (1..=16).contains(&cfg.threads));
        let cfg = config(&["--dry-run", "dir", "--include-read-only", "--min-size", "9000"]).unwrap();
        assert!(cfg.dry_run && cfg.include_read_only && cfg.min_size == 9000);

        // `--large` is a preset; an explicit value wins wherever it stands.
        for args in [["dir", "--large", "--threads", "8"], ["dir", "--threads", "8", "--large"]] {
            let cfg = config(&args).unwrap();
            assert_eq!((cfg.threads, cfg.buffer), (8, 16 << 20));
        }
        assert_eq!(config(&["dir", "--large"]).map(|cfg| (cfg.threads, cfg.buffer)), Ok((4, 16 << 20)));

        assert_eq!(config(&["dir", "--threads", "256"]).map(|cfg| cfg.threads), Ok(256));
        for bad in [
            &["dir", "--threads", "0"][..],
            &["dir", "--threads", "257"],
            &["dir", "--threads", "99999999999999999999999"],
            &["dir", "--threads", "x"],
            &["dir", "--threads"],
            &["dir", "--buffer-mb", "1025"],
            // 18 buffers of 1 GiB: over the total limit.
            &["dir", "--threads", "16", "--buffer-mb", "1024"],
            &["dir", "--bogus"],
            &["dir", "other"],
            &[],
        ] {
            assert!(config(bad).is_err(), "{bad:?} should be refused");
        }
        // Two threads plus the two comparison buffers, 1 GiB each: exactly the limit.
        assert!(config(&["dir", "--threads", "2", "--buffer-mb", "1024"]).is_ok());
    }
}

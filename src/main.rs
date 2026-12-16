//! drivededup: finds identical files under a directory and makes them share disk clusters
//! (ReFS block cloning, the copy-on-write feature of a Windows Dev Drive).
//!
//! Pipeline: one walker thread groups files by size -> N hash threads (BLAKE3) -> one cloner thread.
//! Files stay separate files: writing to one later does not change the other.
//!
//! Limits found by testing on ReFS 3.14:
//! - only whole clusters can be shared, so a file smaller than one cluster is never touched and the
//!   last partial cluster of every file stays private;
//! - the clone call needs cluster-aligned ranges.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(h: Handle, code: u32, input: *const c_void, input_len: u32, output: *mut c_void, output_len: u32, returned: *mut u32, overlapped: *mut c_void) -> i32;
    fn SetFileTime(h: Handle, creation: *const u64, access: *const u64, write: *const u64) -> i32;
    fn GetVolumeInformationByHandleW(h: Handle, name: *mut u16, name_len: u32, serial: *mut u32, max_component: *mut u32, flags: *mut u32, fs_name: *mut u16, fs_name_len: u32) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, class: u32, info: *mut c_void, info_len: u32) -> i32;
    fn GetDiskFreeSpaceW(dir: *const u16, sectors_per_cluster: *mut u32, bytes_per_sector: *mut u32, free_clusters: *mut u32, total_clusters: *mut u32) -> i32;
}

const FSCTL_DUPLICATE_EXTENTS_TO_FILE: u32 = 0x0009_8344;
const FSCTL_GET_RETRIEVAL_POINTERS: u32 = 0x0009_0073;
const FILE_SUPPORTS_BLOCK_REFCOUNTING: u32 = 0x0800_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_DELETE: u32 = 4;
/// sparse | reparse point (junction, symlink, cloud file) | compressed | offline | encrypted
const SKIP_ATTRIBUTES: u32 = 0x200 | 0x400 | 0x800 | 0x1000 | 0x4000;
/// One clone call takes less than 4 GiB.
const CLONE_CHUNK: u64 = 1 << 30;

#[repr(C)]
struct DuplicateExtentsData {
    source: Handle,
    source_offset: i64,
    target_offset: i64,
    byte_count: i64,
}

struct Job {
    path: PathBuf,
    size: u64,
    /// Last write time at scan (FILETIME); a different value at clone time means the file changed.
    mtime: u64,
}

struct Config {
    dry_run: bool,
    threads: usize,
    buffer: usize,
    min_size: u64,
    cluster: u64,
}

#[derive(Default)]
struct Stats {
    found: AtomicU64,
    found_bytes: AtomicU64,
    candidates: AtomicU64,
    hashed: AtomicU64,
    hashed_bytes: AtomicU64,
    duplicates: AtomicU64,
    cloned: AtomicU64,
    shared: AtomicU64,
    freed: AtomicU64,
    over_limit: AtomicU64,
    failed: AtomicU64,
    /// "what failed: why" -> (count, one example path)
    errors: Mutex<HashMap<String, (u64, PathBuf)>>,
}

impl Stats {
    fn fail(&self, what: &str, err: &io::Error, path: &Path) {
        self.failed.fetch_add(1, Relaxed);
        let mut errors = self.errors.lock().unwrap();
        errors.entry(format!("{what}: {err}")).or_insert((0, path.to_path_buf())).0 += 1;
    }
}

fn main() {
    let (root, mut cfg) = parse_args().unwrap_or_else(|msg| {
        eprintln!("{msg}\n\nusage: drivededup <path> [--dry-run] [--threads N] [--buffer-mb N] [--large] [--min-size BYTES]\n\
                   \x20 --dry-run     report what would be shared, change nothing\n\
                   \x20 --threads N   hashing threads (default: cores, at most 16)\n\
                   \x20 --buffer-mb N read buffer per hashing thread (default 1, at most 1024)\n\
                   \x20 --large       preset for big files: 16 MiB buffers, 4 threads\n\
                   \x20 --min-size B  ignore smaller files (default and minimum: one cluster)");
        std::process::exit(2);
    });
    let root = fs::canonicalize(&root).unwrap_or_else(|e| die(&format!("{}: {e}", root.display())));
    cfg.cluster = cluster_size(&root).unwrap_or_else(|e| die(&e));
    cfg.min_size = cfg.min_size.max(cfg.cluster);

    let stats = Stats::default();
    let done = AtomicBool::new(false);
    let started = Instant::now();
    // Bounded queues: the walker waits for the hashers, the hashers wait for the cloner.
    let (job_tx, job_rx) = mpsc::sync_channel::<Job>(65536);
    let (hash_tx, hash_rx) = mpsc::sync_channel::<([u8; 32], Job)>(65536);
    let job_rx = Mutex::new(job_rx);

    std::thread::scope(|s| {
        for _ in 0..cfg.threads {
            let hash_tx = hash_tx.clone();
            s.spawn(|| hash_worker(&job_rx, hash_tx, &cfg, &stats));
        }
        drop(hash_tx);
        let cloner = s.spawn(|| clone_worker(hash_rx, &cfg, &stats));
        let progress = s.spawn(|| {
            while !done.load(Relaxed) {
                eprint!("\r{}", progress_line(&stats, &cfg));
                std::thread::park_timeout(Duration::from_millis(500));
            }
        });
        walk(root, job_tx, &cfg, &stats);
        cloner.join().unwrap();
        done.store(true, Relaxed);
        progress.thread().unpark();
        progress.join().unwrap();
    });

    eprint!("\r{:110}\r", "");
    let n = |v: &AtomicU64| v.load(Relaxed);
    println!("files found:     {} ({})", n(&stats.found), bytes(n(&stats.found_bytes)));
    println!("hashed:          {} ({}), same size as another file and at least {}", n(&stats.hashed), bytes(n(&stats.hashed_bytes)), bytes(cfg.min_size));
    println!("duplicates:      {}", n(&stats.duplicates));
    println!("{:<17}{}", if cfg.dry_run { "would share:" } else { "now shared:" }, n(&stats.cloned));
    println!("{:<17}{} (computed from cluster counts)", if cfg.dry_run { "would free:" } else { "freed:" }, bytes(n(&stats.freed)));
    println!("already shared:  {}", n(&stats.shared));
    println!("over the limit:  {} (a cluster takes about 8175 references; these files became new sources)", n(&stats.over_limit));
    println!("failed:          {}", n(&stats.failed));
    let mut errors: Vec<_> = stats.errors.into_inner().unwrap().into_iter().collect();
    errors.sort_by_key(|(_, (count, _))| std::cmp::Reverse(*count));
    for (what, (count, example)) in errors.iter().take(10) {
        println!("  {count} x {what}\n      e.g. {}", example.display());
    }
    println!("time:            {:.1} s", started.elapsed().as_secs_f64());
}

fn die(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1);
}

fn parse_args() -> Result<(PathBuf, Config), String> {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let mut cfg = Config { dry_run: false, threads: cores.min(16), buffer: 1 << 20, min_size: 0, cluster: 0 };
    let mut root = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> Result<u64, String> {
            let value = args.next().ok_or(format!("{name} needs a number"))?;
            value.parse().ok().filter(|n| *n > 0).ok_or(format!("{name}: not a positive number: {value}"))
        };
        match arg.as_str() {
            "--dry-run" => cfg.dry_run = true,
            "--large" => (cfg.buffer, cfg.threads) = (16 << 20, 4),
            "--threads" => cfg.threads = number("--threads")? as usize,
            "--buffer-mb" => cfg.buffer = (number("--buffer-mb")?.min(1024) as usize) << 20,
            "--min-size" => cfg.min_size = number("--min-size")?,
            _ if arg.starts_with("--") => return Err(format!("unknown option: {arg}")),
            _ if root.is_none() => root = Some(PathBuf::from(arg)),
            _ => return Err(format!("unexpected argument: {arg}")),
        }
    }
    Ok((root.ok_or("missing <path>")?, cfg))
}

/// Cluster size of the volume holding `dir`; an error if the volume cannot share clusters between files.
fn cluster_size(dir: &Path) -> Result<u64, String> {
    let handle = OpenOptions::new().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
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
fn walk(root: PathBuf, jobs: mpsc::SyncSender<Job>, cfg: &Config, stats: &Stats) {
    // size -> the first file of that size, held back until a second one shows up (then None).
    let mut by_size: HashMap<u64, Option<Job>> = HashMap::new();
    let send = |job: Job| {
        stats.candidates.fetch_add(1, Relaxed);
        let _ = jobs.send(job);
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
            let Ok(meta) = entry.metadata() else { continue };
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
                continue;
            }
            let job = Job { path: entry.path(), size, mtime: meta.last_write_time() };
            match by_size.get_mut(&size) {
                None => {
                    by_size.insert(size, Some(job));
                }
                Some(first) => {
                    if let Some(first) = first.take() {
                        send(first);
                    }
                    send(job);
                }
            }
        }
    }
}

fn hash_worker(jobs: &Mutex<mpsc::Receiver<Job>>, hashes: mpsc::SyncSender<([u8; 32], Job)>, cfg: &Config, stats: &Stats) {
    let mut buffer = vec![0u8; cfg.buffer];
    loop {
        let Ok(job) = jobs.lock().unwrap().recv() else { return };
        match hash_file(&job, &mut buffer) {
            Ok(hash) => {
                stats.hashed.fetch_add(1, Relaxed);
                stats.hashed_bytes.fetch_add(job.size, Relaxed);
                let _ = hashes.send((hash, job));
            }
            Err(e) => stats.fail("read", &e, &job.path),
        }
    }
}

/// BLAKE3 picks SSE4.1 / AVX2 / AVX-512 at run time. A file that fits the buffer takes one read call.
fn hash_file(job: &Job, buffer: &mut [u8]) -> io::Result<[u8; 32]> {
    let mut file = OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(&job.path)?;
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    while total < job.size {
        let n = file.read(buffer)?;
        if n == 0 {
            return Err(io::Error::other("file shrank while it was read"));
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
    Ok(*hasher.finalize().as_bytes())
}

type Runs = Vec<(u64, u64, u64)>;
type Key = (u64, [u8; 32]);

/// The first file seen with a given content. Its handle and cluster map are kept while copies of it arrive.
struct Keeper {
    job: Job,
    open: Option<(File, Option<Runs>)>,
}

/// Keeper files held open at once; the oldest is closed beyond this.
const MAX_OPEN_KEEPERS: usize = 2048;

/// The only thread that changes files. The first file seen with a given content is the keeper;
/// each later one gets the keeper's clusters.
fn clone_worker(hashes: mpsc::Receiver<([u8; 32], Job)>, cfg: &Config, stats: &Stats) {
    // More than one keeper per content only after a cluster reached its limit of references (about 8175).
    let mut keepers: HashMap<Key, Vec<Keeper>> = HashMap::new();
    let mut open: VecDeque<(Key, usize)> = VecDeque::new();
    let mut buffers = [vec![0u8; cfg.buffer], vec![0u8; cfg.buffer]];
    for (hash, job) in hashes {
        let key = (job.size, hash);
        let Some(list) = keepers.get_mut(&key) else {
            keepers.insert(key, vec![Keeper { job, open: None }]);
            continue;
        };
        stats.duplicates.fetch_add(1, Relaxed);
        // Already sharing with any keeper counts; only the newest keeper is cloned from.
        let newest = list.len() - 1;
        let mut outcome = Ok(true);
        for (i, keeper) in list.iter_mut().enumerate() {
            let was_open = keeper.open.is_some();
            outcome = share(keeper, &job, cfg, i == newest, &mut buffers);
            if !was_open && keeper.open.is_some() {
                open.push_back((key, i));
            }
            if matches!(outcome, Ok(false)) {
                break;
            }
        }
        match outcome {
            Ok(true) => {
                stats.cloned.fetch_add(1, Relaxed);
                stats.freed.fetch_add(job.size / cfg.cluster * cfg.cluster, Relaxed);
            }
            Ok(false) => {
                stats.shared.fetch_add(1, Relaxed);
            }
            Err((what, e, new_keeper)) => {
                // 347: the keeper's clusters reached the limit of references. Expected with thousands of copies.
                if e.raw_os_error() == Some(347) {
                    stats.over_limit.fetch_add(1, Relaxed);
                } else {
                    stats.fail(what, &e, &job.path);
                }
                // The keeper changed or its clusters are full: later copies share with this file instead.
                if new_keeper {
                    list.push(Keeper { job, open: None });
                }
            }
        }
        while open.len() > MAX_OPEN_KEEPERS {
            let (key, i) = open.pop_front().unwrap();
            keepers.get_mut(&key).unwrap()[i].open = None;
        }
    }
}

type ShareError = (&'static str, io::Error, bool);

/// Makes `dup` use the keeper's clusters. Ok(true): shared now (or would be: dry run, or `clone` is false);
/// Ok(false): they already were. The bool in the error says another keeper is needed.
fn share(keeper: &mut Keeper, dup: &Job, cfg: &Config, clone: bool, buffers: &mut [Vec<u8>; 2]) -> Result<bool, ShareError> {
    let clone = clone && !cfg.dry_run;
    let whole = dup.size / cfg.cluster * cfg.cluster;
    if keeper.open.is_none() {
        // No write sharing: nobody can open the keeper for writing while we hold it. Delete and rename stay allowed.
        let source = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(&keeper.job.path)
            .map_err(|e| ("open keeper", e, true))?;
        unchanged(&source, &keeper.job).map_err(|e| ("keeper", e, true))?;
        let runs = extents(&source, whole / cfg.cluster);
        keeper.open = Some((source, runs));
    }
    let (source, source_runs) = keeper.open.as_ref().unwrap();
    let open_error = |e| ("open duplicate", e, false);

    // Look first through a read-only handle: a file that already shares, or a hard link, is never opened for writing.
    {
        let probe = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(&dup.path).map_err(open_error)?;
        unchanged(&probe, dup).map_err(|e| ("duplicate", e, false))?;
        let hard_link = file_id(&probe).is_some() && file_id(&probe) == file_id(source);
        if hard_link || (source_runs.is_some() && *source_runs == extents(&probe, whole / cfg.cluster)) {
            return Ok(false);
        }
        if !clone {
            return Ok(true);
        }
    }

    let open_target = || OpenOptions::new().read(true).write(true).share_mode(FILE_SHARE_READ).open(&dup.path);
    let target = match open_target() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // Read-only file (git objects, Go module cache): lift the attribute just long enough to open it.
            let permissions = fs::metadata(&dup.path).map(|m| m.permissions()).map_err(open_error)?;
            if !permissions.readonly() {
                return Err(open_error(e));
            }
            let mut writable = permissions.clone();
            #[allow(clippy::permissions_set_readonly_false)]
            writable.set_readonly(false);
            fs::set_permissions(&dup.path, writable).map_err(open_error)?;
            let target = open_target();
            // Write access is decided when the file is opened, so the attribute can go back before the clone.
            fs::set_permissions(&dup.path, permissions).map_err(|e| ("restore read-only attribute", e, false))?;
            target
        }
        other => other,
    }
    .map_err(open_error)?;
    unchanged(&target, dup).map_err(|e| ("duplicate", e, false))?;
    // The hashes are from earlier, and size + time do not prove the bytes are still the same (a write through
    // a memory map leaves the time alone). Both files are now closed to writers: compare them byte for byte.
    same_content(source, &target, dup.size, buffers).map_err(|e| ("verify", e, false))?;

    // Keep the timestamps: build tools (cargo, make) rebuild when the modification time moves.
    // 0xFFFFFFFF_FFFFFFFF tells Windows not to update these times for writes through this handle.
    let keep = u64::MAX;
    unsafe { SetFileTime(target.as_raw_handle(), null(), &keep, &keep) };
    // Only whole clusters can be shared; the partial last cluster is already identical, leave it alone.
    let mut offset = 0;
    while offset < whole {
        let count = CLONE_CHUNK.min(whole - offset);
        let request = DuplicateExtentsData { source: source.as_raw_handle(), source_offset: offset as i64, target_offset: offset as i64, byte_count: count as i64 };
        let mut returned = 0u32;
        let ok = unsafe {
            DeviceIoControl(target.as_raw_handle(), FSCTL_DUPLICATE_EXTENTS_TO_FILE, &request as *const _ as *const c_void, size_of::<DuplicateExtentsData>() as u32, null_mut(), 0, &mut returned, null_mut())
        };
        if ok == 0 {
            // Both files hold the same bytes, so a clone that stops half way leaves the content intact.
            // Only a full keeper (347: its clusters reached the limit of references) calls for another keeper;
            // any other failure is about this file and must not make it the source for later copies.
            let e = io::Error::last_os_error();
            let keeper_full = e.raw_os_error() == Some(347);
            return Err(("clone", e, keeper_full));
        }
        offset += count;
    }
    Ok(true)
}

fn same_content(a: &File, b: &File, size: u64, buffers: &mut [Vec<u8>; 2]) -> io::Result<()> {
    let [x, y] = buffers;
    let mut offset = 0;
    while offset < size {
        let n = x.len().min((size - offset).try_into().unwrap_or(usize::MAX));
        read_exact_at(a, &mut x[..n], offset)?;
        read_exact_at(b, &mut y[..n], offset)?;
        if x[..n] != y[..n] {
            return Err(io::Error::other("content differs from the keeper: a file changed after it was hashed"));
        }
        offset += n as u64;
    }
    Ok(())
}

fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        let n = file.seek_read(buffer, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buffer = &mut buffer[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Volume serial number and 128-bit file id: equal for two hard links to one file.
fn file_id(file: &File) -> Option<[u64; 3]> {
    let mut id = [0u64; 3]; // FILE_ID_INFO
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 18 /* FileIdInfo */, id.as_mut_ptr() as *mut c_void, 24) };
    (ok != 0).then_some(id)
}

fn unchanged(file: &File, job: &Job) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.len() == job.size && meta.last_write_time() == job.mtime {
        Ok(())
    } else {
        Err(io::Error::other("changed since it was scanned"))
    }
}

/// Where the first `clusters` clusters of a file live on disk, as merged (file cluster, disk cluster, length) runs.
/// None when unknown: the call failed, the file has too many fragments for the buffer, or data is not on disk yet.
fn extents(file: &File, clusters: u64) -> Option<Runs> {
    let start = 0i64;
    // RETRIEVAL_POINTERS_BUFFER: extent count (u32 + padding), starting VCN, then (next VCN, LCN) pairs.
    let mut buffer = vec![0u64; 8192];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(file.as_raw_handle(), FSCTL_GET_RETRIEVAL_POINTERS, &start as *const _ as *const c_void, 8, buffer.as_mut_ptr() as *mut c_void, (buffer.len() * 8) as u32, &mut returned, null_mut())
    };
    if ok == 0 {
        return None;
    }
    let mut runs = Runs::new();
    let mut vcn = buffer[1];
    for &[next, lcn] in buffer[2..].as_chunks::<2>().0.iter().take(buffer[0] as u32 as usize) {
        let next = next.min(clusters);
        if vcn >= next {
            break;
        }
        if lcn == u64::MAX {
            return None;
        }
        match runs.last_mut() {
            Some(last) if last.1 + last.2 == lcn => last.2 += next - vcn,
            _ => runs.push((vcn, lcn, next - vcn)),
        }
        vcn = next;
    }
    Some(runs)
}

fn progress_line(stats: &Stats, cfg: &Config) -> String {
    let n = |v: &AtomicU64| v.load(Relaxed);
    let line = format!(
        "found {} ({}) | hashed {}/{} ({}) | duplicates {} | {} {} | failed {}",
        n(&stats.found), bytes(n(&stats.found_bytes)), n(&stats.hashed), n(&stats.candidates), bytes(n(&stats.hashed_bytes)),
        n(&stats.duplicates), if cfg.dry_run { "would free" } else { "freed" }, bytes(n(&stats.freed)), n(&stats.failed)
    );
    format!("{line:110}")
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

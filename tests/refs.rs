//! End-to-end checks: they run the built program on files under `target/tmp` and need that folder to be on a
//! volume with block cloning (ReFS / Dev Drive). Elsewhere each test prints "skipped" and passes.
//!
//! Test files are flushed to disk when written: a file still in the write cache has no place on disk yet,
//! which would hide what the cluster map checks are meant to show.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Three whole 4 KiB clusters and a one-byte tail.
const SIZE: usize = 12289;

struct Run {
    code: i32,
    out: String,
    err: String,
}

impl Run {
    /// The text after `label:` in the summary.
    fn text(&self, label: &str) -> &str {
        let line = self.out.lines().find(|line| line.starts_with(&format!("{label}:")));
        line.unwrap_or_else(|| panic!("no '{label}:' line in:\n{}\n{}", self.out, self.err))[label.len() + 1..].trim()
    }

    fn number(&self, label: &str) -> u64 {
        self.text(label).split(' ').next().unwrap().parse().unwrap()
    }
}

fn run(dir: &Path, args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_drivededup")).arg(dir).args(args).output().unwrap();
    Run { code: output.status.code().unwrap(), out: String::from_utf8_lossy(&output.stdout).into(), err: String::from_utf8_lossy(&output.stderr).into() }
}

/// A fresh, empty folder for one test, or None when the volume cannot clone.
fn test_dir(name: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    remove(&dir);
    fs::create_dir_all(&dir).unwrap();
    let probe = run(&dir, &["--dry-run"]);
    if probe.code == 1 && probe.err.contains("block cloning") {
        eprintln!("skipped: {} is not on a volume with block cloning", dir.display());
        return None;
    }
    Some(dir)
}

fn remove(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove(&path);
        } else {
            read_only(&path, false);
            fs::remove_file(&path).unwrap();
        }
    }
    fs::remove_dir(dir).unwrap();
}

fn read_only(path: &Path, on: bool) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(on);
    fs::set_permissions(path, permissions).unwrap();
}

/// Repeatable pseudo-random content.
fn content(seed: u64, size: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

fn write(path: &Path, bytes: &[u8]) {
    let mut file = File::create(path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}

#[test]
fn identical_files_share_whole_clusters_and_stay_separate_files() {
    let Some(dir) = test_dir("basic") else { return };
    let (a, b) = (dir.join("a.bin"), dir.join("b.bin"));
    let bytes = content(1, SIZE);
    write(&a, &bytes);
    write(&b, &bytes);
    write(&dir.join("other.bin"), &content(2, SIZE)); // same size, different content
    write(&dir.join("small1.txt"), &content(3, 3000)); // under one cluster: never touched
    write(&dir.join("small2.txt"), &content(3, 3000));
    let times = [&a, &b].map(|p| fs::metadata(p).unwrap().modified().unwrap());

    let first = run(&dir, &[]);
    assert_eq!(first.code, 0, "{}", first.out);
    assert_eq!((first.number("files found"), first.number("hashed")), (5, 3));
    assert_eq!((first.number("duplicate files"), first.number("now sharing"), first.number("failed")), (1, 1, 0));
    assert!(first.text("newly shared").starts_with("12.0 KiB"), "{}", first.out);
    assert_eq!((fs::read(&a).unwrap(), fs::read(&b).unwrap()), (bytes.clone(), bytes.clone()));
    assert_eq!([&a, &b].map(|p| fs::metadata(p).unwrap().modified().unwrap()), times);

    // A second run finds everything shared already.
    let second = run(&dir, &[]);
    assert_eq!((second.number("now sharing"), second.number("already shared"), second.code), (0, 1, 0));
    assert!(second.text("newly shared").starts_with("0 B"), "{}", second.out);

    // Copy-on-write: a write to one file leaves the other alone.
    OpenOptions::new().write(true).open(&b).unwrap().write_all(&[bytes[0] ^ 0xFF]).unwrap();
    assert_eq!(fs::read(&a).unwrap(), bytes);
}

/// bugs.md 03: only clusters that were private count as newly shared.
#[test]
fn partly_shared_files_count_only_the_private_clusters() {
    let Some(dir) = test_dir("partial") else { return };
    let (a, b) = (dir.join("a.bin"), dir.join("b.bin"));
    let bytes = content(1, SIZE);
    write(&a, &bytes);
    write(&b, &bytes);
    assert_eq!(run(&dir, &[]).number("now sharing"), 1);

    // Rewriting the first cluster with the same bytes gives `b` a private copy of that cluster only.
    let mut file = OpenOptions::new().write(true).open(&b).unwrap();
    file.write_all(&bytes[..4096]).unwrap();
    file.sync_all().unwrap();
    drop(file);

    let dry = run(&dir, &["--dry-run"]);
    assert_eq!(dry.number("would share"), 1);
    assert!(dry.text("would newly share").starts_with("4.0 KiB"), "{}", dry.out);
    let real = run(&dir, &[]);
    assert_eq!(real.number("now sharing"), 1);
    assert!(real.text("newly shared").starts_with("4.0 KiB"), "{}", real.out);
    let again = run(&dir, &[]);
    assert_eq!((again.number("now sharing"), again.number("already shared")), (0, 1));
    assert!(again.text("newly shared").starts_with("0 B"), "{}", again.out);
    assert_eq!(fs::read(&b).unwrap(), bytes);
}

/// bugs.md 06: other names of one file are counted once, the same in a dry run and a real one.
#[test]
fn hard_links_count_once_in_both_modes() {
    let Some(dir) = test_dir("links") else { return };
    let bytes = content(1, SIZE);
    write(&dir.join("a.bin"), &bytes);
    write(&dir.join("b.bin"), &bytes);
    fs::hard_link(dir.join("b.bin"), dir.join("c.bin")).unwrap();

    let dry = run(&dir, &["--dry-run", "--threads", "1"]);
    assert_eq!((dry.number("would share"), dry.number("hard links"), dry.number("failed")), (1, 1, 0), "{}", dry.out);
    assert!(dry.text("would newly share").starts_with("12.0 KiB"), "{}", dry.out);
    let real = run(&dir, &["--threads", "1"]);
    assert_eq!((real.number("now sharing"), real.number("hard links"), real.number("failed")), (1, 1, 0), "{}", real.out);
    assert!(real.text("newly shared").starts_with("12.0 KiB"), "{}", real.out);
    for name in ["a.bin", "b.bin", "c.bin"] {
        assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
    }

    // A group that is one file under three names has nothing to share.
    let Some(dir) = test_dir("links-only") else { return };
    write(&dir.join("x.bin"), &bytes);
    fs::hard_link(dir.join("x.bin"), dir.join("y.bin")).unwrap();
    fs::hard_link(dir.join("x.bin"), dir.join("z.bin")).unwrap();
    let only = run(&dir, &[]);
    assert_eq!((only.number("duplicate files"), only.number("hard links"), only.number("failed"), only.code), (0, 2, 0, 0), "{}", only.out);
}

/// bugs.md 05 and 10: the exit status tells a clean run from a bad start, bad arguments and failed files.
#[test]
fn exit_status_reports_failures() {
    let Some(dir) = test_dir("exit") else { return };
    let (a, b) = (dir.join("a.bin"), dir.join("b.bin"));
    let bytes = content(1, SIZE);
    write(&a, &bytes);
    write(&b, &bytes);

    for bad in [&["--bogus"][..], &["--threads", "0"], &["--threads", "257"], &["--threads", "16", "--buffer-mb", "1024"], &["extra-path"]] {
        assert_eq!(run(&dir, bad).code, 2, "{bad:?}");
    }
    assert_eq!(Command::new(env!("CARGO_BIN_EXE_drivededup")).output().unwrap().status.code(), Some(2));
    assert_eq!(run(&dir.join("missing"), &[]).code, 1);

    // A file another program holds open without sharing cannot be read: the run completes and says so.
    let lock = OpenOptions::new().read(true).write(true).share_mode(0).open(&b).unwrap();
    for args in [&["--dry-run"][..], &[]] {
        let locked = run(&dir, args);
        assert_eq!((locked.code, locked.number("failed")), (3, 1), "{}", locked.out);
    }
    drop(lock);
    let clean = run(&dir, &[]);
    assert_eq!((clean.code, clean.number("now sharing"), clean.number("failed")), (0, 1, 0), "{}", clean.out);
}

/// bugs.md 01: read-only files are left alone unless asked for, and stay read-only when they are shared.
#[test]
fn read_only_files_are_skipped_unless_included() {
    let Some(dir) = test_dir("readonly") else { return };
    let (a, b) = (dir.join("a.bin"), dir.join("b.bin"));
    let bytes = content(1, SIZE);
    write(&a, &bytes);
    write(&b, &bytes);
    read_only(&a, true);
    read_only(&b, true);
    let times = [&a, &b].map(|p| fs::metadata(p).unwrap().modified().unwrap());
    let still_read_only = || [&a, &b].iter().all(|p| fs::metadata(p).unwrap().permissions().readonly());

    for args in [&["--dry-run"][..], &[]] {
        let skipped = run(&dir, args);
        assert_eq!((skipped.code, skipped.number("read-only skipped"), skipped.number("failed")), (0, 1, 0), "{}", skipped.out);
        assert_eq!(skipped.number(if args.is_empty() { "now sharing" } else { "would share" }), 0);
    }
    assert!(still_read_only());

    let included = run(&dir, &["--include-read-only"]);
    assert_eq!((included.code, included.number("now sharing"), included.number("read-only skipped"), included.number("failed")), (0, 1, 0, 0), "{}", included.out);
    assert!(still_read_only());
    assert_eq!((fs::read(&a).unwrap(), fs::read(&b).unwrap()), (bytes.clone(), bytes));
    assert_eq!([&a, &b].map(|p| fs::metadata(p).unwrap().modified().unwrap()), times);
    // Shared now, so a later run without the option has nothing to skip.
    let later = run(&dir, &[]);
    assert_eq!((later.number("already shared"), later.number("read-only skipped")), (1, 0), "{}", later.out);
}

/// bugs.md 04: a file with integrity streams on cannot share with one that has them off, and must not stop
/// the others from sharing with each other.
#[test]
fn integrity_setting_splits_a_group() {
    let Some(dir) = test_dir("integrity") else { return };
    let bytes = content(1, SIZE);
    for name in ["a.bin", "b.bin", "c.bin"] {
        write(&dir.join(name), &bytes);
    }
    let command = format!("Set-FileIntegrity -FileName '{}' -Enable $true -ErrorAction Stop", dir.join("a.bin").display());
    let set = Command::new("powershell").args(["-NoProfile", "-Command", &command]).output();
    if !set.is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: Set-FileIntegrity is not available");
        return;
    }
    // One thread: `a.bin` is hashed first and would be the source for all three.
    let dry = run(&dir, &["--dry-run", "--threads", "1"]);
    assert_eq!((dry.number("would share"), dry.number("failed")), (1, 0), "{}", dry.out);
    let real = run(&dir, &["--threads", "1"]);
    assert_eq!((real.code, real.number("now sharing"), real.number("failed")), (0, 1, 0), "{}", real.out);
    assert!(real.text("newly shared").starts_with("12.0 KiB"), "{}", real.out);
}

/// A file that changes between the scan and the clone is left alone (the size no longer matches).
#[test]
fn appended_file_is_not_touched() {
    let Some(dir) = test_dir("changed") else { return };
    let bytes = content(1, SIZE);
    write(&dir.join("a.bin"), &bytes);
    write(&dir.join("b.bin"), &bytes);
    assert_eq!(run(&dir, &[]).number("now sharing"), 1);
    let mut file = OpenOptions::new().write(true).open(dir.join("b.bin")).unwrap();
    file.seek(std::io::SeekFrom::End(0)).unwrap();
    file.write_all(b"more").unwrap();
    drop(file);
    let after = run(&dir, &[]);
    assert_eq!((after.number("duplicate files"), after.number("failed"), after.code), (0, 0, 0), "{}", after.out);
    assert_eq!(fs::read(dir.join("b.bin")).unwrap().len(), SIZE + 4);
}

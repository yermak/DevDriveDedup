# DevDriveDedup

Finds identical files under a folder on a Windows Dev Drive (ReFS) and makes them share disk clusters with block cloning. The files stay separate: each keeps its own name, timestamps and attributes, and writing to one later gives it a private copy again (copy-on-write). Nothing is deleted or turned into a link.

It is meant for trees with many copies of the same files: git worktrees, `node_modules`, build output, package caches.

The program is `devdrivededup.exe`. Windows ignores case in command names, so `DevDriveDedup` runs it too.

## Requirements

- Windows 11 or Windows Server 2016+, with the folder on a ReFS volume that supports block cloning (a Dev Drive does). On any other volume the tool refuses to start.
- Rust (stable, MSVC) to build it.

## Build and install

```powershell
.\build.ps1                     # release build: target\release\devdrivededup.exe
.\build.ps1 lint test install   # targets run in order and stop at the first failure
```

| Target | What it does |
|---|---|
| `build` | Release build (the default). |
| `lint` | `cargo fmt --check` and clippy with warnings as errors. |
| `test` | Unit tests and end-to-end tests. The end-to-end tests run the program on files in `target\tmp`; they need that folder on ReFS and report "skipped" elsewhere. |
| `install` | Copies the release build to cargo's bin folder (`%CARGO_HOME%\bin`), which is on `PATH`. |
| `uninstall` | Removes it from there. |
| `clean` | Deletes `target`. |

### Releases

Every push to `main` (a merged pull request) is linted, tested on a Dev Drive and built by GitHub Actions ([`.github/workflows/build.yml`](.github/workflows/build.yml)). When that passes it is tagged and published as a release with generated notes and `devdrivededup-vX.Y.Z-windows-x64.zip` attached. Pull requests get the same checks without a release.

Versions follow semver. `X.Y` comes from `Cargo.toml` and `Z` counts up by one per release: the first release is `0.1.0`, then `0.1.1`, `0.1.2` and so on. To move to `0.2.0` or `1.0.0`, change the version in `Cargo.toml`. `devdrivededup --version` prints the version a build was released as.

## Usage

```
devdrivededup <path> [--dry-run] [--include-read-only] [--threads N] [--buffer-mb N] [--large] [--min-size BYTES]
```

| Option | Meaning |
|---|---|
| `--dry-run` | Report what would be deduplicated and saved; change nothing. |
| `--include-read-only` | Also deduplicate read-only files (git objects, Go module cache). Their read-only attribute is lifted for a moment to open them; if the program is killed at that moment the file stays writable. Without this option they are skipped and counted. |
| `--threads N` | Hashing threads, 1 to 256. Default: number of cores, at most 16. |
| `--buffer-mb N` | Read buffer per hashing thread, 1 to 1024 MiB. Default 1. |
| `--large` | Preset for trees of big files: 16 MiB buffers, 4 threads. `--threads` and `--buffer-mb` override it. |
| `--min-size B` | Ignore files smaller than B bytes. The default and the minimum is one cluster. |

All buffers together, (threads + 2) x buffer, may not exceed 4 GiB.

Start with a dry run. Running it again later is cheap: files already deduplicated are recognised and left alone.

### Output

```
Scanned 1,201 files (10.5 MiB) in 0.4 s
  too small to share, under 4.0 KiB:          400 files   273.4 KiB
  no other file of the same size:               1 file      9.8 KiB  not read
  read and compared:                          800 files    10.2 MiB
  could not be read:                            0 files

Duplicates: 400 files in 400 sets (copies of another file; each set also has one original)
  deduplicated by this run:                   400 files     4.3 MiB  saved
  already deduplicated:                         0 files         0 B  saved by earlier runs
  skipped, read-only:                           0 files              --include-read-only shares them too
  failed:                                       0 files

Saved by this run:      4.3 MiB by deduplicating 400 file(s)
Saved here in total:    4.3 MiB, earlier runs included
Sizes come from the files' cluster maps (whole clusters of 4.0 KiB); the volume's free space was not measured.
```

The first block accounts for every file found, the second for every duplicate. Problems, if any, are listed with one example path each. A progress line on stderr shows the counts while it runs.

### Exit status

| Code | Meaning |
|---|---|
| 0 | Done. |
| 1 | Could not start: the path is missing, or the volume cannot clone. |
| 2 | Bad arguments. |
| 3 | Done, but some files could not be read or deduplicated (see the summary). Files that are open elsewhere count, so this is common on a busy drive. |

## How it works

1. One thread walks the tree and keeps only files whose size matches another file's. A file with a unique size cannot have a duplicate and is never read.
2. Several threads hash those files with BLAKE3 (which uses AVX2 / AVX-512 when the CPU has them).
3. One thread handles the files with equal size, hash and integrity-stream setting. The first one seen is the original; each later one is checked again, compared byte for byte with the original while both are locked against writers, and then gets the original's clusters through `FSCTL_DUPLICATE_EXTENTS_TO_FILE`. Its timestamps are kept, so build tools do not see a change.

Files are opened so that other programs can keep using them; a file is locked against writers only during its own comparison and clone. A file that changed after it was hashed, was replaced by another file, or is open for writing elsewhere is skipped and reported.

## Limits

- **Small files save nothing.** ReFS shares whole clusters only, so files under one cluster (usually 4 KiB) are never touched, and the last partial cluster of every file stays private.
- **About 8,175 copies per cluster.** Beyond that ReFS refuses another reference; the tool makes the next copy a new original and carries on. A dry run cannot see this limit and overestimates groups that large.
- **Space is calculated, not measured.** "Saved" counts clusters that stopped being private copies, read from the files' cluster maps. Clusters that other files outside the scanned folder still use are not freed, and the volume's free space may change by a different amount.
- **Skipped file types:** sparse, compressed, encrypted, offline (cloud placeholders) and reparse points (symlinks, junctions). Junctions and symlinks are not followed.
- **Integrity streams:** files with integrity streams on cannot share with files that have them off; each kind is deduplicated among its own.

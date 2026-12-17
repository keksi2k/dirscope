# dirscope

A fast folder size analyzer for Windows and Linux. Pick a drive or folder and get a
sortable tree with the size, share of the parent, file count and folder count of every entry.

![dirscope scanning a drive: tree table on top, treemap colored by file type below](docs/screenshot.png)

<sub>The screenshot shows generated demo data.</sub>

## Features

- **NTFS MFT reader (Windows, administrator):** reads the drive's Master File Table
  directly in one sequential pass instead of enumerating every directory. This also works
  for subfolders of local NTFS drives and for SUBST drive letters. Without admin rights, or on other file systems, the
  app falls back to the directory walk automatically. Use *Restart as administrator* in
  the toolbar to enable it.
- **Parallel directory walk (all platforms):** work-stealing scan using rayon. On
  Windows it uses `FindFirstFileExW` with `FindExInfoBasic` + large fetch, so no extra
  call per file. Junctions and symlinks are listed but not followed. On Linux,
  hard-linked files are counted once and scans stay on one file system by default.
- **Live tree:** in walk mode the tree is shown while the scan is still running. Sizes
  grow in place and open folders re-sort a few times per second. Cancelling keeps the
  partial result.
- **Treemap (optional):** a panel below the table shows the space as nested rectangles,
  colored by file type (video, archives, images, audio, documents, code, programs, other).
  Click a tile to select it in the table, double-click to zoom into a folder, right-click
  for more. The breadcrumb bar and ⬆ go back up. Tiles too small to see are merged into
  one gray block per folder, so it stays fast on drives with millions of files. It also
  updates while scanning.
- **Network shares:** UNC paths (`\\server\share\...`) and mapped network drives work.
  They are scanned with more threads (32), because remote scans wait on network
  latency, not CPU. Mapped drives show their target in the drive list instead of
  free space, so an unreachable server does not stall the start.
- **Virtualized tree table:** only visible rows are drawn, so folders with hundreds of
  thousands of entries stay smooth. Sort by name, size, files or folders.
- English and German UI (switch at the top right).

## Usage

```
dirscope [PATH] [--scan]          open the GUI (optionally scan PATH right away)
dirscope --cli PATH [OPTIONS]     scan PATH and print a summary

  --no-mft      do not use the NTFS MFT reader
  --all-fs      cross file system boundaries (Unix)
  --top N       number of largest entries to list (default 20)
```

Keyboard: ↑/↓/PgUp/PgDn move the selection, → / Enter expand, ← collapse or jump to the parent.
Right-click a row to open it in the file manager, copy its path, show it in the treemap or
scan just that folder.

The environment variable `DIRSCOPE_THREADS` overrides the number of walker threads
(default: number of cores, clamped to 4–8, or 32 for network paths. On local NTFS, more threads
make the scan slower because of lock contention).

## Download

Prebuilt binaries for Windows (`.exe`) and Linux (`.tar.gz`, x86-64) are on the
[releases page](https://github.com/keksi2k/dirscope/releases). Each is a single portable
executable; no installation needed. `SHA256SUMS.txt` lists their checksums.

## Building

```
cargo build --release
```

The binary is `target/release/dirscope(.exe)`. On Linux, eframe needs the usual X11/Wayland
development packages.

## Notes

- Sizes are logical file sizes (not allocated size on disk).
- Windows: a process started as administrator does not see network drives mapped by the
  normal user (UAC keeps them per session). Use the UNC path there, or stay non-elevated.
  The *Restart as administrator* button is hidden for network paths, since the MFT reader
  only works on local NTFS volumes.
- In MFT mode, NTFS metadata files (`$MFT`, `$LogFile`, …) appear under the drive root, so the
  total matches the real disk usage more closely than the directory walk does.

## License

MIT, see [LICENSE](LICENSE).

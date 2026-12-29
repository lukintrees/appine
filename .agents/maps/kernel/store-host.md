# kernel/store-host Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/store-host.md` for the paired decision history.
>
> Verified: 2026-12-29 (Phase 1 research across import, export/validation, browse, and crate-root host wrappers; Phase 2 verification 7 confirmed, 2 partial patched)

## Responsibilities

Host-side operations against the persistent rootfs inode `Store` outside any running guest syscall path:

- **Cancellable rootfs import** (`vfs::import`): streams `.tar.gz` archives into a single `Store` transaction, preserving permissions (including setuid/setgid/sticky), ownership, mtimes, symlinks, hardlinks, device nodes/FIFOs, and filtered PAX `SCHILY.xattr.*` attributes while confining paths inside the store.
- **Write-free streaming backup export** (`vfs::export`): walks persistent `dentries` depth-first inside a read-only `Store::snapshot`, writing a deterministic PAX `.tar.gz` archive with runtime/cache pruning, hardlink deduplication, CoW-shared file materialization, prefetched xattr presence, mid-stream cancellation, and throttled progress callbacks.
- **Pre-activation backup validation** (`vfs::export`): inspects a stopped imported store inside a read-only `Store::snapshot` to classify distro (`Alpine` or `Debian`), check `/etc/passwd`, and verify an executable `aarch64` little-endian ELF64 `/bin/sh` across symlinks and `#!` interpreter hops.
- **Host store browse and home-confined mutations** (`vfs::browse`): exposes a persistent-store-only file/directory view for SAF/UI browsing, path encoding/decoding, text sniffing, substring search, document path generation tracking, and login-home-confined mutations emitting `Change` records for post-commit replay into running kernels.
- **Crate-root host wrappers** (`core/kernel/src/lib.rs`): exposes panic-contained (`bug::host_call`), transaction-scoped, short-lived `Store::open_short` wrappers (`import_rootfs*`, `export_rootfs`, `validate_backup_store`, `sync_store`, `with_store`, `{read,write}_file*`, `browse`, `browse_changing`) plus `/dev` node seeding on import.

## Key types

- `vfs::import::ImportReport` — Counters (`dirs`, `files`, `symlinks`, `hardlinks`, `nodes`) returned by import entry points.
- `vfs::import::CountingReader` — Private `Read` adapter checking `AtomicBool` cancellation (`ECANCELED`) and throttling compressed-byte progress callbacks to a minimum `256 KiB` (`PROGRESS_BYTES`) interval.
- `ExportReport` (re-exported from `vfs::export`) — Non-PAX `entries` written and total compressed `bytes` written.
- `BackupDistro` (re-exported from `vfs::export`) — `Alpine` or `Debian` detected during backup validation.
- `BackupValidationError` (re-exported from `vfs::export`) — `UnsupportedDistro`, `WrongArchitecture`, `InvalidArchive`, or `Io(Errno)`.
- `vfs::export::Exporter` — Holds `Store` snapshot handle, `tar::Builder<GzEncoder<CountingWriter<W>>>`, `hardlinks` first-path map (`HashMap<Ino, Vec<u8>>`), prefetched `xattr_inos: HashSet<Ino>`, `cancel`, `written_entries`, and `ProgressTracker`.
- `vfs::export::ProgressTracker` & `CancellableFileReader` — Throttles export callbacks (`50` entries or `256 KiB` compressed bytes) and streams regular file payloads up to `st.size` with per-read cancellation checks.
- `vfs::browse::Entry` — Host browse directory entry (`name: Vec<u8>`, symlink-followed `stat: Stat`).
- `vfs::browse::Change` — Post-commit host mutation record (`Created`, `Removed`, `Moved`, `Opened`, `Unshared`, `Written`) replayed via `machine::store_changed`.

## Public entry points

### Crate-root host wrappers

- `appine_kernel::import_rootfs` / `import_rootfs_reader` — Create a new `Store` (`Store::create`), import `.tar.gz` inside one `store.transaction`, and seed `/proc`, `/sys`, `/run`, and `/dev` via `vfs::dev::ensure_dev_nodes`.
- `appine_kernel::export_rootfs` — Open `Store::open_short` and run `vfs::export::export_tar_gz`.
- `appine_kernel::validate_backup_store` — Open `Store::open_short` and run `vfs::export::validate_imported_store`.
- `appine_kernel::sync_store` — Flush the store filesystem via `appine_hal::syncfs` (the only host wrapper not wrapped in `bug::host_call`).
- `appine_kernel::with_store` / `write_file_in` / `read_file_in` / `write_file` / `read_file` — Batch or single-shot persistent host config I/O (`write_file_committed` calls `vfs::write_file_owned` and `store.commit()`).
- `appine_kernel::browse` / `browse_changing` — Run read-only or mutating `vfs::browse` closures on `Store::open_short`; `browse_changing` drops `Store` to commit before calling `machine::store_changed`.
- Crate-root re-exports: `ExportReport`, `BackupDistro`, `BackupValidationError`.

### Import, export, and validation functions

- `vfs::import::import_tar_gz` / `import_tar_gz_cancellable` — Transaction-scoped `.tar.gz` store ingestion.
- `vfs::export::export_tar_gz` / `validate_imported_store` — Read-only `Store::snapshot` archive streaming and backup validation.

### Browse and path functions

- Reads: `browse::stat`, `browse::list`, `browse::open`, `browse::looks_like_text`, `browse::is_text`, `browse::search`.
- Paths and SAF generations: `browse::dir_path`, `browse::encode_path`, `browse::decode_path`, `browse::resolve`, `browse::document_generations`.
- Home-confined mutations: `browse::create`, `browse::import_file`, `browse::remove`, `browse::rename`, `browse::move_to`, `browse::open_write`, `browse::written`.

## Data flow / lifecycle

### Rootfs import

- `import_rootfs_in` calls `Store::create` first, then wraps `import_tar_gz_cancellable(..., BufReader::new(reader), ...)` and `vfs::dev::ensure_dev_nodes` in a single `store.transaction` (`Store::snapshot`, `Store::transaction`, and `Store::operation` check `self.writing.get()` so `ensure_dev_nodes` joins the active transaction). On failure or cancellation inside `import_rootfs_in`, imported entries/objects roll back while leaving the initialized `ROOT`-only store on disk so retrying in the same path returns `EEXIST`.
- `CountingReader` -> `GzDecoder` -> `tar::Archive` normalizes archive paths via `components()` (stripping leading `/`, empty parts, and `.`; rejecting `..` with `EINVAL`). Empty normalized paths update `ROOT` without incrementing `report.dirs`.
- Missing parent directories are created by `ensure_dir` (`0o755`, `0:0`, no symlink following). Regular files stream in `64 KiB` chunks with cancellation and `EINTR` retry; hardlinks resolve their target without following symlinks and record target inodes in `hardlinked_inos`.
- `filter_xattr` extracts PAX `SCHILY.xattr.*` attributes, rejecting names `> 255` B, NUL bytes, values `> 65536` B, and empty suffixes; keeps `security.*` (validating `security.capability` with `FileCaps::valid_xattr`), `trusted.*`, `user.*` on `S_IFREG | S_IFDIR`, valid extended `system.posix_acl_access` on non-symlinks, and valid `system.posix_acl_default` on `S_IFDIR`, silently dropping others.
- At archive EOF, `copy_cancellable` drains remaining gzip stream into `io::sink()` so `flate2` checks the gzip CRC32 and ISIZE trailer, refreshes `cache_object_stat` on `hardlinked_inos` (since `store.link` clears cached object stats and bumps `ctime_ns`), and applies deferred directory mtimes (`dir_times`) last.

### Streaming backup export

- `export_tar_gz` runs inside a single read-only `store.snapshot`, prefetching `store.xattr_inos()` (`SELECT DISTINCT ino FROM xattrs`) and `total_entries = store.dentry_count() + 1`, then emits `./` (`ROOT`) and walks `store.readdir` depth-first with `GzEncoder` level `3`.
- Skips `etc/appine/browser` (`S_IFREG`) and all `S_IFSOCK` nodes (advancing progress without counting `written_entries`). Emits `run/`, `dev/shm/`, `tmp/`, and `var/cache/apk/` directory headers without recursing; emits `var/cache/apt/archives/` followed only by `var/cache/apt/archives/partial/` (`S_IFDIR`, if present) without recursing; preserves `var/cache/appine/`.
- Non-directories with `nlink > 1` record the first path in `Exporter::hardlinks` and emit subsequent links as `EntryType::Link` with no payload or xattrs.
- Regular files open via `store.open_object_readonly` and stream via `CancellableFileReader` up to `st.size` (`UnexpectedEof` maps to `Errno::EIO`); CoW shared files materialize as ordinary regular files.
- Ustar headers fall back to PAX `XHeader` (`PaxHeaders.0/entry`) when `path`/`linkpath` exceeds `99` B or ASCII, `uid`/`gid > 0o777_7777`, `size`/`mtime > 0o7777_7777_7777`, or xattrs exist. Device major/minor uses ustar fields only (`> 0o777_7777` fails with `EIO`).

### Pre-activation backup validation

- Inside `store.snapshot`, checks `/etc/alpine-release` (`S_IFREG` -> `Alpine`, checked first) then `/etc/debian_version` (`S_IFREG` -> `Debian`, else `UnsupportedDistro`), requires `/etc/passwd` (`S_IFREG`), and resolves `/bin/sh` (`MAX_LINKS = 40`).
- `/bin/sh` must be `S_IFREG` with any executable bit (`0o111`); reads up to `256` bytes, follows up to `4` (`MAX_SHEBANG_DEPTH`) `#!` absolute interpreter hops, and requires `\x7fELF` little-endian ELF64 `EM_AARCH64` (`183`), distinguishing `InvalidArchive` from `WrongArchitecture`.

### Host browse, confinement, and live replay

- `walk_with` traverses `Store` from `ROOT` without honoring runtime mounts or guest permissions, following symlinks up to `MAX_LINKS = 40` (`ELOOP` on loops); `stat` and `list` expose only `S_IFDIR` and `S_IFREG`. `document_generations` fast-paths when `!store.has_retired_documents()` and otherwise collects the max `document_generation` across all traversed components (stopping with the max seen on `ENOENT | ENOTDIR | ELOOP`).
- Mutations confine `top` via `top_of`: allows `["root", ..]`, `["home", _, ..]`, or verified custom homes parsed from `/etc/passwd` (`uid >= 1000`, active shell), rejecting `/`, `/home`, and `18` protected top-level directories with `EACCES`.
- `import_file` uses two transactions so the SQLite write lock is released between staging detached temp creation and `fill(&file)` + `sync_all()`, then re-checks `top_of` (`ESTALE` if moved) and renames into place with `with_available_name` (`0..=100` numeric suffix fallback).
- `open_write` unshares `held` CoW objects (`open_provider_object`), drops `security.capability`, shoots down guest mappings if `truncate` (`truncate_host_object`), and pins `HOST_WRITERS` (`host_opened`); if post-tx truncate or pin fails after unshare, it records `Change::Unshared(ino)`. `written` unpins `HOST_WRITERS` first (`host_closed`), then emits `Change::Written`.
- `browse_changing` drops `Store` (flushing deferred commit and releasing lock) before calling `machine::store_changed`, which acquires BKL on live kernels matching the canonical store path, calls `shared.invalidate_ovl_stat()`, and runs `syscall::host_change`.

## Dependencies (inbound / outbound)

### Inbound

- `android/native` (`hosts/android/src/lib.rs`) — `guarded!` JNI bridges for import/export/validation, `STORE_SESSIONS` config I/O, and `Native_browse*` SAF operations (backing `android/documents`, `android/setup`, `android/settings`, `android/file-import`).
- `harness/cli` (`hosts/cli/src/main.rs` and `hosts/cli/tests/*.rs`) — `--import`, `--export`, `validate_backup_store`, and `browse_changing` integration tests.
- `core/kernel` tests — `vfs/store.rs` and `syscall/fast.rs` test callers.

### Outbound

- `kernel/store` — `Store::{create, open_short, transaction, snapshot, commit}` and inode/dentry/xattr/object/document-generation APIs.
- `kernel/vfs` — `vfs::dev::ensure_dev_nodes`, `vfs::{write_file_owned, read_file, open_config_file}`.
- `kernel/cred` — `FileCaps::valid_xattr`, `XATTR_NAME_CAPS`; `kernel/xattr` — `vfs::acl` validation/re-encoding.
- `kernel/bug` — `bug::host_call` (all wrappers except `sync_store`).
- `kernel/process`, `kernel/inotify`, `kernel/fileio` — `machine::{store_changed, truncate_host_object}`, `shared.invalidate_ovl_stat`, `inotify::host_change`.
- `hal` (`appine_hal::syncfs`), `kernel/signal` (`Errno`), `debug::log`, external `tar` and `flate2`.

## Invariants and gotchas

- **Panic containment and label reuse**: All crate-root wrappers except `sync_store` run inside `bug::host_call` (panics become `Errno::EIO` or `BackupValidationError::Io(EIO)` when `bug::contain()` is enabled). `write_file_in`, `read_file_in`, and `browse_changing` reuse `"write_file"`, `"read_file"`, and `"browse"` labels.
- **`Store::create` pre-transaction side effect**: A failed or cancelled `import_rootfs*` rolls back imported entries/objects inside `store.transaction` while leaving the initialized `ROOT`-only store created beforehand (retrying in the same path yields `EEXIST`).
- **`write_file_committed` non-atomic partial commits**: `store.commit()` runs unconditionally after `vfs::write_file_owned` even when `write_file_owned` returns `Err`, committing earlier `mkdir` parents or a newly created/truncated file before a later failure. `read_file` / `read_file_in` return `ENOENT`, `ENOTDIR`, `EINVAL`, or `ENAMETOOLONG` without following symlinks.
- **`browse_changing` error vs panic replay**: Returning `Err` from the closure commits pending SQLite writes on drop and still replays all already-pushed `Change`s; panicking commits pending SQLite writes on unwind and skips `machine::store_changed`.
- **`CountingReader` throttling & export progress totals**: `CountingReader` throttles compressed-byte callbacks to at least `256 KiB` between invocations (plus EOF `finish_progress`); export's `total_entries = dentry_count() + 1` includes pruned subtrees, snapping `(total, total, final_bytes)` on completion while `ExportReport::entries` counts only non-PAX written entries.
- **`browse` edge semantics**: `stat`/`open` propagate `ELOOP` on symlink loops; `search` does not reject non-directory `dir` with `ENOTDIR` (`Store::readdir` returns empty) and checks `limit` after pushing (`limit == 0` yields up to 1 match); `move_to` to the same directory fails with `EEXIST` (unlike `rename` with equal name, which no-ops); `dir_path` bounds paths at `comps.len() > 4096`; forgetting `written` after `open_write` leaks the `HOST_WRITERS` pin until process exit.
- **Byte-for-byte path encoding contract**: `browse::{encode_path, decode_path}` must stay identical to `Documents.kt` (`documentId`/`percentDecode`) in `android/documents`.
- **Import stat cache ordering**: Regular-file `set_times_open` and `cache_object_stat` run after `apply_xattrs`, and hardlink targets refresh `cache_object_stat` at archive EOF because `set_xattr` and `link` mutate timestamps / clear cached stats.

## Open questions

None.

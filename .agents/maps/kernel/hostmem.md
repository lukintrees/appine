# kernel/hostmem Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/hostmem.md` for the paired decision history (pre-split decisions are D2, D3, D12, D14, D15, D17, D30, D45, D47 and the host-backing parts of D4, D18, D20, D27, D33, D38 in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-12-29 (full source-verified refresh; 14 adversarial claims checked: 12 confirmed, 2 partial patched, 0 refuted; 1 confirmed bug)

## Responsibilities

Owns host virtual memory backing every guest VMA inside the single app host process (`core/kernel/src/mm.rs` `Host backing` section and `Mm::mmap_gpu` retention contract):

- `HostRegion` lifetime across anonymous, pooled/dedicated/segment `memfd`, file, `PROT_NONE` reserved (`RESERVED_HOST`), foreign `[vvar]`, and coherent GPU/DMA-BUF/audio (`gpu::Mapping`) mappings, plus `[used_start, used_end)` hull, `memfd_written`, and `io_write_pins` guards;
- kernel-wide read-only private file sharing (`FileMaps`), file content trust (`content_version`, `WRITABLY_SHARED`, fast-unlink handshake), Direct-Arena private-file `memfd` materialization and revert (`make_private_file_memfd`, `reback_private_file_memfds`), and `SharedMemory::new_with_arena`;
- commit estimation (`OVERCOMMIT_MEMORY`, `Vma::{accounted, noreserve}`, `Mm::commit_too_big`, `ram_and_swap` checks) and 16 KiB host-page alignment;
- recycling and fork pools (`recycled`, `spare`, `Carved`, `ForkFileView`), BKL-deferred teardown (`Unmapped`, `DeferState`, `UNMAPPING`, `UNMAPPED_FILLS`), and host-page discard, hole-punch, and `copy_nonzero_pages` primitives.

Outside: VMA lifecycle, syscalls, fault policy, `[vvar]` / `Fill` semantics, and Direct Arena pool/mirroring internals (`kernel/mm`); fork CoW lending (`kernel/cow`); soft page tables and shootdowns (`kernel/mmu`, `engine/mmu`); resident accounting and OOM (`kernel/oom`); BKL hooks (`kernel/process`); DBT disk-cache persistence (`kernel/dbt-cache`); SysV IPC tables (`kernel/ipc`); host OS wrappers (`hal`); Vulkan/DMA-BUF/ALSA mappings (`kernel/files`, `android/gpu`, `android/native`).

## Key types

- `HostRegion` — `Arc`-shared owner of one host VA range (`base: NonNull<u8>`, `len: usize`) carrying `return_to: Option<Weak<ForkFileView>>`, `anonymous: Option<bool>` (`Some(reserve)` for private anonymous, `None` otherwise), atomic `[used_start, used_end)` exposed byte hull (active for `anonymous.is_some() || is_memfd()`), `io_write_pins: AtomicU32`, `memfd_written: AtomicBool`, `reserved: bool`, `foreign: bool`, `gpu: Option<Arc<dyn crate::gpu::Mapping>>`, and `arena_backing: Option<ArenaBacking>` (`fd: Arc<OwnedFd>`, `base_offset`, `shared`, `is_memfd`, `owner: Option<MemfdBackingOwner>` with `Slab(MemfdSlabLease)` or `Seg(SegMemfdLease)`).
- `RESERVED_HOST` — sentinel host base (`0x00f0_0000_0000_0000`, bit 55 set in host kernel half) for `HostRegion::reserved()`; never dereferenced.
- `SegMemfd` / `SegMemfdLease` (`core/kernel/src/direct_arena.rs`) — `128 MiB` sparse anonymous `memfd` per `(Mm, high-VA segment)` (`Mm::seg_memfds`) with `occupied: Mutex<BTreeMap<usize, usize>>` guarding 1:1 guest-offset leases under process-wide `ACTIVE_SEG_MEMFDS` (`SEG_MEMFD_MAX_39BIT = 256` / `SEG_MEMFD_MAX_48BIT = 1024`).
- `PinnedIo` / `PinnedSpan` — retains `Arc<HostRegion>` and increments/decrements `io_write_pins` when `write_pin == true`.
- `SharedMemory` — cloneable wrapper around page-rounded `Arc<HostRegion>` backing SysV shm (`ShmSeg::mem`); `new_with_arena(len, direct_arena)` allocates `memfd` on 4 KiB hosts when Direct Arena applies, else `Mm::new_anonymous(len, true)`.
- `FileMaps` / `FileMap` — kernel-wide LRU cache (`Arc<Mutex<Vec<FileMap>>>`, `MAX = 128`) of `PROT_READ | MAP_PRIVATE` file mappings keyed by `[dev, ino, offset, len, ctime, size]` (or `BundledLibc` snapshot key with `ctime = 0`).
- `ForkFileView` — per-parent-VMA single-slot pool (`idle: Mutex<Option<Arc<HostRegion>>>`) retaining small (`<= FORK_FILE_VIEW_MAX`, 64 KiB) `PrivateFile` child views.
- `content::WRITABLY_SHARED` / `content::FastUnlinkGuard` — process-wide `Mutex<Option<HashSet<(u64, u64)>>>` of linked `(dev, ino)` pairs mapped writable `MAP_SHARED`, synchronized via `SeqCst` atomics `TRACKED` and `FAST_UNLINKS`.
- `OVERCOMMIT_MEMORY` / `Vma::accounted` / `Vma::noreserve` — process-global `AtomicU8` (`0..=2`, default `0`) and per-VMA commit flags (`ac`/`nr` in `smaps`).
- `recycled::Cache` / `spare::Spares` / `Carved` — `recycled` caches `(len, reserve)` private anonymous regions up to `MAX_BYTES = 256 MiB`, `MAX_EACH = 32`, `MAX_DISCARD = 2 MiB`; `spare` (`NEED_REFILL`) caches `PER_LEN = 2` `MAP_NORESERVE` pieces across `LENS = 8` sizes; `Carved` maps forked child VMA starts (`<= FORK_PIECE_MAX`, 1 MiB) into one `spare::anonymous` region.
- `Unmapped` / `DeferState` / `UNMAPPING` / `UNMAPPED_FILLS` — thread-local `DEFERRING` (`Off` | `Empty` | `Pending`) batching `disk_cache`, `regions`, `anonymous`, `memfd_extents`, `file_views`, `mmus`, and `audio_streams` into `UNMAPPED` under BKL; `UNMAPPING: AtomicUsize` tracks pending host-memory bytes; `UNMAPPED_FILLS: AtomicUsize` counts queued FUSE writebacks (`Mm::unmapped_fills`).

## Public entry points

- BKL hooks (`kernel/process`): `defer_unmaps`, `release_unmapped`, `spare::refill`.
- Address-space file cache (`kernel/boot`, `kernel/exec`, `kernel/process`): `Mm::share_files`, `FileMaps::clear`.
- SysV shm (`kernel/ipc`): `SharedMemory::new_with_arena`, `SharedMemory::len` (`SharedMemory::new` is `#[cfg(test)]`).
- File trust, FUSE writeback, audio teardown & OOM (`kernel/mm`, `kernel/store`, `kernel/files`, `kernel/oom`): `content_version`, `try_enter_fast_unlink`, `forget_writably_shared`, `defer_audio_close`, `UNMAPPING`, `has_unmapped_fills`, `Mm::{has_unmapped_fills, take_unmapped_fills}`.
- Internal `mm` / `cow` / `gpu` primitives: `HostRegion::{anonymous, memfd_alloc, file, reserved, has_io_write_pins, is_memfd, is_slab_memfd, is_memfd_written, mark_memfd_written, memfd_backing_at, touched_pages, note_used, used_range}`, `Mm::{private_anonymous_for_mm_at, new_anonymous_for_mm_at, new_anonymous_for_mm, new_anonymous_reserved_for_mm, new_anonymous_with_for_mm, alloc_seg_memfd_at, new_anonymous, new_anonymous_with, make_private_file_memfd, reback_private_file_memfds, back_reserved, unshare, commit_too_big, carve, map_vvar, mmap_gpu, persist_after_unlock}`, `spare::{anonymous, anonymous_reserved}`, `recycled::{take, put}`, `return_fork_file_view`, `populate_write_host`, `discard_whole_host_pages`, `discard_file_host`, `discard_host`, `discard_region_host`, `remove_host`, `copy_nonzero_pages`.

## Data flow / lifecycle

### `HostRegion` allocation and drop across VMA kinds

- Soft-MMU (`!direct_arena_eligible`) anonymous VMAs and fallback SysV `SharedMemory` allocate private anonymous host regions (`recycled::take` -> `appine_hal::map_anonymous`). Direct-Arena-eligible anonymous allocations (`new_anonymous_with_for_mm`) enforce `len <= ram_and_swap()` when `reserve && OVERCOMMIT_MEMORY != 1`, then try `Mm::alloc_seg_memfd_at(start, host_len)` (when `arena_prefers_seg_memfd`: `start >= win0_end`, outside high-vDSO zone, within one `128 MiB` segment, and `arena_sparse_high_va` or outside Window-0 elastic cap), else `direct_arena::alloc_memfd_region_pooled(host_len)` (`MEMFD_SLAB_POOL` `16 MiB` chunks up to `SLAB_MAX_ALLOC = 2 MiB` and `64`/`128` chunks, or dedicated `memfd` mapped `PROT_READ | PROT_WRITE | MAP_SHARED`, never `PROT_EXEC`), else fallback to `Mm::new_anonymous_with`.
- `Mm::map` routes private `PROT_NONE` (non-`MAP_GROWSDOWN`) to `HostRegion::reserved()` (`RESERVED_HOST`, `len = 0`), materializing via `back_reserved` (`new_anonymous_for_mm_at`) on `mprotect` (`mmu_prot != 0`) or `write_kernel`.
- Normal allocations start with `used_start..used_end = 0..len`; oversized stack/heap reservations (`new_anonymous_reserved_for_mm`, `spare::anonymous_reserved`) start empty (`len..0`) and widen monotonically via `HostRegion::note_used` (`insert_vma`, `place_moved_vma`, `grow_tail`, `extend_down`, `grow_heap`, `grow_in_place`).
- `Mm::map_vvar` creates `foreign: true` (`Backing::Shared`, `prot::READ`, `may_write = false`, `may_exec = false`). `Mm::mmap_gpu` validates non-zero guest-page-rounded `len <= mapping.size()`, `check_mmap_prot(prot)`, and 4 KiB (`PAGE_SIZE`) alignment of `mapping.base()`, wraps `Arc<dyn gpu::Mapping>` (`AndroidMapping`, `dmabuf::Window`, or `audio::SharedRing`) with `gpu: Some(mapping)` (`Backing::Shared`, `may_write = true`, `deny_exec`), relying on `advise_ranges`, `next_msync`, `remove`, `discard_range`, `check_lru`, `populate_step`, `prefill_file_ptes`, `pin_io`, and `mremap` skipping/rejecting `gpu.is_some()`.
- `Mm::pin_io(..., write: true)` settles CoW (`cow_settle`), ensures anon PTEs or calls `prepare_memfd_private_write`, and increments `io_write_pins` (`PinnedIo`); while `has_io_write_pins()` is true, fork CoW sharing/lending, `discard_unlent_in`, `rollback_materialize`, `reclaim_droppable`, `try_retain_munmap_slab`, and `vma_anon_memfd_promotable` / `try_promote_vma_for_arena` skip the region.
- On `Mm::munmap`, exclusively owned small (`<= 256 KiB`) slab-memfd private anonymous VMAs without `io_write_pins` can be retained in `direct_arena.retained` via `try_retain_munmap_slab`. Otherwise, dropping the last `Arc<HostRegion>` in `HostRegion::drop`:
  1. `reserved || foreign || gpu.is_some()` -> early return (`gpu` drops `Arc<dyn gpu::Mapping>` inline with no `UNMAPPED` deferral or `UNMAPPING` update).
  2. `arena_backing.owner` (`Slab` or `Seg`) -> `Unmapped::memfd_extents` (`UNMAPPING += owner.len()`) or inline `owner.release(used_start, used_end)`.
  3. `anonymous == Some(reserve)` -> `Unmapped::anonymous` (`UNMAPPING += len`) or inline `recycled::put`.
  4. `return_to` upgrades -> `Unmapped::file_views` (`UNMAPPING += len`) or inline `return_fork_file_view`.
  5. Fallback (plain `file` or dedicated `memfd`) -> `Unmapped::regions` (`UNMAPPING += len`) or inline `appine_hal::unmap`.

### `FileMaps`, content trust, private-file `memfd`, and `SharedMemory`

- `Kernel::file_maps` attaches via `Mm::share_files` (`Machine::run`, `exec`), while `Mm::fork` clones `self.files`. `FileMaps::clear` drops cached handles on `Machine::trim_memory` without affecting live VMAs.
- In `Mm::map_with_canonical_key`, non-`Fill`, non-tmpfs `PrivateFile` mappings compute `content::disk_version` and `content::outside_racy_window` (`ctime + 2s <= now_ns`). Read-only (`!shared && prot & WRITE == 0`) trusted maps (or `EXEC` matching `BundledLibc`) query `FileMaps::get`; on a cache miss with a trusted key, it maps `BundledLibc` (when `prot & EXEC != 0`) or reopens `/proc/self/fd/{fd}` (closing the fd right after `map_file_read_only` so cached views never pin store `flock`s) and inserts into `FileMaps` (`MAX = 128`, min-`used` `swap_remove` eviction), setting `v.cow = true` (falling back to uncached `appine_hal::map_file` only when no trusted key exists or `/proc/self/fd/{fd}` fails). `Mm::fork` also shares RO `PrivateFile` (`!tmpfs && !io_write_pins`) with `v.cow = true`.
- `content::disk_version` rejects `st_nlink == 0` and `(dev, ino)` in `WRITABLY_SHARED`. Inserting a non-`Fill` writable-fd `MAP_SHARED` VMA with `st_nlink > 0` calls `content::writably_shared(fd, dev, ino)` (acquires `WRITABLY_SHARED`, increments `TRACKED`, waits for `FAST_UNLINKS == 0`, rechecks `fstat(fd).st_nlink > 0`, inserts `(dev, ino)`). `vfs::store::remove_object` fast-unlinks via `try_enter_fast_unlink()` when `TRACKED == 0`, else pins `O_PATH | O_NOFOLLOW` across `unlink_at` + `forget_writably_shared(dev, ino)`. Existing VMAs shrink on `Mm::file_truncated`.
- **Direct-Arena `PrivateFile` `memfd` & `memfd_written`**: Writable `Mm::map_with_canonical_key` (`allow_private_memfd && !cached && !is_memfd()`, gated by `private_file_memfd_eligible`: `direct_arena_eligible && PrivateFile && !fill && !tmpfs && len <= 64 MiB`, where `syscall::mem` sets `allow_private_memfd = false` if fd is writable or `open_for_write`) and `Mm::unshare` (preserving `initial_written = vma_has_private_writes(v)`) allocate pooled/dedicated `memfd` via `make_private_file_memfd` (`copy_nonzero_pages`), keeping `memfd_written = false` (and `prefill_prot` RO) until the first write calls `mark_memfd_written()`. Before writable open or path truncation, `reback_private_file_memfds` reverts matching `PrivateFile` `memfd` VMAs back to `HostRegion::file`, preserving divergent 4 KiB pages when `v.written || v.region.is_memfd_written()` and setting `v.no_memfd_promote = true`.
- **SysV `SharedMemory`**: `SharedMemory::new_with_arena(len, direct_arena)` allocates `memfd` via `alloc_memfd_region_pooled` when `direct_arena && direct_arena::host_page_eligible()`, else `Mm::new_anonymous(len, true)`.

### Commit accounting, pools, and 16 KiB host alignment

- `noreserve = droppable || (flags & MAP_NORESERVE != 0)`. `Vma::accounted` starts `(backing != Shared) && (prot & WRITE != 0) && !noreserve` and is sticky on writable `mprotect`. `Mm::fork` enforces `commit_too_big(ram_and_swap())` unless `OVERCOMMIT_MEMORY == 1` (`2` acts like `0`), and `new_anonymous_with_for_mm` checks `len > ram_and_swap()` for `reserve && OVERCOMMIT_MEMORY != 1`.
- `Mm::carve` packs eligible `<= 1 MiB` child anonymous VMAs into one host-page-aligned `spare::anonymous(total)` (`reserve = false`, `full = true`); fork heaps/stacks use `spare::anonymous_reserved`. `spare` keeps `PER_LEN = 2` pieces across `LENS = 8` sizes and refills off-BKL via `spare::refill()`. `ForkFileView` caches one released child view (`<= 64 KiB`, discarded via `appine_hal::discard`).
- `recycled::put` rounds `[used_start, used_end)` outward to host pages and caches `(len, reserve)` up to `256 MiB` total / `32` per key only when aligned `host_discard_len < 2 MiB` (`MAX_DISCARD`).
- On `> 4 KiB` host pages, `FilePages::page_size()` uses host `page_size()` for ordinary private files (and guest `PAGE_SIZE` for tmpfs); `discard_whole_host_pages`, `discard_file_host`, `discard_host`, `discard_region_host`, and `remove_host` operate on inward host pages and zero (or re-read FUSE `Fill::host`) partial edges. `copy_nonzero_pages` scans 4 KiB pages with `align_to::<u64>()` (`touched = None` at all current callers).

### BKL-deferred teardown (`Unmapped`) and `UNMAPPED_FILLS`

- `Bkl::new` sets `DEFERRING = Empty`. Any `with_deferred` switches `Empty -> Pending` and lazily creates `UNMAPPED` (outside BKL, `with_deferred` returns `false` and actions run inline). While `UNMAPPING != 0`, `oom::check` suppresses `memory.high` notifications and `memory.max` kills.
- `Bkl::drop` runs `release_unmapped()` (atomically switching `DEFERRING` to `Off` first so drain never re-defers) in fixed order: (1) drop `mmus`; (2) `memfd_extents` (`owner.release`, hole-punching `[used_start, used_end)` before returning slab/seg slot) `-= UNMAPPING`; (3) `anonymous` (`recycled::put`) `-= UNMAPPING`; (4) `file_views` (`return_fork_file_view`) `-= UNMAPPING` (rejections move to `regions`); (5) sorted coalesced `regions` (`appine_hal::unmap`) `-= UNMAPPING`; (6) `audio_streams` (`AudioStream::close()`); (7) `disk_cache` (`DbtDiskCache::flush_pending()`). Then `spare::refill()` runs off-BKL.
- `Mm::munmap` queues writable shared FUSE `Fill` spans into `Mm::unmapped_fills` (`UNMAPPED_FILLS += 1`), flushed by `post_syscall_sweeps` -> `fuse::sweep` (`Mm::drop` decrements `UNMAPPED_FILLS` without flushing).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/mm`: allocates/drops `HostRegion` (`reserved`, `anonymous`, `file`, `foreign`, `Mm::mmap_gpu`), queries/inserts `FileMaps`, tracks `WRITABLY_SHARED`, calls `note_used`, `populate_write_host`, `discard_*`, `remove_host`, pins `graveyard` and unlocked spans (`PinnedIo`, `AdviseRange`, `MsyncHost`).
- `kernel/cow`: clones `files`, calls `spare`, `Carved`, `ForkFileView`, `Mm::new_anonymous`, `copy_nonzero_pages`, `discard_region_host`, and checks `has_io_write_pins()`.
- `kernel/process` / `kernel/boot` / `kernel/exec`: `Bkl::{new, drop}` (`defer_unmaps`, `release_unmapped`, `spare::refill`); `Machine::run` / `exec` (`Mm::share_files`, `ExeCache` `content_version`, `BundledLibc`); `Machine::trim_memory` (`FileMaps::clear`).
- `kernel/oom`: `oom::check` reads `UNMAPPING`; `Mm::{release, reclaim_droppable}` call `discard_region_host` / `discard_whole_host_pages` and check `has_io_write_pins()`.
- `kernel/mmu`: `Mm::drop` defers `Mmu` into `Unmapped::mmus`; `persist_after_unlock` queues `disk_cache`.
- `kernel/ipc` / `kernel/store` / `kernel/fileio` / `kernel/files` / `android/gpu` / `android/native` / `kernel/sysctl` / `kernel/procfs`: `SharedMemory::new_with_arena`; `try_enter_fast_unlink` / `forget_writably_shared`; `reback_private_file_memfds` / `Mm::file_truncated`; `gpu::Mapping` (`AndroidMapping`, `dmabuf::Window`, `SharedRing`) and `defer_audio_close`; `OVERCOMMIT_MEMORY` and `smaps` `ac`/`nr`.

### Outbound

- `hal`: `map_anonymous`, `memfd`, `map_memfd`, `punch_hole`, `map_file`, `map_file_read_only`, `unmap`, `discard`, `remove`, `fstat`, `page_size`, `ram_and_swap`, `private_pages` (plus `std::fs::File::open` on `/proc/self/fd/{fd}`).
- `kernel/mm` (`direct_arena`): `MemfdAlloc`, `MemfdBackingOwner`, `SegMemfd`, `SegMemfdLease`, `alloc_memfd_region_pooled`, `host_page_eligible`, `WRITABLE_FILE_MEMFD_MAX`, `ArenaLease::{retain_slab, peek_retained_exact}`.
- `kernel/files`: `gpu::Mapping`, `audio::AudioStream::close`.
- `engine/mmu` & `kernel/dbt-cache`: `Mmu` drop and `DbtDiskCache::flush_pending` in `release_unmapped`.

## Invariants and gotchas

- **`RESERVED_HOST` sentinel**: `0x00f0_0000_0000_0000` must never be dereferenced; `HostRegion::drop` and `Mm::munmap` skip it.
- **`memfd` discard requires hole-punching**: `memfd` regions map `MAP_SHARED` so `MADV_DONTNEED` does not zero/free pages; `discard_region_host` and `MemfdBackingOwner::release` must use `punch_hole` / `remove` (with sub-host-page zeroing).
- **`SegMemfd::occupied` order**: `release_seg_memfd_lease` removes an extent only *after* `reclaim_memfd_extent` finishes, so overlapping claims safely fall back to `MEMFD_SLAB_POOL`.
- **`recycled` `MAX_DISCARD` PMD guard**: Regions with aligned used span `>= 2 MiB` are unmapped rather than cached to prevent arm64 Linux 6.18–7.x full-PMD `MADV_DONTNEED` minor-fault livelocks.
- **`FileMaps` concurrency & trust**: `FileMaps::get` and `insert` release the mutex between lookup and insertion, so concurrent unlocked `execve`s can insert duplicate entries up to `MAX = 128`; `WRITABLY_SHARED` entries persist until store object unlink (`forget_writably_shared`), even if the writable `MAP_SHARED` VMA is unmapped.
- **`reback_private_file_memfds` `try_borrow_mut`**: skips any `Mm` currently mutably borrowed under BKL assumptions.
- **`Unmapped::disk_cache` single-slot**: stores `Option<Arc<DbtDiskCache>>`, assuming at most one disk cache flushes per BKL hold.
- **`UNMAPPED_FILLS` vs `UNMAPPING`**: `UNMAPPED_FILLS` is a FUSE writeback counter cleared on `Mm::drop` without flushing; `defer_audio_close` does not change `UNMAPPING`.

## Confirmed bugs / technical debt

- `HostRegion::gpu` mappings (`v.region.gpu.is_some()`, including `AndroidMapping`, `Backing`, `dmabuf::Window`, and `audio::SharedRing`) are not filtered out in `resident_in`, `resident_split`, `rss_plan`, `exact_swap_pages`, `dump_regions`, or `Mm::pagemap` (`resident_in`/`resident_split`/`rss_plan`/`exact_swap_pages` filter `v.foreign()` and `v.reserved()`, `dump_regions` filters only `v.dontdump || v.foreign()` without checking `v.reserved()`, and `pagemap` filters only `v.reserved()`), distorting guest RSS/pagemap/coredump outputs (e.g., via `shmem_like` in `resident_split`, `exact_swap_pages`, and `dump_regions`).

## Open questions

- Whether `SharedRing::drop` calling `appine_hal::unmap` synchronously under the BKL (when `HostRegion::drop` skips `Unmapped` due to `self.gpu.is_some()`) is intentional for small audio ring buffers or an unintended deferral gap.

## To verify

- Whether the host Linux kernel commit-accounts read-write `MAP_PRIVATE` file mappings (`appine_hal::map_file`) that miss `FileMaps`: depends on host kernel policy (`security_vm_enough_memory_mm`), not repository code.
- Real 16 KiB-page hardware coverage for `Mm::mmap_gpu` coherent renderer mappings and 16 KiB partial-page discard/re-read paths.

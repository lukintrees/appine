# Host backing and deferred release (kernel/hostmem) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/hostmem"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on kernel/hostmem made before it was split from kernel/mm keep their `kernel/mm` tags and live in `.agents/decisions/kernel/mm.md`: D2, D3, D12, D14, D15, D17, D30, D45, D47 and the host-backing parts of D4, D18, D20, D27, D33 and D38.

## Active

### D1: Host memory backing, caches and deferred unmapping have a dedicated module

- **What**: kernel/hostmem owns the `Host backing` section of `core/kernel/src/mm.rs` (`RESERVED_HOST`, `HostRegion`, `SharedMemory`, `FileMaps`, `FileMap`, `content_version`, `content`/`WRITABLY_SHARED`, `Carved`, `spare`, `Unmapped`/`UNMAPPED`/`UNMAPPING`, `defer_unmaps`, `release_unmapped`, `recycled`, `discard_host`, `discard_file_host`, `remove_host`, `copy_nonzero_pages`) plus `Mm::mmap_gpu`'s host-mapping retention contract, independently source-verified in `.agents/maps/kernel/hostmem.md`.
- **Why**: Host-memory ownership, `FileMaps` sharing, anonymous recycling, fork spare pools and BKL-deferred unmapping (~590 lines in `mm.rs`) needed a dedicated map.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/mm.md`, and fork's spare pool lives alongside recycling and deferred unmapping rather than in `kernel/cow`.
- **Watch out**: Changes to VMA allocation, `MADV_DONTNEED`/`MADV_REMOVE`, BKL deferral, OOM `UNMAPPING` checks or GPU backing retention require reading `kernel/hostmem` alongside `kernel/mm`, `kernel/cow`, `kernel/process` or `kernel/oom`, and two external/hardware `To verify` residuals from `5980ca1d` (host Linux commit accounting and real 16 KiB-page hardware coverage) remain outside source-only verification.
- **Source**: 610d623f, 5980ca1d

### D2: Anonymous recycling discards only exposed sub-PMD ranges and unmaps at 2 MiB

- **What**: `HostRegion` tracks an atomic `[used_start, used_end)` hull (empty on `new_anonymous_reserved` and `spare::anonymous_reserved`, widened via `note_used` on `insert`, `place_vma`, `extend_down` and `grow_heap`), so `recycled::put` discards only the host-page-aligned used slice and unmaps regions whose aligned discard reaches `MAX_DISCARD` (2 MiB). Report whole host pages actually discarded so callers can preserve the remaining edge bytes.
- **Why**: Full-region `MADV_DONTNEED` across recycled 8 MiB stacks spanned four 2 MiB arm64 PMDs and triggered a 3.6–3.7M `minflt/s` host page-fault livelock on Linux 6.18–7.x arm64 CI runners upon stack reuse.
- **Tradeoffs**: Regions that actually expose `>= 2 MiB` fall back to `munmap` instead of recycling, and anonymous VMA insertions or in-place growths perform two relaxed atomic updates.
- **Watch out**: Any new path allocating reserved anonymous regions or growing one in place without calling `note_used` risks leaving stale data across reuse, and guest `madvise(MADV_DONTNEED) >= 2 MiB` through `discard_file_host` remains unchunked.
- **Source**: 23e3b01e, bb31dbda

### D3: Writable shared mappings invalidate trusted file versions by live inode

- **What**: Register writable sharing after VMA insertion, check link count while holding the content lock, and forget the identity on object removal.
- **Why**: An inode number can be reused and an unlinked file lacks a trusted stable version.
- **Tradeoffs**: A linked file stays tracked until deletion.
- **Watch out**: Pin and recheck the inode across concurrent unlink and registration.
- **Source**: 9163f493, 4768d932, 9951951a

### D4: Deferred `ForkFileView` returns and a `SeqCst` fast-unlink handshake guard `WRITABLY_SHARED`

- **What**: Route released `ForkFileView` regions through `HostRegion::return_to` and `Unmapped::file_views` for off-BKL discard, and guard unpinned `remove_object` unlinks with `TRACKED`/`FAST_UNLINKS` `SeqCst` atomics (`try_enter_fast_unlink`/`FastUnlinkGuard`) while `writably_shared()` increments `TRACKED` and drains `FAST_UNLINKS` before `fstat(fd)`.
- **Why**: Synchronous `ForkFileView` discards under the BKL would stall forks, and unconditional `openat(O_PATH)`, `fstat`, and `WRITABLY_SHARED` locking slowed every reaped file even when no writable shared mappings existed.
- **Tradeoffs**: Adds a lightweight `SeqCst` atomic handshake to writable shared file registration and object reaping.
- **Watch out**: Moving the `TRACKED` increment after `fstat(fd)` or removing the `FAST_UNLINKS` drain in `writably_shared()` would let an unpinned unlink race with host inode reuse.
- **Source**: b38371ff

### D5: Guest reclaim controls when droppable host pages are discarded

- **What**: Back guest `MAP_DROPPABLE` mappings with private anonymous `MAP_NORESERVE` memory and call `discard_host` from `Mm::reclaim_droppable` on every supported host.
- **Why**: Explicit discard keeps recycled regions interchangeable and lets the guest kernel revoke translations and page watches before the bytes disappear.
- **Tradeoffs**: Host-only pressure below Appine's memory limit does not independently discard these pages.
- **Watch out**: Discard whole host pages and zero only the requested bytes on partial pages, an edge case checked by inspection on the 16 KiB path.
- **Source**: 6ee31f08

### D6: BKL-exit hostmem hooks skip zero-work `UNMAPPING` updates, idle spare refills, and eager TLS `Unmapped`

- **What**: Guard `UNMAPPING.fetch_sub` with `reused != 0`, gate `spare::refill()` with `spare::NEED_REFILL` while deferring evicted stale-length unmaps out of `SPARES` and the BKL, and replace eager TLS `Option<Unmapped>` with `DEFERRING: Cell<DeferState>` (`Off`/`Empty`/`Pending`) initialized lazily through `with_deferred()`.
- **Why**: Every `Bkl::drop` previously executed a global `UNMAPPING.fetch_sub(0, Release)` atomic RMW, locked `SPARES` to scan up to 128 slots, and constructed and dropped a ~120 B TLS `Option<Unmapped>` even when nothing was unmapped.
- **Tradeoffs**: Replaces `Option<Unmapped>` with a three-state TLS `DeferState` (`Off`/`Empty`/`Pending`).
- **Watch out**: Panic unwinds and nested releases must always reset `DEFERRING` to `Off` via `release_unmapped`.
- **Source**: 0dbe5b03

### D7: Audio stream teardown defers off-BKL in `Unmapped::audio_streams` and `SharedRing` reuses `Mm::mmap_gpu`

- **What**: Queue dropped `AudioStream` closures via `mm::defer_audio_close` into `Unmapped::audio_streams` for synchronous off-BKL execution at the end of `release_unmapped` after host memory unmaps, and implement `gpu::Mapping` on PCM `SharedRing` to reuse `Mm::mmap_gpu` VMA retention across `fork`, `close`, and `HW_FREE`.
- **Why**: `AlsaPcmFile::drop` can run under the BKL during `close`, `exec`, or `SIGKILL`, where closing an AAudio stream over Binder IPC would risk tripping the 2 s BKL watchdog, and PCM ring mappings need the same lifetime guarantees as GPU mappings.
- **Tradeoffs**: Extends `release_unmapped` to run deferred stream closures synchronously immediately after BKL unlock.
- **Watch out**: A stalled `audioserver` during stream close still blocks the exiting guest's host thread after BKL release, although other guest threads continue running.
- **Source**: becaa503

### D8: Direct Arena selection follows `Tier::DirectArena` and `host_page_eligible()` without runtime toggle overrides

- **What**: Remove `parse_toggle`, `android_prop_toggle`, `host_env_toggle`, `enabled_for_envp`, and `enabled_global` from `direct_arena.rs`, expose `host_page_eligible()` and `is_supported()`, and add `SharedMemory::new_with_arena(len, direct_arena)` driven solely by the kernel's `Tier`.
- **Why**: Probing `debug.appine.direct_arena` via `__system_property_get` triggered SELinux denial log noise on unrooted Android devices, and process-global `APPINE_DIRECT_ARENA` toggles conflicted with per-kernel `Tier` selection.
- **Tradeoffs**: Per-process zero-restart `APPINE_DIRECT_ARENA=0|1` toggling inside one guest session is removed in favor of switching kernels between `--tier 1` and `--tier 2`.
- **Watch out**: SysV shared memory created under Tier 1 lacks `memfd` backing and cannot be mirrored if a kernel ever changed tiers mid-flight, which is prevented because `Tier` stays fixed per `Kernel`.
- **Source**: 2ef5f4ed

### D9: Pooled memfd slab allocation factors `MemfdSlabPool::alloc_existing` and `alloc_dedicated_memfd`

- **What**: Extract `MemfdSlabPool::alloc_existing` and `alloc_dedicated_memfd` in `direct_arena.rs` to deduplicate `alloc_memfd_region_pooled` chunk scans and fallback unmaps, standardize imported `NonNull` usage, and import `MemfdAlloc` and `MemfdSlabLease` in `mm.rs`.
- **Why**: `alloc_memfd_region_pooled` previously duplicated slab-pool chunk-scan lookup and race-fallback unmap cleanup loops inline.
- **Tradeoffs**: Adds two internal slab-pool helper functions in `direct_arena.rs` with no behavior change.
- **Watch out**: Preserve the slab pool locking order and race-fallback unmap cleanup if `alloc_existing` or `alloc_dedicated_memfd` is refactored further.
- **Source**: 850529e1

### D10: `MEMFD_SLAB_POOL` chunk caps scale by host VA width (`64` on 39-bit, `128` on 48-bit)

- **What**: `MEMFD_SLAB_POOL` replaces its fixed 16-chunk cap with `SLAB_MAX_CHUNKS_39BIT = 64` (`1 GiB` lazy VA) on 39-bit hosts and `SLAB_MAX_CHUNKS_48BIT = 128` (`2 GiB` lazy VA) on 48-bit hosts while retaining `SLAB_MAX_IDLE_CHUNKS = 2` (`32 MiB`) when idle.
- **Why**: Backing Layer 2 high-VA anonymous VMAs with `memfd` overflowed the fixed `256 MiB` slab cap into `16,000+` dedicated `memfd`s on 48-bit VS Code and `1,137` on 39-bit Android Chromium.
- **Tradeoffs**: Permits up to `1 GiB` (39-bit) or `2 GiB` (48-bit) of peak lazy slab VA under heavy multi-process workloads before shrinking back to two idle chunks.
- **Watch out**: Monitor slab fragmentation during long multi-process sessions where small surviving allocations pin partially empty `16 MiB` chunks.
- **Source**: ac68970a

### D11: Per-segment `SegMemfd` backing tracks live extents in `occupied` and shares unified off-BKL `Unmapped::memfd_extents` release

- **What**: `Mm::seg_memfds` weakly caches per-`128 MiB`-segment `Arc<SegMemfd>` instances (unmapping automatically off-BKL once the last `HostRegion` drops), guards claims with `SegMemfd::occupied` (`try_claim` falling back to `MEMFD_SLAB_POOL` on overlap), and unifies `Slab` and `Seg` deferred release under `MemfdBackingOwner::{len,release}` and `UNMAPPING`-accounted `Unmapped::memfd_extents` so `FALLOC_FL_PUNCH_HOLE` finishes strictly before `SegMemfd::release_extent`.
- **Why**: Reusing 1:1 offsets in a per-segment `SegMemfd` across `munmap`, CoW `Borrowed` child pins, `graveyard`, `PinnedIo`, and deferred BKL teardown would silently alias live memory unless extent lifetime is serialized against off-BKL hole-punching, and slab/segment release previously duplicated deferral logic.
- **Tradeoffs**: Reallocating the exact same address before `Mm::sync_except` and `release_unmapped` complete falls back to `MEMFD_SLAB_POOL` for that single VMA instead of blocking on teardown.
- **Watch out**: Leaking a `SegMemfdLease` or skipping `release_extent` pins `ACTIVE_SEG_MEMFDS` and a `128 MiB` host mapping indefinitely.
- **Source**: 1ce540eb

## Superseded

- ~~Whole-region `MADV_DONTNEED` recycling regardless of size in `kernel/mm` D14 (round 109)~~ → narrowed by **D2** in 23e3b01e (2026-11-22, cross-module predecessor in `.agents/decisions/kernel/mm.md`)

# Guest memory (kernel/mm) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/mm"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333). D1–D17 were seeded by hand from the retired design
> doc §5 and the round records in `docs/rounds/`, so their sources cite rounds; later entries cite
> commits.

## Constraint index (compressed active decisions)

> Full text of D1, D2, D4, D6–D9, D11–D17, D19–D21, D23–D26: `git show 248d79f637c8f05dadc6ef9fdb0733c568c6a468:.claude/decisions/kernel/mm.md`
> Full text of D3, D5, D10, D28–D33, D36, D38–D39, D41–D44: `git show 597290948791d48aa8074f338e2dba5f0fc6cfab:.agents/decisions/kernel/mm.md`

- **D1** — Guest memory uses a software radix page table per address space and a software TLB per thread, never emulated ARM translation hardware, and the TLB layout is a contract with the Tier 1 translator, which inlines the check (design review 2026-10-24, round 23)
- **D2** — Unmapped host memory is released only after the other threads are quiesced (the graveyard) and then after the BKL drops (a thread-local list), so any new path freeing host memory under the BKL must use the same deferral, and the OOM killer skips a round while releases are pending (rounds 04, 29, 36, 109)
- **D3** — Host memory is requested as accounted or `MAP_NORESERVE` from the guest's prot and flags (including shared anonymous `MAP_NORESERVE`) rather than the always-read-write host mapping, so host and guest commit views can differ (rounds 10, 179, 199; 5d23297)
- **D4** — New `PROT_NONE` mappings get no page-table entries, so mprotect away from `PROT_NONE` must rebuild them, and `MADV_DONTNEED` hands whole host pages to the host's madvise while zeroing partial ones on 16 KB hosts (round 12)
- **D5** — truncate, ftruncate and `O_TRUNC` remove PTEs past the new EOF and sync every affected address space (caller included) before shrinking the host file so stale translations cannot raise host `SIGBUS`, though a failed host shrink leaves mappings clipped until remapped (round 12; 400817d)
- **D6** — fork finds the pages the host touched through `/proc/self/pagemap`, never `mincore` (which reports zram-swapped pages as absent), and lends every page of mappings of at most 16 pages or when pagemap is unreadable (rounds 13, 26, 179)
- **D7** — VMAs are never merged and each keeps its own host memory, so `same_vma` treats adjacent pieces as one Linux VMA (D22) and must compare every flag shown in maps and smaps, and the guest's `max_map_count` is enforced per address space (rounds 17, 18; e03c0cc)
- **D8** — The first brk growth reserves 256 MB of `MAP_NORESERVE` host address space that later growth lengthens as one VMA and fork recreates, with growth beyond it falling back to separate mappings (round 17)
- **D9** — execve reserves host memory below the main stack down to `RLIMIT_STACK` (at most 8 MB), and the stack grows into it and then into chunks about as large again, but only at syscall entry, for signal frames and on failed accesses through the user-copy helpers and `/proc/<pid>/mem`, never through direct `Mm::read`/`write` (round 22; e03c0cc)
- **D10** — fork lends written private anonymous pages read-only in soft page tables (borrowers copy on write, owners recall before writing), and `translate` does not break CoW so kernel write paths must break CoW or fault the page in first (round 26; e4d3386)
- **D11** — When the last borrower returns a lent page, the owner's entries get the VMA permission back at once instead of waiting for a write fault (round 26)
- **D12** — Read-only private mappings of files with a trusted content version share one kernel-wide read-only host mapping, so a VMA must copy before it becomes writable, and a missed copy faults instead of corrupting other processes' code (round 28)
- **D13** — Address spaces of the same executable with consistent executable layouts share one Tier 1 translation space, a diverging member leaves for good with a shootdown, and the last member to leave must not leave other members' translations behind (rounds 108, 181)
- **D14** — Private anonymous host ranges are discarded with `MADV_DONTNEED` and reused for the next request of the same size and accounting class (up to 32 ranges per size, 256 MB in all), and must be discarded before reuse so guests never see stale data (round 109)
- **D15** — fork carves the child's small mappings, heap and stack from a pool of pre-mapped host memory refilled after the BKL drops, a carved region is returned only when all its pieces are unmapped, and pool misses and mappings over 1 MB still mmap under the BKL (round 109)
- **D16** — Mappings over 1 MB (except executable ones) get page-table entries on first access in 2 MB leaf tables, so every private anonymous page with content must have an entry and any kernel path writing guest memory directly must fill it, since fork and RSS look only where entries exist (round 179)
- **D17** — A private anonymous mapping that has been `PROT_NONE` since creation holds no host memory until it becomes accessible or the kernel writes into it, and its fake host base must never be dereferenced (round 199)
- **D19** — `MADV_WIPEONFORK` and `MADV_DONTFORK` are VMA flags that fork honours (dontfork VMAs are skipped, in the commit check too, and wipeonfork ones are never lent, so the child gets zeroes), and every path that copies a VMA must carry them along with dontdump (e020977)
- **D20** — mm.rs, syscall/mem.rs and oom.rs read in the order their code runs (mm.rs in the sections Address space, Consistency and code, Copy-on-write, Introspection types and Host backing), so new code goes where it runs rather than at the end of `impl Mm` or of the file (80d41b5)
- **D21** — mremap with an old length of 0 duplicates shared mappings in 6.1's error order, mapping shared files again and cloning shared anonymous and SysV VMAs onto the same host memory, so a copy's `file_len` is capped at its host region's end and need not equal its length, and SysV copies count as attachments per kernel/ipc D2 (5dcf7db)
- **D23** — mlock, mlock2 and munlock validate and page-align their range in the syscall with `do_mlock`'s arithmetic before calling `Mm::set_locked` (09188ec)
- **D24** — `vm.overcommit_memory=1` makes fork skip `commit_too_big` (kernel/procfs D16), while mode 2's strict accounting is not emulated and behaves as 0 (42d2ffe)
- **D25** — `Mm::fork` copies the membarrier registrations, as Linux's `dup_mm` copies `membarrier_state` (cbf7267)
- **D26** — `resident_split` sorts whole VMAs into anonymous, file and shared pages for status's Rss lines (kernel/procfs D20), counting a written private file mapping as anonymous, and shares `shmem_like` with core dumps (566da95)
- **D28** — `Mm::mapped_above` checks whether the last VMA ends above an address (like Linux's `find_vma`) to choose `SEGV_ACCERR` vs `SEGV_MAPERR` for forced signal-frame `SIGSEGV`s (kernel/signal D18) (41bd6ec)
- **D29** — OOM checks, code-view release and load-average sampling stop only via `Shared::stop_checks`, using SeqCst stores/loads on `checks_idle` and every task's `sleeping` flag so a fast-path waking thread never leaves checks stuck off (5d23297)
- **D30** — File mapping identities use host `st_dev` and `st_ino` as `u64` without casts on the remaining aarch64 Linux/Android hosts (hal D1), which would require re-casting on a 32-bit target (7c5e636)
- **D31** — Private futexes key on non-reused `Mm::id` and user address (no mapping or CoW break needed), while `shared_maps` tracks all writable shared mappings so shared-anon futexes take the BKL path, leaving a brief window in mmap/shmat before recording (kernel/process D32) (f6a82cc, 5d7b936)
- **D32** — `Oom::stuck` skips victims that outlive a second until their last thread ends, `badness` scores unclamped as `oom_badness` (skipping vfork children whose `Task::vfork` must clear in `release_mm`, omitting swap/page tables), and `proc_score` scales against host RAM plus swap for `oom_score` (kernel/procfs D30) (b43ff37, 39ea702)
- **D33** — `MADV_REMOVE` forwards whole host pages to host `MADV_REMOVE` and zeroes edges or refused ranges (tmpfs accounting updates only on recount), and `MADV_DONTNEED` refills the vDSO from its image (dropping debugger breakpoints) (5d7b936)
- **D36** — madvise counts every advice value refused up front (KSM, THP, hwpoison, plus invalid test advice) as an unimplemented path (kernel/signal D24) (99b4216)
- **D38** — `Mm::map_vvar` maps host live vvar pages below the vDSO as a read-only foreign Shared VMA (`[vvar]`, never written/unmapped/discarded, omitted from RSS/smaps/core dumps), and `Mm::vdso_syscalls` patches svc clock stubs on entering an offset time namespace (restored across discard) (kernel/signal D4, hal D18) (16364c0)
- **D39** — Shootdowns kick threads in guest code without holding later entrants out (only `quiesce` does), so `mprotect` updates per VMA without relying on a prior shootdown: drop write, install RO CoW entries, then restore write in runs around them (f51f688, 04163e7)
- **D41** — `Mm::code` and `Mm::data` record main-program `start_code`/`end_code`/`start_data`/`end_data` from the loader (copied at fork) alongside `brk_start` and `start_stack` for `/proc/<pid>/stat` (kernel/procfs D34) (6d9a9e8)
- **D42** — `mremap` moves (`MREMAP_MAYMOVE`, `MREMAP_FIXED`, `MREMAP_DONTUNMAP`) check `move_room` before mutating and re-insert via `place_vma`, so any new `move_range` caller must check `move_room` first (a host PTE allocation failure in `move_entries` still leaves a partial move) (004f5be)
- **D43** — `READ_IMPLIES_EXEC` (cleared on every execve) adds `PROT_EXEC` to readable mmaps (except on noexec mounts or for writable requests under MDWE), per-VMA `Mm::protect` where `may_exec` and MDWE permits the change, and `Mm::brk`'s heap (splitting differing permissions into a new VMA) (5760479, d72bdef7)
- **D44** — Cgroup `memory.current` uses `mm::Usage` via `Mm::plan` to merge overlapping host spans and measure each shared host page once in one mincore pass (lending across cgroups still charges both, and distinct host addresses per process would double-count) (kernel/procfs D5) (1d3d559)

> Full text of D27, D34–D35, D37, D40, D45–D58: `git show 408a94cd4ca8d1c91fe5bcf3b07b1cec5f7253f2:.agents/decisions/kernel/mm.md`

- **D27** — For written private file VMAs, `MADV_DONTNEED` (`discard`) passes whole host pages to host `MADV_DONTNEED` via `discard_file_host` and returns `Reread` ranges for 16 KB partial pages or unshared anonymous copies to refill from the store object via `Mm::fill_private` (queueing executable invalidation; later file writes do not show in re-read copies) (8127cfe)
- **D34** — `munmap`, `mremap`, and `MAP_FIXED` call `reap_shm` for destroyed SysV shm segments (kernel/ipc D7), and `Mm::can_write` is removed so callers rely on actual `UserSlice` writes rather than VMA pre-checks when partial faults matter (5d7b936, 15347732)
- **D35** — `process_mrelease` calls `Mm::release` (re-pointing borrowed pages without copying, leaving lent/executable/reserved mappings intact, discarding other written private pages; never reuse `discard`) once every sharing `ThreadGroup` is `exiting` without a core dump, while `process_madvise` stays `ENOSYS` (b141001, 39ea702, 983fc3d)
- **D37** — Store mappings unshare backed files before writable shared admission, pin private file backing as needed, and refill from the pinned read descriptor after extent changes, synchronizing all affected address spaces before shrinking backing and preserving guest mappings on provider writes (df6ee70, 523ae8a9, 568b6a48, f495f2cc, 68130f74)
- **D40** — FUSE mappings retain their source per mapping, share filled pages through a per-inode sparse memfd, and revoke translations and stale fills across mappings on range changes so an outstanding read never restores an invalidated page (c008749, 3957a03, b421eac0, 576501d3)
- **D45** — Guest GPU mappings retain coherent renderer storage in shared, aligned, non-growable, non-executable VMAs across fork, splits, and TLB invalidation so closing a GEM handle leaves live mappings intact (87c7d9db)
- **D46** — `Mm::memops` tracks read-only non-FUSE versioned `PrivateFile` executable mappings across fork (narrowed to the verified bundled musl snapshot per kernel/exec D2, kernel/mmu D5) and prunes centrally in `Mm::sync` (including after `write_force`), so internal `Mm::map` callers skipping `sync` do not publish new memops until the next `sync` or `code_space` creation (f2690b02, 9b3b6860)
- **D47** — `BundledLibc` records its snapshot memfd's `(st_dev, st_ino)` (kept open by the global `OnceLock`) and `Mm::map` keys `FileMaps` by `[snap_dev, snap_ino, offset, len, 0, size]` so dynamic Alpine processes share host mappings of the verified snapshot (c8f01dbf)
- **D48** — When `len >= LEAF_SPAN` (2 MiB), `Mm::find_free` searches top-down for a 2 MiB-aligned gap first for `stlb` superpage hits and falls back to `PAGE_SIZE` alignment when fragmented or constrained (42d49fc0)
- **D49** — Non-destructive `madvise` coalesces host-page-aligned `AdviseRange` slices holding `Arc<HostRegion>` (skipping reserved/foreign/GPU/FUSE `Fill`/untouched anon; keeping `NORMAL`/`RANDOM`/`SEQUENTIAL` file-only so recycled anon regions stay unsplit), prefills RO non-FUSE file PTEs up to 4 GiB, forwards unlocked via `appine_hal::advise` (exclude any future `HostRegion` needing BKL-only drop), handles `MADV_POPULATE_READ` explicitly, and fetches cold FUSE pages unlocked for `mlock`/`WILLNEED` (d0945a96, 20631a25, b3b7ee74)
- **D50** — File-backed VMAs hold `MountPin(MountId)` via `Mm::set_mnt` so detached mounts stay pinned while mapped, `move_range`/`munmap` keep moved SysV `v.shm` bases and `Mm::vdso` synchronized (partial vDSO move clears `Mm::vdso` to 0), `MREMAP_DONTUNMAP` preserves `VmaFlags`/`mnt` on remnants and calls `reap_shm`, and `Fill::store` records only complete pages on short FUSE replies unless at EOF (0e02d7cd)
- **D51** — `Mm::fault_past_eof` checks VMA permissions before `SIGBUS`, `populate_mlock` stops at `PROT_NONE` (`ENOMEM`; `mlockall` still ignores it) and settles/atomically write-faults writable private anon without inflating RO/CoW RSS, `resident_in` (kernel/oom area) skips untouched anon and `cow.borrowed` pages, and `Mm::discard` unshares written `cow` private-file VMAs before reverting (2609ab43)
- **D52** — `Mm::discard` branches explicitly on mutually exclusive `Backing::Anonymous` and `Backing::PrivateFile` variants, so any future `Backing` kind needing `MADV_DONTNEED` must add an explicit branch (3a90a0ef)
- **D53** — Shared anonymous `mremap` regrowth and duplication reuse the original host region bounded by its backing length and preserve or update the SysV attachment base, with RSS and pagemap walks obeying the same extent (54ce6b50, 74584914)
- **D54** — File mappings share pinned read descriptors across a fork family, retain executing image references, derive prefill rights and refreshed tail extents from the actual VMA, and invalidate aliases on hole removal (68b70897, 93a9b204, 71790fde, 11816722)
- **D55** — Kernel copies retry missing FUSE pages and validate the complete forced-write range against `contents_len` before CoW or storage mutation so a valid prefix is never mutated on an invalid forced write (4309ef58, 30e5002e, f985c1f8, 865d24c1, 6084b8af)
- **D56** — Page walks read reserved pages as zero and re-evaluate file extents after growth so a cached prior EOF never hides newly accessible bytes (25b0f2a0)
- **D57** — Range operations use one next-VMA walk preserving Linux's per-operation hole/progress rules, and publish or roll back `shared_maps` membership around page-table changes (c3514220, 3de64361)
- **D58** — `MAP_LOCKED`, future `mlock`, and growth check `RLIMIT_MEMLOCK` up front with operation-appropriate Linux errors, distinguishing a zero unprivileged allowance from exhausted capacity (99b74cef)

> Full text of D22, D59–D79: `git show 988c6c0c92fe344f1fe9938d526e735b2bb1b5e5:.agents/decisions/kernel/mm.md`

- **D22** — `same_vma` computes Linux VMA boundaries across unmerged pieces (including `anon_pgoff`, lazy `anon_vma`, `may_exec`, noreserve, sticky accounting), `mprotect` follows `do_mprotect_pkey`, guard gaps and `MMAP_MIN_ADDR` bound placement, and failed kernel accesses grow stacks (not direct `Mm::read`/`write`) (1459292, e03c0cc, 9d0ad1b6, ab417943)
- **D59** — Two-phase unmaps prepare fallible superpage demotion before mutating CoW/host state (preserving watches on failed `munmap`), while truncation clipping and FUSE invalidation fall back to `Mmu::unmap_noalloc` via `unmap_or_clear_superpages` on demotion OOM (d7a28ce2, f2d15cfd, 33e95609, e9761fd4)
- **D60** — `Mm::mremap_dontunmap` computes `[vma_start, vma_end)` after fixed-target unmapping, keeps `anon_pgoff` on remnants, resets `anon`/`has_anon_vma` only on whole-VMA moves, unlocks in one scan, and guards `dump_page` on `v.reserved()` (d747205b, 8a839900)
- **D61** — `STACK_TOP = 1 << 47` stays the default `mmap_top` window while `brk_limited`, `map_anonymous`, and in-place `mremap_limited` growth enforce `end <= 1 << VA_BITS` via shared `Mm::range_fits(start, len, limit)` (7e2143cf, ee941aed)
- **D62** — `tmpfs` faults batch via `fault_range`/`FilePages::admit`, tracked-file `mprotect` updates PTEs in place, eager writable anon starts writable via `probe_writes` (`<= EAGER_MAX`; call `was_written`/`finish_write_probe` before VMA edits), and pagemap hosts keep PTEs intact in `discard_with_pagemap` while expiring watches (b38371ff, 6ee31f08)
- **D63** — Linux 6.12 VMA seals (`mseal` checked before destructive ops), MDWE (blocking RWX and execute gains), and `MAP_DROPPABLE` (unlocked, unreserved, wipe-on-fork, dontdump, rejecting `MADV_KEEPONFORK`/`MADV_DODUMP`) persist across edits; `MADV_GUARD_*` stay disabled (d72bdef7)
- **D64** — Anonymous VMA names sit on pieces, bound heap/stack grouping (empty `[anon:]`/`[anon_shmem:]` vs cleared), feed `memory_merge` in smaps, skip holes in `mapped_ranges` for `PAGEMAP_SCAN`, and preserve `EBADF`/`EAGAIN`/`EINVAL` rename errors (3dbd72b8, 44857822)
- **D65** — `find_free` clamps intermediate and bottom gaps to `mmap_min()`, `fault_past_eof` checks `mmu_prot(v.prot)`, and vDSO base checks use `Mm::is_vdso_start(start)` (`self.vdso != 0 && start == self.vdso`; `signal.rs` sigreturn still lacks a `vdso != 0` guard) (380ff224)
- **D66** — `FileKind::AlsaPcm` maps shared non-exec non-grows-down ring offset 0 via `Mm::mmap_gpu` and returns `ENXIO` on status/control offsets (`0x80000000`/`0x81000000`) for `SNDRV_PCM_IOCTL_SYNC_PTR` (becaa503)
- **D67** — `FileKind::HostOwned` `fstat`s host fds (`ENODEV` non-regular, `EACCES` writable `MAP_SHARED` on RO fds) and maps regular RO host memfds via `Mm::mmap_file_fd` (`ro = true`) (7ed6797e)
- **D68** — `Mm::munmap` and `Mm::protect` probe `mmu.next_present(lo, hi) < hi` to skip zero-PTE shootdowns and `graveyard` pinning (keeping `!pagemap` `MADV_DONTNEED` PTE zapping) and note `tl_sweep::EPHEMERAL_CLOSED` on ephemeral teardown (3a3fe189)
- **D69** — Executable mutators route private JIT edits through `ExecChanges::record_vma`/`is_private_vma` (marking `full` on growths/moves/rollbacks and calling `note_exec_vma` before clearing `self.vdso = 0` in `munmap`) to skip full sync scans on JIT W^X flips (0c910c0f)
- **D70** — Unhinted non-fixed `MAP_PRIVATE` offset-0 `PROT_READ` regular files with `disk_content` map into 2 MiB-aligned Build-ID slots in `[CANONICAL_LIB_START, CANONICAL_LIB_END)` (`30 TiB`, 16 probes before `find_free`) (56b0c450)
- **D71** — Unhinted non-fixed `PROT_NONE | MAP_PRIVATE | MAP_ANONYMOUS | MAP_DENYWRITE` glibc reservations consume `Task::last_ro_regular_fd`, revalidate via `canonical_reserve_key_for_fd`, and route through `map_with_canonical_key` (06556564)
- **D72** — Per-`Mm` `EphemeralInos(BTreeMap<u64, u32>)` tracks non-FUSE (`v.fill.is_none()`) ephemeral VMAs through `put_vma`/`take_vma`/`label` to serve ephemeral `maps_ino`/`visit_mapped_inos` and `Mm::drop` without scanning `self.vmas` (322045e6)
- **D73** — `FileKind::{Render, DmaBuf, AlsaPcm}` share one `mmap` admission arm in `syscall/mem.rs`, keeping `file_mnt = None` for `DmaBuf` and `Some(f.mnt)` for non-pseudo `Render`/`AlsaPcm` (9c63d02b)
- **D74** — `ArenaLease::retain_slab` evicts excess slabs before `mprotect(PROT_NONE)`/`mirrored` removal (forgetting owners on poisoned `Drop`), `peek_retained_exact` requires `READ | WRITE`, and every VMA install/move/growth calls `arena_evict_retained` (via `finish_evict_retained`, `remove_mirrored`, `try_retain_munmap_slab`) (bb7d4665, 850529e1)
- **D75** — Native `mmap` and `munmap` in `syscall/mem.rs` align to `native::host_page_size()` when `native_exec` is true, leaving DBT tasks on 4 KiB `PAGE_SIZE` (f3f7aafe)
- **D76** — Native mode clears `native_maps` in `Mm::release`, routes `write_force`/`write_kernel` via `native_pid`, hardens `native_label_for` and `filter_and_overlay_proc_maps`, rejects unpopulated `fuse_fill` (`ENODEV`), and reopens `/proc/self/fd` `O_RDONLY` (or RO memfd for `/dev/zero`) for RO/sealed `MAP_SHARED` (5fbcb237)
- **D77** — `syscall/mem.rs::mmap` computes `scan_fast_svc` once (`EXEC && !shared_map && should_scan_fast_svc_lib`, false for GPU/ALSA and RO `/dev/zero`) and passes `stage_map_fd` args via named `crate::native::MapFdArgs` (7bc39396, 86095e2b)
- **D78** — Native `Mm` setup centralizes in `Mm::{from_native_spawn, fork_native}`, and `/dev/zero` memfd sizing checks `libc::off_t::try_from(aligned)` then calls `File::set_len(aligned)` with zero `unsafe` in `syscall/mem.rs` (9702ecdc)
- **D79** — Writable `MAP_SHARED` regular-file mappings use `OvlMapHoldKind::{Persistent, Tmpfs(u64)}` via shared `make_ovl_map_hold` for native and DBT, registering `HostWriterState` when `tmpfs_dev.is_none()` and releasing on `OvlWritableMapHold::drop` (254f0694, f29e6ad7)

## Active (full detail)

### D18: kernel/mm covers VMA semantics and memory syscalls, with soft-MMU, OOM, CoW and host backing split out
- **What**: kernel/mm covers address-space VMA semantics, layout, `[vvar]`/vDSO mapping, Direct Arena (`direct_arena.rs`) pooling/slab retention/demotion, Tier 3 `kernel/native` VMA/uaccess/mmap routing, memory syscalls (`syscall/mem.rs` except `process_mrelease`), FUSE `Fill`, fault order, `uaccess.rs`, file EOF/truncation/moves and maps/core-dump views (keeping `.agents/maps/kernel/mm.md` unsplit through full source-verified refresh), while the soft-MMU belongs to `kernel/mmu`, memory accounting and OOM to `kernel/oom`, fork/copy-on-write to `kernel/cow` and host backing to `kernel/hostmem`.
- **Why**: Splitting four child modules brought `kernel/mm.md` under the single-read budget from 48,272 B (104.8%), and subsequent growth from Direct Arena, Tier 3 native integration, and `EphemeralInos` was absorbed by full source-verified refreshes in place without adding a fifth child module.
- **Tradeoffs**: VMA mutations that settle CoW or allocate/discard host regions cross into `kernel/cow` and `kernel/hostmem`, section boundaries inside `mm.rs` live in `.agents/MODULES.md`, pre-split decisions stay here, and condensing details across `mm.rs`, `direct_arena.rs`, and `syscall/mem.rs` omits per-helper minutiae to keep the single-file map compact.
- **Watch out**: VMA paths must preserve `kernel/cow`'s no-in-place-write rules, `kernel/hostmem`'s `RESERVED_HOST`, foreign/GPU and deferred-unmap contracts and `kernel/mmu`'s `sync` tracking, rapid Direct Arena or Tier 3 native-mm changes require targeted map refreshes, and open map bugs remain (shared-anon `mremap` regrowth, approximate `madvise`/VMA boundaries, whole-range gap failures and FUSE non-page-cache semantics).
- **Source**: cd53f35, 44a21b7 (scope since extended by 3f3db11 and d2b1dc3; bug list since updated by 3f3db11, 1459292, 4e64e74, 400817d, 5d23297, d9e1f0c and 5760479); 36083476; 20137e4c; cf029f9a; 8a17e4a9; d053be24; 60790c14; 39e55b4b; 610d623f; 4fcd3e13; a1dc6e27

### D80: Buddy Direct Arena pool, 4 GiB compact layout, and elastic `ensure_arena_covers` growth

- **What**: Replace fixed `4 × 32 GiB` `CANDIDATE_BASES` slots in `direct_arena.rs` with lazy power-of-two `PROT_NONE | MAP_NORESERVE` superblocks and a buddy allocator (`orders 0..=4`, `4 GiB` base, shared `64 KiB` guards, `mark_poisoned`, `trim_idle_superblocks()`, `32`/`128` GiB caps + `128` GiB headroom floor on 39-bit vs `64`/`256` GiB on 48-bit), gate `4 GiB - 64 KiB` layout (`STACK_TOP_DIRECT`, `ET_DYN_BASE_DIRECT = 256 MiB`, `256–384 MiB` gaps, canonical `[1 GiB, 3.5 GiB)`) on `Mm::compact_layout`, and grow elastically via `Mm::ensure_arena_covers`.
- **Why**: Fixed `32 GiB` slots capped concurrency at four processes, wasted over 90% per slot, let helpers evict foreground browsers, and demoted any `> 32 GiB` mapping (`b3dfd8dd` only patched `32 GiB` demotion fallback).
- **Tradeoffs**: Relies on `ARENA_BASE`/`ARENA_MASK` codegen, narrows the Direct Arena canonical window to `2.5 GiB` (`1,280` 2 MiB slots), and clamps main-stack gaps to `256–384 MiB`.
- **Watch out**: Large `.so` sets face higher probe density in `[1 GiB, 3.5 GiB)`, and concurrent Tier 2 leases increase host `vm.max_map_count` pressure without reversible admission and idle reclaim.
- **Source**: b3dfd8dd, 8351a7f3

### D81: Reversible Direct Arena scheduling, lock-free LRU eviction, and idle reclamation

- **What**: Gate newborn Tier 2 admission on buddy headroom (`>= 25%` free and `< 16 GiB` via `AcquirePolicy` / `has_newborn_headroom`), track lock-free `ArenaActivity` for reversible LRU `Mm::evict_direct_arena` vs permanent `demote_direct_arena` (sharing `release_direct_arena`), re-promote via cooldown-gated `try_promote_direct_arena`/`maybe_promote_direct_arena`, reclaim after `IDLE_RECLAIM_MS` (`45 s`) or `trim_memory` (`reclaim_all_sleeping`), and evict reversibly on pool exhaustion during `ensure_arena_covers`.
- **Why**: FIFO eviction and permanent demotion let short-lived helpers permanently drop long-lived browsers to Tier 1 and trapped failed acquisitions on Tier 1.
- **Tradeoffs**: Evicted/gated processes retain `direct_arena_eligible = true` (keeping slab `memfd` backing for zero-copy re-promotion), and `EVICT_MIN_IDLE_MS` (`1 s`) prevents thrashing while delaying warm contenders up to `1 s`.
- **Watch out**: `evict_sleeping_victims` must re-register owners whose thread re-enters `in_guest` lock-free before eviction, and tuning constants (`64` exits, `200 ms` age, `1 s` idle, `45 s` reclaim) depend on monotonic clock progress.
- **Source**: 69b27513

### D82: Lazy fork-child Tier 2 promotion converts `<= 64 MiB` anonymous VMAs on demand and mirrors CoW borrows RO

- **What**: Lazily convert inherited non-`memfd` `Backing::Anonymous` VMAs (`<= ANON_PROMOTE_MEMFD_MAX = 64 MiB`) on first non-borrowed access via `try_promote_vma_for_arena`/`promote_anon_to_memfd`/`collect_present_own_runs` (quiescing siblings, finishing probes, recalling lent pages, copying non-zero own pages, rolling back on OOM), extend `PrivateFile` promotion to unwritten writable copies, mirror `memfd` `Borrowed` pages strictly `PROT_READ` via `arena_mirror_borrowed_range`, bound `hint_fits` to `mmap_top` while `arena_promotable`, skip `try_retain_munmap_slab` when `has_borrowed`, and run `50 ms` `FORK_PROMOTE_TIMER_INTERVAL` checks.
- **Why**: Promoted fork children inherit non-`memfd` anonymous VMAs and CoW borrows that would either duplicate ForkServer RAM eagerly or trap to Tier 0 if unmirrored.
- **Tradeoffs**: Inherited non-`memfd` anonymous VMAs `> 64 MiB` stay unmirrored for own/post-CoW accesses (Tier 0 single-step; `memfd` borrowed reads still mirror RO), and promoted heaps/stacks grow via fresh `memfd` chunks.
- **Watch out**: Promotion thresholds (`256` exits, `20 ms` CPU, `64 MiB` cap) may need tuning if workloads write heavily into inherited `> 64 MiB` non-`memfd` fork VMAs.
- **Source**: 8e723fcd

### D83: Banded `[1 GiB, 3.5 GiB)` Direct Arena canonical `.so` window and `find_free` shielding

- **What**: Band `compact_layout` canonical `.so` placement into Small (`<= 4 MiB`: `[1.0, 2.0 GiB)`), Medium (`4..=32 MiB`: `[2.0, 2.5 GiB)`), and Large (`> 32 MiB`: `[2.5, 3.5 GiB)`) with `32` coprime `gcd_u64` probes, wrap-around `find_free_above`, and full-window fallback, while steering `Mm::find_free` through `[3.5 GiB, mmap_top)`, `[brk + HEAP_RESERVE, 1 GiB)`, `[GUARD_BYTES, brk_start.min(1 GiB))`, and `[4 GiB, DEFAULT_MMAP_TOP)` first (honoring `STACK_GUARD_GAP` in `search_below`).
- **Why**: Flat hashing and top-down `find_free` spillover fragmented `[1 GiB, 3.5 GiB)` below `140 MiB` and pushed monolithic libraries (`libxul.so`, Mesa) out of canonical slots, causing `CodeGroup` evictions and `.dbt` misses.
- **Tradeoffs**: Processes exceeding ~`1 GiB` anonymous VA (or a `> ~508 MiB` single anon mapping) grow from `4 GiB` to `8 GiB` earlier, and Tier 2 canonical VAs shifted once relative to older `.dbt` files.
- **Watch out**: Loading `> 1 GiB` of simultaneous `> 32 MiB` libraries falls back to the full `[1.0, 3.5 GiB)` window; monitor `8 GiB` growth frequency on `1–2 GiB` anonymous workloads.
- **Source**: e8fab7fd

### D84: Typed `ArenaOpResult` relieves host `ENOMEM` pressure before demoting the faulting process

- **What**: Return `ArenaOpResult::{Ok, OutOfBounds, OutOfMemory, HostError}` from `ArenaLease::{mirror_fd, protect, unmirror, evict_retained_range}` with idempotent partial updates on `ENOMEM`, flush `evict_all_retained` then evict cold sleeping owners with `host_vma_count() > 0` (`evict_for_vma_pressure`) via `arena_op_with_relief_parts`/`Mm::arena_op_or_demote`, drop `old_lease` before re-mirroring in `ensure_arena_covers`, and add `#[cfg(test)]` `INJECT_ENOMEM_COUNT`.
- **Why**: Host `vm.max_map_count` `ENOMEM` caused silent `mirror_fd` Tier 0 trap storms or abrupt demotion on `protect`/`unmirror`, and keeping `old_lease` live during growth transiently doubled host VMAs.
- **Tradeoffs**: Retries only on host `ENOMEM` (zero success-path cost) and permanently demotes only the faulting process when `ENOMEM` persists after exhausting sleeping victims.
- **Watch out**: If every peer is actively `in_guest` during a host VMA spike, the faulting process demotes permanently to Tier 1 rather than retrying promotion later.
- **Source**: 1c1a8948

### D85: `PrivateFile` `memfd` compatibility preserves `Reread.file` and re-backs on writable opens

- **What**: Add `ACTIVE_LEASES`/`has_active_arenas()` in `direct_arena.rs`, carry `file: Option<Rc<OwnedFd>>` on `Reread` for `ino == 0` memfds, skip `memfd` promotion (`Vma::no_memfd_promote`, `allow_private_memfd`) when open for writing, and run `Mm::reback_private_file_memfds` (gated by `SAW_PRIVATE_FILE_MEMFD` and `has_private_file_memfds`) on writable open/truncate to copy only modified pages into fresh host `MAP_PRIVATE` backing and unmirror.
- **Why**: `MADV_DONTNEED` zeroed `memfd_create` private mappings when `Reread` only reopened store inodes, and detached `PrivateFile` `memfd`s hid subsequent file writes from clean pages (`reflink.c` `private_mapping`, `mremap(MREMAP_DONTUNMAP)`).
- **Tradeoffs**: Simultaneously writable-opened and privately-writable-mapped files fall back to soft-MMU/Tier 0 for that VMA, and `reback_private_file_memfds` scans pages once up to `page_up(contents_len).min(v.len)`.
- **Watch out**: External host writes outside guest `open`/`truncate` are not intercepted, and direct `Mm::map` unit tests still default to `allow_private_memfd = true`.
- **Source**: 5fea3e7d

### D86: Hybrid Tier 2 locks past-cap spaces into `arena_sparse_high_va` with high-VA `[vvar]`/`[vdso]`

- **What**: Skip premature growth for `PROT_NONE` within cap (growing in `set_protection` only on `max_accessible_end`), lock past-cap spaces into `Mm::arena_sparse_high_va` (inherited across `Mm::fork`) in `check_arena_reserved_end`/`ensure_arena_covers` instead of demoting, place `[vvar]`/`[vdso]` at high VA (`VDSO_TOP_DIRECT`, `find_high_vdso_base`, exempted in `insert_vma`), and allow `hint_fits` up to `DEFAULT_MMAP_TOP` when `arena_sparse_high_va` holds while shielding `[1 GiB, 3.5 GiB)`.
- **Why**: PartitionAlloc's `~48 GiB` GigaCage and V8's `1 TiB` sandbox exceeded `max_arena_size() - GUARD_BYTES`, forcing Chromium and VS Code through wasted arena growths or permanent Tier 1 demotion.
- **Tradeoffs**: Sparse high-VA spaces cap Window 0 at `4 GiB` (or pre-lock size) and rely on Layer 1 Soft-TLB or Layer 2 sparse segments above Window 0.
- **Watch out**: A transient single high-VA VMA past `max_arena_size()` locks Window 0 permanently at its current size and relies on Layer 2 segments for active high-VA regions.
- **Source**: 475d63cb, 74c92379

### D87: Layer 2 sparse `128 MiB` high-VA segments (`SegPool`) and zero-copy `Backing::Shared` `tmpfs` mirroring

- **What**: Carve `31` `±64 KiB`-guarded `128 MiB` slots per `4 GiB` `SegChunk` in `SEG_POOL` with `MirrorMap`/`SparseSegLease`, re-enable `arena_prefers_memfd = direct_arena_eligible && !is_high_vdso_zone(start)` with eager/demand attachment, sticky collision handling, dead-slot reclamation, and per-segment detach (`detach_sparse_segments_in_range`), and demand-mirror present `Backing::Shared` `tmpfs` pages (unmirroring via `unmap_and_unmirror` in `punch_tmpfs`).
- **Why**: High-VA PartitionAlloc/V8 heaps needed demand hardware-MMU windows without exhausting 39-bit host VA or demoting whole processes, and Wayland SHM / Mojo `tmpfs` buffers hit a `56.9M`-trap `SIGSEGV + Tier 0` cliff.
- **Tradeoffs**: High-VA `memfd` backing raises host VMA counts (mitigated by slab scaling, D90 `SegMemfd`, and `trim_memory`), while `Backing::Shared` `tmpfs` preserves `v.eager_len() == 0`, per-page quota, and `PrivateFile` `tmpfs` exclusion.
- **Watch out**: Monitor `vm.max_map_count` on 39-bit Android under heavy browser loads and keep `punch_tmpfs`/`clip_file_mappings` unmirroring every revoked shared `tmpfs` page.
- **Source**: ac68970a

### D88: Incremental `ensure_mirrored_fd` gap mapping and `mprotect(PROT_NONE -> RW)` write-probe arming

- **What**: Add `MirrorMap::ensure_mirrored_range` and `ArenaLease::ensure_mirrored_fd` (with `FdMirror`) to skip spans satisfying `(old_hp & hp) == hp`, upgrade `shared` mirrors via `mprotect` (`map_gap` fallback on `HostError`), and `mmap` only gaps, while arming `probe_writes` on isolated `<= EAGER_MAX` `mprotect(PROT_NONE -> RW)` commits via `maybe_arm_mprotect_write_probe` and skipping eager RO mirroring (`skip_eager_ro_anon`) for non-probed writable anon commits.
- **Why**: Unconditional `mirror_fd` on `Backing::Shared` `tmpfs` faults caused `54,725` `O(N^2)` `mmap(MAP_FIXED)` calls on VS Code, and keeping `mprotect(PROT_NONE -> RW)` read-only caused `18,908` first-write `SIGSEGV` traps.
- **Tradeoffs**: Non-probed writable anon commits mirror on first access, and `ensure_mirrored_fd` requires callers to unmirror any replaced `(fd, offset)` backing first.
- **Watch out**: Every backing-replacement path (`back_reserved`, `unshare`, `reback_private_file_memfds`, `promote_anon_to_memfd`, `materialize_range`, `extend_down`, `repossess`) must call `arena_unmirror` before `ensure_mirrored_fd` so stale host mirrors never survive.
- **Source**: 19cfdd87

### D89: `MirrorMap::protect_range` bridges `<= 64 KiB` already-matching gaps via `ProtectBatch`

- **What**: Batch contiguous mirrored runs in `MirrorMap::protect_range` with `ProtectBatch` to merge host `mprotect` syscalls across contiguous already-`hp` spans up to `PROTECT_BRIDGE_MAX = 64 KiB`, trimming leading/trailing unchanged spans without crossing holes.
- **Why**: Sparse CoW upgrades split host `mprotect` syscalls around small already-matching intervals, inflating syscall counts and blocking Linux host VMA merging.
- **Tradeoffs**: Bridged `mprotect` calls re-touch up to `64 KiB` of already-matching PTEs to collapse syscalls and enable host VMA merging.
- **Watch out**: Merging must stay guarded by `sub_lo == b.contig_hi` so bridged spans never expose `PROT_NONE` holes.
- **Source**: e81b64de

### D90: Per-`128 MiB` `SegMemfd` and lazy `UnifiedSegMap` unify Layer 2 mirroring via pure `mprotect`

- **What**: Back single-segment high-VA anonymous VMAs (`start >= win0_end`) with per-`(Mm, guest_seg)` `128 MiB` `SegMemfd`s at 1:1 offsets (`arena_vma_fd` requiring `guest_seg == seg_tag && fd_off == seg_rel`), lazily bind `UnifiedSegMap` over `[host_base, host_base + 128 MiB)` with one `PROT_NONE` `MAP_SHARED | MAP_FIXED` `mmap` when `mirrored` is empty, mirror/unmirror via pure `host_mprotect_checked`, track external/CoW/`mremap`-shifted overwrites in `non_unified: IntervalSet`, share `MirrorMap::unmirror_with`, and drop `_fd` on `unmirror_all`.
- **Why**: Distinct per-commit slab offsets and dedicated memfds fragmented VS Code sparse segments into `9,513` unmergeable host VMAs and `22,242` `mmap(MAP_FIXED)` calls (`128.2 ms` BKL).
- **Tradeoffs**: Each active sparse segment adds one `128 MiB` lazy `MAP_SHARED` host mapping (`0 B` untouched RSS; global cap `256` on 39-bit / `1024` on 48-bit), and segments whose first mirror is external defer binding until `mirrored` empties.
- **Watch out**: Keep `UnifiedSegMap::non_unified` exact across every external `mmap`, `unmirror_rel`, and `unmirror_all` so stale mappings or pinned external fds never leak.
- **Source**: 1ce540eb

### D91: `Mm::hint_fits` shields `[1 GiB, 3.5 GiB)` only for `>= 2 MiB` hints and keeps Window 0 `SegMemfd` reverted

- **What**: Scope `Mm::hint_fits`'s `[1 GiB, 3.5 GiB)` shield under `compact_layout` (`475d63cb`) to `len >= LEAF_SPAN`, keep Window 0 `SegMemfd` reverted, and advise `MADV_NOHUGEPAGE` on `child`'s buffer in `extent_recall_and_materialize_roll_back_across_leaves`.
- **Why**: Shielding `< 2 MiB` hints broke LTP `remap_file_pages02`'s 4 KiB `0x4800_0000` hint, Window 0 `SegMemfd` regressed fork+exec `7%–13%` for `< 4%` VMA gain, and host `THP=[always]` collapsed the rollback test buffer into a 2 MiB hugepage.
- **Tradeoffs**: `< 2 MiB` non-fixed advisory hints inside `[1 GiB, 3.5 GiB)` remain permitted on `compact_layout`, and Window 0 stays on slab-pooled `memfd`s.
- **Watch out**: A `< 2 MiB` hint overlapping a future `.so` canonical slot could trigger a single-range `CodeGroup` demotion (verified zero evictions on Chromium/VS Code).
- **Source**: 7e1ac748

### D92: `Mm::break_page` test hook #2 demotes active Direct Arena before soft-MMU fault injection

- **What**: Call `self.demote_direct_arena()` inside `#[cfg(any(debug_assertions, feature = "test-hooks"))]` `Mm::break_page` so subsequent accesses fault through the poisoned soft-MMU PTE instead of hitting Window 0 arena mirrors.
- **Why**: Under Tier 2 Direct Arena, `Mm::break_page` poisoned only `self.mmu`, causing Android `bugsKillOnlyTheGuestProcess` to bypass the poisoned PTE and exit `4` instead of raising `Exit::HostFault` (`-SIGSEGV`).
- **Tradeoffs**: Adds zero production overhead while testing soft-MMU fault containment (Tier 2 arena `SIGSEGV` isolation under ART `libsigchain` is covered by `tier2FaultIsolationUnderArtLibsigchain`).
- **Watch out**: Active only in debug/`test-hooks` builds; testing hook #2 while staying inside Direct Arena mode would need a separate arena-side fault hook.
- **Source**: 424dafa8

## Superseded

- ~~Adjacent VMAs joined only for display in maps and in fork's commit estimate (D7 in part, rounds 17, 18)~~ → replaced by **D22** in e03c0cc (2026-11-07)
- ~~The kernel grows the stack only at syscall entry and for signal frames (D9 in part, round 22)~~ → replaced by **D22** in e03c0cc (2026-11-07)
- ~~process_mrelease stays `ENOSYS` until earlyoom and oom_score make it worth doing (b141001 in part)~~ → replaced by **D35** in 39ea702 (2026-11-08)
- ~~FUSE mappings copy the whole range into a memfd at mmap (c008749)~~ → replaced by **D40** in 3957a03 (2026-11-09)
- ~~Guest memory, with the page table, software TLB and OOM killer, is one kernel/mm module (D18, cd53f35)~~ → replaced by **D18** in 44a21b7 (2026-11-11)
- ~~Direct unpruned `Mm::map` memop registration in f2690b02~~ → replaced by **D46** in 9b3b6860 (2026-11-21).
- ~~Bypassing `FileMaps` for `bundled_libc` mappings in 6b59a1b4~~ → replaced by **D47** in c8f01dbf (2026-11-21, cross-module predecessor tagged under kernel/mmu and kernel/exec).
- ~~D18 ownership of fork/copy-on-write and host backing in kernel/mm (cd53f35, 44a21b7)~~ → replaced by **D18**, kernel/cow **D1** and kernel/hostmem **D1** in 610d623f (2026-11-22).
- ~~`Mm::can_write` VMA writability pre-check before kernel writes (D34 in part, 5d7b936)~~ → replaced by **D34** in 15347732 (2026-11-23).
- ~~Excluding Files app writes from the shared mapping coherence policy~~ → replaced by **D37** in 523ae8a9 (2026-11-24)
- ~~Deferring restoration of shrunken shared anonymous mappings~~ → replaced by **D53** in 74584914 (2026-11-24)
- ~~Moving a checked set of existing mappings as the normal way to admit a shared store mapping~~ → replaced by **D37** in f495f2cc (2026-11-24)
- ~~Giving each FUSE mmap a separate memfd and refusing writable sharing~~ → replaced by **D40** in b421eac0 (2026-11-24)
- ~~Allowing a private store mapping to rely on stale backing after a split~~ → replaced by **D37** in 68130f74 (2026-11-24)
- ~~Implementing MADV_POPULATE_READ as an advisory WILLNEED request~~ → replaced by **D49** in 20631a25 (2026-11-25)
- ~~Approximating anonymous VMA joining without anonymous page offsets~~ → replaced by **D22** in 9d0ad1b6 (2026-11-26)
- ~~Expiring page watches alone when truncation or FUSE invalidation unmap fails (D59 in part, f2d15cfd)~~ → replaced by **D59** in e9761fd4 (2026-11-26)
- ~~Always creating a fresh anonymous remnant on `MREMAP_DONTUNMAP` (D22 in part, 9d0ad1b6)~~ → replaced by **D60** in d747205b (2026-11-26)
- ~~Unconditional write-trapping for lazy `anon_vma`, single-page `tmpfs` faults, whole-VMA `FilePages` `mprotect` unmaps, and unconditional `MADV_DONTNEED` soft-PTE zapping (D22 and D54 in part, plus cross-module `kernel/mmu` D8 and `kernel/oom` D2; 9d0ad1b6, 11816722, 71790fde, e6e88b55)~~ → replaced by **D62** in b38371ff (2026-11-27)
- ~~Restoring `mmap_top = DEFAULT_MMAP_TOP` on `demote_direct_arena` (e8e52f6d, pre-Decision commit)~~ → replaced by **D80** in b3dfd8dd (2026-12-27)
- ~~Fixed `4 × 32 GiB` `CANDIDATE_BASES` `ArenaPool`, `32 GiB` initial Direct Arena layout, and `mmap_top < DEFAULT_MMAP_TOP` bottom-up fallback (b3dfd8dd)~~ → replaced by **D80** in 8351a7f3 (2026-12-27)
- ~~Immediate past-cap `PROT_NONE` permanent demotion to Tier 1 (475d63cb in part)~~ → replaced by **D86** in 74c92379 (2026-12-28)
- ~~Excluding out-of-Window-0 anonymous VMAs from `arena_prefers_memfd` (D86 in part, 74c92379)~~ → replaced by **D87** in ac68970a (2026-12-28)

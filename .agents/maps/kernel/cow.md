# kernel/cow Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/cow.md` for the paired decision history (decisions from before the split are D6, D10, D11, D19, D24, D25 and the fork/copy-on-write parts of D15, D16, D18, D20, D22, D31 and D39 in `.agents/decisions/kernel/mm.md`).
>
> Verified: 2026-12-29 (full source-verified refresh; 14 adversarial claims checked: 14 confirmed, 0 partial, 0 refuted, 0 external_unverifiable)

## Responsibilities

`kernel/cow` implements address-space `fork` and lazy-split extent copy-on-write in the soft page tables:

- `Mm::fork`: overcommit estimation (`commit_too_big`), `anon_vma_fork` identity assignment, Direct Arena inheritance (`ForkArenaStats`, `arena_promotable` / `direct_arena_eligible`), per-VMA backing selection and carving (`carve`, `spare_below`), eager copy of I/O-write-pinned anonymous VMAs (`copy_pinned_anon`), and extent-based lending (`lend`, `LendingPlan`);
- fork-family host-extent loans (`Loans` / `LoanTable` / `Loan`) and per-address-space coalesced guest extents (`Cow` / `Borrowed` / `GuestExtent`);
- CoW fault breaking (`cow_break`), owner recall (`recall_range` / `recall_loans`), borrower materialization with leaf-by-leaf rollback (`materialize_range` / `rollback_materialize`), loan return and owner repossession with Direct Arena protection coalescing (`return_loans` / `repossess` / `repossess_arena_protect`);
- CoW hooks for VMA mutations, fills, and teardown (`cow_settle`, `cow_unmap` / `give_back`, `fill_anon_non_cow`, `Cow::cow_ranges` / `cow_entries` / `write_around`, `discard_unlent` / `discard_unlent_in`).

Root: in `core/kernel/src/mm.rs`, the `fork` section (`Mm::fork`, `commit_too_big`, `carve`, `spare_below`) and the `Copy-on-write` section (`MmRef`, `Loan`, `LoanTable`, `Loans`, `OwnerReturns`, `Runs`, `Borrowed`, `Cow`, `GuestExtent`, `LendingPlan`, `StagedLeaf`, extent/run helpers, and CoW `impl Mm` methods except `shootdown` and `shootdown_users`, which belong to `kernel/mmu`).

Outside: VMA syscalls, fault dispatch, `finish_write_probe`, `copy_private_file` / `fill_copy` / `unshare`, `touched_windows`, `Drop for Mm` / `release_cow`, Direct Arena lease/pool internals, and kernel-memory access (`kernel/mm`); host backing, `spare`, `Carved`, `ForkFileView`, deferred release (`kernel/hostmem`); PTE fills, `shootdown` / `shootdown_users`, `quiesce`, `sync`, code groups (`kernel/mmu`); resident accounting, `cow_shared`, `Mm::release` (`kernel/oom`); `clone` and `execve` (`kernel/process`, `kernel/exec`); futexes (`kernel/futex`).

## Key types

- `MmRef` (`Weak<RefCell<Mm>>`) — weak self-handle (`Mm::me`, initialized via `Rc::new_cyclic` in `Mm::into_shared`) stored in `Loan` and `OwnerReturns` without reference cycles.
- `Loan` — host-extent sharing record (`len`, `owner: Option<(MmRef, u64)>` cleared on owner exit, inline `first`, overflow `others: Vec<(MmRef, u64)>`); `users()` returns mapcount.
- `LoanTable` / `Loans` (`Rc<RefCell<LoanTable>>`) — fork-family `BTreeMap<usize, Loan>` keyed by page-aligned host start; `bounds` splits intervals (`split_at`), `join_at` rejoins contiguous extents when `owner`, `first`, and `others` match in order with contiguous guest offsets, `take_range` / `restore_after_recall` bracket recalls, `orphan_range` clears `owner`, and `give_back_range` builds `OwnerReturns`.
- `Borrowed` — borrowed host span (`len`, `host: NonNull<u8>`, `region: Arc<HostRegion>` pinning owner backing past owner unmap or exit).
- `Cow` — per-`Mm` private-anonymous CoW state (`lent: BTreeMap<u64, u64>`, `borrowed: BTreeMap<u64, Borrowed>`, `borrowed_pages: u64` maintained in `insert_borrowed` / `remove_borrowed`). `GuestExtent` splits/coalesces guest extents independently of host splits; adjacent `Borrowed` spans coalesce only with matching `Arc::ptr_eq(&region)` and contiguous host pointers.
- `LendingPlan` — fork staging buffer (`borrowed`, `lent`, `child_runs`, `parent_runs`) declared before `child` so `child` drops before `plan.borrowed`'s `HostRegion` handles on early error.
- `Runs` — coalesces consecutive `(vma_start, guest, host, len)` PTE updates without crossing a VMA boundary.
- `StagedLeaf` — per-2 MiB-leaf materialization record (`addr`, `len`, `prot`, `borrowed`, `own`, `&HostRegion`) for provisional RO->RW upgrade and `rollback_materialize`.
- `ForkArenaStats` (`direct_arena::ForkArenaStats`) — `Arc`-shared per-parent atomic counters (`promoted`, `execed`) lazily initialized on `Mm::fork` (`fork_arena_stats` / `parent_fork_stats`) driving Tier 2 child fast-tracking (`should_fast_track()`).
- `Vma` CoW/fork fields (`kernel/mm`): `accounted`, `noreserve`, `written`, `probe_writes`, `has_anon_vma`, `anon`, `cow`, `fork_view`, `dontfork`, `wipeonfork`, `droppable`, `growsdown`, `anon_pgoff`, `relro_hash`, `ro_prefilled`.

## Public entry points

- **Process creation** (`kernel/process`): `Mm::fork` (`clone` without `CLONE_VM` after `Mm::quiesce`); `Mm::note_fork_exec` (called on non-`vfork` `execve`).
- **Faults and writes** (`kernel/process`, `kernel/mm::Mm::for_each_page`, `kernel/futex`): `Mm::cow_break`.
- **VMA mutations, fills, and teardown** (`kernel/mm`, `kernel/oom`): `cow_settle`, `cow_unmap` / `give_back`, `fill_anon_non_cow`, `Cow::cow_ranges` / `cow_entries` / `write_around`, `discard_unlent` / `discard_unlent_in`, `return_loans`, `LoanTable::{orphan_range, shared_stats}`.

## Data flow / lifecycle

### Address-space fork (`Mm::fork`)

- After `Mm::quiesce`, `Mm::fork` checks commit unless `OVERCOMMIT_MEMORY == 1`: `commit_too_big(ram_and_swap())` skips `!accounted || dontfork`, merges adjacent runs with `same_vma(last, v)`, and returns `ENOMEM` if any merged run exceeds RAM+swap (`limit == 0` disables; mode `2` behaves like `0`).
- Child allocates `plan = LendingPlan::default()` before `Mm::new().into_shared()`, starts with `direct_arena: None` and `direct_arenas: None`, shares `loans`, `files`, and `private_files`, and copies `brk_start`, `brk`, `vdso`/`vdso_svc`, `code`/`data`/`args`/`env`, `membarrier`, `mdwe` (`inherited_mdwe()`, cleared on `mdwe::NO_INHERIT`), `memory_merge`, `auxv`, `exe`/`exe_open`, `dbt_regs`, `memops`, `fills`, `has_private_file_memfds`, `start_stack`, `stack_low`, `compact_layout`, `mmap_top`, and `arena_sparse_high_va`.
- **Direct Arena fork inheritance**: When `(self.direct_arena_eligible || self.arena_promotable) && self.compact_layout && self.mmap_top <= direct_arena::max_arena_size()`, `Mm::fork` lazily initializes `self.fork_arena_stats`, sets `child.parent_fork_stats`, `arena_created_ms`, and `arena_activity`, and sets `child.direct_arena_eligible = true` when `self.direct_arena.is_some() && parent_stats.should_fast_track() && direct_arena::has_newborn_headroom(self.target_arena_size())` (else `child.arena_promotable = true`). Later promotion via `try_promote_direct_arena` increments `promoted`, while non-`vfork` `execve` calls `Mm::note_fork_exec()` (`execed`), disabling fast-tracking for that parent.
- Pre-pass 1 computes `spare_below(s)` for each `growsdown` anonymous VMA (free bytes in `v.region` below `v.host` above any lower VMA sharing the region; `0` if reserved).
- Pre-pass 2 carves (`carve`) non-`dontfork`, non-`growsdown`, non-reserved, non-heap anonymous VMAs `<= FORK_PIECE_MAX` (1 MiB) from one `spare::anonymous` (`MAP_NORESERVE`) region at host-page alignment. Heap is `s == page_up(brk_start) && v.len <= HEAP_RESERVE` (256 MiB).
- Pre-pass 3 (`anon_vma_fork`) walks all parent VMAs (including `dontfork`): calls `finish_write_probe(s, v)` (calling `demote_direct_arena()` after the loop if any VMA returns `true`), computes `own` (`false` for `Shared`; `has_anon_vma && !wipeonfork` for `Anonymous`; for `PrivateFile`, `written` plus `is_memfd_written()` or cached/direct `private_pages` / `has_private_pages`), and assigns `0` when `!own`, `prev`'s nonzero `anon` when adjacent with `same_vma(prev, v)`, else a fresh `ANON_IDS` id.
- Per-VMA pass skips `MADV_DONTFORK` and checks `io_pinned = v.region.has_io_write_pins()`:
  - Reserved, `Shared`, and read-only (`prot & WRITE == 0`) non-tmpfs `PrivateFile` without `io_pinned` share `(v.region.clone(), v.host)`; RO private files set `v.cow = true` on parent and child.
  - Non-shared `PrivateFile` VMAs populate/reuse `v.fork_view` when eligible (`<= FORK_FILE_VIEW_MAX`, no fill, non-tmpfs, `!snapshot`) and call `copy_private_file`.
  - Non-reserved `Anonymous` VMAs take their carved slice, else `spare::anonymous_reserved(HEAP_RESERVE)` for heap, else `spare::anonymous_reserved(below + v.len)` offset by `below`, else `new_anonymous(v.len, writable && !noreserve)`. Written non-`wipeonfork` VMAs queue into `eager_copy` if `io_pinned`, else `cow`. `MADV_WIPEONFORK` and `MAP_DROPPABLE` get zeroed memory with no loans.
  - Child `Vma` clears `locked`, `fork_view`, and `ro_prefilled`, detaches `pages`, sets `cow = v.cow && share`, `written = v.written && !wipeonfork`, `has_anon_vma = (Anonymous && id != 0)`, `anon = id`, and clones remaining metadata (`relro_hash`, `accounted`, `noreserve`, `sealed`, `droppable`, `dontdump`, `wipeonfork`, `growsdown`, `name`, `anon_pgoff`).
- `copy_pinned_anon` copies `eager_copy` VMAs (borrowed runs from owner memory; own touched runs over `[start, end)` for `<= LEND_ALL_MAX` or `touched_windows(start)` via `memfd_touched_pages` / `touched_pages`) and installs PTEs via `child.mmu.fill_shared` + `note_present` (including `prot == 0` entries for `PROT_NONE`).

### Lending and copy-on-write

- **Lending (`lend`, `LendingPlan::map`)**: VMAs `<= LEND_ALL_MAX` (64 KiB) lend `[start, end)`; larger VMAs walk `touched_windows(start)` (2 MiB `LEAF_SPAN` windows with present PTEs or CoW ranges, merged up to `WINDOW_MAX` = 1 GiB) and sample `HostRegion::touched_pages` (`SEEK_DATA`/`SEEK_HOLE` on `memfd`, `/proc/self/pagemap` otherwise; full own gap if unavailable). Borrowed spans re-lend directly from the original owner (`new = false`); already-lent spans lend again (`new = false`); dirty own runs emit `new = true` into `plan.lent` and `plan.parent_runs`. `LendingPlan::map` maps `child_runs` RO first (`cow_map_shared`), then downgrades `parent_runs` RO in `parent.mmu` and coalesces contiguous same-prot `parent.arena_protect` calls via `pending_prot`; on error at parent run `i`, it flushes `pending_prot` and restores `&runs[..=i]` to `mmu_prot(v.prot)` (`protect_shared` and `parent.arena_protect`) before returning `ENOMEM`. On success, `fork` publishes `LoanTable` (`insert_new` / `lend_range`), `child.cow.borrowed`, `self.cow.lent`, and `self.dirty |= !plan.lent.is_empty()`.
- **Breaking CoW (`cow_break`)**: requires writable `Anonymous` VMA. Borrowed pages run `materialize_range(page, PAGE_SIZE, true).is_ok()`. Lent pages run `recall_range(page, page + PAGE_SIZE).is_ok() && mmu.translate(page, prot::WRITE).is_some()` (if `repossess` fails `protect_shared`, the loan is already removed and fault paths retry via `try_fault_in` / `fault_in`, while `Mm::for_each_page` returns `EFAULT`). In `task::handle`, a successful `cow_break` then calls `ensure_arena_mirrored_for`.
- **Borrower materialization (`materialize_range`, `rollback_materialize`)**: walks `cow.borrowed_in` clipped by `anon_parts` and split at 2 MiB `leaf_chunks`. Copies `borrowed -> own`, unmirrors any active Direct Arena mapping (`arena_op_with_relief(|a| a.unmirror(at, chunk))`) *before* installing `own` PTEs or returning the loan, and maps `own` via `cow_map_shared` (`full` for single page; `full & !WRITE` provisionally when `len > PAGE_SIZE`). On error (including Direct Arena unmirror failure), `rollback_materialize` restores `&staged[..len - 1]` to `borrowed` RO, runs `shootdown()` if any leaf was mapped, coalesces contiguous `own` slices per `&HostRegion`, and calls `discard_region_host` when `!has_io_write_pins()`. On success, multi-page upgrades writable leaves via `protect_shared`, removes `[gva, gva + len)` from `cow.borrowed`, runs `shootdown()`, and calls `return_loans(returned, notify)`.
- **Owner recall (`recall_range`, `recall_loans`)**: snapshots `cow.lent_in(start, end)`, walks `anon_parts` (removing stale non-anonymous `lent` gaps), and detaches `[host, host + len)` via `LoanTable::take_range`. Each surviving borrower runs `mm.borrow().materialize_range(addr, len, false)` (`notify = false`). On error, `recall_borrowers` keeps remaining borrowers, `restore_after_recall` reinserts failed/unattempted loans and runs `join_at`, `repossess(&done)` restores the completed prefix, and `recall_range` returns the error.
- **Loan return and repossession (`return_loans`, `repossess`, `repossess_arena_protect`)**: `give_back_range` splits `LoanTable` bounds, removes the borrower, joins edges when borrowers remain, or deletes the empty `Loan` and queues `(owner, ranges)` when `notify`. Surviving owners call `owner.borrow().repossess(&ranges)`, removing `cow.lent`, upgrading soft-MMU via `protect_shared` in VMA-bounded `Runs` (without shootdown), and upgrading Direct Arena mirrors (`arena_op_with_relief(|a| a.protect(...))`): when `has_arena && runs.runs.len() > 1`, `repossess_arena_protect` sorts runs, merges adjacent same-protection runs and `<= REPOSSESS_BRIDGE_MAX` (64 KiB) non-CoW gaps inside written non-probe anonymous VMAs before dropping `self.cow`, and issues merged `arena.protect` calls (relying on `MirrorMap::protect_range` to skip unmirrored `PROT_NONE` holes).

### VMA mutations, faults, kernel I/O, and teardown

- `munmap` (`MAP_FIXED`, `mremap` shrink/fixed-target, `brk` shrink): calls `mmu_prepare_unmap`, `cow_unmap` (recalling lent pages and detaching borrowed extents), `try_retain_munmap_slab` (rejecting `!borrowed.is_empty()` or `v.cow`), unmaps PTEs/Direct Arena, and calls `give_back` (`shootdown()` + `return_loans(..., true)`).
- `mprotect` (`set_protection`): unshares `PrivateFile` `v.cow` on write gain; for `Anonymous`, skips write probing on CoW VMAs, calls `cow_entries` when `new != 0` to install `old & !WRITE` PTEs on CoW extents, protects with `effective & !WRITE`, prefills holes up to `eager_len()` if `old == 0`, calls `write_around` on `non_cow_runs`, and updates Direct Arena around `arena_cow_intervals` without breaking CoW.
- `mremap` (`move_range`), `MADV_DONTNEED`, `MADV_POPULATE_WRITE`, writable `mlock` / `MAP_POPULATE`, `write_kernel` / `write_force`, `promote_anon_to_memfd` (recall), and writable `Mm::pin_io` (capped at `COW_PIN_MAX` = 64 KiB) call `cow_settle` (`recall_range` then `materialize_range`).
- `Mm::for_each_page` calls `cow_break`; `try_fault_in` / `fault_range` install RO CoW PTEs (`cow_map_shared`); `fill_anon_non_cow` fills non-CoW holes and copies/touches borrowed pages.
- `Mm::release` (`kernel/oom`): remaps non-exec, non-reserved `borrowed` leaf chunks (per-page fallback on `ENOMEM`) to own backing, calls `arena_unmirror` and `give_back`, and calls `discard_unlent_in` (preserving lent and un-remapped borrowed pages, skipping `io_write_pins`).
- `Drop for Mm` (`release_cow`): drops `direct_arena` first (unmirroring RO borrowed mirrors), calls `return_loans(cow.borrowed, true)` without shootdown, orphans `cow.lent` in `LoanTable` (`orphan_range`), and calls `discard_unlent` (skipping `io_write_pins`). Orphaned loans stay RO even for a sole surviving borrower.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process`: `Mm::fork`, `Mm::note_fork_exec`, `maybe_promote_direct_arena`; task fault path calls `cow_break` then `ensure_arena_mirrored_for`.
- `kernel/mm`: `cow_break`, `cow_settle`, `cow_unmap` / `give_back`, `fill_anon_non_cow`, `Cow::cow_ranges` / `cow_entries` / `write_around`, `discard_unlent` / `discard_unlent_in`, `return_loans`, `LoanTable::orphan_range`, `Cow` queries.
- `kernel/futex`: `writable_word` calls `cow_break`.
- `kernel/oom`: `LoanTable::shared_stats`, `Cow` extent/count queries, `Mm::release` (`leaf_chunks`, `cow_map_shared`, `give_back`, `discard_unlent_in`).

### Outbound

- `kernel/mm`: `Mm` fields, `same_vma`, `finish_write_probe`, `demote_direct_arena`, `insert_vma`, `copy_private_file` / `fill_copy`, `unshare`, `touched_windows`, `arena_protect` / `arena_op_with_relief` / `arena_unmirror`, `ArenaLease::{protect, unmirror}`, `ForkArenaStats`, `OVERCOMMIT_MEMORY`, `ANON_IDS`.
- `kernel/hostmem`: `HostRegion::{has_io_write_pins, is_memfd, is_memfd_written, touched_pages}`, `ForkFileView`, `spare::{anonymous, anonymous_reserved}`, `Carved`, `Mm::new_anonymous`, `discard_region_host`, `copy_nonzero_pages`.
- `engine/mmu`: `Mmu::{map_shared, fill_shared, protect, protect_shared, translate, next_present, invalidate_page_watches}`.
- `kernel/mmu`: `shootdown`.
- `hal`: `ram_and_swap`, `page_size`, `touched_pages`, `memfd_touched_pages`, `has_private_pages`, `private_pages`.

## Invariants and gotchas

- **Plan declaration order in `Mm::fork`**: `plan: LendingPlan` must be declared before `shared` / `child` so early errors drop `child` (and its `Mmu` PTEs) before `plan.borrowed`'s `Arc<HostRegion>` handles.
- **Direct Arena unmirror before remap/return**: `materialize_range` unmirrors `[at, at + chunk)` before `cow_map_shared` and `return_loans` so an owner cannot regain write access while a borrower still mirrors the page in its Direct Arena; `Drop for Mm` drops `direct_arena` before `release_cow`.
- **Leaf-level atomicity and `protect_shared` infallibility**: `materialize_range` maps multi-page leaves provisionally RO so leaf tables are allocated ahead of the post-loop `protect_shared` upgrade (and `rollback_materialize` restore).
- **`io_write_pins` safety**: `rollback_materialize` skips `discard_region_host` when `run[0].region.has_io_write_pins()` is true, and `Mm::fork` uses `copy_pinned_anon` instead of CoW lending/sharing for pinned VMAs.
- **Unmap -> shootdown -> return ordering**: `cow_unmap` + `give_back` must unmap/unmirror guest PTEs and `shootdown()` before returning loans to owners; `repossess` needs no shootdown.
- **`cow_break` false-negative on `repossess` demotion OOM**: `cow_break` on a lent page returns `false` if `repossess`'s `protect_shared` fails even though the loan is already gone; fault callers retry via `try_fault_in` / `fault_in`, whereas `Mm::for_each_page` returns `EFAULT`.
- **`fork` inheritance changes**: `Mm::fork` copies `arena_sparse_high_va` and no longer checks `arena_size_for_end(highest_vma_end())` when setting `arena_promotable` / `direct_arena_eligible`; `Vma::relro_hash` is preserved across `fork` while `ro_prefilled`, `locked`, and `fork_view` reset.
- **`dontfork` in `anon_vma_fork`**: `anon_vma_fork` iterates `&self.vmas` without skipping `v.dontfork` (so `finish_write_probe` still runs on them), while `can_merge` prevents merging `anon` ids across `dontfork` boundaries.

## Open questions

- `LendingPlan::map` caches `let has_arena = parent.direct_arena.is_some()` before iterating `parent_runs`; if an `arena_protect` call fails and demotes `parent.direct_arena` mid-loop, subsequent iterations still build `pending_prot` and invoke `arena_protect` (a no-op because `arena_op_or_demote` checks `self.direct_arena.is_some()`). Whether caching `has_arena` is solely a fast-path check for non-arena processes cannot be confirmed from source comments alone.

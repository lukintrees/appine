# Fork and copy-on-write (kernel/cow) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/cow"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on kernel/cow made before it was split from kernel/mm keep their `kernel/mm` tags and live in `.agents/decisions/kernel/mm.md`: D6, D10, D11, D19, D24, D25 and the fork/copy-on-write parts of D15, D16, D18, D20, D22, D31 and D39.

## Active

### D1: Fork and copy-on-write have a dedicated module

- **What**: kernel/cow owns the `fork` section (`Mm::fork`, `commit_too_big`, `carve`, `spare_below`) and the `Copy-on-write` section (`MmRef`, `Loan`, `LoanTable`, `Loans`, `OwnerReturns`, `Runs`, `Borrowed`, `Cow`, `GuestExtent`, `LendingPlan`, `StagedLeaf` and CoW `impl Mm` methods including `copy_pinned_anon`, except `kernel/mmu`'s `shootdown` and `shootdown_users`) in `core/kernel/src/mm.rs`, verified against current source in `.agents/maps/kernel/cow.md`.
- **Why**: Fork and copy-on-write across two contiguous sections of `mm.rs` needed a focused, source-verified map and an updated registry boundary after lazy-split extents replaced `PageHasher`.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/kernel/mm.md`, section boundaries inside `mm.rs` live in `.agents/MODULES.md`, and the refreshed map grew to 17,335 B (37.6% of budget) to capture extent and rollback invariants.
- **Watch out**: Changes to `mprotect`, `munmap`, `mremap`, `MADV_DONTNEED`, `Mm::write`, futex writes, `has_io_write_pins`, `shootdown`/`shootdown_users` or fork carving require reading `kernel/cow` alongside `kernel/mm`, `kernel/mmu` or `kernel/hostmem`.
- **Source**: 610d623f, f89d75eb

### D2: Copy-on-write lending publishes only completed page-table transitions

- **What**: Prepare parent and child mappings before publishing loans, retain ownership on failure, and use ordered non-CoW runs and shared failpoints to verify rollback.
- **Why**: A borrower must never retain a mapping to memory already returned to its owner.
- **Tradeoffs**: Fork needs staging storage and recall can return ENOMEM.
- **Watch out**: Drop the child MMU before releasing staged region handles.
- **Source**: 2609ab43, 9d9c5c7f, bb31dbda, 33e95609

### D3: Fork retains backing identities while copying private file pages

- **What**: Inherit cached descriptors and executable pins, remap the pinned file, and copy pages marked private through rounded EOF.
- **Why**: Children need private writes and stable executable references even after unlink or rename.
- **Tradeoffs**: Fork inspects page state and copies private data.
- **Watch out**: Same-value writes still count as private.
- **Source**: 68b70897, 93a9b204, 71790fde, 11816722

### D4: Fork preserves sticky private-memory accounting

- **What**: Carry accounted state through fork and VMA edits once a reserving private write mapping acquires it.
- **Why**: Removing write access does not release the original accounting contract.
- **Tradeoffs**: VMA metadata must survive splits and moves.
- **Watch out**: Forced kernel writes must not acquire this accounting bit.
- **Source**: 9d0ad1b6

### D5: Small writable private-file fork views are pooled and `private_pages` sampling is shared

- **What**: Pool one released `ForkFileView` per small (`<= 64 KiB`) writable `PrivateFile` VMA, share one `appine_hal::private_pages` sample between `anon_vma_fork` and `copy_private_file`, and finalize `probe_writes` before fork lending.
- **Why**: Per-VMA host `mmap`, `fstat`, and repeated pagemap sampling on small writable private-file VMAs regressed `spawnbench` `fork`/`exec` latency by 13–20%.
- **Tradeoffs**: Retains at most one idle 64 KiB file mapping per fork family's small writable private-file VMA until the parent VMA drops.
- **Watch out**: Returning a `ForkFileView` without first discarding its prior user's pages via `MADV_DONTNEED` would leak dirty private data to the next forked child.
- **Source**: b38371ff

### D6: Fork inherits memory policy and VMA names and starts droppable pages at zero

- **What**: Copy the memory-merge flag and inheritable MDWE mask to the child, and preserve VMA names, seals and the no-reserve, wipe-on-fork and dump exclusions of droppable mappings.
- **Why**: A child must retain the parent's mapping policy while reading zeroes from droppable pages without a CoW loan or commit charge.
- **Tradeoffs**: Fork copies the per-address-space policy fields and uses the existing VMA clone for per-mapping state.
- **Watch out**: Clear the entire child MDWE mask when `PR_MDWE_NO_INHERIT` is set and preserve named, sealed and droppable mappings on any path that bypasses `Vma::clone`.
- **Source**: d72bdef7, 3dbd72b8

### D7: Copy-on-write loans and address-space sets track coalesced lazy-split extents

- **What**: Replace per-4 KiB-page CoW maps with a non-overlapping host-extent `LoanTable` (`BTreeMap<usize, Loan>` supporting lazy `split_at` and multi-borrower `join_at`) paired with coalesced guest-extent `Cow::lent`/`Cow::borrowed` maps, VMA-clipped `anon_parts` walks in `repossess`/`recall_range`/`release_cow`, and per-2 MiB-leaf provisional read-only materialization with shootdown-ordered host discard on `ENOMEM` rollback and boundary rejoin on `recall_range` `ENOMEM`.
- **Why**: Per-page `Loans` hashing, `Cow` set entries, `Arc<HostRegion>` clones, and `anon_vma()` lookups dominated fork-and-exit latency on multi-MiB dirty VMAs and broke 2 MiB L2 superpages unnecessarily.
- **Tradeoffs**: Single-page CoW breaks allocate small `BTreeMap` nodes on range splits, and multi-leaf `materialize_range` runs a final `protect_shared` pass to upgrade provisional read-only leaves to read-write after all leaves succeed.
- **Watch out**: Extent splitting and clipping across `mprotect`-split VMAs, multi-generation re-lending, and partial OOM rollback paths must preserve strict alignment between `LoanTable` and `Cow` extents.
- **Source**: bfd0c20a

### D8: Opt-in CoW guest zygote (D8-c) is deferred

- **What**: Mark Direction D8-c (an opt-in userspace CoW guest zygote built on `Mm::fork` and `CodeGroup`) as deferred across `docs/dbt-cold-start-directions.md` while keeping its design notes intact for future work.
- **Why**: Single-threaded `fork()` boundary constraints, state-isolation and shell-signal proxying complexity, and idle Android memory footprint outweigh its value for current target workloads.
- **Tradeoffs**: Forgoes sub-20 ms opt-in spawn latency for repeated short-lived interpreter or GUI toolkit launches in the near term.
- **Watch out**: Revisit D8-c only if repeated short-lived CLI or interpreter startup becomes a higher priority than steady-state performance or Day-1 `.dbt` distribution.
- **Source**: 218c7636

### D9: `Mm::fork` inherits `mmap_top` and `compact_layout` unconditionally from the parent

- **What**: `Mm::fork` preserves both `child.mmap_top = self.mmap_top` and `child.compact_layout = self.compact_layout` unconditionally so forked children of Direct Arena address spaces stay inside the compact `< 4 GiB` canonical window and spill bottom-up above the arena instead of jumping to `128 TiB`.
- **Why**: Resetting `child.mmap_top` to `DEFAULT_MMAP_TOP` exposed forked children of Direct Arena processes (such as Scudo-initialized heaps) to the same `128 TiB` virtual-address discontinuity as demotion, and explicit `compact_layout` inheritance keeps compact placement scoped strictly to Direct Arena-originated address spaces.
- **Tradeoffs**: Non-exec'ing forked children remain in the compact `[1 GiB, 3.5 GiB)` canonical window until `execve` creates a fresh `Mm` or lazy fork promotion runs.
- **Watch out**: Keep `compact_layout` synchronized with `mmap_top` whenever future fork or exec layout resets are added.
- **Source**: b3dfd8dd, 8351a7f3

### D10: Forked children promote lazily into Tier 2 Direct Arena while unmirroring borrowed extents before loan returns

- **What**: `Mm::fork` keeps its existing `carve` and CoW lending path while marking eligible children `arena_promotable` with `arena_created_ms` and `ArenaActivity` when the parent has a compact Direct Arena-compatible layout and all VMAs fit `max_arena_size()`, while `materialize_range`, `Mm::release`, and `Drop for Mm` unmirror borrowed Direct Arena ranges before returning loans (rolling back `ENOMEM` via `rollback_materialize` without dropping the loan).
- **Why**: Clearing Direct Arena eligibility permanently at `fork` trapped ForkServer-spawned browser workers on Tier 1, whereas eagerly allocating `memfd`s or buddy blocks in `Mm::fork` would regress short-lived `fork + exec` latency.
- **Tradeoffs**: Eligible parents pay one `Arc<ArenaActivity>` allocation and one `monotonic_ms()` read in `Mm::fork`, and children execute their first 256 exits or 20 ms of CPU on Tier 1 before promoting.
- **Watch out**: Any future path that removes or returns `cow.borrowed` extents without first unmirroring an active Direct Arena could expose owner writes through a stale read-only borrowed mirror.
- **Source**: 8e723fcd

### D11: `LendingPlan::map` coalesces `arena_protect` ranges and proven Zygote parents fast-track children to Tier 2

- **What**: `LendingPlan::map` merges contiguous same-`ro` runs before calling `parent.arena_protect`, and `Mm::fork` tracks per-parent `ForkArenaStats` (`FORK_FAST_TRACK_MIN_PROMOTES = 2`, `execed == 0`) to attach subsequent children directly to Tier 2 whenever `has_newborn_headroom` holds.
- **Why**: Uncoalesced per-extent `parent.arena_protect` calls emitted tens of thousands of host `mprotect` syscalls during VS Code forks, and Zygote or ForkServer children still paid a transient Tier 1 bridge before lazy promotion.
- **Tradeoffs**: A parent's first two children still follow the lazy promotion path to establish its non-exec pattern before fast-tracking activates on child three onward.
- **Watch out**: A parent that promotes two non-exec children and later switches to `fork + exec` pays one extra Tier 2 attachment before `note_fork_exec()` permanently disables fast-tracking on that parent.
- **Source**: 19cfdd87

### D12: `Mm::repossess_arena_protect` sorts and coalesces contiguous and small non-CoW gaps before `arena.protect`

- **What**: `Mm::repossess` delegates multi-run protection upgrades to `Mm::repossess_arena_protect`, which sorts successful `mmu.protect_shared` runs, coalesces contiguous same-protection VMAs and same-VMA `<= 64 KiB` gaps with no remaining `lent`/`borrowed` extents in written non-probe anonymous VMAs, drops the `self.cow` borrow, and issues one `arena.protect` per merged interval while keeping a zero-allocation fast path for `<= 1` run.
- **Why**: Uncoalesced per-run `arena.protect` calls in `Mm::repossess` cost ~68 ms of BKL time across ~69,800 calls during VS Code startup and 5.1 ms in Chromium startup.
- **Tradeoffs**: Multi-run repossess paths add complexity and an `O(k log k)` sort over returned runs when a Direct Arena is attached.
- **Watch out**: Gap bridging must never span pages that remain `lent`, `borrowed`, unwritten, or listed in `probe_writes`.
- **Source**: e81b64de

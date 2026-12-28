# Tier 2 Direct Arena Dynamic Upgrade Plan

## 1. Context and Problem Statement

Tier 2 (`Tier::DirectArena`) accelerates AArch64-to-AArch64 DBT execution on 4 KiB-page ARM64 hosts by mirroring a guest process's file- and `memfd`-backed VMAs 1:1 into a reserved host VA window `[H_BASE, H_BASE + ARENA_SIZE)` so translated loads and stores bypass the software TLB.

After commit `b3dfd8dd` fixed three correctness and livelock bugs blocking Firefox Wayland startup, device verification on Android (`SM-S9110`, 39-bit / 512 GiB host VA) showed that Firefox launches cleanly in ~5 s—but **all five resident Firefox processes end up running on Tier 1 (soft-MMU)** by the time the first frame renders.

### 1.1 Empirical Observations (`SM-S9110`)

- **Process fan-out during Firefox cold start**: From launch to first Wayland frame (`~3.5 s`), Firefox spawns ~9 processes:
  - **2 `execve`d Firefox processes**: Main process (`pid 135`) and ForkServer.
  - **>= 3 `fork()`-only Firefox children** spawned by ForkServer without `execve`: RDD Process (`pid 349`), Socket Process, and Web Content / Privileged About (growing to 6–8+ resident processes as tabs and preallocated content processes start).
  - **4 short-lived `execve`d helpers**: `gfxtest` (GPU probe) and 3 `bwrap` invocations (2 of which `execve` into `glycin-image-rs` and `glycin-svg`).
  - Logcat reports `Tier 1: demoted 1 conflicting range(s) in code group of inode 3161 (5 members, 110 ranges remain)`—`CodeGroup` is Tier 1 soft-MMU only, confirming every Firefox process fell back to Tier 1.
- **Host VA headroom**: Inspecting `/proc/<pid>/maps` on the same 39-bit Android host shows host mappings concentrated below `~3.7 GiB` (`0x00_ebad_7000`) and above `~398 GiB` (`0x63_7c93_a000`), leaving **~394 GiB of contiguous free host VA** in between.

### 1.2 Structural Bottlenecks in the Current Design

1. **Coarse fixed slots (`4 x 32 GiB`)**: `MAX_SLOTS = 4` (`core/kernel/src/direct_arena.rs`) is forced by baking `H_BASE` into single-cycle `ORR Xd, Xn, #imm` instructions (`core/engine/src/c/dbt_translate.c`), which require 32 GiB-aligned contiguous bit-run logical immediates separated by `64 KiB` guard bands. Most processes use < 2 GiB of VA, leaving > 90% of each 32 GiB slot empty while capping concurrency at 4 processes across the entire guest OS.
2. **Indiscriminate eager allocation + FIFO permanent eviction**:
   - Every `execve` immediately claims a slot on first instruction in `Mm::code_space_with_arenas` (`core/kernel/src/mm.rs`), so 5 ms helpers (`bwrap`, `glycin-*`, `awk`, `sh`) compete directly with Firefox.
   - `ArenaOwners::touch` is called only inside `if self.code_space.is_none()` immediately after `record`, so `OWNER_SEQ` never updates after creation—making eviction **FIFO by birth time** rather than LRU. Firefox's main process always has the lowest `seq`.
   - Victim selection (`!mm.any_user_in_guest()`) treats any foreground process momentarily blocked in `epoll_wait`/`futex`/`poll` (or waiting on `bwrap`) as an evictable sleeping daemon.
   - Eviction invokes `Mm::demote_direct_arena()`, which **permanently** clears `direct_arena_eligible = false`. Even milliseconds later when `bwrap` exits and all 4 slots sit empty, Firefox stays on Tier 1 forever.
   - Similarly, if `acquire_or_evict` returns `None` while all 4 slots are actively `in_guest`, `code_space_with_arenas` caches a Tier 1 `CodeSpace` while leaving `direct_arena_eligible = true`—never retrying Tier 2 while still paying `memfd` allocation overhead on every `mmap`.
3. **Hardcoded `H_BASE` prevents code sharing and disk caching**:
   - Because each slot's `H_BASE` is baked into translated code (`ORR #imm`, `M_LITERAL`, `dbt_loop.c`, `dbt_routines.c`), Tier 2 skips `CodeGroup`, `templates`, and `DbtDiskCache` completely (`core/kernel/src/mm.rs`, `core/engine/src/c/dbt_disk.c`).
   - Even if 5 Firefox processes held Tier 2 slots simultaneously, they would duplicate 5x translation CPU time and 5x W^X code-cache memory for `libxul.so`, and lose warm-start `.dbt` prewarming.
   - Moving a process to another slot requires discarding its entire `DbtSpace`.
4. **`Mm::fork()` unconditionally excludes child processes**:
   - `Mm::new()` sets `direct_arena_eligible = false` and `Mm::fork()` never enables it.
   - Every ForkServer-spawned process (Web Content, RDD, Socket—where the heaviest JS, layout, Canvas, Wasm, and media CPU work lives) is born permanently on Tier 1.

---

## 2. Target Architecture

The upgrade decouples **translated code**, **host VA window placement/size**, and **process lifecycle** along four axes:

### 2.1 Dual-Register Position-Independent Direct Arena Codegen

Instead of baking `H_BASE` and a fixed 35-bit shift into JIT code, Tier 2 uses two dedicated stolen callee-saved registers—**`ARENA_BASE`** and **`ARENA_MASK`**—scoped strictly to Tier 2 register profiles so Tier 1 pays zero register-pressure cost:

| Profile | Existing Stolen Regs (`CTX, T0, T1, T2, SP` + `X18`) | Added Tier 2 Regs (`ARENA_BASE`, `ARENA_MASK`) |
| --- | --- | --- |
| `Default` (Tier 1) | `X28, X16, X17, X27, X26` (+ `X18`) | None |
| `DefaultArena` (Tier 2) | `X28, X16, X17, X27, X26` (+ `X18`) | `X25`, `X24` |
| `Go` (Tier 1) | `X25, X21, X22, X23, X24` (+ `X18`) | None |
| `GoArena` (Tier 2) | `X25, X21, X22, X23, X24` (+ `X18`) | `X20`, `X19` |

Notes on register choice and instruction sequence:
- Measurements documented in `core/engine/src/c/dbt_internal.h` show `X19–X25` combined account for `< 1.5%` of instructions in C/C++ compilers (register allocators assign from low numbers up); `X24`/`X25` are the coldest callee-saved GPRs in AAPCS64.
- `emit_operands_slow` in `core/engine/src/c/dbt_translate.c` already handles > 3 distinct stolen operands cleanly (`if (nmap == 3) return false;` -> Tier 0 fallback).
- Guest loads/stores must **not** modify `NZCV`. Using `ARENA_MASK = arena_size - 1` (for any power-of-two `arena_size` in `{4 GiB, 8 GiB, 16 GiB, 32 GiB, 64 GiB}`):

```asm
bic  T1, Rn, ARENA_MASK   ; non-zero iff Rn >= arena_size, kernel VA, or TBI0-tagged; preserves NZCV
cbnz T1, R_INTERP         ; bail to Tier 0; preserves NZCV
add  T2, Rn, ARENA_BASE   ; arbitrary alignment (no ORR logical-immediate constraint); preserves NZCV
ldr  Rt, [T2, #imm]
```

This matches the current `lsr + cbnz + orr` in instruction count (3 instructions), latency, and NZCV preservation while delivering three properties:
1. `ARENA_BASE` requires no ARM64 logical-immediate contiguous bit-run alignment.
2. `arena_size` can grow dynamically (`4 GiB -> 8 GiB -> 16 GiB -> 32 GiB`) with **zero JIT invalidation**.
3. Processes with different `ARENA_BASE` and `ARENA_MASK` values execute **bit-identical machine code**, enabling full cross-process `CodeGroup` and `.dbt` disk-cache sharing.

### 2.2 Dynamic Host VA Buddy Pool (4 GiB Baseline, Adaptive Superblocks, Shared-Boundary Guards)

Replace the fixed 4-slot `ArenaPool` with a lazy, multi-superblock power-of-two **buddy allocator** sized safely for mainstream 39-bit Android devices as well as 48-bit hosts:

- **Adaptive lazy superblock budget (zero extra VA risk vs. today)**:
  - Rather than grabbing `256 GiB` up front (which could squeeze host mappings on 39-bit Android devices where OEM GPU drivers, Scudo, or ASLR already consume `180–220 GiB`), reserve power-of-two superblocks **lazily on demand** (`32 GiB` or `64 GiB` chunks, falling back to `16 GiB` superblocks on heavily fragmented 39-bit devices, each flanked by outer `64 KiB` `PROT_NONE` guards).
  - **39-bit host soft cap**: **`128 GiB`** default (identical total VA footprint to the existing `4 x 32 GiB` pool already proven on Android, while unlocking up to **32 concurrent `4 GiB` arenas**, or e.g. `1 x 32 GiB + 2 x 16 GiB + 2 x 8 GiB + 12 x 4 GiB = 17` mixed concurrent arenas). Optionally extend up to `160–192 GiB` only when probing confirms `>= 128–160 GiB` of host VA headroom remains free.
  - **48-bit host soft cap**: **`256 GiB+`** (ample headroom inside 256 TiB).
  - **Graceful degradation & reclamation**: Even if a fragmented 39-bit device can only reserve `64 GiB`, the buddy pool still serves **16 concurrent `4 GiB` arenas**. Completely idle superblocks beyond the primary superblock can be `munmap`ped back to the host during `trim_memory`.
- **Exact power-of-two coalescing with zero wasted guard gaps**:
  - Every arena block `[base, base + L)` enforces a mirrorable interior `[64 KiB, L - 64 KiB)` (`GUARD_BYTES = 64 KiB`).
  - `[0, 64 KiB)` is never mirrored (already unmapped for standard Linux processes; any `CAP_SYS_RAWIO` mapping below `64 KiB` cleanly stays unmirrored and single-steps via Tier 0).
  - `[L - 64 KiB, L)` is never mirrored (`STACK_TOP_DIRECT` is capped at `L - 64 KiB` and `mirror_fd` rejects `end > L - 64 KiB`).
  - Because `ARENA_INLINE_IMM_MAX = 32 KiB < 64 KiB`, an out-of-bounds positive offset from adjacent block A (`base_A + L_A - 1 + 32 KiB < base_B + 64 KiB`) lands inside block B's unmirrored `[0, 64 KiB)` `PROT_NONE` band, and a negative offset from block B (`base_B - 32 KiB >= base_A + L_A - 64 KiB`) lands inside block A's unmirrored `[L_A - 64 KiB, L_A)` `PROT_NONE` band.
  - Because `guard.c` checks `si_addr` against the **faulting thread's own** `[arena_base - 64 KiB, arena_base + arena_size + 64 KiB)`, guard-band faults always attribute cleanly to the faulting thread (`APPINE_ARENA_RECOVER_STEP_TIER0`) with zero cross-process leakage.

### 2.3 Compact 4 GiB Initial Guest Layout and Elastic Relocation

To let every process start in a `4 GiB` arena and grow seamlessly without changing guest pointers or breaking span-indexed allocators like Scudo:

- **Initial guest VA layout** (for all Direct Arena eligible processes):
  - `MIN_ARENA_SIZE = 4 GiB` (`0x1_0000_0000`), `MAX_ARENA_SIZE = 32 GiB` (or `64 GiB` if a superblock supports it).
  - `ET_DYN_BASE_DIRECT = 256 MiB` (`0x1000_0000`), leaving `768 MiB` for the main executable and `brk` growth before the canonical `.so` window.
  - Canonical Build-ID `.so` window: `[1 GiB, 3.5 GiB)` (`2.5 GiB` wide, `1,280` 2 MiB slots—fits Firefox's `libscudo.so` 512 MiB `.bss` + `libxul.so` ~200 MiB + system libraries ~300–400 MiB, while guaranteeing identical `.so` VAs across all processes for `CodeGroup` and `.dbt` sharing).
  - `STACK_TOP_DIRECT = 4 GiB - 64 KiB` (`0x0_ffff_0000`), `MIN_GAP_DIRECT = 256 MiB`, `MAX_GAP_DIRECT = 384 MiB` (ensuring `mmap_top >= 3.625 GiB - 64 KiB > 3.5 GiB` even under `RLIMIT_STACK == unlimited`, so every canonical `.so` slot always fits below `mmap_top`).
- **Bottom-up growth and elastic relocation**:
  - When a process exhausts space below `mmap_top` (`< 4 GiB`), `Mm::find_free` grows contiguously bottom-up from `4 GiB` (already implemented in `b3dfd8dd` for `ARENA_SIZE`).
  - Whenever an allocation, `mremap`, or `brk` pushes `end > current_arena_size - 64 KiB` (and `end <= MAX_ARENA_SIZE - 64 KiB`), instead of demoting to Tier 1, `Mm::grow_direct_arena(end)` runs:
    1. Round up target `new_size` to the next power of two (`8 GiB`, `16 GiB`, `32 GiB`, ...).
    2. Acquire a `new_size` block from the buddy pool (evicting cold owners if needed).
    3. `quiesce_except(current)` on sibling threads.
    4. Mirror active VMAs into the new block (`arena_mirror_all_vmas()`—zero data copy, same backing fds/memfds; ~1–3 ms once for a large Firefox process).
    5. Swap `self.direct_arena` (dropping the old block back into the buddy pool) and bump a lightweight **`arena_generation`** (without dropping `self.code_space` or invalidating any JIT code!).
    6. Threads reload `(arena_base, arena_size)` on guest re-entry and resume immediately.
  - Only if `end > MAX_ARENA_SIZE - 64 KiB` or no larger buddy block can be obtained does the process demote to Tier 1.

### 2.4 Demand-Driven Admission, Reversible Eviction, and Lazy `fork()` Promotion

- **Cold start / short-lived processes**: Do not allow newborn/short-lived processes (`bwrap`, `awk`, `sh`) to evict active long-lived processes. When the buddy pool has ample free blocks, `execve`d processes may acquire a `4 GiB` arena immediately (or after a short warmup threshold); when the pool is under contention, admission is gated on recent CPU/execution activity, and eviction selects by **true LRU / activity timestamp** rather than creation-time FIFO.
- **Reversible eviction & long-idle reclaim**: Split `Mm::evict_direct_arena()` (pool pressure or idle reclaim) from `Mm::demote_direct_arena()` (permanent incompatibility: VA > `MAX_ARENA_SIZE` or host `mmap`/`mprotect` failure). Eviction releases the host VA window and clears `direct_arena`, switching the process temporarily to Tier 1 while keeping `direct_arena_eligible = true` (and leaving shared `CodeGroup` translations intact!) so it automatically re-acquires an arena on demand when it becomes active again. Short millisecond-scale sleeps (`epoll_wait`/`futex`/VSync/IPC) keep their arena to avoid `mmap` thrashing, whereas processes continuously idle beyond a long-sleep threshold (e.g., `30–60 s` with zero guest execution) or all sleeping owners during Android `trim_memory` are proactively reclaimed to coalesce buddy blocks, unmap idle secondary superblocks, and release host VMAs (`vm.max_map_count`).
- **Lazy `fork()` promotion**:
  - `Mm::fork()` stays fast (`carve` + CoW lending, zero eager `memfd` conversion or arena allocation), but inherits `arena_promotable = true` whenever the parent had a Direct Arena-compatible layout (`mmap_top <= MAX_ARENA_SIZE` and all VMAs `<= MAX_ARENA_SIZE - 64 KiB`).
  - Short-lived `fork + exec` children (`sh`, `openrc`, `make`) execute briefly on Tier 1 and `execve` away at zero cost.
  - Long-lived `fork()` children (Firefox Web Content, RDD, Socket, prefork workers) promote to Tier 2 once they cross a lightweight activity threshold (e.g., translated blocks / run-loop iterations / elapsed CPU time), acquiring a `4 GiB` buddy block (or the smallest power-of-two block covering their current highest VMA), joining the parent's Tier 2 `CodeGroup` immediately, and lazily promoting any legacy non-`memfd` private anonymous VMAs (and CoW breaks) to pooled `memfd` on first fault via `ensure_arena_mirrored_for`.

---

## 3. Phased Implementation Plan

Each phase is self-contained, preserves passing tests across macOS and Linux/Android arm64, and can be landed and benchmarked independently.

---

### Phase 1: Engine Dual-Register Dynamic Direct Arena (Done)

**Modules touched**: `engine`, `engine/dbt`, `engine/dbt-opt`, `engine/dbt-cache`

**Goal**: Make all Direct Arena generated code independent of `H_BASE` and `arena_size` via `ARENA_BASE` + `ARENA_MASK`, and decouple per-thread `(arena_base, arena_size)` from shared `DbtSpace` so multiple address spaces can share one `DbtSpace` and relocate arenas without invalidating code.

#### Concrete Changes

1. **Register profiles (`core/engine/include/appine/engine.h`, `core/engine/src/c/dbt.c`, `core/engine/src/c/dbt_internal.h`, `core/engine/src/lib.rs`)**:
   - Extend `enum appine_dbt_regs` / `DbtRegs` with `APPINE_DBT_REGS_DEFAULT_ARENA` (`ARENA_BASE = X25`, `ARENA_MASK = X24`) and `APPINE_DBT_REGS_GO_ARENA` (`ARENA_BASE = X20`, `ARENA_MASK = X19`).
   - Add `uint8_t arena_base_reg, arena_mask_reg` (0xFF when unused) to `struct regs`, included in `stolen_mask` only for the `*Arena` profiles.
   - Replace `appine_dbt_new_arena(key, regs, arena_base)` with `appine_dbt_new(key, regs)` where `regs` determines Tier 1 vs Tier 2 (`regs_uses_arena(r)`), or keep a thin compatibility wrapper until Phase 2 lands.

2. **Per-thread arena binding & `enter` ABI (`dbt_routines.c`, `dbt.c`, `guard.c`, `internal.h`)**:
   - Store `uint64_t arena_base; uint64_t arena_size;` on `struct appine_dbt_thread` (updated via `appine_dbt_set_arena(t, base, size)` / `Dbt::set_arena(base, size)` without detaching).
   - Split `struct appine_arena_guard_ctx` (`internal.h`) into:
     - Space-shared immutable/atomic metadata on `d->arena_ctx`: `cache_start`, `cache_end`, `faults`, `fault_count`, `fast_fixups`, `fast_fixup_count`, `memop_ranges`, `stolen_mask`, `sp_host_reg`, `nmemop_ranges`, `guard_bytes`.
     - Per-invocation / per-thread `(arena_base, arena_size)` passed to `appine_guard_run_arena(...)` and cached in `struct guard` alongside `g->arena` / `g->arena_cpu`.
   - Pass `(cpu, code, arena_base, arena_size - 1)` in `x0..x3` into `d->enter`; `enter` moves `x2 -> ARENA_BASE`, `x3 -> ARENA_MASK` (no `struct appine_cpu` pre-`tlb` offset pressure!).
   - In `guard.c::try_recover_arena_sigsegv`, validate `si_addr` against the thread's `[g->arena_base - guard_bytes, g->arena_base + g->arena_size + guard_bytes)` and unshift `ARENA_FAULT_FAST_LOOP` registers using `g->arena_base`.

3. **Codegen updates**:
   - `dbt_translate.c`:
     - Replace `lsr T1, addr, #35; cbnz T1, R_INTERP; orr T2, addr, #imm` in `emit_arena_addr` with `bic T1, addr, ARENA_MASK; cbnz T1, R_INTERP; add T2, addr, ARENA_BASE`.
     - Update `M_LITERAL` lowering in `emit_memop_direct_arena`: for `addr <= APPINE_DIRECT_ARENA_MIN_SIZE - bytes` (`4 GiB`), emit `emit_mov_const(x, T2, addr); add T2, T2, ARENA_BASE` (unchecked); for larger literals, route through `emit_arena_addr`.
   - `dbt_routines.c`: Update Direct Arena memop routines (`emit_memop_da_*`) to validate both endpoints with `bic ..., ARENA_MASK; cbnz` and translate with `add ..., ARENA_BASE`.
   - `dbt_loop.c`: Replace immediate `da_base` shifts and 35-bit bounds checks in Direct Arena fast loops with `ARENA_BASE` (`add`/`sub` in prologue/epilogue) and `bic ..., ARENA_MASK`.
   - `dbt_trace.c`: Update `emit_trace_hoist_preheader_direct_arena` to validate hoisted bases (`base + lo`, `base + hi`, `da_extra_ok`) via `bic ..., ARENA_MASK; cbnz` and compute host bases via `add ..., ARENA_BASE`.

4. **Verification (completed)**:
   - All existing `dbt` (`146`), `dbt_loop` (`21`), `dbt_trace` (`30`), `guard` (`4`), `interp` (`33`), `mmu` (`10`), `appine-lockstep` (`interpreter_matches_hardware`, `whitelist_matches_llvm`), and `appine-kernel` `direct_arena` (`21`) tests pass on Linux arm64; macOS `!DBT_SUPPORTED` builds cleanly.
   - New engine unit tests in `core/engine/tests/dbt.rs`:
     - `direct_arena_shared_space_concurrent_dual_windows`: two `Dbt` threads attached to one `DbtSpace` (`DefaultArena` and `GoArena`), simultaneously executing against `4 GiB` and `16 GiB` windows, verifying isolation, dynamic `ARENA_MASK` boundary (`6 GiB`), `4 GiB - 4` guard-band straddle, `SIGSEGV` + stolen `ARENA_BASE`/`ARENA_MASK` register recovery, `fast_loop`s, hoisted traces, and in-cache memops.
     - `direct_arena_live_relocation_zero_retranslation_and_pool_reuse`: live `4 GiB -> 16 GiB` `Dbt::set_arena` relocation with **0 block retranslations** and exact fault recovery, plus keyed pool reuse across distinct arena bases.
   - Micro-benchmark gate (`appine-bench`, Apple Silicon Linux VM, best of 5 runs, Tier 2 Phase 1 vs baseline `b3dfd8dd` immediate `ORR`, byte-identical output):
     - `DefaultArena` vs `ORR`: `sha256` `-0.95%` (`0.314s` vs `0.317s`), `lz` `-1.67%` (`0.353s` vs `0.359s`), `sort` `+0.26%` (`0.382s` vs `0.381s`), `crc32` `+0.44%` (`0.455s` vs `0.453s`), `vm` `-5.54%` (`0.375s` vs `0.397s`).
     - `GoArena` vs `ORR`: `sha256` `+0.31%` (`0.319s` vs `0.318s`), `lz` `-1.42%` (`0.347s` vs `0.352s`), `sort` `+0.98%` (`0.414s` vs `0.410s`), `crc32` `0.00%` (`0.452s` vs `0.452s`), `vm` `-5.78%` (`0.375s` vs `0.398s`).
   - Note: compile-time `arena_ok_mask` / unchecked `M_LITERAL` fast paths were tightened to `APPINE_DIRECT_ARENA_MIN_SIZE` (`4 GiB`), with runtime `bic ..., ARENA_MASK` checks for `>= 4 GiB` `M_LITERAL`s and `TRACE_HOIST_CONST` groups. The transitional `appine_dbt_new_arena` / `appine_dbt_arena_base` / `DbtSpace::{new_with_arena, arena_base}` compatibility wrapper has since been removed and all engine tests migrated to `DbtSpace::new` + `Dbt::set_arena`.

---

### Phase 2: Dynamic Host VA Buddy Pool, 4 GiB Layout, and Elastic Relocation (Done)

**Modules touched**: `kernel/mm`, `kernel/mmu`, `kernel/exec`, `kernel/process`, `kernel/cow`

**Goal**: Replace the fixed `4 x 32 GiB` pool with a lazy multi-superblock buddy pool (`4 GiB` minimum block, `128 GiB` default soft cap on 39-bit hosts / `256 GiB` on 48-bit hosts), anchor initial guest layout below `4 GiB - 64 KiB`, and implement live arena expansion/relocation (`4 GiB -> 8 GiB -> 16 GiB -> 32/64 GiB`) without demoting to Tier 1.

#### Concrete Changes

1. **Buddy `ArenaPool` (`core/kernel/src/direct_arena.rs`)**:
   - Defined `MIN_ARENA_SIZE = 4 GiB`, `MAX_ARENA_SIZE_39BIT = 32 GiB`, `MAX_ARENA_SIZE = 64 GiB`, `GUARD_BYTES = 64 KiB`, `POOL_SOFT_CAP_39BIT = 128 GiB`, `POOL_SOFT_CAP_48BIT = 256 GiB`, and `HOST_VA_HEADROOM_FLOOR_39BIT = 128 GiB`.
   - Replaced the fixed `CANDIDATE_BASES` 4-slot table with lazy on-demand unhinted `PROT_NONE | MAP_NORESERVE` superblock reservations flanked by outer `±64 KiB` guards, detecting 39-bit vs 48-bit hosts via `/proc/self/maps` + a `512 GiB` `MAP_FIXED_NOREPLACE` probe, enforcing the `128 GiB` 39-bit free-VA headroom floor, and falling back to smaller power-of-two superblocks on fragmented hosts.
   - Added per-superblock buddy orders `0..=4` (`4 GiB`..`64 GiB`) with best-fit splitting, exact buddy coalescing on `release`, `mark_poisoned` leak isolation on `unmirror_all` failure, and `trim_idle_superblocks()` wired into `Machine::trim_memory()` (`core/kernel/src/machine.rs`) off-BKL.
   - Updated `ArenaLease` to carry `(sb_id, base, size, order)`, enforce `[GUARD_BYTES, size - GUARD_BYTES)` across `mirror_fd`/`retain_slab`/`protect`/`unmirror`, and skip `unmirror_all`'s `reset_prot_none` syscall when already empty.

2. **4 GiB guest layout (`core/kernel/src/direct_arena.rs`, `core/kernel/src/loader.rs`, `core/kernel/src/mm.rs`)**:
   - Updated constants: `STACK_TOP_DIRECT = 4 GiB - 64 KiB`, `ET_DYN_BASE_DIRECT = 256 MiB`, `MIN_GAP_DIRECT = 256 MiB`, `MAX_GAP_DIRECT = 384 MiB`, and `CANONICAL_LIB_START_DIRECT = 1 GiB` / `CANONICAL_LIB_END_DIRECT = 3.5 GiB`.
   - Added `Mm::compact_layout: bool` (set by `enable_direct_arena_layout` and preserved across `demote_direct_arena` and `Mm::fork`) so `find_canonical_free` uses `[1 GiB, 3.5 GiB)` and `find_free` grows bottom-up from `MIN_ARENA_SIZE` (`4 GiB`) strictly for compact-layout spaces (also fixing the `b3dfd8dd` regression in `find_free_respects_mmap_min_in_intermediate_gaps`).
   - Updated `loader::fits_direct_arena` against `STACK_TOP_DIRECT - STACK_SIZE` (`4 GiB - 64 KiB - 8 MiB`).

3. **Elastic arena growth / relocation (`core/kernel/src/mm.rs`, `core/kernel/src/kernel.rs`, `core/kernel/src/task.rs`)**:
   - Added `Mm::arena_generation: Arc<AtomicU64>` (exposed in `Generations::arena`), switched `Kernel::direct_arenas` to `Rc<RefCell<ArenaOwners>>` (retained on `Mm::direct_arenas` while attached), and switched `Mm::code_space_with_arenas` to `DbtSpace::new(exe, self.dbt_regs.with_arena())` + `Dbt::set_arena(base, size)` in `task::run`.
   - Replaced `demote_if_above_arena` with `Mm::ensure_arena_covers(end)` across `install_vma`, `place_moved_vma`, `grow_tail`, `move_range`, and `grow_heap`: crossing `usable_end()` (`size - 64 KiB`) within `max_arena_size() - 64 KiB` acquires the next power-of-two buddy lease (evicting sleeping owners if needed), bumps `arena_generation` (`SeqCst`), calls `quiesce_except(None)`, swaps `direct_arena`, mirrors all present VMAs (`arena_mirror_all_vmas()`), drops the old lease back into `POOL`, and keeps `code_space` intact.
   - Updated `task::run` (`SpaceAttachment` + `now.3 != seen.3`) to reload `(ARENA_BASE, ARENA_MASK)` via `Dbt::set_arena(base, size)` under a brief BKL read without detaching `Dbt` or discarding `CodeSpace` / jump cache / return stack.

4. **Verification (completed on Linux arm64 and physical `SM-S9110` 39-bit Android 16)**:
   - `git diff --check`, `cargo fmt --check -p appine-kernel`, `scripts/dev cargo clippy -p appine-kernel --no-deps -- -D warnings`, `scripts/dev cargo clippy --tests -p appine-kernel --no-deps -- -D warnings`, and `scripts/dev cargo check --workspace`: clean.
   - `scripts/dev cargo test -p appine-kernel` (Linux arm64 48-bit): `1081/1081` pass (`direct_arena` `26/26`, `mm::tests` `148/148`, `loader::tests` `14/14`), including new unit and end-to-end tests:
     - `buddy_pool_split_coalesce_poison_and_headroom_unit`: buddy split/coalesce across orders, best-fit placement, poisoned-block isolation, 39-bit headroom floor & fragmented `16 GiB` fallback, idle superblock trim, and `/proc/self/maps` parsing.
     - `shared_boundary_guard_band_invariants`: low `[0, 64 KiB)` and high `[size - 64 KiB, size)` rejection, straddling `[32 KiB, 128 KiB)` VMA partial mirroring, and `[4 GiB - 64 KiB, 4 GiB)` triggering `4 GiB -> 8 GiB` growth.
     - `elastic_growth_across_mmap_mremap_and_brk_preserves_code_space`: live `4 GiB -> 8 GiB -> 16 GiB -> 32 GiB` expansion via `mmap`, `mremap` (`grow_tail` + move), `brk` (`grow_heap`), and bottom-up spillover with identical `CodeSpace` pointer identity and `space_generation` unchanged, plus clean demotion past `max_arena_size() - 64 KiB`.
     - `elastic_growth_evicts_sleeping_owners_when_pool_full`: pool exhaustion growth evicting sleeping owners until an `8 GiB` buddy block coalesces.
     - `multithreaded_tier2_live_relocation_coherence_end_to_end`: real two-thread `Machine` (`Tier::DirectArena`) AArch64 guest executing live `4 GiB -> 8 GiB` relocation via `mmap` while a sibling thread spins in Tier 2 JIT code, verifying `arena_generation` reload and `< 4 GiB` + `>= 4 GiB` memory coherence.
   - Physical Android device (`SM-S9110`, Android 16, 39-bit / 512 GiB VA, 4 KiB pages):
     - Cross-compiled `appine-kernel` tests (`aarch64-linux-android30`) executed natively on device: **`26/26` `direct_arena` tests pass** (`0.33 s`), exercising real 39-bit `128 GiB` soft cap, `4 x 32 GiB` superblock exhaustion + `trim_idle_superblocks()` secondary superblock reclamation, `4 GiB -> 32 GiB` elastic growth, and multithreaded live relocation.
     - `./gradlew installDebug` + `MachineTest#trimMemoryKeepsTheMachineWorking`: pass (`0.463 s`).
     - Live Tier 2 Firefox Wayland launch in `io.github.mthli.appine.debug`: initial boot lazily reserved 1 × `32 GiB` superblock (`0x6afcff0000`, `459.16 GiB` free VA headroom); Firefox Main (`pid 135`) started in a `4 GiB` buddy block, survived `gfxtest` + 3 × `bwrap` + `glycin-*` + ForkServer fan-out without eviction, elastically grew `4 GiB -> 8 GiB` (`0x6cfcfe0000`, `end=0x17fc00000`) and then `8 GiB -> 32 GiB` in `8 ms` after lazily reserving superblock #2 (`0x5b7c92a000`, `64 GiB / 128 GiB`), and entered `DisplayActivity` (`dma-buf`) in `~4.5 s` with **`410.75 GiB` free host VA headroom** (`101.25 GiB` mapped, `10,045` host VMAs).

---

### Phase 3: Cross-Process Tier 2 `CodeGroup` Sharing & Demand-Driven Reversible Scheduling (Done)

**Modules touched**: `kernel/mmu`, `kernel/mm`, `kernel/process`, `kernel/time`

**Goal**: Eliminate redundant per-process JIT translation in Tier 2 by re-enabling `CodeGroup`, `sync_memops`, and shared `.rodata`/`GNU_RELRO`, and replace FIFO permanent eviction with true activity-based, reversible arena scheduling.

#### Concrete Changes

1. **Tier 2 `CodeGroup` integration (`core/kernel/src/mm.rs`)**:
   - Removed the early-return ungrouped Direct Arena branch in `Mm::code_space_with_arenas` and unified Tier 1 and Tier 2 attachment in `Mm::attach_code_space(groups, self.effective_dbt_regs())`.
   - Added `regs: DbtRegs` to `CodeGroup` and partitioned `join_group` / `found_group` by `(exe_inode, regs)` so `Default`/`Go` and `DefaultArena`/`GoArena` groups never collide on the same executable inode, while keeping Tier 2 `DbtSpace`s out of the Tier 1 `.dbt` disk cache until Phase 5.
   - Re-enabled `sync_memops`, `sync_ro_sources` (`deferred_relro_spans` + `private_only` promotion), and `Tier 2` diagnostics for Tier 2 `CodeGroup`s, with `Mm::detach_code_space` leaving groups cleanly on eviction/demotion/promotion/`Drop` without retiring shared tag-0 translations for surviving peers.
   - `task::run` binds `Dbt::set_arena(base, size)` immediately after both `Dbt::attach` and `Dbt::attach_private` whenever `space.uses_arena()`.

2. **True activity tracking, admission gating, reversible eviction, and idle/`trim_memory` reclaim (`core/kernel/src/direct_arena.rs`, `core/kernel/src/mm.rs`, `core/kernel/src/task.rs`, `core/kernel/src/machine.rs`)**:
   - Added lock-free `ArenaActivity` (`exits`, `last_active_ms` via `monotonic_ms()`, shared through `Generations::arena_activity` only for Direct Arena-eligible spaces so Tier 0/1/3 pay zero extra allocations), updated in `task::run` on `FastOutcome::LeftGuest` and `FastOutcome::Fallback` (zero overhead on `FastOutcome::InGuest`).
   - Added `AcquirePolicy::{Admit { warm }, Grow}` and `ArenaPool::has_newborn_headroom`:
     - Newborn processes (`!is_warm_for_arena`) only acquire immediately when `size < 16 GiB` and `>= 25%` of `soft_cap` remains free, and **never** evict existing owners.
     - Warm processes (`arena_ever_attached || exits >= 64 || (age >= 200 ms && active)`) may claim any free block and evict sleeping (`!any_user_in_guest()`) owners idle `>= EVICT_MIN_IDLE_MS` (`1 s`) in true `last_active_ms` LRU order (with `seq` tie-breaker); `Grow` prefers `>= 1 s`-idle sleeping victims before falling back to the coldest sleeping owner.
   - Split reversible `Mm::evict_direct_arena()` (preserves `direct_arena_eligible = true` and `compact_layout`) from permanent `Mm::demote_direct_arena()` (clears `direct_arena_eligible = false`, reserved for VA > `max_arena_size() - 64 KiB` or host `mmap`/`mprotect` failures), and made temporary pool exhaustion during `ensure_arena_covers` reversibly evict rather than permanently demote.
   - Added `Mm::{try_promote_direct_arena, maybe_promote_direct_arena}` with `PROMOTE_RETRY_COOLDOWN_MS = 250 ms` wired into `task::run` (`Flow::Continue` under BKL, gated on cheap `needs_arena_promotion_check()`) and periodic timer maintenance (`direct_arena::check_maintenance` in `machine::timers`).
   - Added `direct_arena::reclaim_idle_at` (`IDLE_RECLAIM_MS = 45 s` + `trim_idle_superblocks()`, returning `None` when idle so no battery wakeups occur) and `direct_arena::reclaim_all_sleeping` wired into `Machine::trim_memory` before `trim_dbt_pool()` and `trim_idle_superblocks()`, re-registering any owner whose thread re-entered guest mode lock-free before eviction.

3. **Verification (completed on Linux arm64 and physical `SM-S9110` 39-bit Android 16)**:
   - `git diff --check`, `cargo fmt --check -p appine-kernel`, `scripts/dev cargo clippy -p appine-kernel --no-deps -- -D warnings`, `scripts/dev cargo clippy --tests -p appine-kernel --no-deps -- -D warnings`, and `scripts/dev cargo check --workspace`: clean.
   - `scripts/dev cargo test -p appine-kernel` (Linux arm64, 48-bit): `1085/1085` pass (`direct_arena` `29/29`, `mm::tests` `148/148`), including 4 new Phase 3 tests:
     - `tier2_code_group_shares_space_memops_relro_and_isolates_tier1`: verifies two Tier 2 processes share one Tier 2 `CodeGroup` (`Arc::ptr_eq`), `private_only` `GNU_RELRO` isolation & promotion to shared tag-0 with zero recompilation, shared `memops`, isolation from Tier 1 (`Default`) and `GoArena` on the same inode, and clean leave/rejoin across `evict_direct_arena()`.
     - `admission_gating_lru_eviction_and_reversible_repromotion`: verifies newborn `>= 16 GiB` gating, 40-newborn burst under pool saturation never evicting the sleeping foreground owner, true `last_active_ms` LRU eviction (over birth-order FIFO), `EVICT_MIN_IDLE_MS` anti-thrashing protection, cooldown-respecting Tier 1 -> Tier 2 re-promotion once capacity frees up.
     - `idle_reclaim_and_trim_memory_coalesce_and_preserve_tier2_code_group`: verifies `reclaim_idle_at` spares `in_guest` and `< 45 s` sleeping owners while reclaiming `>= 45 s` idle owners, coalescing freed `4 GiB` buddy blocks into `8 GiB` and trimming idle secondary superblocks, `reclaim_all_sleeping` sparing `in_guest` owners, and woken owners rejoining the shared Tier 2 `CodeGroup` with zero recompilation.
     - `tier2_machine_shared_code_group_survives_trim_memory_end_to_end`: real two-process `Machine` (`Tier::DirectArena`) AArch64 guest test running `nanosleep` across `Machine::trim_memory()`, waking, re-attaching Tier 2 arenas, verifying pre-trim memory coherence, and exiting 0.
   - Physical Android device (`SM-S9110`, Android 16, 39-bit / 512 GiB VA, 4 KiB pages):
     - Cross-compiled `appine-kernel` tests (`aarch64-linux-android30`) executed natively on device: **`29/29` `direct_arena` tests pass** (`0.47 s`).
     - `./gradlew installDebug connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=io.github.mthli.appine.MachineTest#trimMemoryKeepsTheMachineWorking`: pass.
     - Note: live interactive Firefox Wayland UI launch on `SM-S9110` was not manually run in this automated pass (can be checked interactively on the installed debug APK).

---

### Phase 4: Lazy `fork()` Child Promotion into Tier 2 (Done)

**Modules touched**: `kernel/cow`, `kernel/mm`, `kernel/mmu`, `kernel/process`

**Goal**: Bring Firefox's ForkServer children (Web Content, RDD, Socket) and other `fork()`-only workers into Tier 2 with **zero regression** on `sh`/`make` `fork + exec` latency.

#### Concrete Changes

1. **Zero-overhead `Mm::fork()` inheritance (`core/kernel/src/mm.rs`)**:
   - Kept `Mm::fork()`'s existing fast `carve` + CoW lending path unchanged (no eager `memfd` allocation or buddy block acquisition at fork time).
   - Added `Mm::arena_promotable: bool` (inherited as `true` alongside `arena_created_ms` and `arena_activity` when `(self.direct_arena_eligible || self.arena_promotable) && self.compact_layout && self.mmap_top <= direct_arena::max_arena_size()` and `arena_size_for_end(self.highest_vma_end()).is_some()`), keeping forked children on Tier 1 initially (`direct_arena_eligible = false`), keeping `hint_fits` bounded by `mmap_top`, and clearing `arena_promotable` if an unpromoted child maps past `max_arena_size() - GUARD_BYTES`.

2. **Promotion trigger (`core/kernel/src/direct_arena.rs`, `core/kernel/src/mm.rs`, `core/kernel/src/task.rs`)**:
   - Added `FORK_PROMOTE_EXITS = 256`, `FORK_PROMOTE_CPU_MS = 20` (`FORK_PROMOTE_CPU_NS = 20_000_000`), and `FORK_PROMOTE_TIMER_INTERVAL = 50 ms` (only active while a non-`vfork` `in_guest` forked child awaits initial CPU-time promotion).
   - Updated `Mm::is_ready_for_arena_promotion`, `Mm::needs_arena_promotion_check`, and `Mm::try_promote_direct_arena`: non-`vfork` forked children (`!cx.task.vfork.get()` in `task::run`, and per-`Mm` `has_vfork` + summed `task.cpu_ns()` in `direct_arena::check_maintenance`) promote once crossing `256` exits or `>= 20 ms` age and `>= 20 ms` CPU time—acquiring a buddy block covering `highest_vma_end()`, bumping `space_generation`/`generation`, quiescing, leaving Tier 1 `CodeSpace`, enabling `direct_arena_eligible = true` (`arena_promotable = false`), and mirroring eligible VMAs via `install_direct_arena` so threads immediately rejoin the parent's Tier 2 `CodeGroup`.

3. **Lazy promotion of inherited non-`memfd` anonymous VMAs & RO borrowed mirroring (`core/kernel/src/mm.rs`)**:
   - Extracted `Mm::try_promote_vma_for_arena`, `Mm::promote_anon_to_memfd`, and `Mm::collect_present_own_runs` in `Mm::ensure_arena_mirrored_for`:
     - Promotes eligible inherited non-`memfd` `Backing::Anonymous` VMAs (`<= ANON_PROMOTE_MEMFD_MAX = 64 MiB`, non-reserved/non-foreign/non-droppable, no `io_write_pins`, on non-borrowed pages) on demand by quiescing sibling threads, finishing write probes, recalling only lent pages (preserving untouched sibling CoW borrows!), allocating pooled/dedicated `memfd`, copying only non-zero present own pages via `copy_nonzero_pages`, remapping present own PTEs with OOM rollback, and swapping `v.region`/`v.host` (pushing old `HostRegion` to `graveyard` and marking `dirty = true`).
     - Also extended `PrivateFile` lazy promotion in `try_promote_vma_for_arena` to cover unwritten writable `PrivateFile` VMAs (`v.prot & prot::WRITE != 0`) copied during `Mm::fork()`.
   - Added `Mm::arena_mirror_borrowed_range` to mirror present `memfd`-backed CoW `Borrowed` pages strictly read-only (`PROT_READ`) into promoted forked children's Direct Arenas with zero RAM copy and zero Tier 0 traps, while unmirroring borrowed ranges before loan return across `Mm::materialize_range` (with `rollback_materialize` on unmirror OOM), `Mm::munmap` (skipping `try_retain_munmap_slab` when `has_borrowed`), `Mm::release`, `Mm::arena_protect_vma`, and `Drop for Mm`.
   - Oversized (`> 64 MiB`) non-`memfd` anonymous VMAs still mirror `memfd`-backed borrowed reads RO and safely single-step own/post-CoW accesses via Tier 0.

4. **Verification (completed on Linux arm64 and physical `SM-S9110` 39-bit Android 16)**:
   - `git diff --check`, `cargo fmt --check -p appine-kernel`, `scripts/dev cargo clippy -p appine-kernel --no-deps -- -D warnings`, `scripts/dev cargo clippy --tests -p appine-kernel --no-deps -- -D warnings`, and `scripts/dev cargo check --workspace`: clean.
   - `scripts/dev cargo test -p appine-kernel` (Linux arm64, 48-bit): `1089/1089` pass (`direct_arena` `34/34`), including 4 new Phase 4 tests:
     - `fork_child_lazy_promotion_cow_coherence_and_shared_tier2_code_group`: verifies Tier 1 start, `< 256` exits & sleeping low-CPU non-promotion, `FORK_PROMOTE_EXITS` & `FORK_PROMOTE_CPU_NS` promotion, shared Tier 2 `CodeGroup` with 0 retranslation, RO borrowed `memfd` mirroring, CoW break + lazy anonymous `memfd` promotion preserving untouched sibling borrows, owner recall unmirroring child's RO mirror, oversized `> 64 MiB` VMA Tier 0 safety, and grandchild inheritance.
     - `promoted_fork_anon_vma_madvise_dontneed_and_munmap`: verifies `MADV_DONTNEED` (`pagemap = true` and `false`) zero-fill coherence in both soft-MMU and Direct Arena across borrowed and own promoted pages, plus `munmap` on mixed borrowed+own slab-`memfd` VMAs returning loans to parent RW.
     - `promoted_fork_cow_kernel_write_mprotect_and_release_coherence`: verifies `Mm::write` (`cow_break`), `mprotect(PROT_NONE -> RW)`, and `Mm::release` (`process_mrelease`) on RO-mirrored borrowed pages, plus clearing `arena_promotable` above `max_arena_size()`.
     - `fork_child_promotes_to_tier2_machine_end_to_end`: real AArch64 `Machine` (`Tier::DirectArena`) guest running `clone(SIGCHLD)` -> child looping 300 BKL syscalls -> verifying live fork promotion counter `> 0`, Tier 2 RO borrowed read, CoW break + lazy `memfd` write, `madvise(MADV_DONTNEED)`, and parent isolation.
   - Real Alpine Linux arm64 `appine-run --tier 2` checks (release build):
     - `100 x /bin/sh -c true` loop triggered **0** fork promotions (`317–343 ms` total, matching Phase 3 newborn `execve` cost with zero Phase 4 promotion overhead).
     - Real forked `/bin/sh` subshell doing 300 BKL syscalls (`umask`) and pure-CPU forked `/bin/sh` subshell (`50,000` arithmetic iterations, 0 BKL syscalls) both promoted live (`direct_arena: promoted mm=2 to 4 GiB ... (fork child)`) and exited cleanly.
   - Physical Android device (`SM-S9110`, Android 16, 39-bit / 512 GiB VA, 4 KiB pages):
     - Cross-compiled `appine-kernel` tests (`aarch64-linux-android30`) executed natively on device: **`34/34` `direct_arena` tests pass** (`0.58 s` after code tidying).
     - `./gradlew installDebug connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=io.github.mthli.appine.MachineTest#trimMemoryKeepsTheMachineWorking`: pass.
     - Live Tier 2 Firefox 160.0 Wayland launch (`firefox https://example.com`) in `io.github.mthli.appine.debug`: `Example Domain` rendered cleanly at 120 Hz in `DisplayActivity` in ~5 s with zero crashes, zero panics, and zero `Tier 1:` fallback messages; Firefox Main (`mm=298`) elastically grew `4 GiB -> 8 GiB -> 32 GiB` (`end=0x57fc00000`), **11 ForkServer children** (`mm=308..331`) promoted live into Tier 2 (`4 GiB`, with Web Content children growing `4 GiB -> 8 GiB` and `8 GiB -> 32 GiB`), sharing the Tier 2 `CodeGroup` for `firefox` across all promoted children; `/proc/<pid>/maps` measured `16,081` host VMAs (`4,207` mirrored arena VMAs across all 4 × `32 GiB` superblocks), `169.98 GiB` mapped (`342.02 GiB` free 39-bit host VA headroom), `358` threads, `VmRSS = 1.52 GiB`.

---

### Phase 5: Tier 2 Templates & Persistent `.dbt` Disk Cache (Done)

**Modules touched**: `engine/dbt-cache`, `engine/dbt`, `kernel/dbt-cache`, `kernel/mmu`

**Goal**: Give Tier 2 the same cold-start speed as Tier 1 by enabling the in-memory template arena and persistent `"APPDBTC1"` `.dbt` disk cache for `DefaultArena`/`GoArena` profiles.

#### Concrete Changes

1. **Metadata serialization for Direct Arena recovery (`core/engine/src/c/dbt_internal.h`, `core/engine/src/c/dbt_cache.c`, `core/engine/src/c/dbt_disk.c`)**:
   - Bumped `DISK_VERSION` to `3u` while keeping `sizeof(struct disk_header) == 160`, `sizeof(struct template) == 96`, and `sizeof(struct dbt_disk_record) == 48` (with `flags` at offset 44):
     - Added `uint16_t nfaults; uint8_t nfast_fixups;` to `struct template` (using existing padding bytes) and packed `uint16_t copied, remapped, memory, fallback, grouped, nfaults, nfast_fixups, reserved; uint32_t reserved2, flags;` into `struct dbt_disk_record`.
     - Appended compact 8-byte `struct dbt_disk_arena_fault` (`word_off_flags` packing 12-bit host word offset + 4-bit `ARENA_FAULT_*` flags, 16-bit `borrow_mask`/fixup index, and signed 32-bit `rel_pc_words = (guest_pc - block_pc) / 4` covering both normal blocks and `±128 MiB` inlined same-file leaf `BL` callees) followed by 24-byte `struct appine_arena_fast_fixup` records in identical trailing layout across `struct template::words[]` and `.dbt` records.
     - Added shared inline wire helpers (`dbt_record_*`, `dbt_decode_arena_faults`, `dbt_stage_arena_faults_raw`, `dbt_append_arena_faults_raw_locked`) and strict `valid_arena_meta` validation (zero arena metadata on Tier 1; strictly ascending `word_off`, valid flags/fixup indices/`rel_pc_words`/pins/padding on Tier 2).

2. **Template, direct-mapped staging, and eager/background prewarm paths (`dbt_cache.c`, `dbt_disk.c`, `dbt.c`, `core/engine/src/lib.rs`)**:
   - Removed the `dbt_uses_arena(d)` early returns from `prepare_block` (`dbt_template_fetch`/`dbt_template_store`), `dbt_run` (`install_mapped_direct`), `appine_dbt_export_*`, `appine_dbt_prewarm_source`, `appine_dbt_prewarm_validated`, and `appine_dbt_prewarm_mapped`, and added `DbtSpace::regs()`.
   - Updated `stage_mapped_from_image` (`install_mapped_direct`), `verify_guest`/`install_verified` (eager prewarm), and `appine_dbt_prewarm_mapped` (4-phase background prewarm) to enforce `ARENA_FAULT_MAX` / `ARENA_FAST_FIXUP_MAX` and populate `d->arena_faults` / `d->arena_fast_fixups` monotonically.
   - In 4-phase `appine_dbt_prewarm_mapped`, Phase 2 populates Direct Arena fault/fixup entries under `d->lock` via `bg_prewarm_append_arena_faults_locked` *before* advancing `d->used_words = reserved_end` so `d->arena_faults` stays strictly sorted by `host_word_off` even if foreground threads compile concurrently during unlocked Phase 3, with `bg_prewarm_rewind_arena_locked` rewinding counts cleanly on Phase 4 abort.

3. **Kernel disk-cache enablement (`core/kernel/src/mm.rs`, `core/kernel/src/dbt_cache.rs`)**:
   - `Machine::start` (`core/kernel/src/machine.rs`) already enabled `Kernel::dbt_cache` for `options.tier.uses_dbt()`, and `DiskKey` already hashed `regs as u64`.
   - Removed the Tier 2 `!regs.uses_arena()` / `!cs.space.uses_arena()` early-return guards in `Mm::{attach_code_space, persist_after_unlock, live_disk_persist_snapshot, record_disk_sources, found_group, sync_ro_sources}` and switched `detach_code_space`, `live_disk_persist_snapshot`, `take_disk_loads`, and `sync_ro_sources` (`prewarm_relro_sources`) to pass `cs.space.regs()`.

4. **Verification (completed on Linux arm64, macOS `!DBT_SUPPORTED`, and Android `aarch64-linux-android` build)**:
   - `git diff --check`, `cargo fmt --check -p appine-engine -p appine-kernel`, `scripts/dev cargo clippy --tests -p appine-engine -p appine-kernel --no-deps -- -D warnings`, `scripts/dev cargo check --workspace`, and macOS `cargo check --tests -p appine-engine`: clean.
   - `scripts/dev cargo test -p appine-engine` (Linux arm64): all suites pass (`dbt` `147/147`, including new `disk::direct_arena_templates_disk_export_validate_merge_and_fault_recovery` testing `DefaultArena` and `GoArena` across two distinct 4 GiB arena bases for anonymous templates, export/validate/merge, adversarial arena-metadata corruption, eager `prewarm_validated_source`, `install_mapped_direct`, and concurrent 4-phase `prewarm_mapped_source` with real `SIGSEGV` recovery on `M_PRE`/`M_POST`, `LDP` aliasing, `fast_loop` `arena_fast_fixups`, and inlined same-file leaf `BL` `rel_pc_words`).
   - `scripts/dev cargo test -p appine-kernel` (Linux arm64): `1091/1091` pass (`dbt_cache` `36/36`, `direct_arena` `34/34`), including new `tier2_direct_arena_store_cache_persists_coexists_with_tier1_and_prewarms` and `tier2_direct_arena_trim_memory_live_persists_and_reloads`.
   - Real Alpine Linux arm64 `appine-run --tier 2 --stats` (release build, `/bin/busybox sh` 200-iteration loop): cold run translated `2,140` blocks (`447` from Tier 2 templates, `77` fast loops) and persisted `468 KiB` of `.dbt` files (`231 KiB` + `236 KiB`); warm run in a fresh process translated `282` blocks (`-86.8%`, chain exits `1,901 -> 245`, `0` flushes, `0` interp exits).
   - Physical Android device (`SM-S9110`, Android 16, 39-bit / 512 GiB VA, 4 KiB pages):
     - Cross-compiled `appine-kernel` tests (`aarch64-linux-android30`) executed natively on device (`umask 0022` — note `adb shell`'s default `000` umask triggers `read_image`'s `0o022` trust check on `fs::write`-created test fixtures): **`70/70` pass** (`dbt_cache` `36/36`, `direct_arena` `34/34`, `5.32 s`).
     - `./gradlew installDebug connectedDebugAndroidTest -Pandroid.testInstrumentationRunnerArguments.class=io.github.mthli.appine.MachineTest#trimMemoryKeepsTheMachineWorking`: pass (`17 s`).
     - Cross-compiled release `appine-run` on Alpine minirootfs (`busybox sh` + `seq 1 200 | sha256sum` + `awk` 50k loop):
       - Tier 2 cold: `2,381` blocks (`1,412` from templates, `91` fast loops, `1,744` chain exits, `0.22 s`), persisted `529 KiB` (`293 KiB` + `236 KiB`) — **11.5% smaller** than Tier 1's `598 KiB` (`322 KiB` + `276 KiB`) on the exact same store.
       - Tier 2 warm (after delta merge and Tier 1 coexistence on the same store): `376` blocks (`-84.2%`), `170` chain exits (`-90.3%`), `0` flushes, `0` interp exits, `0.16 s` (vs Tier 1 warm `558` blocks, `486` chain exits, `15` interp exits, `0.20 s`), with all 4 Tier 1 + Tier 2 `.dbt` files coexisting cleanly in `store/dbt-cache/`.
     - Live Firefox `160.0-r0` + `mesa-vulkan-virtio` + `font-dejavu` Wayland launch (`firefox --no-remote --profile /tmp/ffp https://example.com`) in `io.github.mthli.appine.debug`:
       - **Tier 2 cold** (`32.9°C`): `loaded /usr/lib/firefox/firefox` -> `START DisplayActivity` **6.15 s** (`Displayed` **6.45 s**), `VmRSS 1,784 MiB`, `RssAnon 684.5 MiB`, `RssFile 242.8 MiB`, `371` threads, `0` crashes / `0` `Tier 1:` fallbacks; `am send-trim-memory RUNNING_CRITICAL` live-persisted `263 MiB` across `60` `.dbt` files (including `146 MiB` Tier 2 `regs=2` `libxul.so` coexisting cleanly with `48 MiB` Tier 1 `regs=0` `libxul.so` from ForkServer children during warmup).
       - **Tier 2 warm** (`35.7°C`, fresh app process after `am force-stop`, zero-copy `MAP_PRIVATE` mapped `.dbt` files): `START DisplayActivity` **5.30 s** (`-0.85 s` / `-13.8%`), `Displayed` **5.47 s** (`-0.98 s` / `-15.1%`), `VmRSS 1,739 MiB`, **`RssAnon 496.8 MiB`** (`-187.6 MiB` / `-27.4%` vs cold Tier 2, and `-511.7 MiB` / `-50.7%` vs cold Tier 1), `RssFile 435.9 MiB` (`+193.1 MiB` from mapped `.dbt`), `266` threads.
       - **Tier 1 comparison** (same phone and Firefox install, `38.4°C`): cold `START DisplayActivity` **6.45 s** (`Displayed` **6.60 s**), `RssAnon 1,008.5 MiB`, persisted `216 MiB` (`44` `.dbt` files, `libxul.so` **`168 MiB`** — 13% larger than Tier 2's `146 MiB`); warm `START DisplayActivity` **5.08 s** (`Displayed` **5.21 s**), `RssAnon 805.0 MiB` (`-203.5 MiB`), `RssFile 322.6 MiB`. (Note: back-to-back launches pushed battery temperature to `40.5°C` and throttled `cpu7` to `1.71 GHz`, inflating subsequent runs to `7.6–8.4 s`.)

---

## 4. Key Risks, Invariants, and Open Questions

1. **Register pressure from stealing 2 extra registers (`X24`/`X25` or `X19`/`X20`) (verified — no regression)**:
   - *Mitigation & full evaluation*: Both Phase 1 micro-benchmarks (`appine-bench` vs immediate `ORR`) and full large-workload benchmarks on ARM64 Linux `6.12.118` (8 vCPUs, Apple Silicon, VM-local ext4 volume, warm sessions) confirm **zero register-pressure regression** on both `DefaultArena` and `GoArena`:
     - **`appine-bench` (5-program geomean, best of 5 runs)**: Tier 1 `1.42×` -> Tier 2 **`1.17×`** (`-17.6%`: `sha256` `1.04×`, `lz` `1.42×` vs `1.89×`, `sort` `1.16×` vs `1.51×`, `crc32` `1.02×` vs `1.03×`, `vm` `1.24×` vs `1.85×`).
     - **`GoArena` A/B (`X19`/`X20` pressure check)**: on `go-compute` (sieve + 25k struct sort + JSON + SHA-256), `tier2-go` (`GoArena`) runs in `49.7 ms` (`1.56×` native), beating `tier2-default` (`50.7 ms`, `1.59×`, `-2.0%`) and `tier1-go` (`63.0 ms`, `1.97×`, `-21.1%`); on cold `go-build` (`net/http` + `json` + `sha256`), `tier2-go` runs in `7.31 s` (`2.17×` native), beating `tier2-default` (`7.45 s`, `2.21×`, `-1.8%`) and `tier1-go` (`9.79 s`, `2.91×`, `-25.3%`).
     - **Large `DefaultArena` workloads (Tier 2 vs Tier 1)**: `gcc-compile-j1` `1.97×` vs `2.84×` (`-30.7%`), `gcc-compile-j4` `2.03×` vs `2.83×` (`-28.3%`), `gcc-compile-j8` `2.41×` vs `2.94×` (`-17.9%`), `sqlite-mem` `1.67×` vs `2.76×` (`-39.5%`), `sqlite-file` `1.53×` vs `2.05×` (`-25.2%`), `lua-loop` `1.66×` vs `2.27×` (`-27.2%`), `python-loop` `2.16×` vs `2.90×` (`-25.3%`), `gzip-16m` `1.41×` vs `1.79×` (`-21.4%`), `node-compute` `2.56×` vs `2.93×` (`-12.8%`), `java-startup` `2.96×` vs `3.34×` (`-11.5%`), `node-startup` `2.40×` vs `2.67×` (`-10.1%`).
     - **Two Tier 2 cliffs uncovered and fixed during evaluation**: (a) executing host vDSO clock functions against unmirrorable foreign `[vvar]` triggered ~10 host `SIGSEGV`s + BKL trips per `clock_gettime` (`go-build` regressed to `51.9 s` / `14.23×`, `java-startup` `+27.4%`, `node-compute` `9,669` `SIGSEGV`s); fixed by mapping `vdso::svc_image()` (`mm.vdso_svc = true`, BKL-free `syscall/fast` clock path, `ptrace`/`seccomp`-transparent via `clock_stub_at`) for Direct Arena processes with a distinct `CodeGroup::VDSO_SVC_ID` (`go-build` `51.86 s -> 7.31 s`, `7.1×` faster). (b) Forcing `fl->omit_ctrl = false` in `dbt_loop.c` had rejected pointer-bounded 64-bit `CMP` fast loops (`for (p = s; p != e; p++)`, regressing `bench-crc32` `+33.1%`); fixed by keeping `CMP` live and shifting invariant non-stolen `bound_reg` alongside `cnt_reg` (`da_shifted_bound`, with `ARENA_MASK` bounds check, `FL_CMP_DEC` underflow guard, and `guard.c` unshifting), restoring `bench-crc32` to `1.00×` native (`314.0 ms` vs Tier 1 `325.4 ms`).
2. **Host `vm.max_map_count` pressure (mitigated)**:
   - Mirroring VMAs for 10–15 concurrent Tier 2 processes (e.g., Firefox with ~500–800 mirrored VMAs each) consumes ~5,000–12,000 host VMAs out of Android's typical `65,530` limit.
   - *Mitigation (implemented & device-verified)*: Demand-driven admission keeps cold/short-lived processes out of arenas, long-idle reclaim (`45 s` timer sweep + `trim_memory`) actively sheds sleeping processes' mirrored VMAs, `ArenaLease::unmirror_all()` collapses released blocks to 1 VMA, and `Mm::ensure_arena_covers` now drops `old_lease` *before* `arena_mirror_all_vmas()` so elastic growth no longer temporarily doubles a process's host VMA count. All host-VMA Direct Arena operations (`mirror_fd`, `protect`, `unmirror`, `evict_retained_range`, returning `ArenaOpResult::{Ok, OutOfBounds, OutOfMemory, HostError}`) now route through `arena_op_with_relief`: on host `ENOMEM`, it first flushes the lease's own `retained` `PROT_NONE` slab cache (`ArenaLease::evict_all_retained`), then reversibly evicts cold sleeping owners holding mirrored/retained host VMAs (`arena_host_vma_count() > 0`) in LRU order via `direct_arena::evict_for_vma_pressure` while retrying idempotently; if `ENOMEM` still persists with no evictable sleeping peers left, only that single faulting process cleanly demotes to Tier 1 (`demote_direct_arena_on_enomem`, returning `ArenaMirrorOutcome::NotArena` in `ensure_arena_mirrored_for` so `task::run` transitions directly to Tier 1 soft-MMU without Tier 0 trap storms). Verified on Linux arm64 (`1093/1093` `appine-kernel` tests, incl. `enomem_vma_pressure_relief_eviction_and_clean_demotion`) and physical `SM-S9110` (Android 16, 39-bit VA, 4 KiB pages: `35/35` `direct_arena::tests` pass in `0.53 s`).
3. **Shared-boundary `64 KiB` guard-band invariant**:
   - *Hard invariant*: Every mirror path (`mirror_fd`, `retain_slab`, `arena_mirror_vma_range`) must reject `[0, 64 KiB)` and `[arena_size - 64 KiB, arena_size)`, and `ARENA_INLINE_IMM_MAX` (`32 KiB`) must stay strictly `< GUARD_BYTES` (`64 KiB`).
4. **Canonical `.so` window width (`2.5 GiB`) (mitigated)**:
   - Shrinking the canonical window from `12 GiB` (`[16 GiB, 28 GiB)`) to `2.5 GiB` (`[1 GiB, 3.5 GiB)`, `1,280` 2 MiB slots) initially caused huge monolithic libraries (`libxul.so` `102.5 MiB` `.text` and Mesa `165.6 MiB`) on Firefox `160.0` + `mesa-vulkan-virtio` (`SM-S9110`) to fall back out of `[1 GiB, 3.5 GiB)` to top-down `find_free` (`0xe7e54000` / `0xe5600000`), evicting two child `firefox` execs from the shared Tier 2 `CodeGroup` and alternating `libxul.so`'s `GNU_RELRO` hash across processes. Two root causes were responsible: (a) uniform hashing of ~100–120 small `.so`s across the same `2.5 GiB` window fragmented the maximum contiguous gap below `~140 MiB`, and (b) anonymous `find_free` allocations spilled down from `[3.5 GiB, mmap_top)` directly into `[1 GiB, 3.5 GiB)`.
   - *Mitigation (implemented & device-verified)*: In `compact_layout`, `Mm::find_canonical_free` now partitions `[1 GiB, 3.5 GiB)` by mapping length into three disjoint sub-windows—Small (`<= 4 MiB`: `[1.0, 2.0 GiB)`), Medium (`4..=32 MiB`: `[2.0, 2.5 GiB)`), and Large (`> 32 MiB`: `[2.5, 3.5 GiB)`)—using `CANONICAL_PROBE_LIMIT_DIRECT = 32`, a coprime stride (avoiding short cycles when `len / 2 MiB` divides `slots`), and a deterministic wrap-around gap scan (`find_free_above`) in the band before falling back to the full `[1 GiB, 3.5 GiB)` window. Simultaneously, `Mm::find_free` steers anonymous mappings into non-canonical `< 4 GiB` zones first (`[3.5 GiB, mmap_top)`, `[brk + HEAP_RESERVE, 1 GiB)`, and `[GUARD_BYTES, brk_start.min(1 GiB))`, ~1 GiB total), then grows bottom-up from `4 GiB`, preserving `[1 GiB, 3.5 GiB)` for canonical `.so`s even across late `dlopen`s. Verified on Linux arm64 (`1092/1092` `appine-kernel` tests, incl. `compact_canonical_bands_and_find_free_isolation`) and physical `SM-S9110` (Android 16, 39-bit VA, 4 KiB pages): native Android tests `70/70` pass (`direct_arena` `34/34` in `0.50 s`, `dbt_cache` `36/36` in `5.37 s`); live Firefox `160.0-r0` + `mesa-vulkan-virtio` Tier 2 Wayland launch placed `libxul.so` at `0xd6a54000` (Large band, identical across Tier 2 and Tier 1 fork-child `.dbt` images), Mesa at `0xce200000` (Large band), medium libs at `0x8f800000`, and small libs in `[0x4000_0000, 0x8000_0000)` with **0** `CodeGroup` evictions (`differs from theirs`) and **0** `Tier 1:` fallbacks; cold `START DisplayActivity` **6.21 s** (`Displayed` **6.38 s**, `24.5°C`, `RssAnon 594.1 MiB` vs `684.5 MiB` prior), warm `START DisplayActivity` **4.43 s** (`Displayed` **4.55 s**, `27.2°C`, `VmRSS 1,278.6 MiB`, **`RssAnon 314.2 MiB`**, `RssFile 363.6 MiB`, zero-copy `MAP_PRIVATE` hit on `156 MiB -> 160 MiB` `libxul.so` `.dbt` with zero duplicate `.dbt` files across runs).
5. **Stack gap clamp (`MIN_GAP_DIRECT = 256 MiB`, `MAX_GAP_DIRECT = 384 MiB`)**:
   - Replacing the 47-bit `1 GiB` `MIN_GAP` with `256–384 MiB` preserves full headroom for default `8 MiB` `RLIMIT_STACK` and keeps all canonical `.so` slots below `mmap_top` even under `RLIMIT_STACK == unlimited`, while bounding main-stack growth to `<= 384 MiB` in Direct Arena layout.
6. **Memory footprint of lazy anonymous-to-`memfd` promotion on `fork()`**:
   - Promoting a forked child's inherited anonymous VMA copies only touched non-zero pages (`copy_nonzero_pages`) and releases the old host slice on swap, avoiding permanent 2x RSS; cap single-VMA promotion at `64 MiB` (matching `WRITABLE_FILE_MEMFD_MAX`) so huge sparse reservations never stall on promotion.
7. **Mixed Tier 1 / Tier 2 memory budget**:
   - Under demand-driven promotion, a short-lived process runs on Tier 1 while long-lived processes run on Tier 2. Keeping `pool` (`POOL_SIZE = 16`, `POOL_KEEP_WORDS = 64 MiB`) shared across profiles prevents unbounded code-cache retention across tiers.

---

## 5. Final Verification and Rollout Status

End-to-end release-gate verification on `9fcb60d5` (after Phases 1–5, §4 mitigations, Tier 2 CI enablement, and vDSO/pointer-`CMP` fast-loop fixes):

- **GitHub Actions `Full tests` (`full.yml`, run #255)**: `23/23` jobs passed, covering all 10 Tier 2 and 10 Tier 1 `difftest` shards (gVisor, Starnix, and core suites) plus `Network, Wayland, lockstep & clang`.
- **Full LTP syscall suite (`scripts/ltp -t 2 -j 8`, ARM64 Linux VM, 1,552 tests)**: `PASS 1134 / CONF 347 / FAIL 69 / SKIP 2 / BUG 0 / TIMEOUT 0` (`1m20s`), with **0** Tier 2-specific regressions against Tier 1 on the same binary (the 6 failures differing from the older Linux 6.1 baseline—`clock_nanosleep02`, `epoll_pwait03`, `execveat03`, `preadv203`, `preadv203_64`, `recvmsg01`—reproduced identically on Tier 1 and Tier 2).
- **Physical 39-bit Android device (`SM-S9110`, Android 16, 4 KiB pages, 512 GiB host VA)**:
  - Native cross-compiled unit tests (`aarch64-linux-android30`, `umask 0022`): **`304/304` pass** (`appine-engine`: `dbt` `134/134`, `dbt_loop` `21/21`, `dbt_trace` `30/30`, `guard` `4/4`; `appine-kernel`: `direct_arena` `36/36`, `dbt_cache` `45/45`, `vdso` `4/4`, `oom::tests` `16/16`, `loader::tests` `14/14`).
  - Instrumentation E2E on Tier 2 + Vulkan GPU `dma-buf`: `DisplayTest#alpineFirefoxWayland` pass (`21.8 s`, 5-member shared Tier 2 `CodeGroup`, 8 ForkServer children promoted live, `0` `Tier 1:` fallbacks, `0` BKL stalls), `DisplayTest#alpineWestonSimpleShmAndFootRenderPixels` pass (`9.3 s`), `MachineTest#trimMemoryKeepsTheMachineWorking` pass (`0.4 s`).
  - Live Firefox Wayland + `trim_memory` telemetry (`18.2°C`, warm `.dbt` cache): `loaded /usr/lib/firefox/firefox` -> `START DisplayActivity` **`1.88 s`** (`Displayed` **`2.02 s`**); pre-trim `VmRSS 875.3 MiB`, `Pss 722.8 MiB` (`Pss_Anon 186.2 MiB`, `Pss_Shmem 258.4 MiB`, `SwapPss 0.3 MiB`), `6,201` host VMAs (`866` `memfd`), `91.52 GiB` mapped (`420.48 GiB` free 39-bit host VA); after `am send-trim-memory RUNNING_CRITICAL`, `5` sleeping owners evicted (`16 ms`) and `1` idle `32 GiB` secondary superblock reclaimed (`22 ms`), dropping mapped VA to `49.57 GiB` (`462.43 GiB` free), `VmRSS 619.1 MiB`, `Pss 484.1 MiB`, `5,402` host VMAs, waking cleanly on touch input with `0` crashes and `0` `Tier 1:` fallbacks.
- **Rollout status**: Keep Tier 1 as the default execution mode (`tier = 1`) and Tier 2 as an opt-in setting on 4 KiB hosts for several releases to accumulate real-world soak time before switching the default.

### 5.1 Heavy Multi-Process GUI Follow-Up Survey (Chromium & VS Code on `0bfef613`)

Follow-up evaluation of Chromium and VS Code under Tier 2 vs. Tier 1 confirmed **zero crashes, zero BKL stalls, clean `trim_memory`/wake, and `Exited(0)` across all runs**, while exposing **three Tier 2 regressions specific to PartitionAlloc/V8 and high-`.so`-count workloads**:

- **Headless 48-bit ARM64 Linux (`appine-wayland` 60 Hz, Debian 13 `trixie`, `--sandbox`)**:
  - **Chromium `156.0.8078.159`** (SW, `gui-bench.html`):
    - Cold (`empty .dbt`): Tier 2 `window 1,467.5 / ready 1,480.4 ms` (`exits_svc 795,873`, `host_vmas 2,721`) vs. Tier 1 `1,233.5 / 1,247.0 ms` (`exits_svc 142,986`, `host_vmas 3,439`) — **`+234 ms` (`+19%`) slower**.
    - Warm (converged `.dbt`): Tier 2 `window 916.8 / ready 963.5 ms`, `ANIM 59.98 fps`, `SCROLL 59.98 fps`, `V8 43.9 ms`, `VmRSS 1,153.9 MiB`, `exits_svc 789,489` vs. Tier 1 `833.4 / 890.4 ms`, `ANIM 59.96 fps`, `SCROLL 58.49 fps`, `V8 29.1–42.7 ms`, `VmRSS 1,179.7 MiB`, `exits_svc 144,302` — **`+83 / +73 ms` (`+9%`) slower**, **`5.5×` `exits_svc`**, `12` arena growths (`4 -> 16 -> 64 GiB`, `207 GiB` host VA) before **11/11 Chromium processes demoted to Tier 1** (`0` `CodeGroup` evictions).
  - **VS Code `1.151.1`** (Electron 43 / Chromium 150 / Node 24, 120-module TS repo + 4,002-line `big.ts`, 8 s settle):
    - Cold: Tier 2 `window 1,533.6 / title 4,636.4 / visual 4,685.1 ms` (`exits_svc 1,951,719`) vs. Tier 1 `1,383.5 / 4,156.6 / 4,201.8 ms` (`exits_svc 674,253`) — **`+480 ms` (`+11.5%`) slower**.
    - Warm: Tier 2 `window 1,283.7 / title 3,968.9 / visual 4,001.7 ms`, `EDITOR_SCROLL 20.51 fps`, `TYPING p50 35.10 ms`, `VmRSS 2,933.5 MiB` (`Pss 2,825.1 MiB`, `host_vmas 7,400`), `exits_svc 1,802,669` vs. Tier 1 `1,083.6 / 3,686.9 / 3,701.6 ms`, `EDITOR_SCROLL 18.57 fps`, `TYPING p50 36.72 ms`, `VmRSS 3,083.8 MiB` (`Pss 2,990.8 MiB`, `host_vmas 9,437`), `exits_svc 640,656` — **`+200 / +282 ms` (`+7.6%`) slower**, **`2.8×` `exits_svc`**, **`-150 MiB` RSS / `-2,037` VMAs** from compact layout; `31` arena growths (`4 -> 16 -> 64 GiB`, `218 GiB` host VA) before **15/15 `code` processes demoted to Tier 1** (only `copilot-runtime`, 8 GiB, remained on Tier 2; `0` `CodeGroup` evictions).
- **Physical 39-bit Android 16 (`SM-S9110`, 4 KiB pages, Adreno 740 Vulkan `dma-buf`, Alpine 3.24 `chromium 158.0.8127.107-r0`, `--no-first-run https://example.com`)**:
  - Tier 2 Cold (`16.5°C`): `START DisplayActivity 3.81 s`, `Displayed 4.14 s`, `VmRSS 1,300.5 MiB` (`Pss 1,088.0 MiB`), `host_vmas 7,376`; `am send-trim-memory RUNNING_CRITICAL` reclaimed 1 idle `32 GiB` secondary superblock (`VmSize 93.56 -> 52.48 GiB`, `VmRSS 1,300.5 -> 918.1 MiB`, `Pss 727.9 MiB`) and woke cleanly on swipe.
  - **Tier 2 Warm (`17.0°C`) vs. Tier 1 Warm (`18.6°C`)**:
    - `START DisplayActivity` **`4.04 s` vs. `2.31 s` (`+1.73 s` / `+75%` slower)**; `Displayed` **`4.33 s` vs. `2.45 s` (`+1.88 s`)**.
    - **`CodeGroup` evictions (`differs from theirs`)**: **`5` vs. `0`** (Tier 1 kept all `10` members / `168` shared ranges).
    - `VmRSS / Pss / Pss_Shmem`: **`1,624.3 / 1,480.2 / 638.8 MiB` vs. `1,173.4 / 988.3 / 218.8 MiB`** (`+451 MiB` RSS / `+492 MiB` PSS / **`+420 MiB` `Pss_Shmem`** from duplicated per-process `DbtSpace` caches).
    - `host_vmas`: `7,942` vs. `8,899`.
- **Three root causes identified and fixed**:
  1. **Wasted pre-demotion arena growth churn**: PartitionAlloc's 48 GiB GigaCage (`end = 0x2_000f_0000 -> 0x9_0000_0000 -> > MAX_ARENA_SIZE`) and V8's 1 TiB `PROT_NONE` sandbox triggered `12–31` `4 -> 16 -> 64 GiB` live arena growths (`207–218 GiB` host VA) immediately before `ensure_arena_covers` permanently demoted the process to Tier 1.
     - *Fix (`core/kernel/src/mm.rs`)*: Added `target_arena_size()` (checking `highest_vma_end()` against the cap while sizing buddy leases from accessible `prot != 0` VMAs only), added `check_arena_reserved_end(end)` for `PROT_NONE` (`prot == 0`) VMAs (skipping premature elastic growth while `end <= max_arena_size() - GUARD_BYTES` and immediately demoting when `end` exceeds the cap so single-threaded processes demote cleanly into one Tier 1 `CodeGroup`), and wired `set_protection` (`mprotect`) to pre-demote before `back_reserved` past the cap and call `ensure_arena_covers(max_accessible_end)` only when a sub-range becomes accessible.
  2. **Stale `vdso_svc = true` after demotion to Tier 1**: `loader.rs` maps `vdso::svc_image()` for Direct Arena processes, and `demote_direct_arena()` never restored host `[vdso]` + `[vvar]`, leaving demoted Tier 1 processes paying `2.8×–5.5×` extra `exits_svc` on `clock_gettime`.
     - *Fix (`core/kernel/src/mm.rs`)*: Tracked `Mm::vdso_timens` (set in `vdso_syscalls`, preserved across `Mm::fork`) and added `Mm::restore_host_vdso()` called on permanent `demote_direct_arena()`, restoring native host `vdso::image()` clock entries (`vdso_svc = false`, `invalidate_code`, `exec_changes.full = true`) whenever `!vdso_timens`, `users.len() <= 1` (single-threaded so no sibling can be parked at `vdso + off + 8`), and both `[vvar]` and the unmodified `svc_image()` VMA are intact.
  3. **`CodeGroup` eviction cascade on Alpine Chromium (`compact_layout`)**: Inspecting `/proc/<pid>/maps` on `SM-S9110` pinpointed the exact cause: V8's `CodeRange::InitReservation` passed an advisory non-fixed `256 MiB` `mmap` hint at `0xd000_0000..0xe000_0000` (`[3.25 GiB, 3.50 GiB)`), which `Mm::hint_fits` accepted directly inside the Large canonical `.so` band (`[2.5 GiB, 3.5 GiB)`), colliding with `RemapEmbeddedBuiltins` (`0xd7dc_0000..0xd7fe_f000`) and Mesa/Vulkan `.so`s and evicting 5 Chromium processes from `CodeGroup`.
     - *Fix (`core/kernel/src/mm.rs`)*: Updated `Mm::hint_fits` under `compact_layout` to decline advisory non-fixed hints overlapping `[CANONICAL_LIB_START_DIRECT, CANONICAL_LIB_END_DIRECT)` (`[1 GiB, 3.5 GiB)`), steering V8's `CodeRange` via `find_free` outside the canonical `.so` window while leaving `MAP_FIXED*` dynamic-linker overlays unaffected.
- **Post-fix verification**:
  - **Unit, workspace, and differential checks**: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `appine-kernel` (`1,108/1,108` pass, incl. `39/39` `direct_arena::tests` with 3 new regression tests `prot_none_reservations_skip_growth_within_cap_and_demote_past_cap`, `demote_restores_host_vdso_unless_timens_or_multithreaded`, and `compact_layout_hint_fits_shields_canonical_so_window`, plus `4/4` `vdso::tests`), and `scripts/difftest -t 2 vdso ptrace seccomp` (`3/3` ok).
  - **Headless 48-bit ARM64 Linux (Debian 13 Chromium & VS Code, Tier 2 post-fix)**:
    - **Chromium 156**: wasted arena growths **`12 -> 0`**, host VA **`207.33 -> 79.31 GiB` (`-128 GiB`)**, `exits_svc` **`789,489 -> 141,372–143,682` (`5.5×` drop, exact parity with Tier 1 `144,302`)**, `ANIM 60.04 fps`, `SCROLL 60.00 fps` (`j33 = 0`), `VmRSS 1,141.1 MiB` (`Pss 1,096.3 MiB`, `host_vmas 2,762` — lower than Tier 1 `1,179.7 MiB` / `3,572` VMAs), `0` `CodeGroup` evictions.
    - **VS Code 1.151.1**: wasted arena growths **`31 -> 1`** (only `copilot-runtime` grew `4 -> 8 GiB` and remained on Tier 2), host VA **`218.22 -> 90.24 GiB` (`-128 GiB`)**, `exits_svc` **`1,802,669 -> 600,611` (`3.0×` drop, below Tier 1 `640,656`)**, `EDITOR_SCROLL 23.75 fps` (vs. Tier 1 `18.57 fps`), `TYPING p50 36.95 ms`, `VmRSS 3,023.2 MiB` (`Pss 2,919.1 MiB`, `host_vmas 7,440` vs. Tier 1 `3,083.8 MiB` / `9,437` VMAs), `0` `CodeGroup` evictions (`0` demoted ranges).
  - **Physical 39-bit Android 16 (`SM-S9110`, Alpine Chromium 158.0 + Vulkan `dma-buf`, Tier 2 Warm post-fix `15.8°C`)**:
    - `START DisplayActivity` **`4.04 s -> 2.55 s` (`-1.49 s` / `-36.9%`)**, `Displayed` **`4.33 s -> 2.73 s` (`-1.60 s` / `-37.0%`)** (near Tier 1 Warm `2.31 / 2.45 s`).
    - `CodeGroup` evictions **`5 -> 0`** (`10` members, `168` shared ranges — identical to Tier 1); wasted arena growths **`7 -> 0`**.
    - `VmRSS` **`1,624.3 -> 1,226.8 MiB` (`-397.5 MiB`)**, `Pss` **`1,480.2 -> 1,022.1 MiB` (`-458.1 MiB`)**, `Pss_Shmem` **`638.8 -> 308.9 MiB` (`-330 MiB`)**, `SwapPss` **`100.7 -> 0.3 MiB`**, `host_vmas` **`7,870`** (`-1,029` vs. Tier 1 `8,899`).
    - Instrumentation regression check on `SM-S9110`: `DisplayTest#alpineFirefoxWayland` and `MachineTest#trimMemoryKeepsTheMachineWorking` pass (`32 s`, `0` regressions).

---

## 6. Future Work: Keeping Sparse High-VA Workloads (Chromium / VS Code) on Tier 2

Commit `475d63cb` eliminated the Tier 2 demotion regressions on Chromium and VS Code (bringing them to parity with Tier 1 while retaining lower RSS and fewer host VMAs), but every Chromium/Electron process using PartitionAlloc or V8 still permanently demotes to Tier 1. Keeping these workloads **on Tier 2**—to unlock the `~15–30%` CPU gains seen on Firefox, Node (when in-arena), and compiler/interpreter benchmarks—requires handling sparse high-VA layouts without inflating host VA budgets.

### 6.1 Core Constraint: Sparse VA Span vs. Compact Working Set

- **Why simpler shortcuts do not work**:
  - *Ignoring `PROT_NONE` until `mprotect`*: Already tested during §5.1; PartitionAlloc (`~48 GiB` GigaCage) and V8 (`1 TiB` Sandbox) actively `mprotect(RW)` and hammer loads/stores inside high-VA slices, so deferred demotion only causes late multithreaded demotion, buddy pool exhaustion, and split `CodeGroup`s.
  - *Enlarging `max_arena_size()`*: Physically impossible on 39-bit Android hosts (`512 GiB` total host VA < V8's `1 TiB` sandbox) and prohibitive across 10–15 concurrent processes even on 48-bit hosts.
  - *Returning `ENOMEM` above `32 GiB` to force smaller guest reservations*: PartitionAlloc and V8 enforce hard minimum reservation sizes; rejecting their `PROT_NONE` reservations crashes processes at startup.
- **The actual opportunity**: Although guest VA spans `48 GiB–1 TiB`, actual committed (`prot != 0`) heap memory per Chromium/Electron process is typically only tens to a few hundred MiB, concentrated in a few discrete islands:
  - Low VA `[0, 4 GiB)`: stacks, main binary, `.so`s, globals, `brk`.
  - PartitionAlloc pools: committed `2 MiB` superpages concentrated in the front few hundred MiB of each pool.
  - V8 JS heap: contained inside a single `4 GiB`-aligned **Pointer Compression Cage** within the `1 TiB` sandbox.

### 6.2 Layer 1 (Foundation): Hybrid Tier 2 + JIT Soft-TLB Fallback

Eliminate permanent demotion past `max_arena_size() - GUARD_BYTES` by keeping the process on Tier 2 with a compact primary arena (`4 GiB` or `8 GiB`) and replacing the Tier 0 bailout on out-of-bounds addresses with a JIT-side Soft-TLB slow path:

- **Codegen (`core/engine/src/c/dbt_translate.c`)**:
  - Keep the in-arena hot path (`bic T1, Rn, ARENA_MASK; cbnz T1, .cold; add T2, Rn, ARENA_BASE`) unchanged so `< arena_size` accesses pay zero extra cost.
  - Retarget `.cold` from `R_INTERP` (Tier 0 interpreter) to an out-of-line Soft-TLB lookup reusing Tier 1's existing 2 MiB STLB / 4 KiB TLB (`dbt_emit_tlb_check_reg`), which `Mm` already maintains for all VMAs.
  - Preserve block-local `t2_base_reg` / `arena_ok_mask` soundness: `.cold` must never mark an out-of-arena register as validated in-arena (execute the single memop in the cold path, or only populate `T2` across a bounded multi-offset sequence when a 2 MiB STLB entry covers the full offset span).
- **Host VA & VMA footprint**: Each Chromium/VS Code process holds only a `4 GiB` primary arena with **zero** mirrored host VMAs for high-VA PartitionAlloc/V8 pages.
- **Bonus vDSO win**: Placing `[vvar]` + `[vdso]` above `arena_size` allows native host `vdso::image()` clock reads of `[vvar]` to miss `ARENA_MASK` and resolve directly through the JIT Soft-TLB (`0` host `SIGSEGV`s, `0` `exits_svc`, `0` BKL trips), removing the `2.8×–5.5×` `exits_svc` cost of `vdso::svc_image()` even while staying on Tier 2.
- **Expected ceiling of Layer 1 alone**: Low-VA accesses (`< 4 GiB`: stack, vtables, `.rodata`/`.bss`) run at full Tier 2 speed, but high-VA PartitionAlloc/V8 heap accesses (`~40–60%` of dynamic loads/stores) pay a taken branch to the cold Soft-TLB stub plus return branch (and lose Tier 2 fast loops on high-VA pointers). Layer 1 alone therefore serves primarily as the non-demoting foundation; Layer 2 delivers the bulk of the speedup.

### 6.3 Layer 2 (Performance): Window 0 + Sparse High-VA Segment Table

Accelerate hot PartitionAlloc and V8 heap accesses with hardware MMU mirroring—without mirroring empty `PROT_NONE` gaps—by pairing Window 0 with a small, position-independent sparse segment table in `CTX`:

- **Window 0 + XOR-hashed direct-mapped segment table (zero extra stolen registers)**:
  - Window 0 (`[0, arena_size)`) keeps its existing 3-instruction `ARENA_BASE` / `ARENA_MASK` fast path (zero regression on Firefox, compilers, and stack accesses).
  - On Window 0 miss, the cold path probes a small L1-resident direct-mapped segment table in `CTX`—**128 entries × `128 MiB`** (`2 KiB` total, covering `16 GiB` of sparse active heap; or `128 × 256 MiB`) indexed by an XOR-folded hash (`(seg ^ (seg >> 5)) & 127` for `128 MiB` or `(seg ^ (seg >> 7)) & 127` for `256 MiB`) to prevent `16 GiB`-aligned PartitionAlloc/V8 pools from colliding at slot 0—in 8 NZCV-preserving instructions before falling back to Layer 1's Soft-TLB:

    ```asm
    lsr  T1, Rn, #27              ; 128 MiB guest segment number (or #28 for 256 MiB)
    eor  T1, T1, T1, lsr #5       ; fold upper bits so 16 GiB-aligned pools never collide
    and  T1, T1, #127             ; 128 entries = 2 KiB in L1
    add  T1, CTX, T1, lsl #4
    ldp  T1, T2, [T1, #SEG_OFF]   ; T1 = expected guest_seg_tag, T2 = host_base - guest_base
    eor  T1, T1, Rn, lsr #27
    cbnz T1, .soft_tlb_fallback   ; unmirrored segment -> Layer 1 Soft-TLB (never Tier 0)
    add  T2, Rn, T2
    b    .rejoin                  ; rejoins the same hardware-MMU ldr/str [T2, #imm]
    ```

- **Demand-allocated `128 MiB` (or `256 MiB`) host segment slots & outer `±64 KiB` guards**:
  - Allocate a `128 MiB` host slot from the buddy pool only when a guest `128 MiB` segment has committed (`prot != 0`) demand-faulted pages; pure `PROT_NONE` regions consume **0 bytes of host VA and 0 host VMAs**. Measured across all 13 live Chromium processes and all 17 live VS Code processes, 100% of active high-VA segments fit in just `7.4 GiB` (Chromium) and `20.1 GiB` (VS Code) of host VA at `128 MiB` granularity—keeping total host VA (`59.4 GiB` / `88.1 GiB` including `4 GiB` Window 0s) comfortably inside 39-bit Android's `128 GiB` budget.
  - Flank each host segment slot with outer `±64 KiB` `PROT_NONE` guards so the entire `[0, seg_size)` interior is hole-free while any `[T2, #imm]` (`|imm| <= 32 KiB`) straddling a segment boundary faults cleanly into `guard.c` for exact Tier 0 single-stepping.
- **Zero impact on code sharing**: Because the segment table lives in per-thread/`Mm` `CTX` rather than translated instructions, all generated code remains bit-identical across processes—preserving Tier 2 `CodeGroup` and `.dbt` disk-cache sharing and allowing live segment updates via `arena_generation` with zero JIT invalidation.
- **High-VA hot-code optimizations**:
  - *Loop / trace preheader hoisting* (`core/engine/src/c/dbt_loop.c`, `core/engine/src/c/dbt_trace.c`): Hoist segment lookup and `128 MiB` runway checks into loop/trace preheaders so V8 TypedArray, Blink scan, and TypeScript compiler loops (`20.0–26.2%` of all high-VA accesses) run at native Tier 2 speed with zero per-iteration lookup.
  - *Window 0 first everywhere*: Step 1 profiling confirmed that under `compact_layout`, `94–100%` of dynamic accesses originate from `< 4 GiB` PCs (V8 `CodeRange` lands below `4 GiB` in nearly all processes) and even `>= 4 GiB` JIT code still performs `43.7%` of its accesses `< 4 GiB`, so keeping Window 0 as the universal inline fast path is optimal without JIT-only codegen variants.

### 6.4 Step 1 Empirical Survey Findings (Done)

Measured on headless 48-bit ARM64 Linux (`Debian 13`, Chromium `156.0.8078.159` + VS Code `1.151.1` under `--tier 2 --sandbox` compact layout) via `/proc/<pid>/smaps` + `/proc/<pid>/stat` snapshots and an isolated exact dynamic load/store profiler (`5.25 B` Chromium memops, `28.94 B` VS Code memops, `0` counter overflows, zero committed engine changes):

- **Dynamic `< 4 GiB` vs. `>= 4 GiB` access split**:
  - **Chromium 156**: `82.32%` `< 4 GiB` vs. `17.68%` `>= 4 GiB` (`gpu-process` `98.1%` `< 4 GiB`; `browser` `69.5% / 30.5%`; active `renderer`s `64.0–68.9%` `< 4 GiB` vs. `31.1–36.0%` `>= 4 GiB`).
  - **VS Code 1.151.1**: `53.63%` `< 4 GiB` vs. `46.37%` `>= 4 GiB` (main renderer `46.5%` `>= 4 GiB`; `tsserver` `50.8–51.1%` `>= 4 GiB`; `extHost`/`NodeService` `42.7–51.1%` `>= 4 GiB`).
  - **`SP`-based accesses**: `100.0%` `< 4 GiB` (`27.2%` of Chromium / `25.1%` of VS Code total memops).
  - **`[4 GiB, 8 GiB)` spillover**: negligible (`0.06%` Chromium / `0.48%` VS Code) — keeping Window 0 fixed at `4 GiB` is optimal.
  - **Self-loop concentration**: `20.0%` of Chromium's high-VA accesses and `26.2%` of VS Code's high-VA accesses (`12.1%` of all VS Code memops) execute inside self-loops.
- **Dual-Window rejected**: Every renderer/Electron/Node process splits hot high-VA accesses across 2–5 separate `4 GiB`/`16 GiB`-aligned islands (PartitionAlloc pools + V8 Pointer Compression Cage). Window 0 + Top-1 `4 GiB` Window 1 captures only **`57.04%`** of high-VA accesses on both Chromium (`92.4%` total) and VS Code (`80.1%` total; main renderer `52.3%`) while requiring `136.0 GiB` total host VA across 17 VS Code processes (exceeding 39-bit Android's `128 GiB` budget).
- **Direct-mapped hash finding (`ubfx #28, #6` conflict bug caught before implementation)**: PartitionAlloc pools (`0x8_0000_0000`, `0xc_0000_0000`, `0x14_0000_0000`, `0x1c_0000_0000`) and V8 cages (`0x50_0000_0000`, `0x60_0000_0000`) are `16 GiB`-aligned (`seg256 & 63 == 0`), so naive `dm64 raw (s & 63)` maps all of them to slot 0 (only `2.4%` / `12.5%` conflict-free hi-VA accesses; `59.7%` / `76.7%` best-in-slot hit rate). Adding a single XOR fold + 128 entries (`2 KiB`) resolves conflicts almost completely:
  - **`128 × 128 MiB`, `(s ^ (s >> 5)) & 127`**: Chromium **`100.00%`** hi-VA hit (`100.0%` conflict-free, `7.38 GiB` host VA for 100% / `5.50 GiB` for 99%), VS Code **`99.92%`** hi-VA hit (`99.71%` conflict-free, `20.12 GiB` host VA for 100% / `11.00 GiB` for 99%, total `88.1 GiB` incl. 17 × `4 GiB` Window 0s).
  - **`128 × 256 MiB`, `(s ^ (s >> 7)) & 127`**: Chromium **`100.00%`** hi-VA hit (`100.0%` conflict-free, `14.75 GiB` host VA), VS Code **`99.99%`** hi-VA hit (`97.0%` conflict-free, `38.75 GiB` host VA, total `106.8 GiB`).
- **Selected architecture**: Skip Dual-Window; proceed to Step 2 (Layer 1 Hybrid Tier 2 + JIT Soft-TLB + high-VA `[vvar]`/`[vdso]`) followed by Step 3 (Layer 2 `128 × 128 MiB` XOR-hashed sparse segment table + `dbt_loop.c`/`dbt_trace.c` preheader hoisting).

### 6.5 Step 2 Implementation & Verification (Done)

Implemented Layer 1 across `core/engine` (`dbt_internal.h`, `dbt.c`, `dbt_translate.c`, `dbt_trace.c`) and `core/kernel` (`direct_arena.rs`, `loader.rs`, `mm.rs`):

- **Engine Hybrid Tier 2 (`STUB_ARENA_TLB`)**:
  - Replaced out-of-arena `R_INTERP` bailouts in `emit_memop_direct_arena`, `M_LITERAL > 4 GiB`, `M_REG`, atomics, `DC ZVA`, and `DC CVAC`/`IC IVAU` with an out-of-line Soft-TLB stub (`STUB_ARENA_TLB`, `<= 18` words, using existing `TO_REFILL_READ`/`TO_REFILL_WRITE` relocs so `.dbt` disk templates remain format-compatible).
  - Added straight-line `arena_scan_t2_span` lookahead (up to `GROUP_SPAN = 2048 B`, skipping non-clobbering DP-imm/DP-reg/SIMD/hint ops) and per-block `[t2_tlb_lo, t2_tlb_hi)` / `t2_tlb_write` tracking (met across forward joins in `resolve_fwd_join`), keeping runtime-checked bases out of `arena_ok_mask` while preserving full `t2_hit` coalescing for both in-arena and high-VA accesses.
- **Kernel High-VA `[vvar]`/`[vdso]` & Non-Demoting Sparse-VA Mode**:
  - Mapped host `[vvar]` + native `vdso::image()` at `VDSO_TOP_DIRECT = (1 << 47) - 16 MiB` (`mm.vdso_svc = !vdso::host()`), removing `vdso_timens` and `restore_host_vdso()`.
  - Added `Mm::arena_sparse_high_va` (inherited across `Mm::fork`): past-cap `PROT_NONE` or accessible VMAs lock into a compact `4 GiB` Window 0 instead of permanently demoting to Tier 1, allow advisory hints up to `DEFAULT_MMAP_TOP` (still shielding `[1 GiB, 3.5 GiB)`), and skip `memfd` backing for out-of-window anonymous mappings (`arena_prefers_memfd(start)`).
- **Verification & Benchmarks**:
  - `appine-engine` (all 148 `dbt` tests including new `direct_arena_hybrid_soft_tlb_high_va_and_precision` + `.dbt` round-trip, `dbt_loop`, `dbt_trace`, `guard`, `interp`, `mmu`), `appine-kernel` (`43/43` `direct_arena`/`dbt_cache`/`loader` tests including `hybrid_tier2_sparse_high_va_machine_end_to_end`), `clippy --workspace --all-targets -- -D warnings`, `cargo fmt`, macOS `!DBT_SUPPORTED` check, and `difftest -t 2 vdso ptrace seccomp` all passed.
  - **`appine-bench` (pure in-arena Tier 2)**: `1.16×` geomean vs Tier 1 `1.41×` (zero regression).
  - **Chromium 156 (`--sandbox`, warm `.dbt`, 15 procs)**: **0 permanent demotions** (all 11 Chromium procs on Tier 2 in 1 `CodeGroup`, 1 × `64 GiB` superblock); `window = 1050 ms` (Tier 1 `900 ms`), `anim/scroll = 59.4–60.0 fps`, `V8 = 40.0–46.9 ms` (Tier 1 `31.3 ms`), `exits_svc = 147,840` (Tier 1 `147,619`, confirming native high-VA vDSO), `exits_interp = 5,664` (Tier 1 `5,806`, `-2.4%`), `Pss = 1112.7 MiB` (Tier 1 `1133.2 MiB`), `host_vmas = 2,795` (Tier 1 `3,584`, `-22%`), `host_va = 79.32 GiB`, live `trim_memory = 5.1 ms` (`wake ok=true`).
  - **VS Code 1.151.1 (`--sandbox`, warm `.dbt`, 18 procs)**: **0 permanent demotions** (all 17 Code/Electron procs on Tier 2, 1 × `64 GiB` superblock); `window = 1284 ms` / `visual_ready = 4152 ms` (Tier 1 `1134 ms` / `3819 ms`), `scroll = 27.6–32.2 fps` (`j33=12, j50=9` vs Tier 1 `j33=15, j50=13`), `typing p50 = 22.35 ms` (Tier 1 `22.28 ms`), `exits_svc = 524,887` (Tier 1 `545,253`), `exits_interp = 93,053` (Tier 1 `98,708`, `-5.7%`), `Pss = 2790.0 MiB` (Tier 1 `2906.1 MiB`, `-116 MiB`), `host_vmas = 6,778` (Tier 1 `9,021`, `-25%`), `host_va = 88.43 GiB`, live `trim_memory` wake `ok=true`.

### 6.6 Step 3 Implementation & Verification (Done)

Implemented Layer 2 across `core/engine` (`engine.h`, `cpu.c`, `guard.c`, `internal.h`, `dbt_internal.h`, `dbt.c`, `dbt_routines.c`, `dbt_translate.c`, `dbt_disk.c`, `dbt_loop.c`, `dbt_trace.c`, `lib.rs`, `tests/dbt.rs`) and `core/kernel` (`direct_arena.rs`, `mm.rs`, `task.rs`) in two stages (**Step 3a** core sparse segment table + fault recovery + memops + kernel pool/mirroring; **Step 3b** fast-loop & trace preheader hoisting + production tuning):

- **Step 3a — Engine Sparse Segment Table, Split `STUB_ARENA_TLB`, Guard & Memops**:
  - Added `struct appine_arena_seg_table` (`128 × 128 MiB` XOR-hashed `slots[128]` at offset `0` + sorted `rev[128]` reverse index) and `cpu->dbt_arena_segs` (relocating `orig_x0` into alignment padding before `stlb` so `TLB_OFF == 480`, `STLB_OFF == 143360`, and `sizeof(appine_cpu) == 176128` stay unchanged), bound per-thread via `Dbt::set_arena_segs` without detaching or invalidating code.
  - Upgraded `STUB_ARENA_TLB` (`ARENA_TLB_STUB_MAX_WORDS = 20`) to a **two-tier V2 layout**: a 10-word inline Layer 2 sparse-segment probe (`dbt_emit_arena_seg_probe`, `0` spills, NZCV-free) rejoining `[T2, #imm]` directly on hit, plus a 6–7 word cold tail branching (`b TO_ARENA_TLB`) to shared center-island `emit_arena_tlb_slow` (Layer 1 4 KiB Soft-TLB + `d->refill[write]`). Keeping Layer 2 inline while outlining Layer 1 cuts `.dbt` image size (`285 MiB` Chromium vs `332 MiB` inline-both) without the `bl/ret` + `x30` spill overhead that regressed V8 when outlining Layer 2.
  - Extended `guard.c` (`appine_guard_run_arena`, `find_arena_seg_rev`, `find_arena_unshift_delta`) for async-signal-safe fault recovery and multi-segment fast-loop register unshifting across Window 0 and all active sparse segments (preserving `±64 KiB` outer guard -> `STEP_TIER0` and interior -> `FAULT`).
  - Upgraded all 7 Direct Arena center-island memops (`emit_da_memop_resolve`) to resolve single-segment sparse high-VA spans alongside Window 0; doubled `ARENA_FAULT_MAX` from `2^21` (`32 MiB`) to **`2^22` (`64 MiB` virtual)** so VS Code's 18-process shared `CodeGroup` no longer hits fault-table capacity flushes at 54% code-cache occupancy.
- **Step 3a — Kernel `SegPool`, High-VA Mirroring & Production Fixes**:
  - Added `SegChunk`/`SegPool` (`31` slots per `4 GiB` order-0 buddy block at `128 MiB + 128 KiB` stride with exclusive `±64 KiB` `PROT_NONE` guards; empty non-poisoned chunks return to `POOL`), refactored `MirrorMap` + `SparseSegLease` on `ArenaLease`, enabled high-VA `memfd` backing (`arena_prefers_memfd = direct_arena_eligible && !is_high_vdso_zone(start)`), added eager (`<= EAGER_MAX`) and demand (`ensure_arena_mirrored_for`) sparse segment activation with sticky hash-collision handling, dead-slot reclamation, and graceful per-segment detach on high-VA `ENOMEM` or unmirrorable VMA overlap (keeping the process on Tier 2), and wired `direct_arena_seg_table_ptr()` into `SpaceAttachment` + `arena_generation` live reloads.
  - Scaled `MEMFD_SLAB_POOL` chunk cap to **`SLAB_MAX_CHUNKS_39BIT = 64`** (`1 GiB` lazy VA cap on 39-bit hosts, `< 0.2%` of 512 GiB VA) and **`SLAB_MAX_CHUNKS_48BIT = 128`** (`2 GiB` lazy VA cap on 48-bit hosts; `16 MiB` chunks, `SLAB_MAX_IDLE_CHUNKS = 2`), cutting dedicated `memfd` churn by `-70%` on 39-bit Android Chromium (`1,137 -> 340`) and cutting host VMAs by `-59%` on 48-bit VS Code.
  - **Key pre-existing Tier 2 fix — `Backing::Shared` `tmpfs` demand mirroring**: Permitted `Backing::Shared` `tmpfs` mappings (Wayland SHM framebuffers and Chromium/Electron `/dev/shm` Mojo buffers) to zero-copy mirror on demand via `arena_vma_fd` strictly for pages already faulted into `mmu.translate` (preserving `v.eager_len() == 0`, per-page tmpfs quota charging, `PrivateFile` `tmpfs` exclusion, and `unmap_and_unmirror` in `Mm::punch_tmpfs`). Eliminated **56.9M** `SIGSEGV + Tier 0` single-step traps per VS Code run (`step_once: 56,909,582 -> 12`).
- **Step 3b — Loop & Trace Preheader Hoisting**:
  - Updated `dbt_loop.c` (`emit_fast_da_resolve_endpoints`, `da_shifted_bound`, `M_LITERAL >= 4 GiB`, `emit_fast_epilogue`) to resolve each pointer root across Window 0 or a single `128 MiB` sparse segment into per-root `cpu->dbt_groups[i]` addends so high-VA V8/Blink/TypeScript self-loops run natively across multiple segments.
  - Updated `dbt_trace.c` (`tb->da_entry_win0_mask`, `emit_trace_da_resolve` in `emit_trace_hoist_preheader_direct_arena`) to resolve hoisted base windows across Window 0 and sparse segments while gating `da_extra_ok` on Window 0 entry observations so high-VA invariant bases never trigger repeated `R_UNGROUP` bails.
- **Verification & Benchmarks** (headless 48-bit ARM64 Linux Debian 13, release builds, `--sandbox`, warm `.dbt`):
  - **Tests**: `appine-engine` (`114` `dbt` tests incl. `direct_arena_layer2_sparse_segments_guard_and_memops` and `direct_arena_layer2_sparse_fast_loops_and_traces`, `36` `dbt::disk`, `21` `dbt_loop`, `30` `dbt_trace`, `guard`, `interp`, `mmu`), `appine-kernel` (all `47` `direct_arena` tests incl. `seg_pool_split_poison_and_chunk_reclaim_unit`, `sparse_segments_eager_demand_collision_enomem_cow_and_trim`, `multithreaded_layer2_sparse_segments_machine_end_to_end`, and `shared_tmpfs_mirrors_on_demand_and_unmirrors_on_punch`), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`, macOS `!DBT_SUPPORTED` check, and `scripts/difftest -t 2 vdso ptrace seccomp` all passed.
  - **`appine-bench --skip-tier0`**: Tier 2 geomean **`1.19×`** vs Tier 1 **`1.43×`** (`sha256 1.05×`, `lz 1.44×` vs `1.90×`, `sort 1.22×` vs `1.51×`, `crc32 1.03×`, `vm 1.25×` vs `1.86×`) — zero regression on in-arena workloads.
  - **Chromium `156.0.8078.159`** (15 procs, warm `.dbt`, 2 runs): **0 permanent demotions** (`1 × 64 GiB` superblock, `host_va = 79.64 GiB`), `window = 1083 ms` / `visual_ready = 1086 ms` (Tier 1 `867–918 ms`), `anim/scroll = 60.0 fps` (`j33=0, j50=0, max 19.7 ms`), **`V8 = 33.5–33.6 ms`** (down from Step 2 `40.0–46.9 ms`, **`-22% to -28%`**; Tier 1 `24.6–28.3 ms`), **`exits_interp = 113`** (down from Step 2 `5,664` / Tier 1 `5,239–5,418`, **`-97.9%`**), `Pss = 1,104–1,109 MiB` (Tier 1 `1,121–1,130 MiB`), live `trim_memory = 15.8–20.3 ms` (`Pss = 674.5 MiB` vs Tier 1 `893.2 MiB`, `wake ok=true`), `.dbt = 19 files / 285.1 MiB`.
  - **VS Code `1.151.1`** (18–19 procs, warm `.dbt`, 2 runs): **0 permanent demotions**, **`EDITOR_SCROLL = 41.45–43.13 fps`** (`106–111` frames, `p50 16.81 ms`, `p95 64.6 ms`, `max 83.6–116.8 ms` vs Tier 1 `22.75–25.83 fps`, `max 533–802 ms` — **`+70% to +90%` higher scroll FPS and `5–7×` lower max hitch than Tier 1**), `EDITOR_TYPING = 25/25 p50 36.29–36.33 ms` (Tier 1 `35.8–37.9 ms`), `window = 1383–1400 ms` / `visual_ready = 4653–4853 ms`, **`exits_interp = 5,408–5,696`** (down from Step 2 `93,053` / Tier 1 `96,433–105,453`, **`-94.3%`**), `Pss = 2,714–2,829 MiB` (Tier 1 `2,890–2,949 MiB`), live `trim_memory = 42.2–46.7 ms` (`Pss = 1,586 MiB` vs Tier 1 `2,613 MiB`, `wake ok=true`).
  - **Physical 39-bit Android 16 (`SM-S9110`, 4 KiB pages, 512 GiB VA, Adreno 740 Vulkan `dma-buf`)**:
    - Native cross-compiled unit tests (`aarch64-linux-android30`, `umask 0022`): **`315/315` pass** (`appine-engine`: `lib` `3/3`, `guard` `4/4`, `dbt` `134/134`, `dbt_loop` `21/21`, `dbt_trace` `30/30`; `appine-kernel`: `direct_arena` `44/44`, `dbt_cache` `45/45`, `vdso` `4/4`, `oom` `16/16`, `loader` `14/14`); instrumentation `MachineTest#trimMemoryKeepsTheMachineWorking` pass.
    - **Alpine Chromium `158.0.8127.107-r0`** (`io.github.mthli.appine.debug`, `--no-first-run https://example.com`, 120 Hz, `24.6–26.0°C`): **0 permanent demotions**, **0 `CodeGroup` evictions** (`10` members / `168` shared ranges in one unified Tier 2 `CodeGroup`, `0` `Tier 1:` fallbacks, `0` wasted growths), `58–90` Layer 2 sparse high-VA segments attached (`1` unmirrorable segment detached cleanly without demotion); Tier 2 Warm `START DisplayActivity 3.34–3.81 s` (`Displayed 3.50–3.97 s`, `2 × 32 GiB` superblocks, `VmSize 93.3–93.4 GiB` leaving `418.6 GiB` free 39-bit VA headroom, `Pss 1,130–1,203 MiB`; Tier 1 Warm `2.34 s / 2.47 s`, `Pss 910.9 MiB` — startup delta is the one-time fork-child Tier 1 -> Tier 2 promotion + dual-tier `.dbt` mapping while single-process launch to zygote is faster on Tier 2: `0.42 s` vs `0.51 s`); live `am send-trim-memory RUNNING_CRITICAL` evicted `14` sleeping owners in `36 ms` and reclaimed `1–2` idle secondary superblocks in `17 ms` (dropping `VmSize` from `126.4 -> 52.6 GiB` and `Pss` from `1,083 -> 608 MiB` on cold run), waking cleanly on touch input. Raising `SLAB_MAX_CHUNKS_39BIT` from `16` to `64` cut dedicated `memfd` creations from `1,137` to `340` (`-70%`).
    - **Alpine Node.js `24.24.0` V8 compute + memory benchmark** (`Int32Array(1M)×20` + `80k` object sort + `20k` JSON + `16 MiB Buffer` fill/copy×8, warmed `r2`): in-window Tier 2 **`181.0 ms`** vs Tier 1 `227.0 ms` (**`-20.3%`**); past-`32 GiB` Layer 2 sparse high-VA (`12 × 4 GiB = 48 GiB` WebAssembly reservations, `0` demotions) Tier 2 **`191.6 ms`** (`typed 36.1 ms`, `obj 131.0 ms`, `buf 24.6 ms`) vs Tier 1 `210.5 ms` (`typed 46.0 ms`, `obj 144.4 ms`, `buf 20.1 ms` — **`-9.0%` overall, `-21.5%` TypedArray**).

### 6.7 Step 3 Follow-Up: Startup, PSS & Fork-Child `.dbt` Optimizations (Done)

Focused profiling of Chromium 156 and VS Code 1.151.1 on headless 48-bit ARM64 Linux (`Debian 13`, 4 KiB pages) pinpointed five concrete startup, fault-path, and `.dbt` code-size overheads and resolved them across `core/kernel` (`direct_arena.rs`, `mm.rs`, `syscall/proc.rs`) and `core/engine` (`dbt_internal.h`, `dbt.c`, `dbt_translate.c`):

- **1. Incremental Direct Arena mirroring (`ensure_mirrored_fd`) + direct `Backing::Shared` `tmpfs` fault mirroring**:
  - Profiling showed `54,725` `ensure_arena_mirrored_for` traps on `Backing::Shared` `tmpfs` pages (`~180 ms` BKL time in VS Code) because `fault_range` left newly admitted `tmpfs` pages unmirrored and `ensure_arena_mirrored_for` re-`mmap(MAP_FIXED)`ed pages `0..k-1` on every 4 KiB fault inside a `2 MiB` `LEAF_SPAN` (`O(N²)`).
  - Added `MirrorMap::ensure_mirrored_range` / `ArenaLease::ensure_mirrored_fd` (skips sub-intervals already covering requested host protection `(old_hp & hp) == hp` without downgrading existing RW mirrors on reads, upgrades `shared` mirrors in-place via `mprotect`, and calls `mmap(MAP_FIXED)` only on unmirrored gaps) and added direct `arena_mirror_vma_range` in `fault_range` for `Backing::Shared` `tmpfs`.
- **2. Eager `probe_writes` on `mprotect(PROT_NONE -> RW)` commits**:
  - PartitionAlloc and V8 reserve `PROT_NONE` arenas and commit chunks via `mprotect(PROT_NONE -> RW)`. Previously `Mm::set_protection` left `probe_writes = false` and eagerly mirrored RO, triggering `18,908` (VS Code) and `3,177` (Chromium) immediate first-write `SIGSEGV` traps + duplicate `mmap(MAP_FIXED, RW)` upgrades.
  - Armed `v.probe_writes` (using the exact `Mm::map` neighbor rule) on single-VMA `mprotect(PROT_NONE -> RW)` commits of `<= EAGER_MAX` unwritten non-growsdown non-CoW anonymous spans, and skipped eager RO mirroring (`skip_eager_ro_anon`) for non-probed writable anonymous commits.
- **3. Coalesced CoW `LendingPlan::map` `arena_protect` calls**:
  - VS Code's `fork()` emitted `46,503` uncoalesced per-extent `parent.arena_protect` calls (`100,506` host `mprotect` syscalls, `40.7 ms` BKL time); `LendingPlan::map` now coalesces contiguous same-`ro` ranges before invoking `arena_protect`.
- **4. Suppress transient Tier 1 `.dbt` I/O on fork-promotable children + Zygote/ForkServer fast-track**:
  - Fork-promotable children (`arena_promotable`) briefly attached to a Tier 1 `CodeGroup`, loading/prewarming and persisting duplicate Tier 1 `.dbt` files (`4.3 MiB` Linux; `48 MiB` `libxul`/Chromium binaries on Android, driving the Android `+1.0–1.5 s` / `+220–290 MiB PSS` dual-tier gap).
  - Skipped `record_disk_sources`, `persist_after_unlock`, and `live_disk_persist_snapshot` while `!uses_arena() && is_fork_promotion_pending()`. Added per-parent `ForkArenaStats` (`promoted`, `execed`): once `promoted >= 2 && execed == 0` under `has_newborn_headroom`, subsequent `Mm::fork()` children fast-track straight into Tier 2 (`direct_arena_eligible = true`); any non-`vfork` child executing `execve` calls `Mm::note_fork_exec()`, immediately disabling fast-tracking so `fork + exec` workloads pay zero overhead.
- **5. Slim `SP` `STUB_ARENA_TLB` (`8–11` words) + `SP`-on-`T1` live-`T2` preservation**:
  - `SP` accesses are `100.0%` `< 4 GiB` in compact layout, yet every `SP` access (including `M_PRE` function prologues staged in `T0`) emitted a 17–20-word `STUB_ARENA_TLB` with a dead 10-word inline sparse-segment probe, bloating VS Code's `code.dbt` to `350 MiB` (`+57%` vs Tier 1 `223 MiB`); interleaved `[sp, #imm]` spills/reloads also evicted live high-VA heap pointers from `T2`.
  - Added `ARENA_TLB_SP_STUB_MAX_WORDS = 11` (`8–9` words for `T2`, `11` words for `dst_t1` saving/restoring live `T2` in `cpu->dbt_groups[7]`) routing rare high-VA stacks directly to center-island `TO_ARENA_TLB`, routed interleaved plain `[sp, #imm]` accesses (`arena_can_use_sp_t1`) through `host_base = T1` without evicting live non-`SP` `T2`, and updated `arena_scan_t2_span` to scan past interleaved `[sp, #imm]` accesses.
- **Verification & Benchmarks** (headless 48-bit ARM64 Linux Debian 13, release builds, `--sandbox`, warm `.dbt`):
  - **Tests & Checks**: `appine-engine` (`151/151` `dbt` incl. new `direct_arena_sp_t1_preserves_heap_base_and_high_va_sp_stub`, `21/21` `dbt_loop`, `30/30` `dbt_trace`, `4/4` `guard`, `interp`, `mmu`), `appine-kernel` (`1,116/1,116` unit tests incl. `47/47` `direct_arena::tests` with 3 new regression tests), `scripts/difftest -t 2 vdso ptrace seccomp`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`, and macOS `!DBT_SUPPORTED` `cargo check --tests -p appine-engine` all passed.
  - **`appine-bench --skip-tier0`**: Tier 2 geomean **`1.19×`** vs Tier 1 **`1.42×`** (zero regression).
  - **`fork + exec` (`100 × /bin/sh -c true`)**: Tier 2 **`60 ms`** vs Tier 1 **`67 ms`** (`0` fork promotions, zero `fork + exec` regression).
  - **Chromium `156.0.8078.159`** (warm converged, 2 runs): `window = 1,066.8–1,067.0 ms` (was `1,083 ms`), `visual_ready = 1,069.0–1,069.5 ms`, `V8 = 32.2–32.9 ms` (was `33.5–33.6 ms`), `anim/scroll = 60.0 fps` (`j33=0, j50=0`), `exits_interp = 96–101` (was `113`), `Pss = 1,002–1,004 MiB` startup / `646–671 MiB` post-trim (vs Tier 1 `1,029 / 898 MiB`), **`0` Tier 1 `.dbt` files** (`18 files / 297.3 MiB`), Zygote `fork_promote` dropped `6 -> 4` (2 Zygote children fast-tracked directly into Tier 2).
  - **VS Code `1.151.1`** (`settle-ms 8000`, warm converged, 2 runs): `window = 1,334.7–1,367.5 ms` (was `1,383–1,400 ms`), `visual_ready = 4,684.9–4,701.5 ms`, `code.dbt` shrank **`350 MiB -> 327 MiB` (`-23 MiB` / `-6.6%`)**, `EDITOR_SCROLL = 37.09–43.31 fps` (`max 83.49–100.88 ms` vs Tier 1 `22.75–25.83 fps`, `max 533–802 ms`), `EDITOR_TYPING p50 = 8.15–21.46 ms` (was `36.3 ms`), `Pss = 1,405 MiB` startup / `2,780–2,821 MiB` post-interactive / `1,638–1,769 MiB` post-trim (all lower than Tier 1 `2,871–2,949 / 2,522–2,613 MiB`), **`0` Tier 1 `.dbt` files**.
  - **Pending physical-device sign-off**: 39-bit Android real-device confirmation of the Chromium warm-launch / PSS gain from eliminating dual-tier `.dbt` files and Zygote fast-tracking remains to be measured once a physical phone is connected.
  - **Remaining architectural headroom (future work)**: Per-`128 MiB`-segment backing `memfd`s (so contiguous PartitionAlloc/V8 commits inside a sparse segment merge into one host VMA instead of `4,255` startup / `13,281` interactive unmergeable `MEMFD_SLAB_POOL` VMAs) remain an optional future phase if further VS Code / Chromium startup reduction is desired.

### 6.8 Step 3 Follow-Up B: Tier 2 Multi-Base `dbt_groups[]` Caching & Stub Reduction (Done)

Enabled Tier 1's intra-block multi-base grouping (`dbt_plan_group` + `dbt_emit_group` + 3-register `{T2, T1, T0}` LRU / 8-slot `cpu->dbt_groups[]`) for Tier 2 Direct Arena across `core/engine/src/c/` (`dbt_internal.h`, `dbt_translate.c`, `dbt_group.c`) so alternating non-`SP` high-VA heap bases, affine aliases, `SP` prologues/epilogues, `M_REG` pairs, and compile-time constant pages validate once per group instead of re-probing Layer 2 sparse segments and emitting redundant `STUB_ARENA_TLB` stubs:

- **Direct Arena group leader (`emit_group_host_base_arena`) & guard-band anchoring (`dbt_group.c`)**:
  - `emit_memop` runs `dbt_plan_group` + `dbt_emit_group` ahead of standalone `emit_memop_direct_arena`.
  - `finish_group` enforces Direct Arena's `±64 KiB` guard-band invariant via `arena_anchor_group` by forcing a 16-byte-aligned anchor `(int32_t)((uint32_t)g->lo & ~15u)` whenever `[g->lo - g->anchor, g->lo + g->bytes - g->anchor]` exceeds `±ARENA_INLINE_IMM_MAX` (`±32 KiB`, declining the group if any member fails `dbt_member_fits`).
  - `dbt_plan_group` skips 2-member spilled affine groups when a non-stolen base is already proven in Window 0 (`arena_ok_mask`) within `±32 KiB` (where two standalone `add T2, rn, ARENA_BASE` instructions beat spilling/reloading `dbt_groups[]`).
  - `emit_group_host_base_arena` lowers `< 4 GiB` `g->known` groups unchecked via `ARENA_BASE` (reusing non-stolen `lead->rn` when `delta == 0`) and validates all other groups once via `dbt_emit_arena_addr_tlb(..., R_UNGROUP)` (sharing `group_load_base` and the `dbt_emit_group` spill/member tail with Tier 1 soft-MMU), while fixing `dbt_emit_member` SP `wb_reg` writeback to kill `ARENA_T2_SP`.
  - Extended standalone `SP`-on-`T1` (`emit_memop_direct_arena`) to also preserve a live active group in `T2` (`x->grp_reg[0] >= 0`) while gating `dst_t1` on `!(x->active_groups & (1u << 7))` so `cpu->dbt_groups[7]` is never clobbered when all 8 group slots are live; updated `arena_scan_t2_span` to stop at `is_grouped_idx(x, j)`.
- **Verification & Benchmarks** (headless 48-bit ARM64 Linux Debian 13, release builds, `--sandbox`, warm `.dbt`):
  - **Tests & Checks**: `appine-engine` (`152/152` `dbt` incl. new `direct_arena_multi_base_grouping_guard_ungroup_and_fault_precision` covering alternating Seg A/Seg B/alias/stolen bases, `> 32 KiB` forced `LDR Q` guard-band anchoring, all-8-slot `dbt_groups[7]` preservation, `M_REG`, two-strike Layer 1 `R_UNGROUP`, `LDP Rt == Rn` page-crossing fault precision, and `< 4 GiB` `g->known` groups across `DefaultArena` and `GoArena`; `21/21` `dbt_loop`, `30/30` `dbt_trace`, `4/4` `guard`, `33/33` `interp`, `10/10` `mmu`, `3/3` lib), `appine-kernel` (`47/47` `direct_arena::tests`, `45/45` `dbt_cache::tests`), `scripts/difftest -t 2 vdso ptrace seccomp` (`3/3` ok), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`, `git diff --check`, and macOS `!DBT_SUPPORTED` `cargo check --tests -p appine-engine` all passed.
  - **`appine-bench --skip-tier0`**: Tier 2 geomean **`1.19×`** vs Tier 1 **`1.42×`** (`sha256 1.04×`, `lz 1.43×` vs baseline `1.45×`, `sort 1.22×`, `crc32 1.03×`, `vm 1.27×`; zero in-arena regression).
  - **Chromium `156.0.8078.159`** (warm converged, 2 runs): `window = 983.9–1,000.1 ms` (was `1,067 ms`, **`-67 to -83 ms`**), `visual_ready = 986.0–1,002.1 ms`, `V8 = 30.3–32.0 ms` (was `32.2–32.9 ms`), `anim/scroll = 60.0 fps` (`j33=0, j50=0`), `exits_interp = 94–98`, `Pss = 939.2–945.0 MiB` startup / `1,044.2–1,050.1 MiB` post-interactive / `636.2–646.0 MiB` post-trim (all below Tier 1 `1,029 / 1,130 / 898 MiB`), `chromium.dbt` shrank **`283.2 -> 247.8 MiB` (`-35.4 MiB` / `-12.5%`)**, total Chromium `.dbt` **`297.3 -> 260.4 MiB` (`-36.9 MiB` / `-12.4%`)**.
  - **VS Code `1.151.1`** (`settle-ms 8000`, warm converged, 2 runs): `window = 1,233.4–1,250.1 ms` (was `1,335–1,368 ms`, **`-101 to -117 ms`**), `visual_ready = 4,051.8–4,101.8 ms` (was `4,685–4,702 ms`, **`-600 to -633 ms` / `-13.5%`**, faster than Step 2's `4,152 ms`), cold `visual_ready = 4,735 ms` (was `5,079 ms`, **`-344 ms`**), `code.dbt` shrank **`326.7 -> 282.2 MiB` (`-44.5 MiB` / `-13.6%`)**, `exits_interp` dropped **`5,408–5,696 -> 931–1,068` (`-81%`)**, `EDITOR_SCROLL = 40.38–45.06 fps` (`p95 36–51 ms`, `j33=10–13, j50=5`), `Pss = 1,309–1,310 MiB` startup / `2,738–2,748 MiB` post-interactive / `1,220–1,281 MiB` post-trim (vs `1,405 / 2,780–2,821 / 1,638–1,769 MiB` prior and Tier 1 `2,871–2,949 / 2,522–2,613 MiB`).

### 6.9 Step 3 Follow-Up C: Compact `STUB_ARENA_TLB` Encoding, Wide Grouping & Slim `x29` Stubs (Done)

Empirical X-ray of converged §6.8 Tier 2 `.dbt` images showed `STUB_ARENA_TLB` still accounted for `41.4%` (`61.45 MiB` in `chromium.dbt`) to `45.6%` (`78.11 MiB` in `code.dbt`) of host code (`~1.31M` stubs in `code.dbt`, of which `~53K` used `x29` frame pointers and most carried `±2 KiB` offsets with inline 64-bit guest PCs and stub-side `mov T0, base`). Since outlining Layer 2 behind `bl/ret` already proved a `+19%` V8 regression in Step 3a, Follow-Up C compacted the Layer 1 tail, widened Direct Arena grouping, and slimmed `x29` stubs with zero extra cycles on Window 0 or Layer 2 sparse-segment hits across `core/engine/src/c/` (`emit.h`, `dbt_internal.h`, `dbt_routines.c`, `dbt.c`, `dbt_disk.c`, `dbt_group.c`, `dbt_translate.c`) and `core/engine/tests/dbt.rs`:

- **Compact `STUB_ARENA_TLB` encoding & unified center-island `emit_arena_tlb_slow` (`dbt_routines.c`, `dbt.c`, `dbt_internal.h`, `emit.h`, `dbt_disk.c`)**:
  - Replaced unused soft-MMU `d->refill[0/1]` slots on `*Arena` spaces with a unified `emit_arena_tlb_slow` exposing three entry points (`TO_REFILL_READ` compact read, `TO_REFILL_WRITE` compact write, `TO_ARENA_TLB` extended r/w) requiring no `.dbt` format changes.
  - Added a 32-entry (64-word) register-loader table in `emit_arena_tlb_slow` reading `base_reg` from `meta0[17:13]` into `T0` (eliminating stub-side `mov T0, base` and preserving `T0` unmodified for `pre_t0_live` `M_PRE` writebacks), inline `emit_arena_tlb_refill_body` on Soft-TLB miss, direct `T2 = base + addend` computation, and direct branch return to `s->resume` (or immediately after metadata when `resume_back == 0` for `dst_t1`).
  - Packed common `<= 4096 B` stubs with `offset ∈ [-2048, +2047]` into 2 metadata words (`meta0` + `meta1`) referencing a per-block shared `.quad x->pc` pool emitted in `dbt_emit_stubs` strictly when compact savings exceed 2 words; tightened `ARENA_TLB_STUB_MAX_WORDS` (`20 -> 16`, `14` words compact) and `ARENA_TLB_SP_STUB_MAX_WORDS` (`11 -> 10`, `4–6` words for `T2`, `8–10` for `dst_t1`), and mixed `ARENA_TLB_SP_STUB_MAX_WORDS` and `ARENA_GROUP_SPAN` into `appine_dbt_cache_fingerprint`.
- **Widened Direct Arena grouping, anchored `arena_ok_mask` skip & slim `x29` stubs (`dbt_group.c`, `dbt_translate.c`, `dbt.c`)**:
  - Widened Direct Arena group span from `GROUP_SPAN` (`2048 B`) to `ARENA_GROUP_SPAN = ARENA_INLINE_IMM_MAX - 16` (`32,752 B`) in `span_fits` and `plan_affine_uimm_step` (wide `bytes > 4096` stubs exit `R_UNGROUP` on Layer 2 miss / slim miss).
  - Allowed cross-page `plan_const_group` joining for `< 4 GiB` Window 0 constants, allowed `emit_group_host_base_arena` `skip_check` for `arena_ok_mask` bases even when `g->anchor != 0` (when `[g->lo, g->lo + g->bytes] ⊆ [-32 KiB, +32 KiB]`), and routed non-`M_REG` `x29` (`FP`) bases through slim `is_sp` stubs in both `dbt_group.c` and `dbt_translate.c` (keeping `SP_HOST`/`dbt_emit_sp_check`/`dst_t1` strictly scoped to `SP`).
- **Verification & Benchmarks** (headless 48-bit ARM64 Linux Debian 13, release builds, `--sandbox`, warm `.dbt`):
  - **Tests & Checks**: `appine-engine` (`153/153` `dbt` incl. new `direct_arena_compact_stubs_wide_groups_and_disk_roundtrip` covering compact/extended Layer 1 stubs, fault PC reconstruction, `12 KiB` wide groups, cross-page `< 4 GiB` const groups, anchored `arena_ok_mask`, and `.dbt` disk round-trip across `DefaultArena` and `GoArena`; `21/21` `dbt_loop`, `30/30` `dbt_trace`, `4/4` `guard`, `33/33` `interp`, `10/10` `mmu`, `3/3` lib), `appine-kernel` (`47/47` `direct_arena::tests`, `45/45` `dbt_cache::tests`), `scripts/difftest -t 2 vdso ptrace seccomp` (`3/3` ok), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`, `git diff --check`, and macOS `!DBT_SUPPORTED` `cargo check --tests -p appine-engine` all passed.
  - **`appine-bench --skip-tier0`**: Tier 2 geomean **`1.18×`** (down from `1.19×`; `vm 1.21×` down from `1.27×`) vs Tier 1 **`1.42×`**.
  - **Chromium `156.0.8078.159`** (warm converged, 2 runs): `chromium.dbt` shrank **`247.8 -> 234.4 MiB` (`-13.4 MiB` / `-5.4%`)**, total Chromium `.dbt` **`260.4 -> 246.4 MiB` (`-14.0 MiB` / `-5.4%`)**; `window = 1,033.4–1,050.7 ms`, `visual_ready = 1,035.5–1,052.5 ms`, `anim/scroll = 59.98–60.00 fps` (`j33=0, j50=0`), `V8 = 31.2 ms`, `exits_interp = 79–110`, `Pss = 867.4–889.6 MiB` startup (down from `939.2–945.0 MiB`, **`-55 to -72 MiB`**) / `967.6–1,002.2 MiB` post-interactive / `574.4–648.9 MiB` post-trim, `wake ok=true`.
  - **VS Code `1.151.1`** (`--settle-ms 8000`, warm converged, 2 runs): `code.dbt` shrank **`282.2 -> 268.9 MiB` (`-13.3 MiB` / `-4.7%`; cumulatively `-81.1 MiB` / `-23.2%` from Step 3's `350 MiB`)**; `window = 1,283.9–1,300.1 ms`, `title_ready = 4,014.2–4,057.5 ms`, `visual_ready = 4,068.1–4,135.4 ms`, `EDITOR_SCROLL = 41.04–45.39 fps` (`p50 16.73–16.75 ms`, `p95 66.25–66.26 ms`), `EDITOR_TYPING = 25/25` (`p50 4.72–20.49 ms`), `Pss = 1,254.0–1,263.4 MiB` startup (down from `1,309–1,310 MiB`, **`-46 to -56 MiB`**) / `2,722.6–2,774.9 MiB` post-interactive / `1,235.3 MiB` post-trim (warm 2), `exits_interp = 1,153` (warm 2), `wake ok=true`.
  - **Intermittent VS Code renderer `SIGSEGV` diagnosed & fixed**: Root-caused to `guard.c::find_arena_unshift_delta` reverse-looking up shifted fast-loop base pointers by host address instead of using the exact per-root addend in `cpu->dbt_groups[ptr_idx]`. In cross-`128 MiB`-segment `M_REG` fast loops (V8 `SerializedCodeData` `str q0, [x10, x11]` at `0x182b7ca4` and `ldrh/strh [x8, x10, lsl #1]` at `0x18286520`), a base pointer in segment `S_A` indexed into segment `S_B` shifted to `host_base(S_B) - offset` inside adjacent `SegChunk` slot `k - 1` (`S_OTHER`), so a mid-loop `2 MiB` demand-page fault unshifted the base using `S_OTHER.delta` and corrupted the guest pointer into `S_OTHER` (`+0x20000` stride error). Fixed by extending `struct appine_arena_fast_fixup` (`24 -> 40 B`, `sizeof` mixed into `appine_dbt_cache_fingerprint` and validated in `valid_arena_meta`) with packed 4-bit `shift_slot[16]` mapping each shifted guest reg `0..31` to its exact `cpu->dbt_groups[0..6]` slot in `dbt_loop.c`, deleting `find_arena_unshift_delta`, and unshifting directly via `cpu->dbt_groups[slot]` in `guard.c`. Verified with new engine regression test `direct_arena_fast_loop_cross_segment_mreg_fault_unshifts_via_dbt_groups` (failing before fix, passing after across `DefaultArena`/`GoArena` + `.dbt` round-trip) and `10/10` cold + `2/2` full warm interactive VS Code Tier 2 runs (`0` crashes, down from `5/15` pre-fix; warm `EDITOR_SCROLL 44.32–45.00 fps`, `EDITOR_TYPING p50 4.93–5.06 ms`, `POST_TRIM_WAKE ok=true`).

### 6.10 Post-Follow-Up C Joint Startup & Engine Profiling Survey (`fabccdb4`)

A joint kernel + engine + `.dbt` profiling survey on `fabccdb4` (headless 48-bit ARM64 Linux Debian 13, 4 KiB pages, release builds, `--sandbox`, warm `.dbt`, zero committed code changes) broke down the remaining Tier 2 vs. Tier 1 warm-startup gap (`+100 ms` Chromium `window` `1,016.8` vs. `916.8 ms`; `+183 / +351 ms` VS Code `window/visual_ready` `1,350.2 / 4,235.5` vs. `1,166.8 / 3,884.8 ms`), host VMA growth (`10,517` vs. `3,478` Chromium; `9,061 -> 22,220` vs. `3,576 -> 9,735` VS Code), V8 throughput, and `.dbt` size delta:

- **Kernel startup & VMA bottlenecks (`0 -> STARTUP` BKL memory-management delta: `+56–119 ms` Chromium, `+152.6 ms` VS Code startup + `+250 ms` during 8 s settle)**:
  1. **4 KiB `Backing::Shared` `tmpfs` page-fault + `mmap(MAP_FIXED)` storm (VS Code #1, also affects Tier 1)**: VS Code startup incurs `29,842` `PageFault`s (`208.6 ms` Tier 2 vs. `119.2 ms` Tier 1, **`+89.4 ms`**, with `20,049` `SIGSEGV`s inside fast loops writing `/dev/shm` Mojo / Wayland SHM buffers) and `32,997` more during 8 s settle (`305.0 ms` vs. `197.5 ms`, **`+107.5 ms`**). Because `fault_range` (`core/kernel/src/mm.rs`) passes `demand = PAGE_SIZE` (`4 KiB`) into `TmpfsMapping::fault_range` (`core/kernel/src/vfs/mod.rs`), every 4 KiB page runs `fstat` + `SEEK_DATA` + `FIEMAP` + `fallocate` + `futimens` plus a host `SIGSEGV` and `libc::mmap(MAP_FIXED, 4 KiB)` (`mir_w0 = 29,783 / 48.1 ms` startup + `30,924 / 66.6 ms` settle).
  2. **Fragmented `MEMFD_SLAB_POOL` VMAs & sparse-segment `mmap(MAP_FIXED)` churn (Chromium & VS Code)**: `/proc/self/maps` breakdown shows Chromium startup at `10,383` host VMAs (`win0 = 6,162` incl. `2,561` `memfd` and `2,423` `PROT_NONE` holes; `seg = 1,958` incl. `1,633` `memfd`), spending `58.6 ms` across `mir_w0` (`4,117 / 25.0 ms`), `mir_seg` (`3,105 / 15.1 ms`), `a_prot` (`2,985 / 8.9 ms`), and `a_unmir` (`2,900 / 9.6 ms`). VS Code climbs from `9,218` startup VMAs (`seg = 3,046`) to `23,081` interactive VMAs (`win0 = 9,075`, **`seg = 10,865` with `9,513` unmergeable `memfd` VMAs** across `101` slab chunks and `5` `SegChunk`s), spending **`128.2 ms`** across `22,242` `mir_seg` `mmap(MAP_FIXED)` calls (`3.7 -> 9.6 µs/call` as host VMA count grows) — empirically confirming the high value of per-`128 MiB`-segment backing `memfd`s (§6.7).
  3. **Uncoalesced `Mm::repossess` `arena.protect` calls**: Unlike `LendingPlan::map` (coalesced in §6.7), `Mm::repossess` (`core/kernel/src/mm.rs`) invokes `arena.protect(g, n, full)` per CoW run — emitting **`~69,800` host `mprotect` calls (`68 ms` BKL)** across a VS Code run (`4,925 / 7.6 ms` startup, `47,694 / 48.6 ms` settle, `5,988 / 5.0 ms` interactive, `11,220 / 6.8 ms` exit) and `1,883 / 5.1 ms` during Chromium startup.
  4. **Ruled out as non-bottlenecks**: `try_promote_direct_arena` (`4 / 3.4–4.0 ms` Chromium, `2 / 1.5 ms` VS Code), `ensure_sparse_segments_for_range` `quiesce_except` (`0.0–1.0 ms`), and off-BKL `.dbt` async load/prewarm (`d_imp` `72–74 ms` vs. `43–49 ms`, `d_pw` `159–165 ms` vs. `153–156 ms`).
- **Engine, V8 & `.dbt` X-ray findings**:
  1. **Standalone Electron 43 / V8 microbenchmarks** (`ELECTRON_RUN_AS_NODE=1 /usr/share/code/code`, 5 warmed runs, median Tier 2 vs. Tier 1): `json` `17.25` vs. `16.21 ms` (`+6.4%`), `sieve` `1.53` vs. `1.41 ms` (`+8.5%`), `typed_i32` `63.78` vs. `62.63 ms` (`+1.8%`), `obj_sort` `22.89` vs. `25.40 ms` (`-9.9%`), `tree_alloc` `22.06` vs. `22.43 ms` (`-1.6%`), with **`0` Layer 1 writes, `0` `l1_fail`, `0` `R_UNGROUP`, and `0` flushes**. The `+2%–8%` delta on high-VA JS loops reflects the 2-taken-branch `STUB_ARENA_TLB` Layer 2 probe (12 insns) vs. straight-line Tier 1 soft-TLB hit (8 insns) plus private (`tag != 0`) V8 JIT code not using multi-block traces.
  2. **`.dbt` size breakdown**: `code.dbt` (`270.26` vs. Tier 1 `222.20 MiB`, `+48.06 MiB`) splits into **`+22.63 MiB` (`47%`) `dbt_disk_arena_fault` metadata** (8 B/entry), `+21.75 MiB` (`45%`) host code (`4.97×` vs. `4.42×`; `STUB_ARENA_TLB = 61.91 MiB` = `39.2%` of host: `40.02 MiB` 10-word L2 probes + `21.90 MiB` L1 tails), and `+3.68 MiB` (`+4.9%`) extra blocks. `chromium.dbt` (`234.76` vs. Tier 1 `192.54 MiB`, `+42.22 MiB`) splits identically (`+17.86 MiB` `42%` faults, `+17.66 MiB` host code with `STUB_ARENA_TLB = 46.90 MiB` / `34.7%`, `+6.70 MiB` extra blocks). Compact 4-byte disk fault encoding for standard intra-block entries would recover `~10–11 MiB` with zero runtime overhead.
  3. **VS Code Layer 2 hash-collision fallback & `fork + exec` cold Tier 1 `R_UNGROUP` churn**: During VS Code's 8 s settle, sparse-segment hash collisions (`seg_col = 9..100` in the 128-slot direct-mapped `ArenaSegTable`) sent **`13.94M` reads + `1.71M` writes + `0.64M` ext** into `emit_arena_tlb_slow` (while Chromium's `1.91M` pure-read L1 hits in interactive mode come from high-VA `[vvar]` `clock_gettime`). Expanding `ArenaSegTable` to `256` slots (`4 KiB`, zero extra probe instructions) directly addresses the VS Code write collisions. Separately, `147,450 / 147,457` (`99.995%`) of VS Code `R_UNGROUP` exits (and `22` `DBT_FLUSH_WANTED` flushes) came from **Tier 1 (`arena = 0`, `tag = 1..58`)** in short-lived `fork + exec` children executing `0x18ee5xxx` inside an unprewarmed Tier 1 `CodeGroup`, while Tier 2 itself incurred only **`7`** `R_UNGROUP` exits across the entire run.

### 6.11 Recommended Staging

1. **Step 1 — Empirical VA/access survey (Done)**: Completed above; selected `4 GiB` Window 0 + `128 × 128 MiB` XOR-hashed sparse segment table (`idx = (s ^ (s >> 5)) & 127`).
2. **Step 2 — Layer 1 foundation (Done)**: Implemented Hybrid Tier 2 + `STUB_ARENA_TLB` + high-VA `[vvar]`/`[vdso]` and eliminated past-cap permanent demotion (`0` demotions on Chromium 156 & VS Code 1.151.1).
3. **Step 3 — Layer 2 acceleration (Done)**: Implemented the `128 × 128 MiB` XOR-hashed sparse segment table (`SegPool` + `TO_ARENA_TLB` split + `guard.c` + memops + `Backing::Shared` `tmpfs` mirroring + `ARENA_FAULT_MAX = 2^22` + `dbt_loop.c`/`dbt_trace.c` preheader hoisting), cutting Chromium V8 by `-22% to -28%`, cutting `exits_interp` by `-94% to -98%`, and lifting VS Code scroll FPS to `41.5–43.1 fps` (`+70–90%` above Tier 1).
4. **Step 3 Follow-Up — Startup, PSS & Fork-Child `.dbt` Optimization (Done)**: Eliminated `O(N²)` tmpfs remirroring, `mprotect(PROT_NONE -> RW)` first-write traps, uncoalesced CoW `arena_protect` calls, transient Tier 1 `.dbt` I/O on fork-promotable children (plus Zygote/ForkServer fast-tracking), and bloated `SP` `STUB_ARENA_TLB` stubs (plus `SP`-on-`T1` live-`T2` preservation). Real-device Android 39-bit re-verification deferred until hardware is available.
5. **Step 3 Follow-Up B — Tier 2 Multi-Base `dbt_groups[]` Caching (Done)**: Unified Direct Arena with `dbt_plan_group`/`dbt_emit_group` (`±32 KiB` guard-band forced anchoring, `R_UNGROUP` fallback, `dbt_groups[7]` protection), shrinking `.dbt` images by `-12.5%` to `-13.6%` (`-80 MiB` across Chromium + VS Code), cutting VS Code warm `visual_ready` by `-600 ms` (`4,685 -> 4,052 ms`) and `exits_interp` by `-81%`, and cutting Chromium warm startup by `-67 to -83 ms` and PSS by `-60 MiB`.
6. **Step 3 Follow-Up C — Compact `STUB_ARENA_TLB`, Wide Grouping & Slim `x29` Stubs (Done)**: Unified `emit_arena_tlb_slow` across `TO_REFILL_READ`/`TO_REFILL_WRITE`/`TO_ARENA_TLB` with 2-word compact metadata + shared per-block `.quad x->pc` pool, widened Direct Arena grouping to `ARENA_GROUP_SPAN = 32,752 B` with anchored `arena_ok_mask` skip and `< 4 GiB` cross-page `plan_const_group`, and slimmed `x29` stubs — shrinking `chromium.dbt` by `-13.4 MiB` (`247.8 -> 234.4 MiB`), `code.dbt` by `-13.3 MiB` (`282.2 -> 268.9 MiB`), Chromium startup PSS by `-55 to -72 MiB`, VS Code startup PSS by `-46 to -56 MiB`, and improving `appine-bench` Tier 2 geomean to `1.18×`.
7. **Next Planned Follow-Ups (Prioritized by §6.10 Profiling ROI)**:
   - **P0**: Coalesce contiguous `arena.protect` ranges in `Mm::repossess` (`-55 to -68 ms` BKL on VS Code, `-5 ms` on Chromium); cluster `Backing::Shared` `tmpfs` fault admission/mirroring while preserving quota/`st_blocks`/`mtime` semantics (`-120 to -180 ms` VS Code startup, `-200 ms` settle, benefiting both Tier 1 and Tier 2).
   - **P1**: Per-`128 MiB`-segment unified backing `memfd`s (collapsing VS Code's `9,513` unmergeable sparse-segment `memfd` VMAs and eliminating `128 ms` / `15–24 ms` `mir_seg` `mmap(MAP_FIXED)` churn); widen `ArenaSegTable` to `256` slots (`4 KiB`) to eliminate VS Code's `1.71M` Layer 1 write fallbacks, and investigate `0x18ee5xxx` cold Tier 1 `fork + exec` `R_UNGROUP` churn; complete physical 39-bit Android re-verification and extend `MachineTest.kt` to cover Tier 2.
   - **P2**: Compact 4-byte disk `dbt_disk_arena_fault` encoding (`~10–11 MiB` smaller `code.dbt`/`chromium.dbt` at zero runtime cost).

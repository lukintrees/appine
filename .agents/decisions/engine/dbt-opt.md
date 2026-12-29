# Tier 1 optimizing passes (engine/dbt-opt) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: engine/dbt-opt"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on engine/dbt-opt made before it was split from engine/dbt keep their `engine/dbt` tags and live in `.agents/decisions/engine/dbt.md`: D6, D18, D26–D28, and the fast-loop parts of D4, D7, D15 and D21.

## Active

### D1: Tier 1 fast loops and hot traces have a dedicated `engine/dbt-opt` module

- **What**: `engine/dbt-opt` owns `core/engine/src/c/dbt_loop.c`, `core/engine/src/c/dbt_trace.c`, `core/engine/tests/dbt_loop.rs`, `core/engine/tests/dbt_trace.rs` and loop/trace-only declarations in `dbt_internal.h` (full-refreshed to `23,933 B` / `51.9%` in `f4140be4`), while single-block translation, dispatcher, memops and pooling stay in `engine/dbt` and code cache, templates and disk images live in `engine/dbt-cache`.
- **Why**: Strip-mined fast loops (`dbt_loop.c`, 2,949 lines) and canonical-ABI hot multi-block traces (`dbt_trace.c`, 1,981 lines) form a distinct optimizing layer whose documentation pushed `engine/dbt.md` to 99.0% of one read, and subsequent fast-loop/trace growth plus the `engine/dbt-cache` split required a full map refresh and repointed cache references.
- **Tradeoffs**: Pre-split fast-loop and trace decisions remain in `.agents/decisions/engine/dbt.md`, and changes spanning `dbt.c`/`dbt_cache.c`/`dbt_disk.c`/`dbt_translate.c`/`dbt_group.c` hook seams and `dbt_loop.c` or `dbt_trace.c` now read `engine/dbt-opt` alongside `engine/dbt` and/or `engine/dbt-cache`.
- **Watch out**: Keep hook contracts aligned across `engine/dbt`, `engine/dbt-cache`, and `engine/dbt-opt`, and further growth in loop and trace optimization passes could eventually warrant separating `dbt_loop.c` and `dbt_trace.c` once `engine/dbt-opt.md` outgrows its ~50% headroom.
- **Source**: f89d75eb, f4140be4

### D2: Traces hoist multi-window, TLS and invariant `M_REG` bases, prioritize hinted sequential prewarm slots, and fast loops load `nwatch` directly

- **What**: `dbt_trace.c` replaces `reg_plan[32]` with 64-entry 2 KiB multi-window clustering ranked into `TRACE_HOIST_MAX = 6`, adds TLS (`HOIST_BASE_TPIDR = 32`, invalidated by `MSR TPIDR_EL0`) and loop-invariant `M_REG` hoisting (with SP alignment checks), applies zero-offset `_reg` base elision and `tmp_guest[2]` coherence resets across trace boundaries, records retired plain templates on `trace_meta` to emit `RECORD_FLAG_TRACE_HEAD` hints in `.dbt` images, allocates prewarm counter slots sequentially via `d->prewarm_next_slot` (0..511) prioritizing hinted trace heads when present, and loads `nwatch` directly in `dbt_loop.c`.
- **Why**: Single-window `reg_plan[32]` hoisting left multi-window bases, TLS accesses and loop-invariant `M_REG` loads unhoisted, while direct-mapped prewarm profiling slots and unhinted installation could alias or spend trampoline budget on cold loops.
- **Tradeoffs**: Hinted `.dbt` images restrict prewarm trampolines to hinted trace heads (newly hot loops fall back to normal runtime profiling), and sequential prewarm slots cap distinct prewarmed back-edges at 512 per space.
- **Watch out**: Incorrect invariance or `MSR TPIDR_EL0` tracking in `trace_collect_hoist_cands` would hoist a mutated base, and `RECORD_FLAG_TRACE_HEAD` export/merge must preserve `sizeof(struct record) == 48` plus strict mask and mutual-exclusion validation so corrupted cache files cannot install malformed templates.
- **Source**: 2c2bd7fe

### D3: Trace profiling teardown uses a sparse `prof_used` bitmap, batched branch syncs and 2 MiB `exec_span_view` checks

- **What**: `dbt_trace.c` tracks armed slots in `uint64_t prof_used[TRACE_PROF_SLOTS / 64]` to iterate only set bits during pool preparation and clearing, batches relinked-branch icache syncs through a shared `struct syncs`, and uses `dbt_exec_span_at` for 2 MiB span caching in `segs_match_mmu`.
- **Why**: Arming even one profiling trampoline previously faulted and zeroed all 160 KiB of `d->prof` with one synchronous `dbt_sync_all` per slot, while `segs_match_mmu` cached only 4 KiB pages.
- **Tradeoffs**: Adds 128 B of bitmap state to each `struct appine_dbt` instance.
- **Watch out**: Every code path that activates a `d->prof[slot]` entry must set its `prof_used` bit so teardown clears and relinks it.
- **Source**: 0dbe5b03

### D4: Multi-segment trace retirement supports `O(log n)` `shared_ranges` checks for atomic unshare

- **What**: `dbt_trace.c` factors shared `trace_retire_outside` iteration and exposes `dbt_trace_retire_outside_ranges`, checking each trace segment against sorted/merged `shared_ranges` via `shared_ranges_contains` in `O(log n)` time under `d->lock`.
- **Why**: Atomic `appine_dbt_unshare` needed to retire tag-0 traces outside shrunk `shared_ranges` without linearly scanning raw `DbtSource` arrays.
- **Tradeoffs**: Adds one internal cross-unit symbol (`dbt_trace_retire_outside_ranges`) across the `engine/dbt` and `engine/dbt-opt` seam.
- **Watch out**: Keep `dbt_trace_retire_outside_ranges` inspecting every `m->segs[k]` segment whenever trace segment metadata changes.
- **Source**: 38578d5c

### D5: Runtime trampoline allocation checks `TRACE_TRAMP_MAX` and cache headroom before `find_live_block`

- **What**: `dbt_trace_trampoline_locked` checks `tramps >= TRACE_TRAMP_MAX` and code-cache headroom ahead of calling `find_live_block`.
- **Why**: Once `d->prof_tramps` reached `TRACE_TRAMP_MAX`, backward links still scanned `d->table` via `find_live_block` (14 ms on Firefox Parent) before failing the budget check.
- **Tradeoffs**: After the trampoline cap is exhausted, second caller sites no longer look up existing armed slots to share them.
- **Watch out**: Returning `orig_target` safely links callers directly to the block entry without breaking profiling invariants.
- **Source**: 1195f1fd

### D6: Runtime trace profiling gates on hinted mapped images, Bloom-filters `find_live_block`, batches `!alone` syncs and disarms victims directly

- **What**: `dbt_trace.c` gates runtime profiling on hinted mapped `.dbt` images via lock-free seqlock-protected 1024-bit Bloom `hint_cache[]` (`dbt_mapped_trace_hint_allows`, failing open on unhinted, tainted or concurrently updating images), filters locked `find_live_block` walks with a 2 KiB `no_prof_bloom` (cleared on flush/free, retained across pooling), defers `!alone` trampoline icache syncs via `TRACE_PROF_STAGING` + `staged_profs`, and disarms evicted cold victims directly to `victim->orig_target`.
- **Why**: Large hinted images such as `libxul.so.dbt` still emitted 26k+ runtime profiling trampolines (1.60 MiB), walked deep `page_head` buckets in `find_live_block`, issued extra locked `dbt_sync_range` calls for `!alone` trampolines and probed `d->table` on cold eviction.
- **Tradeoffs**: Cold loops inside a hinted mapped `.dbt` image skip runtime profiling (~0.56% Bloom FPR) until immutable trust is revoked or the image is refreshed, `no_prof_bloom` adds 2 KiB per `appine_dbt` instance and `hint_cache` adds ~5.6 KiB static BSS.
- **Watch out**: Every path publishing `b->trace = 1` or `b->fast_loop = 1` must call `dbt_no_prof_bloom_add` so `verified_live` callers stay sound, and every `!alone` batch early-exit must call `dbt_trace_abort_staged_locked` so `TRACE_PROF_STAGING` slots are never stranded until flush.
- **Source**: 4d14fc94

### D7: Cross-page fast loops unify on `dbt_extend_page1` and trace compilation explicitly resets forward-folding state

- **What**: `fetch_guest_fast()` in `dbt_loop.c` delegates to `dbt_extend_page1()` and `fetch_guest()` to enforce identical `PROT_EXEC`, `d->shared` domain and non-memop page-1 checks as straight-line cross-page blocks, while `emit_trace_hoist_preheader()` and `trace_compile()` call `dbt_fwd_reset(x)`.
- **Why**: Cross-page fast loops and trace compilation share `struct xlate` with single-block translation, requiring consistent page-1 eligibility rules and preventing traces from inheriting single-block forward-folding state.
- **Tradeoffs**: Slightly tightens `fetch_guest_fast()` on private cross-page blocks in exchange for one shared invariant across fast loops, straight-line blocks, templates and `.dbt` images.
- **Watch out**: Any future work enabling forward folding inside traces must adapt trace-step `dom_end[]`/`fwd_target[]` indexing rather than removing `dbt_fwd_reset(x)`.
- **Source**: 828bfe94

### D8: Fast loops support unshifted rotated roots, tail-duplicated back-edges and 8 side exits while traces reset `.rodata` state

- **What**: `dbt_loop.c` adds `fast_ptr::unshifted` plus `rot_reg`/`rot_off` (borrowing one host addend register with a prologue `A == R + rot_off` check for single-reg `[Rn]` accesses), folds conditional self-back-edges before `B x->pc` via `fl_tail_uncond_back` into internal skips and raises `FAST_LOOP_MAX_SIDE_EXITS` from 4 to 8, while `trace_compile` calls `dbt_ro_reset(x, NULL, NULL)` and `dbt_prep_ro_reset(p)`.
- **Why**: Hot Firefox SWGL loops failed fast-loop promotion due to rotated pointer induction, guest-VA comparisons, tail-duplicated latches and >4 side exits, while stale `.rodata` literal fields on reused `t->xlate` corrupted traces compiled after `.rodata`-folded blocks.
- **Tradeoffs**: Unshifted roots consume one borrowed non-stolen host register each and apply only when all accesses on that root are single-reg `[Rn]` ops, and compiled traces do not fold `.rodata` directly.
- **Watch out**: Exclude unshifted roots from `alias_mask` and epilogue addend subtraction to keep exact guest VAs at all exits, and keep `trace_compile` clearing any future `struct xlate`/`struct prep` fields added by `engine/dbt`.
- **Source**: 80b4f0bd

### D9: Background prewarm emits hinted profiling trampolines into pre-reserved cache and counter slices without `d->lock`

- **What**: `dbt_trace.c` sets `.st = NULL` in `emit_prof_trampoline_at` and exposes `dbt_trace_emit_bg_prewarm_trampoline` to emit trampolines strictly into Phase 2's pre-reserved `[tramp_cursor, tramp_limit)` cache slice and `[tramp_slot_base, tramp_slot_end)` counter bank, deferring `d->prof_tramps` atomic accounting and unused-slot rollback to Phase 4 under `d->lock`.
- **Why**: Phase 3 of background prewarming links in-batch loop back-edges unlocked, where calling `dbt_trace_emit_prewarm_trampoline` would race on `d->prof_tramps` and cache/slot cursors.
- **Tradeoffs**: Introduces a narrow second prewarm-trampoline helper alongside `dbt_trace_emit_prewarm_trampoline` and pre-reserves up to `hinted_count` slots ahead of Phase 3.
- **Watch out**: Unused trampoline slots and cache words must stay within Phase 2's reservation and roll back cleanly on abort or flush so `TRACE_PREWARM_SLOTS` is never exhausted.
- **Source**: 809b9d41

### D10: Fast loops stay capped at `FAST_LOOP_MAX_INSNS = 256` and `trace_compile` clears single-block `fp_entry`/inline fields

- **What**: `dbt_loop.c` defines `FAST_LOOP_MAX_INSNS = 256` (with `_Static_assert(FAST_LOOP_MAX_INSNS <= MAX_BLOCK_INSNS)`) to decouple fast-loop stack arrays from `MAX_BLOCK_INSNS = 1023`, and `trace_compile` in `dbt_trace.c` explicitly clears `x->fp_entry`, `x->inline_start` and `x->inline_len`.
- **Why**: Raising `MAX_BLOCK_INSNS` to 1023 would quadruple `analyze_fast_loop`/`emit_fast_body` stack arrays despite `FAST_LOOP_MAX_WORDS = 1600`, while reused `t->xlate` must never leak single-block FP-entry or leaf-inline state into traces.
- **Tradeoffs**: Strip-mined fast loops remain capped at 256 guest instructions even as straight-line blocks scale to 1023 instructions.
- **Watch out**: Any future single-block fields added to `struct xlate` must continue to be reset in `trace_compile` so trace and single-block layouts never mix.
- **Source**: 1e4bc467

### D11: Trace profiling trampolines, site repatching, and trace publication support the 256 MiB dual-arena cache via center veneers

- **What**: `dbt_trace.c` routes cross-half trampoline emission, `prof_repatch_sites` CAS expected/replacement words, and `disarm_tramp_locked` through center veneers (`dbt_branch_target_locked` / `dbt_veneer_lookup_locked`) to preserve 1-word CMODX-safe `B -> B` at every live site, clamps `dbt_trace_emit_prewarm_trampoline` to `dbt_cache_arena_end`, allocates traces via `dbt_cache_alloc_words`, and validates `dbt_trace_handle_hot` sites across Arena A and Arena B via `tramp_site_in_arena`.
- **Why**: Raw `enc_b` emission and linear `[routine_words, used_words)` bounds checks broke once blocks and traces spanned Arena A and Arena B across the center island.
- **Tradeoffs**: Adds veneer lookups during cross-half trampoline creation and disarming (zero overhead for `<= 126 MiB` spaces).
- **Watch out**: `prof_repatch_sites` assumes every cross-half caller of `pr->tramp` targets the deduplicated veneer returned by `dbt_veneer_lookup_locked(d, pr->tramp)`, so untracked profiling-trampoline veneers would cause CAS misses during disarm.
- **Source**: 8d81f738

### D12: Trace allocation and trampolines honor `d->cold_reserve` and `trace_compile` initializes `last_const_gen`

- **What**: `dbt_trace.c` includes `d->cold_reserve` in `dbt_trace_emit_prewarm_trampoline` and `dbt_trace_trampoline_locked` headroom checks, reserves `p->nlinks * COLD_STUB_WORDS` and syncs hot and cold spans together in `trace_publish_locked` under `d->cold_reserve = trace_cold`, and conservatively sets `x->last_const_gen = tb->nsteps` in `trace_compile`.
- **Why**: Dual-arena downward cold-stub zones and `dbt_plan_group`'s new `last_const_gen` gating require trace allocations and trampolines to avoid encroaching on reserved cold space and to initialize `last_const_gen` cleanly.
- **Tradeoffs**: Defers `dbt_link_block` icache syncs in `trace_publish_locked` into one combined `dbt_sync_all` over both hot and cold slices, and leaves `last_const_gen` conservative instead of scanning trace steps for literal/PC-relative producers.
- **Watch out**: Any new allocation path inside `dbt_trace.c` running while `d->cold_reserve > 0` must use `dbt_cache_fits_need` / `dbt_cache_arena_end` so trampolines cannot overlap reserved cold stub words.
- **Source**: 3e4d903f

### D13: Prewarm trace counter slots partition into disjoint 256-slot unhinted and hinted banks with per-PC rejection checks

- **What**: `dbt_trace.c` and `dbt_internal.h` partition `TRACE_PREWARM_SLOTS` (512 at `t->rs + TRACE_PREWARM_OFF`) into `TRACE_PREWARM_UNHINTED_SLOTS` (`[0, 256)`, `prewarm_next_slot`) and `TRACE_PREWARM_HINT_SLOTS` (`[256, 512)`, `prewarm_hint_slot`) with shared counter-bank helpers, and expose `dbt_trace_is_rejected_locked` for per-PC filtering under `d->lock`.
- **Why**: Early unhinted small-library prewarms previously exhausted the shared 512-slot `d->prewarm_next_slot` bank before hinted small libraries and `libxul.so` ran, starving hinted `RECORD_FLAG_TRACE_HEAD` profiling trampolines.
- **Tradeoffs**: Reduces collision-free counter slots for unhinted prewarmed libraries from 512 to 256 per `DbtSpace` (still 4x the 64-loop test threshold).
- **Watch out**: Workloads with more than 256 distinct hinted trace heads across prewarmed libraries in one `DbtSpace` cap hinted prewarm trampolines at 256 (Firefox uses ~31 across all libraries).
- **Source**: a8f91710

### D14: `dbt_trace_invalidate_locked` scopes trace invalidation by `caller_tag`

- **What**: `dbt_trace_invalidate_locked` takes a `caller_tag` parameter and skips live traces whose `m->tag` fails `dbt_tag_matches_caller(m->tag, caller_tag)`.
- **Why**: Checking every live trace against the calling thread's `mmu` regardless of `m->tag` mirrored `dbt_invalidate_locked`'s missing CodeGroup tag filter and left a latent cross-tag bug if private traces are ever enabled.
- **Tradeoffs**: Adds one integer parameter to the internal `dbt_trace_invalidate_locked` hook across `engine/dbt-cache` and `engine/dbt-opt`.
- **Watch out**: Keep `trace_meta::tag` synchronized with `m->block->tag` across every trace publication and compaction move.
- **Source**: a29abb26

### D15: Direct Arena fast loops enforce compile-time fixup capacity assertions and factor range-check/addend helpers

- **What**: `dbt_loop.c` and `dbt_internal.h` add `_Static_assert`s binding `ARENA_FAST_FIXUP_MAX <= 65536`, `MAX_BLOCK_FAST_FIXUPS <= 255`, and `FAST_LOOP_MAX_PINS <= ARENA_FAST_FIXUP_MAX_PINS` (fixing the `< 8 GiB` register-stride comment), define `FAST_LOOP_MAX_DA_MEMS` (64), and extract `emit_fast_load_addend`, `register_fast_da_fixups`, `emit_fast_da_stride_mul`, `emit_fast_da_in_bounds`, and `emit_fast_da_range_check`.
- **Why**: Cross-header Direct Arena fixup-table limits previously relied only on runtime checks, while `emit_fast_loop` and `emit_fast_epilogue` repeated `da_base` addend loading, a 70-line inline range check, and a magic snapshot-capacity literal.
- **Tradeoffs**: Raising any asserted fixup-table limit requires widening `borrow_mask` or `da_fixup_idx`, and introduces five small static helpers in `dbt_loop.c`.
- **Watch out**: Keep the extracted Direct Arena helpers emitting bit-identical ARM64 instruction sequences and synchronized with `guard.c`'s fixup decoding.
- **Source**: bb7d4665, 850529e1

### D16: Direct Arena trace hoisting uses `APPINE_DIRECT_ARENA_BITS`, a unified `da_extra_ok_out` loop, and shared pre-header base helpers

- **What**: `dbt_trace.c` uses `APPINE_DIRECT_ARENA_BITS` in `emit_trace_hoist_preheader_direct_arena`, guards slot selection with `if (nplans)` so `da_extra_ok_out` scans in a single loop in `trace_plan_hoist`, and extracts `emit_trace_hoist_sp_check` and `emit_trace_hoist_base` shared across both soft-MMU and Direct Arena pre-header emitters.
- **Why**: Hardcoded shift constant `35` drifted from `APPINE_DIRECT_ARENA_BITS`, and `trace_plan_hoist` plus the two pre-header emitters duplicated `da_extra_ok_out` scanning and TPIDR/SP/stolen/`M_REG` base-loading logic.
- **Tradeoffs**: Keeps soft-MMU and Direct Arena pre-header entry functions separate for readability while factoring shared base-loading code without altering emitted instructions.
- **Watch out**: Keep `emit_trace_hoist_sp_check` and `emit_trace_hoist_base` strictly NZCV-free and aligned with both soft-MMU and Direct Arena pre-header contracts.
- **Source**: e15b0232, 512cbbaa

### D17: Dynamic Direct Arena fast loops and trace pre-headers lower bounds and bases via `ARENA_BASE`/`ARENA_MASK`

- **What**: `dbt_loop.c` (`emit_fast_da_in_bounds`, `emit_adjust_reg`, `emit_fast_epilogue`, `emit_fast_loop`) and `dbt_trace.c` (`trace_plan_hoist`, `emit_trace_hoist_preheader_direct_arena`) replace hardcoded 35-bit (`32 GiB`) shifts and immediate `da_base` constants with `bic ..., ARENA_MASK; cbnz` and `ARENA_BASE`, adding runtime checks for `M_LITERAL` and `TRACE_HOIST_CONST` `>= 4 GiB` and updating `DbtRegs` test matches in `dbt_loop.rs`/`dbt_trace.rs`.
- **Why**: Hardcoded 35-bit shifts and materialized `da_base` immediates broke dynamic window sizes and cross-window sharing in Direct Arena fast loops and hoisted traces.
- **Tradeoffs**: Adds 2–3 prologue/pre-header instructions only for constant `M_LITERAL`/`TRACE_HOIST_CONST` addresses `>= 4 GiB` while eliminating `emit_mov_const` sequences in fast-loop prologues and epilogues.
- **Watch out**: Keep `analyze_fast_loop` and `trace_plan_hoist` rejecting addresses `>= 2^48` and keep single-page `M_LITERAL` bounds aligned with power-of-two `arena_size >= 4 GiB`.
- **Source**: 3b4f86a3

### D18: Direct Arena fast loops support pointer-bounded 64-bit `CMP` loops via `da_shifted_bound`

- **What**: `dbt_loop.c` adds `da_shifted_bound` for 64-bit `FL_CMP_INC`/`FL_CMP_DEC` Direct Arena loops whose non-stolen invariant `bound_reg` is referenced only at `ctrl_idx`, validating `bound_reg` via `ARENA_MASK` (plus `bound_reg >= step` for `FL_CMP_DEC`), shifting/unshifting `bound_reg` by `ARENA_BASE` in prologue/epilogue, and recording it in fast-loop fault-unshift metadata for `guard.c`.
- **Why**: Keeping `CMP` live (`omit_ctrl = false`) to preserve `NZCV` on mid-loop `SIGSEGV` tainted `cnt_reg` via `cmps[]` and rejected `for (p = s; p != e; p++)` pointer-bounded loops, regressing `bench-crc32` by `+33.1%`.
- **Tradeoffs**: Pointer-bounded loops whose `bound_reg` is a stolen host register or read by another body instruction remain on the checked loop or unshifted-pointer path.
- **Watch out**: Relies on `ARENA_BASE + arena_size + step < 2^63` (always true on 39/48-bit user VA hosts with 64 KiB guard bands) so shifted 64-bit `CMP` preserves all four `N/Z/C/V` flags identically.
- **Source**: 9fcb60d5

### D19: Direct Arena trace compilation tracks exact `x->stub_words` against `ARENA_TLB_STUB_MAX_WORDS`

- **What**: `trace_compile` in `dbt_trace.c` resets and accumulates exact worst-case `x->stub_words` (including `STUB_LOAD_FP`) and gates trace budget checks on `dbt_uses_arena(d) ? ARENA_TLB_STUB_MAX_WORDS : TRACE_MAX_STUB_WORDS`.
- **Why**: Direct Arena traces emitting `STUB_ARENA_TLB` could overflow `MAX_BLOCK_WORDS` under the uniform Tier 1 `TRACE_MAX_STUB_WORDS = 9` estimate.
- **Tradeoffs**: Tightens maximum trace length slightly on Direct Arena traces with many unhoisted runtime-checked accesses while leaving Tier 1 trace budgets untouched.
- **Watch out**: Keep any newly added stub types accounted for in both `dbt_stub_max_words()` and `per_insn_stub`.
- **Source**: 74c92379

### D20: Direct Arena fast loops and trace pre-headers resolve per-root bases across Window 0 and 128 MiB sparse segments

- **What**: `dbt_loop.c` adds `emit_fast_da_resolve_endpoints` storing per-root Window 0 or `128 MiB` sparse-segment addends into `cpu->dbt_groups[i]` (covering pointer roots, `da_shifted_bound`, `M_LITERAL >= 4 GiB`, and per-root unshifting in `emit_fast_epilogue`), and `dbt_trace.c` adds `tb->da_entry_win0_mask` and `emit_trace_da_resolve` so high-VA invariant bases hoist across sparse segments without `R_UNGROUP` loops.
- **Why**: Profiling showed `20.0–26.2%` of high-VA accesses run inside self-loops, which previously fell back to checked loops or bailed out with `R_UNGROUP` when restricted to Window 0 `< arena_size`.
- **Tradeoffs**: Adds `~12–16` prologue/pre-header words per resolved root or hoist group, and spans crossing a `128 MiB` segment boundary still fall back cleanly to the checked loop or `STUB_ARENA_TLB`.
- **Watch out**: Keep `emit_fast_epilogue` and `fx.shift_slot` (D21) strictly synchronized with `cpu->dbt_groups[i]` across every shifted register and `da_shifted_bound` root.
- **Source**: ac68970a

### D21: Direct Arena fast loops record per-register `dbt_groups[]` root slots in `fl->da_uniq` for `fx.shift_slot`

- **What**: `dbt_loop.c` replaces `fl->da_shifted_mask[]` with deduplicated `fl->da_uniq[MAX_BLOCK_FAST_FIXUPS]` `(sm, slot)` entries populated from `ptr_map[31]`, `ptr_map[snap_root[si][r]]`, and `ptr_map[fl->cnt_reg]` (`da_shifted_bound`), copying packed 4-bit `slot` nibbles into `fx.shift_slot` in `register_fast_da_fixups`.
- **Why**: `guard.c` needed each shifted fast-loop register's exact `cpu->dbt_groups[ptr_idx]` root addend provenance rather than reverse-looking up shifted host addresses across `SegChunk` slots.
- **Tradeoffs**: Deduplication compares both `shifted_mask` and 16-byte `shift_slot`, so instructions aliasing the same register to different pointer roots emit distinct fixups within `MAX_BLOCK_FAST_FIXUPS = 64`.
- **Watch out**: Relies on `FAST_LOOP_MAX_PTRS <= ARENA_FAST_FIXUP_MAX_SLOTS` (`7`, enforced via `_Static_assert`).
- **Source**: fabccdb4

### D22: Tier 2 enables hoisted private `tag != 0` hot traces on single-tag spaces

- **What**: `dbt_trace.c` adds `trace_allow_tag_locked` (allowing `found_tag != 0` on Tier 2 spaces when `!t->private_only && t->tag == found_tag`, bypassing `dbt_mapped_trace_hint_allows`) and gates `trace_compile` on `!(tb->tag && tb->hoist.ngroups == 0)` while preserving `LINK_SHARED == 0` separation and CMODX-safe `d->nthreads > 1` patching.
- **Why**: V8 TurboFan JIT loops live on private `tag != 0` pages with stack/bounds-check exits, forcing every high-VA cage access through out-of-line `STUB_ARENA_TLB` even when bases are loop-invariant, while gating on `t->sole_tag` produced zero traces under V8 worker threads.
- **Tradeoffs**: Slightly increases private trace profiling activity on Tier 2 single-tag multi-threaded V8 processes, bounded by requiring `hoist.ngroups > 0`.
- **Watch out**: Concurrent self-modifying JIT code across threads sharing `t->tag` relies on `staged_profs`, `inval_seq`, `segs_match_mmu`, and `dbt_trace_on_retire` hooks staying intact.
- **Source**: 7e1ac748

## Superseded

- ~~Single-window `reg_plan[32]` trace hoist plan in `engine/dbt` D28 (23948797)~~ → replaced by **D2** in 2c2bd7fe (2026-12-11, cross-module predecessor in `.agents/decisions/engine/dbt.md`)
- ~~Direct-mapped prewarm counter-slot hashing in `engine/dbt` D27 (d5a7dd75)~~ → replaced by **D2** in 2c2bd7fe (2026-12-11, cross-module predecessor in `.agents/decisions/engine/dbt.md`)
- ~~D1 boundary listing code cache, templates, and disk images under `engine/dbt` (f89d75eb)~~ → refined by **D1** and `engine/dbt-cache` **D1** in f4140be4 (2026-12-16, implicit refinement)
- ~~Shared 512-slot `d->prewarm_next_slot` counter bank (0..511) in **D2** (2c2bd7fe)~~ → replaced by **D13** in a8f91710 (2026-12-20, implicit refinement)
- ~~Fixed 35-bit (`APPINE_DIRECT_ARENA_BITS`) Direct Arena shifts and immediate `da_base` loads in fast loops and trace pre-headers (incl. **D16**, e15b0232, 512cbbaa)~~ → replaced by **D17** in 3b4f86a3 (2026-12-27, implicit refinement)
- ~~Flat `fl->da_shifted_mask[]` without per-register `dbt_groups[]` root-slot provenance in **D18**/**D20** (9fcb60d5, ac68970a)~~ → replaced by **D21** in fabccdb4 (2026-12-28, implicit refinement)

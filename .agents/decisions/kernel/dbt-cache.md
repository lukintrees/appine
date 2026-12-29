# Persistent DBT template cache (kernel/dbt-cache) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/dbt-cache"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on kernel/dbt-cache made before it was split from kernel/mmu keep their `kernel/mmu` tags and live in `.agents/decisions/kernel/mmu.md`: D16–D21.

## Active

### D1: Persistent Tier 1 DBT template caching has a dedicated `kernel/dbt-cache` module

- **What**: `kernel/dbt-cache` owns `core/kernel/src/dbt_cache.rs` (`DbtDiskCache`, `DiskSource`, `LoadedImage` and its tests) with a full source-verified map refreshed against current zero-copy mapped loading and background prewarm lifecycles, while `mm.rs` disk-source eligibility and `CodeGroup` hooks stay in `kernel/mmu`.
- **Why**: `core/kernel/src/dbt_cache.rs` was added after `kernel/mmu`'s `2026-11-27` full mapping without independent verification and subsequently accumulated major template-loading, delta-merge, and prewarm rewrites.
- **Tradeoffs**: Pre-split disk-cache decisions remain in `.agents/decisions/kernel/mmu.md` (D16–D21), callers in `kernel/mmu`, `kernel/boot`, `kernel/process`, `kernel/hostmem` and `engine/dbt-cache` reference `kernel/dbt-cache` explicitly, and changes spanning `mm.rs` hooks and `dbt_cache.rs` read both maps.
- **Watch out**: Keep `Vma::invalidate_file_version` triggers (file truncation and mapped-file growth), `task::load_disk` off-BKL invariants, and `DbtDiskCache` prewarm contracts aligned across `kernel/mmu`, `kernel/process`, `engine/dbt-cache` and `kernel/dbt-cache`.
- **Source**: f89d75eb, f4140be4

### D2: `.dbt` cache images are validated off-BKL before `prewarm_validated_source` installation

- **What**: `DbtDiskCache::read_for_load` validates loaded `.dbt` bytes off-BKL via `DbtCacheImage::validate` (`appine_dbt_validate_image`), stores `Result<ValidatedDbtCacheImage, DbtCacheImage>` on `LoadedImage`, and installs via `prewarm_validated_source` (`appine_dbt_prewarm_validated`) under the BKL while preserving `attempt.rejected`, `pending.persisted` and 24-hour LRU `mtime` semantics.
- **Why**: Validating `.dbt` headers, fingerprints, XXH64 checksums and record bounds inside BKL-held `prewarm_source` serialized concurrent processes during startup prewarm.
- **Tradeoffs**: Adds a small FFI and Rust wrapper surface (`ValidatedDbtCacheImage`, `appine_dbt_validate_image`, `appine_dbt_prewarm_validated`) whose safety relies on the validated buffer remaining immutable until installation.
- **Watch out**: Any divergence between `appine_dbt_validate_image` and `appine_dbt_prewarm_validated` assumptions (such as new record flags or header constraints) could bypass checks if both paths are not updated together.
- **Source**: 2c2bd7fe

### D3: `flush_pending` locks `dbt-cache/` once per batch and evicts once after all batch publications

- **What**: `DbtDiskCache::flush_pending` acquires `lock_dir()` lazily once per batch, classifies writes with `WriteOutcome`, removes the redundant pre-publish `scan_cache_dir`, and runs `evict_exempt` once after publishing all images in the batch.
- **Why**: Acquiring `flock` and running two full `readdir` + `fstatat` directory scans for every image in a batch wasted host syscalls and lock time.
- **Tradeoffs**: Transient disk usage can briefly exceed the 512 MiB / 1,024-file budget by up to one pending batch (at most 32 images) until end-of-batch eviction completes.
- **Watch out**: Mid-batch `ENOSPC` during publish must keep triggering immediate fallback eviction inside `write`.
- **Source**: 0dbe5b03

### D4: Grouped disk-cache registration and load acceptance exclude demoted `CodeGroup` ranges

- **What**: Grouped `Mm::record_disk_sources` (fast and slow paths) and `Mm::accepts_disk_load` filter candidates to `CodeGroup::covers(&src.group_source())`, and `admit_or_demote` prunes demoted sources from `CodeGroup::disk_sources`.
- **Why**: Registering or loading `.dbt` templates for ranges demoted to per-member private translations wasted off-BKL I/O and defeated the `members > 1` fast path.
- **Tradeoffs**: Demoted `.so` ranges no longer load or persist shared `.dbt` templates while running inside that group.
- **Watch out**: Preserve the `kernel/mmu` D21 invariant that every `CodeGroup::disk_sources` entry is registered in `DbtDiskCache::tracked` before the `members > 1` fast path skips locking.
- **Source**: 38578d5c

### D5: Images above 16 MiB deduplicate per template generation and `persisted` tracks published entry counts

- **What**: `DbtDiskCache` keeps eager `prewarm_validated_source` for images `<= PREWARM_MAX_IMAGE_BYTES (16 MiB)`, deduplicates larger template-imported images across processes in `DbtDiskCache::imported` (`ImportedTemplates`) keyed by `dbt_template_generation()` (cleared on template reset/trim and evicted per key on publish), and records actual `image.entry_count()` in `PendingQueue::persisted` on `Published` and `job.blocks.max(entries)` on `Unchanged` (with its interim 128 MiB caps and synchronous `import_dbt_templates` load path later superseded by D6 and D7).
- **Why**: Capping `.dbt` files at 32 MiB truncated `libxul.so`, eagerly prewarming >16 MiB multi-process images stalled the BKL and overflowed Parent's 128 MiB code cache, and recording live `job.blocks` undercounted merged disk entries.
- **Tradeoffs**: Libraries larger than 16 MiB skip synchronous BKL bulk-chaining in favor of template-backed materialization to eliminate BKL stalls and dead cross-process code-cache bloat.
- **Watch out**: Keep `imported` lock ordering non-nested (`writer -> imported` in `flush_pending`, never nested with `tracked` or `pending`), and ensure every template-clearing path bumps `dbt_template_generation()` so `ImportedTemplates` never serves stale entries.
- **Source**: ca867e02

### D6: Cache caps widen to 256 MiB and multi-process template-imported sources export `!from_disk` deltas

- **What**: `DbtDiskCache` raises `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` to `256 MiB`, stores `Attempt::template_import_gen` from `LoadedPayload::Templates`, excludes template-imported sources from the prewarmed `loaded` sum, counts `(total, new)` via `DbtSpace::source_persist_counts`, and triggers `DbtSpace::export_new_source` (`require_base = true`, skipping the final `latest_known` growth recheck) when `min(growth_step(known), 8192)` genuinely uncached blocks accumulate in the same template generation.
- **Why**: Large multi-process libraries like `libxul.so` suffered growth-threshold lockout after `forkserver` persisted ~168k blocks, leaving smaller or disjoint worker sets unable to exceed `known + growth_step(known)` while `loaded` miscounted template-imported entries as prewarmed.
- **Tradeoffs**: A template-arena generation bump falls back to the standard total-block threshold rather than risking false `from_disk` deltas against a cleared arena, and `MAX_PENDING_BYTES = 256 MiB` raises the transient pending-export memory ceiling.
- **Watch out**: Watch for multi-process merge churn if short-lived workers repeatedly translate just over 8,192 distinct blocks.
- **Source**: df62dd86

### D7: Large `.dbt` images map read-only and import asynchronously on demand off the BKL

- **What**: `read_image()` maps `.dbt` files via `DbtCacheImage::from_trusted_file`, and for uncached `> PREWARM_MAX_IMAGE_BYTES (16 MiB)` images registers `ImportedEntry::InFlight(Arc<AsyncTemplateLoad>)`, spawns an on-demand `"appine-dbt-load"` worker running `import_dbt_mapped_templates(..., Some(cur_gen))`, returns `LoadedPayload::TemplatesAsync` immediately, promotes `InFlight -> Ready` (guarded by `Arc::ptr_eq`) with off-BKL `persisted` and 24-hour LRU `mtime` updates, resolves `Attempt::async_import` non-blockingly, and joins `bg_loads` on `wait_background_loads()`/`Drop` while workers capture only `Arc` clones of `imported`, `pending` and `read_only`.
- **Why**: Even zero-copy streaming validation and indexing of a 177 MiB `.dbt` file took tens of milliseconds on Parent's main thread during early startup, whereas `ld-musl` relocations provide ~265 ms of overlap before `libxul.so` executes.
- **Tradeoffs**: Blocks executed before background publication completes fall back to live translation, and transient `StaleGeneration` aborts clear `InFlight` without rejecting the on-disk `.dbt` file so later loads can retry.
- **Watch out**: Monitor overlap margin on slower single-core devices and keep `AsyncTemplateLoad::state` strictly a leaf lock to preserve lock ordering and prevent self-join deadlocks on teardown.
- **Source**: 709bd83d

### D8: Large template-imported libraries keep the 16 MiB eager threshold and pre-size `d->table` in `install_loaded`

- **What**: `DbtDiskCache` keeps `PREWARM_MAX_IMAGE_BYTES = 16 MiB`, carries `entries` on `ImportedEntry::InFlight` and `LoadedPayload::TemplatesAsync`, and calls `space.reserve_table((entries / 4).min(196_608))` in `install_loaded` via `reserve_table_for_template` whenever `entries >= 16_384`.
- **Why**: Large template-imported libraries triggered repeated `d->table` doublings during startup, while lowering `PREWARM_MAX_IMAGE_BYTES` below 16 MiB empirically regressed warm startup latency, chain exits and `RssFile`.
- **Tradeoffs**: Spaces exceeding 196,608 live blocks still perform the final table doublings on demand to avoid over-allocating 8 MiB tables in smaller `libxul.so` child processes.
- **Watch out**: Processes mapping a `>= 16_384`-entry `.dbt` library without executing it allocate up to 4 MiB of demand-paged virtual `d->table` space.
- **Source**: 4d14fc94

### D9: Background prewarm runs off-BKL with an 80 MiB cumulative per-`DbtSpace` budget enforced in `engine/dbt`

- **What**: `DbtDiskCache` keeps `BG_PREWARM_MAX_HOST_BYTES = 80 << 20` delegating cumulative per-`DbtSpace` enforcement to `DbtSpace::prewarm_mapped_source`, hands off `BgPrewarm::WaitAsync(Weak<DbtSpace>, Arc<AsyncTemplateLoad>)` to run immediately on `"appine-dbt-load"` upon import completion, spawns `"appine-dbt-prewarm"` (tracked in `bg_loads`) for `BgPrewarm::Ready` or already-finished async imports, dispatches prewarming in `finish_load` even when `read_only` is latched, and calls `space.cancel_bg_prewarm()` at the start of `enqueue_persist`.
- **Why**: Background prewarming must run off the BKL without delaying `mmap`, pinning `DbtSpace` at teardown or duplicating code-cache lock/accounting state in `DbtDiskCache::tracked` when multiple large images target the same space.
- **Tradeoffs**: Spawns a short-lived `"appine-dbt-prewarm"` worker per subsequent space mapping a `> 16 MiB` library (exiting in O(1) when the space's cumulative 80 MiB budget is already spent) and touches up to 80 MiB of code cache per space.
- **Watch out**: Background workers must retain only `Weak<DbtSpace>` and never `Arc<DbtDiskCache>`, `bg_loads` must be joined on `Machine::drop`/`DbtDiskCache::drop`, and `BG_PREWARM_MAX_HOST_BYTES` must stay aligned with `engine/dbt`'s 128 MiB code cache and 16 MiB `BG_PREWARM_HEADROOM_WORDS`.
- **Source**: 809b9d41, 82706a4d

### D10: Quiescent and pre-trim live `.dbt` persistence hot-swaps `> 16 MiB` images and reclaims `templates.arena`

- **What**: `DbtDiskCache` extracts `CacheHandle` (without `Arc<DbtDiskCache>`) to run an off-BKL `"appine-dbt-persist"` worker tracked in `bg_loads` serialized behind `writer`, maps only `> 16 MiB` published images under `flock` before indexing them into `templates.mapped[]` off-`flock` and marking live blocks `from_disk = 1`, and reclaims `templates.arena` via `trim_anon_templates()` in hot-swap mode only when fewer than 512 new anonymous templates arrived during the flush (with its initial `enqueue_persist_live` batch queueing later replaced by streaming in D12).
- **Why**: Teardown-only `Mm::drop` persistence loses cold-start `.dbt` templates when Android trims memory or LMK kills long-lived apps while `templates.arena` retains ~150–180 MiB of unswappable `RssAnon` after startup settles.
- **Tradeoffs**: Libraries `<= 16 MiB` stay out of the 32-slot `templates.mapped[]` table to avoid evicting large libraries like `libxul.so` and keep merging via `require_base` deltas, while a concurrent `>= 512`-block burst defers anonymous arena reclaim to the next quiescent window.
- **Watch out**: Monitor low-core mobile devices to ensure background `"appine-dbt-persist"` I/O and template indexing do not contend with post-startup user interaction.
- **Source**: 21881b15

### D11: Post-D4-b re-evaluation keeps `BG_PREWARM_MAX_HOST_BYTES` at `80 MiB`

- **What**: `DbtDiskCache` retains `BG_PREWARM_MAX_HOST_BYTES = 80 << 20` after re-evaluating the cap against the widened 256 MiB code cache and D4-b RSS savings in `docs/dbt-cold-start-directions.md`.
- **Why**: Raising the cap to 96–104 MiB added ~12.5 MiB of live `VmRSS` and regressed `FULL_ANIM` frame throughput by 0.40–0.56 fps despite trimming warm startup latency by 14.9–36.3 ms.
- **Tradeoffs**: Leaves ~15–36 ms of warm startup latency and ~58% of warm on-demand block materializations unharvested to protect steady-state animation throughput and lower live `VmRSS`.
- **Watch out**: Propagating `RECORD_FLAG_TRACE_HEAD` across `from_disk` blocks or adding profiling trampolines to unhinted prewarmed back-edges could remove the `FULL_ANIM` regression and make 104 MiB worth revisiting.
- **Source**: c5092c20

### D12: `persist_live_spaces` streams live `.dbt` exports largest-space-first under `writer` and marks sibling spaces `from_disk`

- **What**: `persist_live_spaces` holds `writer` once to drain pre-existing teardown `pending.items` into a shared `FlushBatch`, sorts live spaces by descending `block_count()`, exports, writes and immediately drops (`munmap`) each eligible source one at a time while rechecking `latest_known`, and after releasing `flock` extends hot-swap `Attempt` updates and `mark_source_from_disk` to sibling live spaces mapping hot-swapped sources.
- **Why**: Batching all live exports into `pending.items` held up to 256 MiB simultaneously, triggered redundant `libxul.so` exports across Firefox sibling processes, and silently dropped sources past the 32-item queue cap.
- **Tradeoffs**: Holds `writer` (and lazily directory `flock` once the first image writes) across per-source `export_candidate` calls during live drains while keeping teardown `Mm::drop` on `pending.items` so dying `DbtSpace`s return to the pool without waiting on disk I/O.
- **Watch out**: Preserve strict `writer -> tracked -> pending` lock ordering (never acquiring `flock` inside `d->lock` or a template shard lock), and note that genuinely disjoint blocks in smaller cold-launch siblings wait for a later delta merge or teardown.
- **Source**: 92309386

### D14: Cache filenames and tracking unify under file-base `DiskKey` with 512 MiB image/pending caps

- **What**: `DbtDiskCache` introduces `DiskKey { dev, ino, base, ctime_ns, mtime_ns, size }` to key `DiskKey::name`, `SpaceState::attempts`, `ImportedTemplates`, `PendingQueue::{persisted,writing}`, and `FlushBatch::to_map`, raises `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` to `512 MiB`, tracks covered spans in `Attempt::ranges`, passes per-waiter `(Weak<DbtSpace>, DbtSource)` through `AsyncTemplateLoad`, and exports disjoint same-key segments via `normalize_key_ranges` and `PersistCandidate::export`.
- **Why**: Hashing per-VMA `(start, len, offset)` in `DiskSource::name` and keying tracking maps by exact `DiskSource` caused Browser's unsplit mapping to miss Renderer's V8-split `.dbt` files and blocked cross-split merging.
- **Tradeoffs**: Changing the `.dbt` filename hash invalidates existing on-disk `.dbt` caches once on upgrade, and `MAX_PENDING_BYTES = 512 MiB` raises the worst-case transient pending-export memory ceiling.
- **Watch out**: Because disjoint same-file mappings with unmapped gaps share one union-hull `.dbt` header, mapped-template lookups and prewarm paths must keep checking per-PC/target-span bounds rather than trusting `h.source` alone.
- **Source**: 0aaab611

### D15: `.dbt` v2 deduplicates post-`mprotect` RELRO mapped prewarms per `(DbtSpace, DiskKey)`

- **What**: `DbtDiskCache` raises `DISK_HEADER_BYTES` to `160` for `.dbt` v2, adds `SpaceState::relro_prewarmed: HashSet<DiskKey>` (recorded when `"appine-dbt-load"` prewarms `Ok(n > 0)` blocks), and exposes `DbtDiskCache::prewarm_relro_sources` to spawn `"appine-dbt-prewarm"` at most once per `(DbtSpace, DiskKey)` for already-`Ready` (`entries > 0`) images while skipping `InFlight` loads.
- **Why**: Deferred RELRO mapped prewarming must re-trigger once `mprotect(PROT_READ)` publishes `GNU_RELRO` without allowing subsequent `CodeGroup` children (`Zygote`, `GPU`, `Utility`) to spawn redundant 218 MiB `.dbt` scans on the same shared `DbtSpace`.
- **Tradeoffs**: Adds a small per-`DbtSpace` `HashSet<DiskKey>` inside `SpaceState`.
- **Watch out**: Never mark `relro_prewarmed` while an import is still `InFlight` or when `prewarm_mapped_source` returns `Ok(0)` before `mprotect(PROT_READ)`, or the post-`mprotect` unified prewarm will be skipped.
- **Source**: 37862f12

### D16: Quiescent live hot-swap seals startup-block tagging via `DbtSpace::seal_startup()`

- **What**: `CacheHandle::finish_live_hot_swap` calls `space.seal_startup()` on both upgraded and extra live spaces whenever `hot_swap.is_some()`, tying startup-window closure to the 4 s low-translation-rate quiescence detector that triggers live `.dbt` publication and anonymous-template hot-swap.
- **Why**: Long-lived browser spaces never flush a 256 MiB code cache, so without sealing startup tagging once startup settles, later interactive sessions overwrite the startup prefix during live persistence.
- **Tradeoffs**: Post-quiescence session blocks are demoted to Tier 3 while pre-trim flushes (`hot_swap = None`) do not prematurely seal an actively starting space.
- **Watch out**: If a workload pauses translation for over 4 s mid-startup before finishing initial UI rendering, late startup blocks fall into Tier 3 until the next cold run or pool reuse.
- **Source**: 0881a88b

### D17: Persistent `.dbt` caching supports Tier 2 Direct Arena alongside Tier 1 with end-to-end persistence and live-trim tests

- **What**: `core/kernel/src/dbt_cache.rs` documents and tests full Tier 2 Direct Arena persistence, Tier 1/Tier 2 coexistence on the same rootfs store, and live `trim_memory` snapshot persistence with warm reload through real `Machine` (`Tier::DirectArena`) tests.
- **Why**: Although `DbtDiskCache` already keyed files by `regs as u64` and activated for `options.tier.uses_dbt()`, Tier 2 lacked end-to-end store persistence, coexistence, and live-trim reload verification.
- **Tradeoffs**: Running two full `Machine` guest boots adds modest runtime to `cargo test -p appine-kernel`.
- **Watch out**: Native `appine-kernel` test runs under Android `adb shell` (default `umask 000`) must set `umask 0022` so test fixture files satisfy `read_image`'s `0o022` trust check.
- **Source**: 96e96267

### D18: `dbt_cache.rs` hardens partial-rejection reset, transient lock retries, two-stage `ENOSPC` eviction, `.tmp` sweeps, and quiescent handoff

- **What**: `DbtDiskCache` resets `Attempt::installed = 0` on rejection (clearing `attempt.rejected` on `Ok`), retries `flock` on `EINTR` and re-queues drained `PendingImage` jobs on transient lock errors without latching `read_only`, reconciles `batch` and `pending.persisted` across two-stage `ENOSPC` eviction (non-batch files first), sweeps stale `.tmp` files on non-publishing locked batches, and advances `QuiescentTracker::handled_stores` via `mark_handled` only after confirmed persist spawn or an empty `!skipped_busy` snapshot.
- **Why**: Five tracked reliability bugs previously blocked `require_base` repair after partial multi-range rejections, dropped pending jobs on transient lock failures, desynchronized `persisted` when `ENOSPC` deleted same-batch files, leaked stale `.tmp` files on non-publishing flushes, and skipped quiescent persistence after busy snapshots or failed spawns.
- **Tradeoffs**: Locked non-publishing batches execute one `readdir` pass without per-file `fstatat` to clean stale `.tmp` files, and transient lock errors keep pending buffers resident up to `MAX_PENDING_BYTES` until the next flush.
- **Watch out**: Persistent `thread::Builder::spawn` failures while guest tasks stay active will make `check_quiescent` retry every 4 s (`QUIESCENT_SETTLE_DURATION`) until spawning succeeds or tasks go idle.
- **Source**: 0ce687d0

### D19: `dbt_cache::tests` covers `seal_startup`, RELRO prewarm, abort retries, real OS `EACCES`, and v4 fault-table record strides

- **What**: `core/kernel/src/dbt_cache.rs::tests` adds isolated end-to-end unit tests for live hot-swap `seal_startup`, `prewarm_relro_sources` dedup, `StaleGeneration`/`TemplatesAborted` non-rejection retries, and real OS `EACCES` `read_only` latching (via `0o500` directories and RAII `seteuid(65534)` when root), with `parse_disk_record_flags` reading v4 `nfault_words` at offset 38 and advancing by `4 * nfault_words + 40 * nfast_fixups`.
- **Why**: Four production `dbt_cache.rs` code paths lacked direct unit-test coverage, and the test helper's record-flag parser needed updating to stay synchronized with `.dbt` v4's compacted 4-byte arena fault words and 40-byte fast-fixup entries.
- **Tradeoffs**: Four isolated subprocess tests add ~639 lines to `dbt_cache.rs` (~5.3 s total `dbt_cache::tests` runtime), and `OutOfMemory`/`EROFS` share coverage through the `TemplatesAborted` and real OS `EACCES` paths.
- **Watch out**: The root `EACCES` test depends on its RAII drop guard restoring credentials and `0o700` permissions before temp-dir cleanup, and any future `.dbt` record layout change must update `parse_disk_record_flags` alongside `dbt_disk.c`.
- **Source**: 3fcd551e, 44172533

### D20: On-disk `dbt-cache` eviction budget rises to `4 GiB` (`3 GiB` low-water mark) and `2,048` files/entries

- **What**: `DbtDiskCache` raises `MAX_CACHE_BYTES` to `4 GiB` (`3 GiB` low-water mark) and raises `MAX_CACHE_FILES` and `MAX_PERSISTED_ENTRIES` to `2,048` (`1,536`-file low-water mark) in `core/kernel/src/dbt_cache.rs`, while keeping `MAX_IMAGE_BYTES` (`512 MiB`) and in-memory template limits unchanged.
- **Why**: Heavy GUI and toolchain workloads (Firefox, Chromium, VS Code, LLVM) outgrew the `1 GiB` (`768 MiB` low-water) and `1,024`-file budget and thrashed `.dbt` files across multi-app stores.
- **Tradeoffs**: Permits up to `4 GiB` of host disk cache per store (still bounded by `ENOSPC` eviction and Android `cacheDir` reclamation) and doubles the in-memory `PendingQueue::persisted` LRU cap to `2,048` entries.
- **Watch out**: Low-storage devices or CLI stores outside Android's reclaimable `cacheDir` can accumulate up to `4 GiB` of `.dbt` files before eviction or `ENOSPC` triggers.
- **Source**: 768ab333

## Superseded

- ~~128 MiB `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` caps in **D5** (ca867e02)~~ → replaced by **D6** in df62dd86 (2026-12-15)
- ~~Synchronous `import_dbt_templates` in `read_for_load()` for `> 16 MiB` `.dbt` images in **D5** (ca867e02)~~ → replaced by **D7** in 709bd83d (2026-12-15)
- ~~Per-image `BG_PREWARM_MAX_HOST_BYTES` wording in `809b9d41` Decision 3~~ → replaced by **D9** in 82706a4d (2026-12-15)
- ~~Batching live exports into `PendingQueue::items` via `enqueue_persist_live` in **D10** (21881b15)~~ → replaced by **D12** in 92309386 (2026-12-20, implicit refinement)
- ~~512 MiB `MAX_CACHE_BYTES` budget in `kernel/mmu` D19 (dd20574e)~~ → replaced by **D13** in 3870be97 (2026-12-20, cross-module predecessor in `.agents/decisions/kernel/mmu.md`)
- ~~256 MiB `MAX_IMAGE_BYTES` and `MAX_PENDING_BYTES` caps in **D6** (df62dd86, retained in **D13**, 3870be97)~~ → replaced by **D14** in 0aaab611 (2026-12-20)
- ~~Per-VMA `(start, len, offset)` `.dbt` filenames and exact `DiskSource` tracking keys in `kernel/mmu` D16 (b661cf60)~~ → replaced by **D14** in 0aaab611 (2026-12-20, implicit cross-module refinement in `.agents/decisions/kernel/mmu.md`)
- ~~D13: On-disk `dbt-cache` eviction budget at `1 GiB` (`768 MiB` low-water mark) and `1,024` files (3870be97)~~ → replaced by **D20** in 768ab333 (2026-12-29)

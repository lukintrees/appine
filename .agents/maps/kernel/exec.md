# kernel/exec Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/exec.md` for the paired decision history (decisions from before the split are D7, D17, D31, D41, D43, D46 and D51 in `.agents/decisions/kernel/process.md`).
>
> Verified: 2026-12-27 (full refresh: 13 claims independently verified — 11 confirmed, 2 partial patched, 0 refuted)
>
> Maintained: 2026-12-29 (targeted verification only since the full mapping; latest change: `load_prepared_with_defer` and `exec_arena_key` defer short-lived `execve` commands to Tier 1 on compact `< 4 GiB` layout)

## Responsibilities

Implements `execve`/`execveat` (Linux 6.1 `fs/exec.c` / `binfmt_elf.c` with Linux 6.7 `elf_load` order) and `loader::load_prepared` for `Machine::spawn_process`: resolving/opening targets (paths, `AT_EMPTY_PATH`, `/proc/<pid>/{fd,exe}`), bounded argument reading, nested `#!` scripts (max depth 5), `ETXTBSY` + inotify `ExecOpens` tracking across FUSE retries, set-id/fcaps transitions, off-BKL AArch64 ELF loading (`Image::doomed` post-point-of-no-return, Direct Arena layout eligibility, and Tier 3 `NativeElfPlan` / `build_native_stack` planning), segment/vDSO/`[vvar]`/stack/auxv placement, point-of-no-return takeover/commit (`kill_other_threads`, `ExeFile`, `mm_user_ns`, `vdso_syscalls`, `inherited_mdwe`, `memory_merge`, `finish_for_exec_into_proc`), `ExeCache`, and `Executable::ephemeral` / `BundledLibc` SHA-256 memop verification. Root: `core/kernel/src/loader.rs`, `exec*` in `syscall/proc.rs`, `exec_done` in `syscall/mod.rs`, and `ExeFile`/open helpers in `process.rs`.

## Key types

- `loader::Executable` — opened binary (`head: Arc<[u8]>` 4096 B or full bytes, `len`, optional `Arc<File>`, `ephemeral: bool` passing `FileSource::Ephemeral` to `Mm::map` so `kernel/dbt-cache` skips persistence).
- `loader::ExeCache` — 32-entry `Mutex` LRU cache keyed by store inode and validated via `mm::content_version` `(dev, ino, ctime, size)` (`open`, `forget`, `clear`).
- `loader::{Args, Prepared, Elf, Image, LoadError, StackLayout}` — startup bounds/IDs (`stack_limit`, pre-clamp `arg_limit`), BKL-to-unlocked handoff (`Prepared<'a>` holds main `Elf<'a>` and optional `(interp_path, Executable)`), `PT_GNU_RELRO` tracking (`Elf::relros`), load result (`entry`, `sp`, `main`, `interp`, `doomed`), and errno mapping (`load_error`).
- `loader::{NativeLoadSeg, NativeElfPlan, NativeStackImage}` — Tier 3 `< 256 GiB` load plan and host-buffered initial Linux ARM64 stack (`[sp, stack_top)`, shared by `build_stack` and `native::setup_initial_stack`).
- `loader::CanonicalElf` — cached `(key, span, max_align)` metadata in 1,024-entry `canonical_elf_cache` keyed by `(st_dev, st_ino, ctime_ns, mtime_ns, size)`.
- `loader::BundledLibc` — FIPS 180-4 SHA-256 `OnceLock` `memfd` snapshot (`appine-bundled-libc`, `723_480` B Alpine 3.24.3 `ld-musl-aarch64.so.1`) + parsed `(file_offset, kind)` memops inside `PF_X` `PT_LOAD` segments, with `memop_cache()` caching up to 256 `(dev, ino, ctime, size)` results (cleared on overflow).
- `process::{ExeFile, FuseExe}` — `group->exe` (`path`, `node`, `dentry`, `host`, `ovl` + `Hold`, pinned `FuseExe` node/stat/caps), reporting its mount on `Drop`.

## Public entry points

- Syscalls: `execve` (221), `execveat` (281) via `syscall::dispatch` + `exec_done`.
- Loader/helpers (`loader`, `syscall::proc`): `prepare`, `load_prepared`, `load_prepared_with_defer`, `Prepared::plan_native_with_page_size`, `build_native_stack`, `#[cfg(test)] load` / `load_with_arena`, `arg_limit`, `Executable::{open, ephemeral, from_bytes}`, `ExeCache::{open, forget, clear}`, `bundled_libc`, `BundledLibc::{snapshot_id, size, map, register}`, `canonical_library_key`, `canonical_library_reserve_key`, `interp_label`, `label_image`.

## Data flow / lifecycle

### Target resolution, shebangs, credentials and `prepare`

- `execveat` allows `AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW` (`EINVAL`); empty `argv` becomes `[""]`. `read_strings` enforces pre-clamp `arg_limit(RLIMIT_STACK)` (`clamp(limit/4, ARG_MAX [128 KiB], 6 MiB)`) and `MAX_ARG_STRLEN - 1` (`131071` B) per string (`E2BIG`).
- Targets resolve by path, `AT_EMPTY_PATH` fd (`AT_FDCWD` -> `cwd` -> `EACCES`), `PseudoNode::OpenFd`, or `PseudoNode::OpenExe` (`ExeFile`). Regular check (`S_IFLNK` -> `ELOOP`), exec perms, `MS_NOEXEC`, `MS_NOSUID` (plus `!conn_ns.is_ancestor_of(&cred.user_ns)` on FUSE), and `ETXTBSY` (`open_exec` rejects `open_for_write` hits, ignoring pseudo opens) run via `open_exec` + `ExecOpens` (deduplicating `Opened`/`IN_ACCESS` across up to `16384` `FUSE_RETRY` loops). `#!` scripts (`SHEBANG_MAX = 256`, `MAX_INTERP_DEPTH = 5`; `O_CLOEXEC` `dirfd` targets `by_fd` — `AT_EMPTY_PATH` or relative-to-`dirfd` — return `ENOENT` at depth 0) stay open until `opens.close()` closes non-pinned descriptors after loading. Store/overlay binaries use `ExeCache`; ephemeral/tmpfs/FUSE binaries set `Executable::ephemeral()`.
- `S_ISUID`/`S_ISGID | 0o010` apply when `!no_new_privs && !nosuid` and both file uid/gid map in `cred.user_ns`; `file_caps` reads store `security.capability` or FUSE caps (falling back to `FuseExe::caps`). Unsafe execs (`ptraced` w/o `CAP_SYS_PTRACE` or shared `fs`) and `no_new_privs` clamp gains (`Cred::exec`, evaluated after `file_caps` effective-bit checks); `PER_CLEAR_ON_SETID` and `READ_IMPLIES_EXEC` clear accordingly, and `AT_SECURE` clamps `stack_limit` to `STACK_SIZE` (`8 MiB`). `loader::prepare` validates 64-bit LE AArch64 `ET_EXEC`/`ET_DYN` ELF, parses `PT_INTERP` (`ELIBBAD` on bad interp) and `PT_GNU_RELRO` (`Elf::relros`), detects `NT_GO_BUILDID`, and sets `elf.doomed` on malformed segments or empty/invalid-type interpreters.

### Off-BKL load (`NativeElfPlan`, Direct Arena, DBT) and point of no return

- Pre-unlock `exec` checks `native::reserve_for_exec(tier, native_guest, &envp, &exe, Some(cx.task))` and `native::fast_svc_enabled(&envp)`. Inside `cx.unlocked`, if reserved, it calls `native::spawn_and_load`: `Prepared::plan_native_with_page_size(host_page)` validates `exe` (`!doomed`), places main ELF (`ET_DYN_BASE = 16 GiB` when `lo <= 16 GiB`, else bias `0`) within `[0, MMAP_FLOOR = 64 GiB)` and `main_entry < GUEST_VA_LIMIT` (`256 GiB`), places any `PT_INTERP` (`ET_DYN` at `INTERP_BASE = 224 GiB`, `ET_EXEC` bias `0`, non-overlapping main, `< STACK_TOP - STACK_SIZE` `0x3f_f000_0000 - 8 MiB`), enforces single boundary-page-only identical-prot segment overlaps, and for `host_page > 4 KiB` enforces `(vaddr ^ offset) & (host_page - 1) == 0`, `host_page`-aligned `PT_GNU_RELRO` ends, and no `PT_LOAD` bytes in `[r_start & !(host_page - 1), r_start)` when `r_start` is unaligned; `setup_initial_stack` checks `img.sp >= STACK_TOP - STACK_SIZE` (`8 MiB`) from `build_native_stack`. Any `LoadError` logs and falls back inside `cx.unlocked` to DBT `load_prepared`.
- Otherwise `cx.unlocked` runs `load_prepared_with_defer(..., direct_arena, defer_arena)` (where `exec` computes `exec_arena_key = (st.ino, exec_argv_hash(&argv))` and queries `ArenaOwners::is_short_lived_exec`, recording `mm.set_exec_arena_key` on compact loads so `task::release_mm` feeds `record_exec_exit`): calls `mm.enable_direct_arena_layout_deferred()` when `defer_arena` holds else `mm.enable_direct_arena_layout()` when `direct_arena && direct_arena::host_page_eligible() && fits_direct_arena(prepared)`, where `fits_direct_arena` checks against `direct_limit = STACK_TOP_DIRECT - STACK_SIZE` (`4 GiB - 64 KiB - 8 MiB`) that main `exe` (`bias = ET_DYN_BASE_DIRECT [256 MiB] - lo` for `ET_DYN` with `lo <= 256 MiB`, else `0`) satisfies `bias.checked_add(hi) <= direct_limit` and any `PT_INTERP` parses and satisfies `ihi <= direct_limit && ihi.saturating_sub(ilo) <= direct_limit`. Next `load_prepared_with_defer` sets layout (`clamped stack_limit`), clears `memops`, marks `Image::doomed()` on post-commit structural/mapping errors (`exe.doomed`/`interp.doomed`, `end > mm.stack_top() - STACK_SIZE`, missing `ET_DYN` interp slot, or `entry >= TASK_SIZE`), places `ET_DYN` main at `mm.et_dyn_base()` (`256 MiB` compact layout, else `0x5555_5555_0000`) when `lo <= et_dyn_base`, `PT_INTERP` (`ET_DYN` tries `find_canonical_free` via `canonical_slot_key`, falling back to `find_free`), `[vvar]`, and vDSO (setting `mm.vdso_svc = !vdso::host()`, and when `mm.is_compact_layout() && vdso::host()`, placing `[vvar]` + native host `vdso::image()` at a fixed high VA via `mm.find_high_vdso_base` under `VDSO_TOP_DIRECT = (1 << 47) - 16 MiB` so Hybrid Tier 2's `STUB_ARENA_TLB` resolves `[vvar]` loads in JIT with zero host `SIGSEGV`s and zero `exits_svc`). `canonical_library_key` and `canonical_library_reserve_key` share `canonical_elf_cache` (cap 1,024) via a 4 KiB `pread` to key direct `Mm::map` loads and glibc `span + max_align` (`- PAGE_SIZE`) reservations (`PAGE_SIZE < max_align <= LEAF_SPAN`).
- `Elf::map_segment` passes `FileSource::Ephemeral` when `exe.ephemeral`, zeroes final page tail, maps `.bss`, selects `dbt_regs` (`APPINE_DBT_REGS` `OnceLock` or `Go`/`Default`), prunes memops, sets `brk`, and maps `build_stack` (`build_native_stack` bounded by `arg_limit`) at `mm.stack_top()`.
- Relocking checks `killed` (`EINTR`, dropping `spawned.proc` off-BKL via `drop_spawned_unlocked`), labels VMAs (`label_image` -> `native_record_map` if native), installs `mm.exe`/`exe_open`/`keep_interp_open`, calls `opens.close()`, and patches `vdso_syscalls` pre-PONR for nonzero `time_for_children` offsets when `!mm.is_native()`.
- PONR runs `kill_other_threads` (marks siblings `killed`, waits until sole thread, rebinds non-leader `tid` to `tgid` clearing `leader_*`; `exec` drops `spawned_native` unlocked on `kill_other_threads` error such as `EINTR`), enters `time_for_children` (`fast_changed`), unshares/closes `O_CLOEXEC` fds, swaps `ExeFile` (using final interpreter for scripts), updates `dumpable`/`mm_user_ns`/personality/cred/rlimits/timers/`aio`/`sighand`, terminates any prior `NativeThread` via `finish_for_exec_into_proc` and installs the new `NativeProc`/`NativeThread::new_main`/`native_exec`/`sync.set_native_ids` (or clears them on DBT), runs `release_mm`/`flush_mappings`/`pi_owners_exited`, inherits `inherited_mdwe`/`memory_merge` after mapping, resets `cpu.reset`/`mm`/`altstack`/`saved_sigmask`/`last_ro_regular_fd`/`comm`, drops `old_native_proc` inside `cx.unlocked`, kicks if interrupted, and forces `SIGSEGV` if `doomed` (`exec_done` flushes hw debug and skips `PTRACE_EVENT_EXEC`/syscall-exit when `doomed`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/process` (`syscall::dispatch`, `exec_done`), `kernel/boot` (`Machine::spawn_process`), `kernel/native` (`plan_native_with_page_size`, `build_native_stack`), `kernel/files` (`executing`), `kernel/mm` (`bundled_libc`, `canonical_library_key`, `canonical_library_reserve_key`), `kernel/vfs` (`ExeCache`).

### Outbound

- `kernel/{process,mm,mmu,dbt-cache,native,cred,ns,vdso,signal,ptrace,inotify,vfs,mount,overlay,fuse,files,locks,aio,ipc,unix,futex}`, `engine` (`PAGE_SIZE`, `VA_BITS`, `prot`, `guest_hwcap*`), `engine/dbt` (`DbtRegs`, `DbtMemop`), `appine_hal` (`pread`, `fstat`, `memfd`, `map_file_read_only`, `fill_random`).

## Invariants and gotchas

- Zero process mutations occur before `kill_other_threads` (`vdso_syscalls` runs on the detached new `Mm` just before `kill_other_threads`, so `EINTR` discards it cleanly); `old_native_proc` is dropped inside `cx.unlocked` so `waitpid` never blocks under BKL.
- `Executable::ephemeral` passes `FileSource::Ephemeral` so `Mm::map` clears `disk_content` and ephemeral code never enters persistent `kernel/dbt-cache`; `BundledLibc` validates exact byte length (`723_480`) + SHA-256 into an immutable `memfd` snapshot (`SNAPSHOT: OnceLock`).
- `Mm::inherited_mdwe` preserves MDWE unless `PR_MDWE_NO_INHERIT` is set (applied post-load so `REFUSE_EXEC_GAIN` never blocks loader segments), while `memory_merge` is always inherited; `Machine::spawn_process` rejects `Image::doomed` with `LoadError::Malformed`.
- `fits_direct_arena` does not check `exe`/`interp` overlap or `doomed`, and in `compact_layout` mode `Mm::find_free` falls back above `4 GiB` (`MIN_ARENA_SIZE`) when nothing fits below `mmap_top` (`3.625..3.75 GiB - 64 KiB`), so an `ET_DYN` interpreter pushed above `4 GiB` triggers `Elf::map`'s `stack_top() - STACK_SIZE` check and yields `Image::doomed` rather than demoting.

## Open questions

None.

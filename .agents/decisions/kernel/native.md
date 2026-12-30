# ARM64 native execution backend (kernel/native) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/native"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)

## Active

### D1: Helper seccomp, VA bounds, deferred Fast-SVC patching, and SHM synchronization enforce strict Tier 3 isolation

- **What**: Enforce `AUDIT_ARCH_AARCH64` in the 6-instruction seccomp BPF filter and `< 256 GiB` VA limits across helper syscalls and host `vm_read*`/`vm_write`, defer Fast-SVC patching/I-cache flush/final `mprotect` to `BOOT_CMD_GO` with island/sigret/brk and `__unmapself` guards, verify multi-threaded `ThreadCtx` lookup via `g_ever_multithreaded` + `SYS_gettid`/`alive_tid`, redirect guest registers via synthetic `k_rt_sigframe` + `SYS_rt_sigreturn` with per-thread `fault_recover_pc`, and coordinate host/helper IPC via `SeqCst` SHM futexes, pre-initialized `slots[0] = SLOT_IDLE`, serialized `NativeProc::ctrl_op`, raw-pointer `SlotRef` accessors, and a persistent `"native-spawner"` thread (`F_DUPFD >= 5`).
- **Why**: Hardening review uncovered seccomp/VA boundary bypasses, eager Fast-SVC and `__unmapself` hazards, spoofable thread-context lookup, ARMv8.3+ SHM futex reordering, Rust aliasing UB, interleaved `SCM_RIGHTS` control sockets, transient `PR_SET_PDEATHSIG` parents, and a fork slot-0 state overwrite deadlock.
- **Tradeoffs**: Adds modest startup and control-path synchronization overhead from deferred `BOOT_CMD_GO` patching, `ctrl_op` serialization on FD-passing/fork RPCs, and a persistent spawner thread.
- **Watch out**: Keep synthetic `k_rt_sigframe` ABI offsets verified by `_Static_assert` against NDK headers and maintain lockstep `ctrl_op`/SHM protocol semantics between `guest.c` and `native.rs`.
- **Source**: 5fbcb237

### D2: Fast-SVC scanning is scoped to core libraries and RPC spinning uses `CNTVCT_EL0` time budgets

- **What**: Exclude `udisksd`, `geoclue`, `fusermount3`, and `*/geoclue-*/.../agent` in `is_auto_eligible`, limit `BOOT_CMD_MAP_SEG` Fast-SVC patching to interpreters, static binaries without `PT_INTERP`, `<= 4 MiB` dynamically linked main segments, and `should_scan_fast_svc_lib` libraries, and replace fixed 2000-yield loops in `rpc_exchange` and `wait_slot_req` with wrap-safe `CNTVCT_EL0` spinning (`40 us` active, `5 us` on blocking syscalls/`RPC_VFORK_WAIT`/post-`FUTEX_WAIT`) preserving `SeqCst` futex ordering.
- **Why**: Startup `.text` scanning and fixed-yield spinning wasted cycles across CPU speeds, while additional idle daemons unnecessarily consumed slots in the bounded native helper pool.
- **Tradeoffs**: Dynamically linked binaries larger than `4 MiB` with inline `svc #0` outside libc fall back to `seccomp-bpf` trapping.
- **Watch out**: Monitor mobile power/thermal impact under the `40 us`/`5 us` spin budgets and keep `spin_ticks_for_rpc` updated when new blocking syscalls are added.
- **Source**: 7bc39396

### D3: `native.rs` and `guest.c` stay single-file modules organized via private phase helpers and `offsetof` asserts

- **What**: Decompose monolithic loops (`run_loop`, `spawn_and_load`, `wait_slot_req`, `handle_rpc_loop_regs`, `guest_helper_main`) into cohesive private phase/action helpers in place while tightening internal visibility, locking `GuestStartRegs`/`FastSvcFrame` ASM layouts with `offsetof` `_Static_assert`s, removing dead fields/macros (`RPC_CLONE_CHILD_READY`, `FastSvcFrame.orig_x0`), and preserving `x17 = g_shm` across the `native_fast_svc_entry` ID-cache fast path.
- **Why**: Stacked feature, hardening, and tuning commits left oversized control loops, duplicated bookkeeping, dead C/ASM definitions, and overly broad `pub(crate)` visibility.
- **Tradeoffs**: Adds small private helper functions without splitting `native.rs` or `guest.c` into additional files.
- **Watch out**: Preserve `SeqCst` futex orderings, `ctrl_op` lock scopes, `SlotRef` raw-pointer access, `tctx->fault_recover_pc`, and `40 us`/`5 us` spin budgets across future refactors.
- **Source**: 9702ecdc

### D4: `vfork_done` uses `Arc<AtomicBool>` and `NativeThread` is compile-time asserted `Send`

- **What**: Replace `Rc<Cell<bool>>` with `Arc<AtomicBool>` (`Release`/`Acquire`) for `TaskState::vfork_done` and `PendingAction::CloneThread::vfork_done`, and add a compile-time `assert_send::<NativeThread>()` check in `native.rs`.
- **Why**: `PendingAction::CloneThread` previously carried a non-atomic `Rc<Cell<bool>>` across off-BKL RPC waits and dropped it outside the BKL while the child held a clone under the BKL.
- **Tradeoffs**: Allocates one atomic `Arc` per `CLONE_VFORK` instead of a non-atomic `Rc`, negligible relative to fork/exec cost.
- **Watch out**: Keep `Release` stores before `signal_later` paired with `Acquire` loads in parent wait loops so vfork completion stays synchronized across DBT and native execution.
- **Source**: eb21c3fe

### D5: `unmap_tx_seq` orders tracked unmaps across native `fork`, and `ZygoteClient` caps stall retries at 8 s

- **What**: Sequence helper tracked unmaps via `NativeShmHeader.unmap_tx_seq` (`slot->aux1`) captured under `g_mem_lock` during `ACT_FORK_PROC` and coordinated on the host with `FORK_BARRIER_PENDING`, `fork_unmap_barrier`, and `UnmapCommitGuard` so pre-fork unmaps commit before `mm.fork_native` while post-fork unmaps wait until `ForkFlightGuard` drops; tighten `ZygoteClient` to 2 s timeouts with 3 retries (8 s max), pass `MSG_NOSIGNAL`/`MAP_LOCKED` consistently, guard `nw == 0` in `build_sealed_exec_memfd`, and factor `exec_memfd_*_in` for isolated tests.
- **Why**: Concurrent tracked unmaps could cross the `execute_fork` snapshot boundary to strip live child mappings or leak stale parent labels, a wedged Zygote could stall spawns for up to 25 s, and parallel tests raced on global `EXEC_CACHE_EPOCH`/`EXEC_CACHE`.
- **Tradeoffs**: Adds one atomic increment per tracked unmap and an off-BKL sequence check while a fork is in flight, leaving non-unmap RPCs at zero overhead.
- **Watch out**: Every helper path that allocates an `unmap_tx_seq` must deliver that tag to `run_loop` so `UnmapCommitGuard` advances `unmap_done_seq` (helper death unblocks waiters via `helper_exited`).
- **Source**: d5d4ff0a

### D6: Startup-cache, `ACT_MAP_FD`, and polling helpers are factored in place with serialized `ACTIVE_PROCS` tests

- **What**: Extract `map_fd_anon_exec_locked`, `finish_direct_fd_map_locked`, and `install_helper_fds` (unifying `publish_deferred_map_locked`) in `guest.c`, tighten `exec_cache_epoch`/`MapAckMode`/`map_fd_ack_mode` to private, factor `wait_until_or_helper_exited`, `dup_or_clear_cloexec`, `alloc_helper_channels`, `MapFdArgs`/`PendingMapFd`/`MapFdLease`, and RAII test fixtures in `native.rs`, and guard `ProcReservation` tests with `ACTIVE_PROCS_TEST_LOCK`.
- **Why**: Stacked startup-cache and hardening commits left duplicated `ACT_MAP_FD`/fd-shuffling blocks, four repeated polling loops, an 18-parameter `handle_pending_map_fd`, overly wide visibility, and an unguarded `ACTIVE_PROCS` unit test.
- **Tradeoffs**: Adds small private helper functions and parameter structs without changing file layout or wire protocols.
- **Watch out**: Preserve async-signal-safe post-`fork()` rules and `g_mem_lock`/`ctrl_op` lock scopes when editing extracted helper functions.
- **Source**: 86095e2b

### D7: `RPC_RELEASE_HOLD` shares the fork unmap barrier, fast-path panics set `in_rpc`, and fault handlers use `SA_NODEFER`

- **What**: Allocate `alloc_unmap_seq_locked()` under `g_mem_lock` when popping `g_released_holds` (passing the tag in `slot->aux1` for `wait_unmap_fork_barrier` and BKL-scoped `UnmapCommitGuard` in `RPC_RELEASE_HOLD`), set `nt.in_rpc = true` before `reply_exit_for_task` in the BKL-free fast-path panic arm, and install `SIGSEGV`/`SIGBUS` handlers with `SA_NODEFER`.
- **Why**: Without sequencing, a concurrent `fork()` could inherit a pre-fork released `OvlWritableMapHold` and disable `OverlayStatCache`, a fast-path panic left the helper blocked in `rpc_exchange`, and masked `SIGSEGV`/`SIGBUS` turned `safe_store_u32_guest` faults during `ACT_EXIT_THREAD` inside `fault_handler` into helper-wide `force_sig_fault` kills.
- **Tradeoffs**: Adds one atomic `unmap_tx_seq` increment per hold release and permits nested `SIGSEGV`/`SIGBUS` inside `fault_handler` (which exits immediately on unexpected helper PCs when `fault_recover_pc == 0`).
- **Watch out**: `drain_released_holds` must deliver every allocated `seq_tag` via `RPC_RELEASE_HOLD` so `unmap_done_seq` advances.
- **Source**: 254f0694

### D8: Inline path/output RPC helpers and buffer limits are shared between `native.rs` and `guest.c`

- **What**: Export `NATIVE_INLINE_PATH_MAX`/`NATIVE_INLINE_OUT_MAX` as `pub(crate)`, delegate `SlotRef::write_inline_resume` to `write_reply`, extract `FastNativeRpc`/`is_inline_path_syscall`/`is_fast_inline_syscall`/`handle_release_hold_rpc`/`try_fast_native_rpc` in `native.rs` and `maybe_fill_inline_path`/`apply_inline_out` in `guest.c`, and skip the redundant `fast.refresh` on `RPC_SYSCALL` `Flow::Continue`.
- **Why**: Inlined `RPC_RELEASE_HOLD`, BKL-free fast-path RPC handling, and inline buffer copies bloated `run_loop` and `handle_rpc_loop_regs`, duplicated `write_reply` fields, and triggered back-to-back `fast.refresh` calls.
- **Tradeoffs**: Adds a small `FastNativeRpc` enum and static C helpers without changing SHM wire layout or protocol semantics.
- **Watch out**: Keep `NATIVE_INLINE_PATH_MAX` and `NATIVE_INLINE_OUT_MAX` synchronized with `protocol.h`'s `_Static_assert` bounds.
- **Source**: f29e6ad7

### D9: Fast-path stat/readlink output-cap pre-probing is single-threaded only and `NativeInlineIo` buffers enforce 64-byte offsets

- **What**: Restrict `fstat`/`newfstatat`/`statx`/`readlinkat` output-cap pre-probing to single-threaded mode (`g_ever_multithreaded == 0`), short-circuit `g_shared_va_cnt == 0` under `g_mem_lock` in multi-threaded probing, mark `NativeInlineIo` `#[repr(C)]` (tightened to `#[repr(C, align(64))]` in D10) with compile-time 64-byte `offset_of!` assertions on `in_buf`/`out_buf`, and use `read_unaligned`/`write_unaligned` on the host-private side when SHM pointers are 8-byte aligned.
- **Why**: Multi-threaded BKL-free stat/readlink calls contended on `g_mem_lock` during output-cap probing, and default `repr(Rust)` layout could misalign `NativeInlineIo` buffers and disable 64-bit volatile SHM copies.
- **Tradeoffs**: Multi-threaded cache misses on `fstat`/`newfstatat`/`statx`/`readlinkat` fall back to `process_vm_writev` instead of staging through `inline_out` while fast-path hits still reply inline lock-free.
- **Watch out**: Preserve 64-byte alignment of `in_buf` and `out_buf` across future `NativeInlineIo` edits (enforced by compile-time `offset_of!` assertions).
- **Source**: ba3a47b7

### D10: Inline I/O staging helpers are split by syscall family and `NativeInlineIo` is 64-byte aligned

- **What**: Move `clear_slot_inline_io` above `fork_child_reinit`, add `ABI_*_SIZE` constants, and split `stage_inline_{sendmsg,recvmsg,ioctl}` in `guest.c`, while tightening `GUEST_VA_MIN`/`NATIVE_INLINE_IN_MAX`/`NATIVE_INLINE_MAX_SLICES` private, marking `NativeInlineIo` `#[repr(C, align(64))]` with an alignment assertion, and adding `NativeInlineSlice::{new,cap,offset_of}`, `is_valid_inline_va`, `clear_task_inline_io`, and shared inline I/O test helpers in `native.rs`.
- **Why**: Stacked PR #52 commits left duplicated inline-slot zeroing, deeply nested staging with magic ABI struct sizes, `#[repr(C)]` without 64-byte struct alignment on `NativeInlineIo`, wide `pub(crate)` constants, and repetitive test boilerplate.
- **Tradeoffs**: Adds small private helpers and 64-byte alignment on heap-allocated `Box<NativeInlineIo>` (~8.4 KiB) with no change to SHM v3 wire layout or behavior.
- **Watch out**: Keep `ABI_*_SIZE` constants aligned with AArch64 Linux ABI structs and retain the compile-time alignment assertion on `NativeInlineIo`.
- **Source**: 62e1521c

### D11: `.agents/maps/kernel/native.md` is fully source-verified and records the compile-time `NativeSlot` size (`9728 B`)

- **What**: `.agents/maps/kernel/native.md` receives a full source-verified refresh covering `ExecMemfdCache`, `--zygote` prewarmed spawning, `OverlayStatCache` fast-stat routing, and 4-slice inline I/O staging, removes the stale `(not yet created)` marker on its `See` line, and records `NativeSlot` as `9728 B` (`152 * 64 B`) matching `protocol.h` and `native.rs` compile-time assertions.
- **Why**: Tier 3 native execution evolved substantially past its earlier map baseline and `.agents/decisions/kernel/native.md` had just been created, while an external prompt cited an outdated `9472 B` slot size that contradicted code assertions.
- **Tradeoffs**: Overrides the `9472 B` figure from the map-refresh prompt so the architecture map reflects authoritative compile-time invariants.
- **Watch out**: Any future change to `NativeSlot`'s `4096 B` inline input/output staging buffers must update both `protocol.h` assertions and `.agents/maps/kernel/native.md`.
- **Source**: a1dc6e27

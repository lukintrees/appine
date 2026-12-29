# Host abstraction layer (hal) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: hal"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333). D1–D7 were seeded by hand from the design doc §3 and
> the round records in `docs/rounds/`, so their sources cite rounds; later entries cite commits.

## Constraint index (compressed active decisions)

> Full text of D1, D3–D7 and D9–D20: `git show 839fb8065ef8b0c81dc127c77a9bee392669f4e5:.agents/decisions/hal.md`

- **D1** — Single Android (bionic) and Linux (glibc) implementation with `compile_error!` on other targets, raw host errnos passed through, and no Android deps in core crates; handle host-only quirks (Android seccomp, missing `/proc`) in hal or its caller (design doc §3, §13.3; round 07 (`07-m5`); 7c5e636)
- **D3** — `Edges` uses one per-fd host edge-triggered epoll (`take()` folds arrivals; fds rejected by host epoll such as regular-file stdio fall back to level checks in the caller) (round 42 (`42-epoll-edges`))
- **D4** — Affinity, nice, and ioprio apply best-effort to host threads (failures ignored after kernel floors), and thread stats come from `getrusage(RUSAGE_THREAD)` / `/proc/self/task/<tid>` (pooled host threads require a start base) (rounds 48 (`48-exclusive-wakeup`), 109 (`109-spawn-mmap-bkl`), 140 (`140-ioprio-syslog-adjtimex`))
- **D5** — `routes()` parses `/proc/net/{route,ipv6_route}` (`None` when unreadable, e.g. Android where routes come from the app) and `source_for` connects a UDP socket to read its local address (round 98 (`98-routes`))
- **D6** — `adjtimex_query` issues a real read-only `adjtimex` on Linux and returns a synthesized unsynchronized state on Android because app seccomp forbids it (round 140 (`140-ioprio-syslog-adjtimex`))
- **D7** — `copy_file` seeks the output fd and calls `sendfile` (avoiding pre-Android-14 `copy_file_range` `SIGSYS`), so callers must hold the output file position and fall back to chunked copies on refusal (round 33 (`33-file-ops-host-cost`))
- **D9** — `fill_random` loops on `getrandom(2)` retrying `EINTR` and short results instead of opening `/dev/urandom` (9e72dbb, 7c5e636)
- **D10** — `lib.rs` and `net.rs` read in the order of the map's responsibilities with `cfg` twins adjacent (`last_errno` last in `lib.rs`, `sockaddr` last in `net.rs`); avoid appending new code at file ends (9e7bfd5)
- **D11** — `ClockWatch` arms an `ABSTIME | CANCEL_ON_SET` timerfd at `2^40 s` (returning `None` if Android seccomp forbids `timerfd_create`) and re-arms on `ECANCELED` (63b9e59)
- **D12** — `has_private_pages` shares one `/proc/self/pagemap` fd with `touched_pages`, decodes presence/private status per host page and propagates to constituent guest pages, falling back to "has private pages" when pagemap is hidden (e03c0cc, 11816722)
- **D13** — `host_vmstat` and `host_swaps` read `/proc/vmstat` and `/proc/swaps` through hal, returning `None` when unreadable or empty (60921b2, 39ea702)
- **D14** — `poll_until` retries `EINTR` up to a deadline set once per server (once in all on Android), the `SIGWINCH` handler preserves `errno`, and `stop_notifier` routes `SIGINT`/`SIGTERM`/`SIGHUP` into a pipe with rollback on `sigaction` failure (5d23297)
- **D15** — `fallocate` passes `FALLOC_FL_*` modes retrying `EINTR` and `remove` applies `MADV_REMOVE` to host-page-aligned shared memory (callers fall back on `EOPNOTSUPP`; Android seccomp allowance build-checked only) (5d7b936)
- **D16** — `thread_activity(tid)` reads `/proc/self/task/<tid>/syscall` and `stat` for BKL stall reports, silently falling back to the state letter when `syscall` is unreadable (64a6107)
- **D17** — `unsafe map_file_over` atomically replaces shared file mappings with `MAP_FIXED` so concurrent threads never see a hole while provider updates preserve backing-object identity (df6ee70, f495f2cc)
- **D18** — `host_vdso` finds the vDSO from `AT_SYSINFO_EHDR` plus contiguous `[vvar*]` mappings from `/proc/self/maps`, and `timezone` issues raw `gettimeofday` because glibc zeroes the timezone (16364c0)
- **D19** — `memfd(name)` tries `MFD_CLOEXEC | MFD_NOEXEC_SEAL` on Linux and Android API 30+ and falls back to `MFD_CLOEXEC` only on `EINVAL` (data-only; names `> 249` bytes return `EINVAL`) (c008749, d2a4e202)
- **D20** — Socket options whose `optlen` is not a byte count get dedicated wrappers (`net::get_filter` passes instruction count and allocates `count * 8` bytes; bionic `SO_GET_FILTER` CI-checked only) (c65da9d)

## Active (full detail)

### D2: DNS goes to the host's resolver: multiplexed on-demand `android_res_nsend` on Android
- **What**: On Android, `dns_query` multiplexes queries on one lazily started worker thread using cached `libandroid.so` `android_res_nsend` symbols (with private function-pointer type aliases shared with preload), polls to the nearest 30 s deadline, consumes `POLLIN | POLLHUP | POLLERR` via `android_res_nresult`, and cancels only `POLLNVAL`/poll-error/unconsumed fds; non-Android hosts query `/etc/resolv.conf` directly.
- **Why**: The system resolver applies Android's Private DNS, VPNs, and per-network routing (see `kernel/net` D5), deferring `libandroid.so` avoids startup load cost, multiplexing avoids one waiting thread per fd during bursts, and consuming `POLLHUP`/`POLLERR` preserves the resolver's errno.
- **Tradeoffs**: Scans up to 128 descriptors per wake, retains one idle worker thread, relies on `android_res_nresult` closing fds promptly on hangup or socket error, and blocks on initial dynamic load.
- **Watch out**: Missing Android resolver symbols return `ENOSYS`, a slow single-thread `android_res_nsend` can delay the batch, and real device testing under network transitions remains needed.
- **Source**: round 07 (`07-m5`); 86d7523c, 7b8838c8, f14ba567, c2cc3357

### D8: The host abstraction layer is a module of its own
- **What**: hal covers `core/hal` (`lib.rs`, `net.rs`, and `net/android_dns.rs`), described in one source-verified map (full-refreshed on `2026-12-16` with 10 claims checked, keeping bionic/glibc differences and raw-errno contracts explicit) rather than inside each kernel map or left to design §3.
- **Why**: Apart from the design doc's §3, nothing documented the host layer, and 30.2% line drift across interface caching, `MFD_NOEXEC_SEAL`, and multiplexed Android DNS later required a full refresh.
- **Tradeoffs**: Its DNS entry (D2) overlaps `kernel/net` D5 and refers to it, and the refreshed map trims verbose per-wrapper prose.
- **Watch out**: The map records no open source bugs, while runtime and Android-device behaviors remain noted under `To verify`.
- **Source**: 12c4afa (bug list since updated by 5d23297 and 7c5e636), f4140be4

### D21: Non-destructive `madvise` hints go through `appine_hal::advise`

- **What**: `core/hal/src/lib.rs` exposes an `unsafe appine_hal::advise(ptr, len, advice)` wrapper returning raw host errnos for non-destructive host-page-aligned `madvise(2)` hints (kernel/mm D49).
- **Why**: Forwarding guest readahead and access-pattern hints needed a single HAL boundary distinct from the destructive `discard` and `remove` helpers.
- **Tradeoffs**: Callers enforce host-page alignment and non-destructive advice values rather than relying on per-hint enum wrappers.
- **Watch out**: Passing destructive advice through `advise` would bypass `discard`/`remove` edge-zeroing and copy-on-write invariants.
- **Source**: d0945a96

### D22: `Event` uses a hybrid atomic-state futex wait with lazy eventfd fallback

- **What**: `Event` pairs an `AtomicU32` state word (`SIGNALED`, `FUTEX_WAIT`, `FD_WAIT`, `FD_PINNED`, `FD_DIRTY`) with the existing eventfd so `Event::wait` parks via `SYS_futex(FUTEX_WAIT_PRIVATE/WAKE_PRIVATE)`, `Event::poll_with` arms `FD_WAIT` on stack-allocated `pollfd`s, `Event::is_signaled` avoids `ppoll`, `Event::clear` does at most one eventfd read, and `Event::fd` pins `FD_PINNED` for external pollers.
- **Why**: Looping `read()` until `EAGAIN` in `Event::clear`, calling `ppoll()` in `is_signaled`, and using eventfd plus `ppoll` for no-fd futex/sleep waits wasted host syscalls.
- **Tradeoffs**: State-bit and eventfd synchronization is more complex, and calling `Event::fd` keeps eventfd writes active for that `Event`.
- **Watch out**: Preserve `SeqCst` ordering between `Event::signal` and `wait`/`poll_with`/`fd` arming so wakeups cannot be missed across wait modes.
- **Source**: 8c591916

### D23: Socket I/O avoids unneeded `recvmsg` allocations and exposes vectored stream helpers

- **What**: `appine_hal::net` keeps `recvmsg` as a wrapper over `recvmsg_opt(..., true, ...)`, skips address and control setup when `!need_addr && control_len == 0`, uses a 512-byte stack buffer for `0 < control_len <= 512`, and adds `unsafe sendmsg_iov`/`recvmsg_iov` for direct vectored I/O.
- **Why**: `recvmsg` previously allocated peer-address and control `Vec`s even when callers needed neither, and stream I/O lacked vectored helpers for direct guest-page transfers.
- **Tradeoffs**: Expands the public `appine_hal::net` surface by three functions, and control buffers larger than 512 bytes still heap-allocate.
- **Watch out**: Callers of `sendmsg_iov` and `recvmsg_iov` must guarantee buffer pointer validity for the duration of the nonblocking host syscall.
- **Source**: 4dd64f02

### D24: `Event::wait` preserves remaining timeout on retries and `poll`/`Event::poll_with` zero caller `revents`

- **What**: `Event::wait` (D22) lazily captures a checked `Instant` deadline before parking on a non-zero timed wait to recompute remaining duration across retries, and both `Event::poll_with` and `poll` zero each caller slot's `revents` while building `pollfd`s before `poll_raw`.
- **Why**: Re-passing the full relative timeout on `rc == 0`/`EAGAIN` retries extended waits on spurious wakes, and `Event::poll_with` left stale `revents` when `ppoll` returned an error such as `EINTR`.
- **Tradeoffs**: Timed `Event::wait` calls that park pay one vDSO `Instant::now()` read (none for pre-signaled or infinite waits).
- **Watch out**: Keep `checked_add` deadline arithmetic so `Duration::MAX` timeouts cannot overflow.
- **Source**: 2a4010d6

### D25: TCP-AO key queries preserve selectors and use the caller’s record stride

- **What**: `net::get_ao_keys` passes the caller’s selectors and key capacity to `TCP_AO_GET_KEYS` and returns packed records, the host record size and the total match count, including for count-only requests.
- **Why**: This socket option takes the record stride in `optlen` and the key count in `optval`, so the generic byte-length wrapper in D20 loses query information.
- **Tradeoffs**: The wrapper caps aggregate key storage at 1 MiB and returns `ENOBUFS` if the requested results exceed it.
- **Watch out**: Revisit the kernel caller’s 512-byte `TCP_AO_OPT_MAX` if Linux extends its key record beyond that size.
- **Source**: 390d1d60

### D26: `net::interfaces` deduplicates names and reads indices from `AF_PACKET` `sll_ifindex`

- **What**: `appine_hal::net::interfaces` deduplicates `ifaddrs` entries by borrowed interface name, populates `index` from `AF_PACKET` `sockaddr_ll::sll_ifindex`, and falls back to `if_nametoindex` once after `freeifaddrs` only for interfaces lacking an `AF_PACKET` entry.
- **Why**: Calling `libc::if_nametoindex` (socket, ioctl, and close) on every `ifaddrs` node without deduplicating names multiplied host syscalls across multi-address interfaces.
- **Tradeoffs**: Depends on `AF_PACKET` entries appearing for standard Linux and Android links, with a small post-loop fallback scan when absent.
- **Watch out**: An unusual host reporting a stale `sll_ifindex` would diverge from `if_nametoindex`, which the unit test checks against `if_nametoindex`.
- **Source**: b0e174f1

### D27: Host CPU sysfs presence probes check readability without reading files to EOF

- **What**: `appine_hal::cpu_sysfs_readable(cpu, path)` returns `true` for directories via `metadata` and verifies regular-file readability with `File::open` plus a 1-byte stack `read`.
- **Why**: Probing host CPU sysfs presence through `cpu_sysfs` allocated a `Vec<u8>` and read the full file to EOF on every directory entry check.
- **Tradeoffs**: Adds one small public helper to `appine-hal` alongside `cpu_sysfs`.
- **Watch out**: Matches `cpu_sysfs().is_some()` on standard Linux and Android sysfs attributes, though a hypothetical attribute failing only after byte 1 would still fail on full read.
- **Source**: 870c9810

### D28: Asynchronous file readahead hints go through `appine_hal::fadvise`

- **What**: `core/hal/src/lib.rs` exposes `pub fn fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> Result<(), i32>` forwarding `libc::posix_fadvise` across Android bionic and Linux glibc hosts and returning raw positive host errnos on non-zero return.
- **Why**: `kernel/store` needed a cross-target wrapper to hint asynchronous `meta.db` readahead without duplicating unsafe `libc` calls.
- **Tradeoffs**: Relies on host kernel best-effort handling of `POSIX_FADV_WILLNEED` rather than guaranteeing pages are resident before the first query.
- **Watch out**: Host filesystems or kernels that ignore `posix_fadvise` turn warmup into a harmless no-op without affecting correctness.
- **Source**: 3fb3c170

### D29: Host-bridged `SCM_RIGHTS` and raw poll wakeups use `OwnedFd` helpers instead of `Event`

- **What**: Add `dup_owned`, `pipe_nonblock`, and `eventfd_nonblock` returning `OwnedFd` in `core/hal/src/lib.rs` to match the raw non-blocking `eventfd` pattern used by ALSA PCM streams.
- **Why**: Host-bridged `SCM_RIGHTS` and display connection wakeups need leak-safe owned host descriptors and kernel-atomic non-blocking `eventfd` wakeups that draining a raw fd cannot lose the way `appine_hal::Event`'s hybrid atomic state bit (D22) would.
- **Tradeoffs**: Expands `core/hal`'s public surface by three thin Linux/Android wrappers alongside `dup` and `Event`.
- **Watch out**: Future display or host backends exposing a raw wakeup fd for direct kernel polling must use `eventfd_nonblock()` rather than `appine_hal::Event`.
- **Source**: 7ed6797e

### D30: Residency/swap scans use 4 KiB stack buffers and `host_swap_bytes` reads `/proc/self/status`

- **What**: `core/hal/src/lib.rs` adds `status_file`, `read_status`, `status_kb_field`, and `host_swap_bytes() -> Option<u64>` (returning `None` if `VmSwap:` is missing or unreadable), and adds 4 KiB stack buffers to `resident_pages` (up to 4096 host pages) and `swapped_pages` (up to 512 host pages) with bounded 64K-page heap chunks above.
- **Why**: Frequent `/proc/<pid>/status` polling allocated a heap `Vec` on every `resident_pages`/`swapped_pages` span under the BKL and lacked a way to query host `VmSwap` without scanning every VMA in `/proc/self/pagemap`.
- **Tradeoffs**: Uses 4 KiB of host stack during `mincore`/`pagemap` calls and caps the `/proc/self/status` read buffer at 4096 bytes.
- **Watch out**: If a future host kernel expands `/proc/self/status` past 4096 bytes before `VmSwap:`, `host_swap_bytes()` returns `None` and falls back to `pagemap`, losing the fast path rather than misreporting zero swap.
- **Source**: 363206a6

### D31: `zero_memfd_data_pages` guards anomalous `lseek(SEEK_DATA/SEEK_HOLE)` extents with a shared tail-zero fallback

- **What**: `zero_memfd_data_pages` in `core/hal/src/lib.rs` guards non-monotonic or zero-length `lseek(SEEK_DATA/SEEK_HOLE)` extents (`data_u < cur` or `hole_u <= data_u`) by falling back to zeroing the remaining `[cur - offset .. len]` tail via a deduplicated local `zero_tail` closure with explicit `SAFETY` comments and sparse-extent unit tests.
- **Why**: An anomalous `lseek(SEEK_DATA/SEEK_HOLE)` response could underflow pointer arithmetic, loop backward, or leave unzeroed bytes behind, and five repeated fallback arms duplicated unsafe `write_bytes` blocks.
- **Tradeoffs**: On an anomalous kernel `lseek` response, zeroing the remaining tail can touch sparse holes and slightly increase RSS on that fallback path, while the local closure is optimized away by the compiler.
- **Watch out**: Preserves the `lseek` file-offset mutation invariant shared with `memfd_touched_pages`, so callers must not assume the memfd's file offset is unchanged across calls.
- **Source**: bb7d4665, 850529e1

### D32: `memory_usage_pss` reads `/proc/self/smaps_rollup` via a cached fd to deduplicate dual-mapped `memfd` pages

- **What**: `core/hal/src/lib.rs` adds `memory_usage_pss()` reading a `OnceLock`-cached `/proc/self/smaps_rollup` fd from offset 0 for `Pss_Anon`, `Pss_Shmem`, and `SwapPss` (falling back to `Swap`, returning `None` when `Pss_Anon` or `Pss_Shmem` is absent), with a unit test verifying dual-mapped `memfd` deduplication.
- **Why**: `/proc/self/status` `RssShmem` double-counts each host PTE when Tier 2 Direct Arena mirrors a `memfd` alongside its `HostRegion` view.
- **Tradeoffs**: Reading `/proc/self/smaps_rollup` takes milliseconds on large processes and is unavailable before Linux 5.0, so callers must gate its use and retain `/proc/self/status` fallback.
- **Watch out**: Callers fall back to `/proc/self/status` `RssShmem` on kernels or SELinux policies that omit `Pss_Shmem` from `/proc/self/smaps_rollup` (Android 9+ allows `untrusted_app` access).
- **Source**: 5fea3e7d

## Superseded

- ~~Other hosts keep fallbacks so that they at least compile (design doc §3, round 07)~~ → replaced by **D1** in 7c5e636 (2026-11-08)
- ~~Other hosts read random bytes from `/dev/urandom` (D9, 9e72dbb)~~ → replaced by **D1** in 7c5e636 (2026-11-08)
- ~~Linking `libandroid` at startup for Android DNS under D2 (round 07)~~ → replaced by **D2** in 86d7523c (2026-11-21, implicit refinement).
- ~~D19 always created host memfds with plain `MFD_CLOEXEC` (c008749)~~ → replaced by **D19** in d2a4e202 (2026-11-29).
- ~~Blocking per-query Android DNS wait in D2 (86d7523c)~~ → replaced by **D2** in f14ba567 (2026-12-13)
- ~~Cancelling Android DNS descriptors on `POLLHUP`/`POLLERR` instead of calling `android_res_nresult` (f14ba567)~~ → replaced by **D2** in c2cc3357 (2026-12-16, no SUPERSEDES declared)

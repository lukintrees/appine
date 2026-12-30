# hal Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/hal.md` for the paired decision history.
>
> Verified: 2026-12-29 (full source-verified refresh across core/hal/src/; 9 adversarial claims checked: 7 confirmed, 2 partial patched, 0 refuted)

## Responsibilities

Provides the shared Linux/Android host OS abstraction (`appine-hal`, `libc`-only, compile-gated to `target_os = "linux"` or `"android"`) beneath `core/kernel`, `core/wayland`, and `hosts/cli` (`core/hal/src/{lib.rs,net.rs,net/android_dns.rs}`), alongside limited direct `libc` use elsewhere (e.g., `SYS_tgkill` in `core/kernel/src/native.rs`, `preadv`/`pwritev`, `flock`). Normalizes raw positive host errnos (`last_errno` with `EIO` fallback) and masks bionic vs. glibc / Android SELinux-seccomp differences across:

- host virtual memory (`mmap`/`munmap`/`madvise`/`mincore`), `memfd` lifecycle and `SEEK_DATA`/`SEEK_HOLE` sparse scanning, `cachestat`, and `/proc/self/{pagemap,status,smaps_rollup}` residency/PSS/commit metrics;
- object-directory `*at` file/storage ops (`open_dir` returning `OwnedFd`, `open_at`, `statvfs`), `sendfile`-based `copy_file`, `sync_file_range`, `flock`, `getrandom`, and host CPU/thread telemetry and controls;
- futex/`eventfd` waiting (`Event`), `epoll` wrappers (`Edges`, `Watch`, `HostEpoll`), `ppoll`, clocks/`ClockWatch`/`HostVdso`/`adjtimex_query`, CLI terminal/signal pipe helpers (`RawMode`, `sigwinch_notifier`, `stop_notifier`), and non-blocking host sockets, interfaces, routes, and asynchronous DNS (`AndroidResolver` on Android vs. UDP/TCP `/etc/resolv.conf` on Linux).

Outside: guest `xattr` storage (`kernel/store` / `kernel/xattr`), guest `loadavg` / `sysinfo(2)` (`kernel/time` / `kernel/process`), `SYS_tgkill` native signaling (`kernel/native`), and virtual address-space limits `va_bits` (`kernel/mm`).

## Key types

- Memory & storage: `FileMapping` (requested `ptr`, host-page-aligned `base` and `len` for `unmap`), `FsStats`, `MemoryUsage` (`anon`, `shmem`, `swap`), `MemInfo` (16 `/proc/meminfo` fields in bytes with `libc::sysinfo` fallback).
- Waiting & polling: `Event` (hybrid `AtomicU32` `SYS_futex` word + lazy `eventfd(EFD_CLOEXEC | EFD_NONBLOCK)`), `Edges` (`EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET`), `Watch` (level-triggered epoll set), `HostEpoll` (`epoll_create1(EPOLL_CLOEXEC)` with 64-slot stack fast path).
- Time, vDSO & CLI: `ClockWatch` (`CLOCK_REALTIME` `timerfd` with `TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET`), `HostVdso` (`vdso`, `vvar`, `vvar_len`), `RawMode` (RAII `cfmakeraw` restoring saved `termios` via `TCSADRAIN`).
- Networking & DNS: `TcpAoKeys`, `Received`, `Interface`, `Route`, plus Android-only `AndroidResolver` (`dlopen("libandroid.so")`), `Dispatcher`, and `QueryFd` (`android_res_cancel` on drop).

## Public entry points

- **Memory & residency**: `map_anonymous`, `map_inaccessible`, `map_memfd`, `map_file`, `map_file_read_only`, `map_file_over`, `unmap`, `discard`, `remove`, `advise`, `populate`, `memfd`, `punch_hole`, `memfd_touched_pages`, `memfd_has_data`, `zero_memfd_data_pages`, `memfd_resident_pages`, `cachestat`, `resident_pages`, `page_residency`, `touched_pages`, `swapped_pages`, `private_pages`, `has_private_pages`, `pagemap_readable`, `page_size`.
- **Files, storage & limits**: `open_dir`, `open_at`, `read`, `write`, `pread`, `pwrite`, `fallocate`, `lseek`, `copy_file`, `fsync`, `SYNC_FILE_RANGE_WRITE`, `sync_file_range`, `syncfs`, `fadvise`, `msync`, `flock`, `fstat`, `stat_at`, `TIME_NOW`, `set_times_at`, `set_times_fd`, `chmod_at`, `unlink_at`, `ioctl`, `dup`, `dup_owned`, `pipe_nonblock`, `eventfd_nonblock`, `statvfs`, `raise_fd_limit`, `fd_limit`, `fill_random`.
- **Stats, CPUs, threads, clocks & CLI**: `memory_usage`, `memory_usage_pss`, `host_swap_bytes`, `memory_info`, `ram_and_swap`, `host_vmstat`, `host_swaps`, `host_meminfo`, `host_cpus`, `cpu_sysfs`, `cpu_sysfs_readable`, `gettid`, `set_thread_name`, `thread_cpu_clock`, `thread_system_ns_self`, `thread_system_ns`, `thread_ctxt_switches_self`, `thread_ctxt_switches`, `thread_activity`, `set_thread_affinity`, `set_thread_nice`, `set_thread_ioprio`, `thread_ioprio`, `CLOCK_BOOTTIME`, `clock_gettime`, `clock_getres`, `ClockWatch::{new, fd, take}`, `timezone`, `host_vdso`, `TIMEX_SIZE`, `adjtimex_query`, `isatty`, `RawMode::enter`, `sigwinch_notifier`, `stop_notifier`, `drain`.
- **Waiting & networking**: `Event::{new, signal, is_signaled, clear, wait, poll_with, fd}`, `Edges::{new, take, fd}`, `Watch::{new, add, remove, fd}`, `HostEpoll::{new, add, modify, remove, wait_now, fd}`, `poll`, `socket`, `bind`, `connect`, `listen`, `accept`, `sockname`, `setsockopt`, `getsockopt`, `TCP_AO_NKEYS`, `TCP_AO_GET_KEYS`, `get_ao_keys`, `get_filter`, `sendmsg`, `sendmsg_iov`, `recvmsg`, `recvmsg_opt`, `recvmsg_iov`, `shutdown`, `close`, `interfaces`, `tx_queue_len`, `routes`, `source_for`, `sockaddr`, `DNS_MAX_INFLIGHT` (128), `submit_dns`, `preload_android_resolver` (Android only), `dns_query` (non-Android only).

## Data flow / lifecycle

### Memory mappings, `memfd`, and residency accounting

- `map_anonymous` / `map_inaccessible` map `MAP_PRIVATE | MAP_ANONYMOUS` (`MAP_NORESERVE` when `!reserve`); `map_file` / `map_file_read_only` align offsets down to `page_size()` (`sysconf(_SC_PAGESIZE)` on every call) and adjust `ptr` by `delta`; `map_file_over` atomically replaces via `MAP_SHARED | MAP_FIXED`.
- `memfd` requests `MFD_CLOEXEC | MFD_NOEXEC_SEAL` (`0x0008`), falling back to `MFD_CLOEXEC` only on `EINVAL` (pre-6.3 kernels); `map_memfd` runs `ftruncate` + `PROT_READ | PROT_WRITE | MAP_SHARED` `mmap`; `punch_hole` runs `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` with `EINTR` retry.
- `memfd_touched_pages`, `memfd_has_data`, and `zero_memfd_data_pages` iterate shmem `i_pages` via `lseek(SEEK_DATA/SEEK_HOLE)` (`ENXIO` end-of-data) so zRAM-swapped shmem pages are not missed (unlike `mincore`-based `memfd_resident_pages`), falling back to conservative `None` / `true` / `write_bytes` tail zeroing on unexpected errors or non-monotonic offsets.
- `resident_pages` (4096-page stack / 64K-page heap chunks) and `swapped_pages` (512-page stack / 64K-page heap chunks) query `mincore` and cached `/proc/self/pagemap` (`OnceLock`), broadcasting host-page flags across 4 KiB guest pages; `cachestat` scans 256 MiB file windows via `map_file` + `resident_pages`; `memory_usage` and `host_swap_bytes` share a `OnceLock` `/proc/self/status` fd (4 KiB stack read at offset 0); `memory_usage_pss` reads a `OnceLock` `/proc/self/smaps_rollup` fd for `Pss_Anon` + `Pss_Shmem` and `SwapPss` / `Swap`. `host_meminfo` parses `/proc/meminfo` with `libc::sysinfo` fallback; `memory_info` and `ram_and_swap` call `libc::sysinfo`.

### Descriptors, host telemetry, waiting, and networking

- `open_dir` opens `O_PATH | O_DIRECTORY | O_CLOEXEC` (`OwnedFd`); `open_at` forces `O_CLOEXEC`; transfer/blocking wrappers (`read`, `write`, `pread`, `pwrite`, `fallocate`, `copy_file` via `lseek` + `sendfile`, `flock`) retry `EINTR` (note `lseek` does not). `fill_random` uses `libc::getrandom` without consuming an fd; `statvfs` prefers non-zero `f_frsize`.
- `host_cpus` snapshots `sched_getaffinity` capped by `available_parallelism().min(64)` in `OnceLock`; `thread_activity` inspects `/proc/self/task/<tid>/{comm,syscall,stat}`; `adjtimex_query` calls `SYS_adjtimex` on Linux and returns synthesized `(TIME_ERROR, timex)` with `status = STA_UNSYNC` on Android (`SIGSYS` workaround).
- `Event` coordinates `SIGNALED`/`FUTEX_WAIT`/`FD_WAIT`/`FD_PINNED`/`FD_DIRTY` via `SeqCst` (with `Acquire`/`AcqRel` reads and clears): `wait` parks in `SYS_futex(FUTEX_WAIT_PRIVATE)` (single-waiter wake `FUTEX_WAKE_PRIVATE` count `1`), `poll_with` checks `EVENT_SIGNALED` fast-path or runs `ppoll` (9-slot stack fast path), and `fd()` pins permanent `eventfd` mirroring. `sigwinch_notifier` / `stop_notifier` document single-call usage and unconditionally store `WINCH_FD` / `STOP_FD` atomics (resetting to `-1` on `sigaction` failure), installing `SA_RESTART` signal handlers that save/restore `errno` via `__errno` (Android) / `__errno_location` (Linux) around a 1-byte pipe write.
- `socket`/`accept` force `SOCK_NONBLOCK | SOCK_CLOEXEC`; `sendmsg*` add `MSG_NOSIGNAL`; `recvmsg_opt` skips sockaddr/control setup when unused. On Android, `submit_dns` uses a single lazy `"dns-stub"` thread (`sync_channel(128)`, `Event::poll_with` over `QueryFd`s with 30 s deadlines, canceling via `android_res_cancel` on drop); on Linux, it spawns a `"dns-stub"` thread per query (`dns_query`, UDP with truncated-TC fallback to TCP over `<= 3` `/etc/resolv.conf` servers, 3 s deadline each).

## Dependencies (inbound / outbound)

### Inbound

- `core/kernel`: primary consumer across memory/hostmem (`mm.rs`, `direct_arena.rs`, `oom.rs`), VFS/store/files (`vfs/store.rs`, `syscall/*`), process/threads/clocks/signals/net (`task.rs`, `machine.rs`, `kernel.rs`, `watchdog.rs`, `pseudo.rs`, `net.rs`, `netconf.rs`, `netdev.rs`, `forward.rs`, `pipe.rs`, `dmabuf.rs`, `gpu.rs`, `audio.rs`, `terminal.rs`, `display.rs`).
- `core/wayland`: uses `map_*`/`unmap`, `fstat`/`pread`, `clock_gettime`, `poll`, `set_thread_name`, `gettid`, and terminal/keymap helpers.
- `hosts/cli`: uses `isatty`, `RawMode::enter`, `sigwinch_notifier`, `stop_notifier`, `preload_android_resolver`, plus memory/file/ioprio test helpers.

### Outbound

- `libc` crate (`mmap`, `madvise`, `mincore`, `memfd_create`, `fallocate`, `sendfile`, `epoll_*`, `ppoll`, `eventfd`, `timerfd_*`, `SYS_futex`, `SYS_sync_file_range`, `getrandom`, `getifaddrs`, `dlopen`/`dlsym`, sockets).
- Host `/proc` (`/proc/self/{status,smaps_rollup,pagemap,maps,task/*}`, `/proc/{meminfo,vmstat,swaps}`, `/proc/net/{route,ipv6_route}`), `/sys/devices/system/cpu/cpu<n>/*`, `/sys/class/net/<iface>/tx_queue_len`, `/etc/resolv.conf`, and Android `libandroid.so` (`android_res_{nsend,nresult,cancel}`).

## Invariants and gotchas

- **Android vs. Linux differences**: `copy_file` uses `lseek` + `sendfile` because pre-Android 14 seccomp raises `SIGSYS` on `copy_file_range`; `sync_file_range` calls `SYS_sync_file_range` with local `SYNC_FILE_RANGE_WRITE = 2`; `memfd` defines `MFD_NOEXEC_SEAL = 0x0008` locally; `RUSAGE_THREAD = 1` is defined locally; `flock` wraps `libc::flock` (`File::lock` missing on Android); SELinux/seccomp failures on `/proc`/`/sys`/`timerfd` fall back to `None`/`false` or `sysinfo`/`stat`, and `adjtimex_query` synthesizes unsynced state on Android; `interfaces()` hardcodes MTU (`65536` loopback / `1500` others).
- **No `OpenDir`, `xattr`, `loadavg`, `va_bits`, or `tgkill`**: `open_dir` returns `OwnedFd`; guest xattrs live in `kernel/store`/`kernel/xattr`; guest `loadavg` / `sysinfo` live in `core/kernel`; `va_bits` is only in `mm.rs` tests; `SYS_tgkill` is called directly in `core/kernel/src/native.rs`.
- **`memfd_*` offset mutation & `map_memfd` partial failure**: `memfd_touched_pages`, `memfd_has_data`, and `zero_memfd_data_pages` mutate `fd`'s current file offset (safe only for offset-explicit `mmap`/`ftruncate`/`fallocate` `memfd`s); `map_memfd` calls `ftruncate` before `mmap`, leaving `fd` resized if `mmap` fails.
- **4096-byte procfs cap & 16 KiB host pages**: `status_file()` / `smaps_rollup_file()` read 4096 B at offset `0` (`host_swap_bytes` returns `None` if `VmSwap:` falls past 4096 B); `resident_pages` / `swapped_pages` / `touched_pages` / `private_pages` / `memfd_resident_pages` broadcast host-page bits to all constituent 4 KiB guest pages; `host_cpus` snapshots once at first call (`<= 64`).
- **Single-waiter futex & signal notifiers**: `Event::signal` wakes at most one `Event::wait` waiter (`FUTEX_WAKE_PRIVATE`, count `1`); `Event::fd()` permanently sets `EVENT_FD_PINNED`; `sigwinch_notifier` / `stop_notifier` document single-call usage and unconditionally store `WINCH_FD` / `STOP_FD` and overwrite process-wide `sigaction` (repeated calls leak the prior pipe).
- **`lseek` vs. `lseek_raw`**: public `lseek` does not retry `EINTR`, whereas internal `lseek_raw` (used by `memfd_*`) does.

## Open questions

- Should `host_cpus` prefer big cores when a cgroup CPU quota is smaller than the process affinity set?
- Whether `lseek` omitting `EINTR` retry (while internal `lseek_raw` retries `EINTR`) is intentional or an oversight.

## To verify

- Android device runtime behavior for SELinux visibility of `/proc/vmstat`, `/proc/swaps`, `/proc/meminfo`, `/proc/self/{pagemap,smaps_rollup,task/<tid>/syscall}`, `/sys/devices/system/cpu/*`, and seccomp handling of `sync_file_range`, `ioprio_set`, `fallocate`, and `timerfd_create`.
- Whether any `core/kernel` caller concurrently parks multiple threads in `Event::wait` on the same `Event` instance (given count-1 futex wake).

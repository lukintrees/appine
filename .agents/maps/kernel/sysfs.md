# kernel/sysfs Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/sysfs.md` for the paired decision history.
>
> Verified: 2026-12-29 (Phase 1 research across sysfs tree/devices, CPUs, and net/block views; Phase 2 verification 5 confirmed, 4 partial patched, 1 confirmed bug recorded)

## Responsibilities

Synthetic Linux `/sys` (`Fs::Sys`) tree and kernfs-style read-only attribute generation inside `core/kernel/src/pseudo.rs`:

- **Boot and per-netns sysfs mounting**: mounts `SYS_MOUNT` (`Fs::Sys`) at `/sys` (`dev = 0x16`) and `CGROUP_MOUNT` (`Fs::Cgroup`) on `CGROUP_POINT` (`/sys/fs/cgroup/`), and allocates per-`NetNs` sysfs device numbers via `Vfs::sys_dev`.
- **Static and conditional platform/device trees**: exposes `/sys/block/sda/*`, `/sys/class/net/`, `/sys/dev/block/`, `/sys/devices/system/cpu/`, `/sys/fs/cgroup/`, `/sys/kernel/sched_ext/*`, `/sys/module/overlay/parameters/*`, plus conditional `/sys/bus/platform/`, `/sys/dev/char/226:128/` (`SYS_GPU`), and `/sys/class/sound/*` + `/sys/dev/char/116:*` (`SYS_AUDIO`).
- **Dynamic CPU hierarchy**: exposes `/sys/devices/system/cpu/{online,possible,present,offline}` and `cpu0..N`, synthesizing `online`, `regs/identification/{midr_el1,revidr_el1}`, and uniform no-SMT single-package `topology/*`, while lazily probing and remapping host `cache/` and `cpufreq/` attributes via `appine_hal`.
- **Dynamic network and block/loop views**: enumerates per-mount-netns interfaces and bridge/port trees (`/sys/class/net/*`, `<bridge>/brif/<port>`), dynamic loop devices (`/sys/block/loop<n>/*`), and `/sys/dev/block/<major>:<minor>` symlinks.
- **Read-only kernfs I/O and missing-path tracking**: handles `stat`, `open_unwritable`, `refresh_pseudo`/`gone`, `ProcEvent::kernfs` poll readiness, non-`/sys` xattr `ENODATA` responses, and `Stub::Missing` recording with dynamic-directory exclusions.

## Key types

- `PseudoNode` sysfs variants (`core/kernel/src/pseudo.rs`) — `SysRoot`, `Sys(&'static [u8])`, `SysCpu(u32, &'static [u8])`, `SysNet(u32, &'static [u8])`, `SysBrif(u32, u32)`, `SysBlock(u32, &'static [u8])`, `SysDevBlock(u32, u32)`.
- `CGROUP_POINT` — `PseudoNode::Sys(b"fs/cgroup/")` mount point for `Fs::Cgroup`.
- Path tables — `SYS_STATIC` (53 paths), `SYS_PLATFORM` (3 paths), `SYS_GPU` (6 paths), `SYS_AUDIO` (29 paths), `CPU_FILES` (19 paths), `HOST_CPU_FILES` (68 lexicographically sorted `cache/` + `cpufreq/` paths), `NET_FILES` (36), `BRIDGE_FILES` (10), `PORT_FILES` (4), `BLOCK_FILES` (23).
- `HOST_CPU_PRESENT` (`OnceLock<Box<[[AtomicU8; 68]]>>`) — Process-wide tri-state cache (`UNKNOWN = 0`, `ABSENT = 1`, `PRESENT = 2`) per `(guest_cpu, HOST_CPU_FILES index)`.
- `Fs::Sys` / `SYS_MOUNT` (`MountId = 4`, `SYSFS_MAGIC`) & `Mounts::sys_ns` (`core/kernel/src/vfs/mod.rs`).

## Public entry points

- Mount and lifecycle hooks: `Vfs::open_with_devices` / `Mounts::boot`, `Vfs::{sys_dev, sys_net_ns, collect}`, `pseudo::CGROUP_POINT`, `pseudo::gone`.
- Shared `Pseudo` / `View` and VFS dispatchers (`core/kernel/src/pseudo.rs`): `View::{parent, name, lookup, missing_path, kind, readlink, sys_net_ns}`, `pseudo::{stat, fs_of, readdir, node_ino, ino_of, writable, unwritable_error, open_unwritable, pollable, poll_event, has_iter, content}`.
- Shared CPU topology helpers consumed by procfs/sched/cgroup/kernel: `pseudo::{cpus, cpu_list_of, cpu_mask_of}`.
- HAL / engine / device inputs: `appine_hal::{host_cpus, cpu_sysfs, cpu_sysfs_readable}`, `appine_hal::net::{interfaces, tx_queue_len}`, `appine_engine::guest_midr`, `Loops::{numbers, sysfs_exists, sysfs_read}`, `netdev::{interfaces, views, base, interface_index_by_name, has_interface, interface_name_by_index}`, `Traffic::get`.

## Data flow / lifecycle

### Boot and per-netns mounts

- `Vfs::open_with_devices` mounts `SYS_MOUNT` (`Fs::Sys`, `dev = 0x16`) on `/sys` and `CGROUP_MOUNT` (`Fs::Cgroup`) on `Node::Pseudo(SYS_MOUNT, CGROUP_POINT)` when `/sys` exists in the root store.
- Subsequent `mount("sysfs")` / `fsopen("sysfs")` require `CAP_SYS_ADMIN` over both the mount namespace owner (`mnt_ns.owner`) and `cx.ns().net.owner`, exempt `CGROUP_POINT` in `visible_locks`, return `EBUSY` when mounting onto the root of an existing `Fs::Sys` mount in that `NetNs` (while `mount(2)` onto a different directory reuses the same instance, and `fsconfig(CMD_CREATE_EXCL)` returns `EBUSY` whenever that `NetNs` already has an instance), and obtain a per-`NetNs` `dev` from `Vfs::sys_dev` (`0x16` for `INIT_NET_NS`, pruned on `Vfs::collect`).

### Static and conditional trees

- `View::lookup` and `readdir` search active tables (`SYS_STATIC`, plus `SYS_PLATFORM` when `k.gpu.is_some() || k.audio.is_some()`, `SYS_GPU` when `k.gpu.is_some()`, `SYS_AUDIO` when `k.audio.is_some()`) via linear scan (`tree_lookup`/`tree_children`).
- `SYS_GPU` adds `/sys/dev/char/226:128/device/{drm/renderD128/,subsystem -> /sys/bus/platform,uevent}`.
- `SYS_AUDIO` adds `/sys/class/sound/{card0,controlC0,pcmC0D0c,pcmC0D0p,timer}/*` (with `card0/device/` as a directory containing `subsystem -> /sys/bus/platform` and `uevent` `OF_FULLNAME=/appine-audio`; `*/subsystem -> /sys/class/sound`) and relative symlinks `/sys/dev/char/116:{0,16,24,33} -> ../../class/sound/{controlC0,pcmC0D0p,pcmC0D0c,timer}`.
- Absent Linux trees include `/sys/firmware`, `/sys/power`, `/sys/hypervisor`, `/sys/devices/virtual`, `/sys/devices/platform`, NUMA nodes, `/sys/class/{block,tty,misc,drm}`, `/sys/fs/*` outside `cgroup/`, and CPU `kernel_max`, `isolated`, `nohz_full`, `smt/`, `cpuidle/`, `vulnerabilities/`, `power/`, `thermal*/`.

### CPU hierarchy (`devices/system/cpu/`)

- `Kernel::new` eagerly warms `appine_hal::host_cpus()` (a `OnceLock` snapshot of `sched_getaffinity` capped at `available_parallelism().min(64)`, falling back to `(0..n)` on syscall error or empty mask) before guest threads alter host CPU affinity. `cpus()` drives `/sys/devices/system/cpu/{online,possible,present}`, `/proc/cpuinfo`, `/proc/stat`, `/proc/<pid>/status`, `sched_getaffinity`, `cgroup::online_cpus()`, `pid_max_min()`, and `max_spinners()`.
- `cpu<n>` lookup uses `parse_num` (rejects leading zeros such as `cpu00`, empty strings, `> 10` digits, and `> i32::MAX`) and requires `n < cpus()`. `offline` emits `"\n"`.
- Under `cpu<n>/`: `CPU_FILES` synthesizes `online` (`"1\n"`), uniform single-package no-SMT `topology/*`, `revidr_el1` (`0x0`), and `regs/identification/midr_el1` (`appine_engine::guest_midr()`, `0x000f0000`, which stays synthetic even when `Tier::Native` tasks see `native::host_hwcap{,2}` in `/proc/cpuinfo` `Features`).
- `HOST_CPU_FILES` (68 paths under `cache/index{0..3}/*` and `cpufreq/*`) are probed once per `(guest_cpu, idx)` via `appine_hal::cpu_sysfs_readable` and cached for process lifetime in `HOST_CPU_PRESENT` (`binary_search`). Reads delegate to `host_cpu_file` -> `appine_hal::cpu_sysfs` (`ENOENT` if a previously present file later fails), remapping `shared_cpu_list` (`parse_cpu_list` caps `a-b` ranges at `a + 4096`), `shared_cpu_map`, `affected_cpus`, and `related_cpus` to guest CPU indices `0..cpus()`.

### Network interfaces and block devices

- `/sys/class/net/*` (`SysNet`, `SysBrif`) resolves the mount's `NetNs` via `View::sys_net_ns(mnt)`. `net_file` queries `netdev::views(ns)` (virtual `Veth`/`Bridge`/`Dummy`, where `devs(ns)` calls `d.prune()` to drop veths with `d.paired && d.peer.strong_count() == 0`) before `netdev::base(ns)` (`netdev::host_interfaces()` 100 ms TTL cache over `appine_hal::net::interfaces()` in `init_ns`—which synthesizes `mtu` as `65536` loopback / `1500` otherwise—or per-ns `netns::lo_interface(ns)` in non-initial netns), while `lookup`/`readdir` consult both sets via `interface_index_by_name`/`interfaces`. Only non-virtual interfaces in `init_ns` query `k.traffic` and `appine_hal::net::tx_queue_len` (`1000` fallback); virtual interfaces use `v.txqlen` and zero traffic, and non-init base `lo` reports `1000` `tx_queue_len` and zero traffic. `<bridge>/brif/<port>` symlinks to `../../<port>/brport`.
- `/sys/block/` merges static `sda/` (`sda1/size` from `Store::fs_stats`, `sda/size` adding `ROOT_PART_START = 2048`) with dynamic `loop<n>/` (`Loops::{numbers, sysfs_exists, sysfs_read}`); `/sys/dev/block/` links `7:<n> -> ../../block/loop<n>` (re-checking `sysfs_exists` on `readlink`) and `8:0`/`8:1 -> ../../block/sda{/sda1}`.

### Kernfs I/O, polling, and missing-path recording

- All sysfs nodes are owned `(0, 0)` with modes `0755` (dirs), `0777` (symlinks), and `0444` (files, `size = 4096`, `blocks = Some(0)`, `ino = 1` for `SysRoot` else `ino_of | 1`).
- `open_pseudo` adds `MAY_WRITE` for `O_TRUNC` before `cred.permission(&st, mask)`, rejecting non-root callers (`EACCES`) while letting root/`CAP_DAC_OVERRIDE` check `vfs.readonly` (`EROFS`) and reach `open_unwritable` (`EACCES` on `O_WRONLY`/`O_RDWR`, `Ok` on `O_RDONLY | O_TRUNC`).
- Regular-file opens of `Sys(_)`, `SysCpu(..)`, `SysNet(..)`, and `SysBlock(..)` (not `SysRoot`, `SysBrif`, `SysDevBlock`, or directories, which open as `FileKind::Directory` before `poll_event`) eagerly snapshot `pseudo::content()` at `open()` and attach `ProcEvent::kernfs(1)` (`POLLIN | POLLOUT | POLLRDNORM | POLLWRNORM | POLLERR | POLLPRI` until the first non-empty offset-0 read). `refresh_pseudo` reuses the snapshot on that first offset-0 read unless `pseudo::gone` returns `true` (covers non-directory `SysBlock`, NOT `SysNet`), then re-runs `content()` on subsequent offset-0 reads (`lseek(0)`/`pread(0)`). Directory fds cache `readdir` until `lseek(0)`.
- `getxattr` on `Fs::Sys` rejects `system.*` (`EOPNOTSUPP`), checks `permission`, and uses `pseudo_has_xattr` to return `ENODATA`, while `listxattr` returns empty for all `Node::Pseudo` nodes directly without calling `pseudo_has_xattr`; `truncate` returns `Ok(0)` only for root on regular files; `missing_path` suppresses dynamic parent directories (`class/net/`, `block/`, `dev/block/`, `brif/`, and `cpu<digits>` directly under `devices/system/cpu/`).

## Dependencies (inbound / outbound)

### Inbound

- `kernel/procfs` — shared `Pseudo`/`View` infrastructure, `ProcEvent::kernfs`, `cpus`/`cpu_list_of`/`cpu_mask_of` for `/proc/{cpuinfo,stat,<pid>/status}`.
- `kernel/vfs`, `kernel/mount`, `kernel/files`, `kernel/fileio` — `Fs::Sys`, `Vfs::{open_with_devices, sys_dev, sys_net_ns, collect}`, `CGROUP_POINT`, `open_pseudo`, `refresh_pseudo`/`pseudo::gone`, `getdents64`, `node_stat`, `dev_ino`, `fs_magic`, `truncate`, `store_dir`, `rename_synthetic`, `Attrs::of`.
- `kernel/xattr`, `kernel/poll`, `kernel/process`, `kernel/cgroup` — `pseudo_has_xattr`, `ProcEvent::kernfs`, `sched::online_cpus`, `cgroup::online_cpus`, `pid_max_min`, `max_spinners`, `Kernel::new` `host_cpus()` pre-warm.

### Outbound

- `hal` — `appine_hal::{host_cpus, cpu_sysfs, cpu_sysfs_readable}`, `appine_hal::net::{interfaces, tx_queue_len}`.
- `engine` — `appine_engine::guest_midr` (and `kernel/native` for `/proc/cpuinfo` Tier 3 native `Features` divergence).
- `kernel/netns`, `kernel/net`, `kernel/loop`, `kernel/store`, `kernel/signal` (`stub::record` `Stub::Missing`), `kernel/process` (`Kernel::{gpu, audio, loops, traffic}`).

## Invariants and gotchas

- **Table disjointness and ordering**: `SYS_STATIC`, `SYS_PLATFORM`, `SYS_GPU`, and `SYS_AUDIO` must remain pairwise disjoint (`View::lookup`/`readdir` scan linearly without deduplication); `HOST_CPU_FILES` must stay strictly lexicographically sorted (`HOST_CPU_PRESENT` indexes via `binary_search`).
- **`HOST_CPU_PRESENT` & `host_cpus()` lifetime**: Both cache for the host process lifetime (`host_cpus()` clamped `1..=64` matching 64-bit affinity bitmasks); if a cached-`PRESENT` host CPU file later vanishes, the entry stays visible in `lookup`/`readdir` while `host_cpu_file` returns `ENOENT`. Non-guest host CPUs are stripped from translated lists/maps; `parse_cpu_list` caps `a-b` ranges at `a + 4096`.
- **`SysNet` eager open vs `pseudo::gone` omission**: Because `open_pseudo` runs `content()` eagerly and `pseudo::gone` omits `SysNet`, `carrier` on `!IFF_UP` fails at `open()` (`EINVAL`), whereas an open fd on a later-removed interface returns its open-time snapshot on the first offset-0 read before returning `ENODEV` on subsequent offset-0 reads. `appine_hal::net::interfaces()` synthesizes MTU (`65536` lo / `1500` others) with a 100 ms `HOST_INTERFACES` cache.
- **`dev_ino` vs `node_stat` `st_dev` & missing `/dev/sda*`**: `node_stat` returns the per-netns `vfs.dev_of(node)` (`Vfs::sys_dev`), whereas `syscall::fs::dev_ino` returns `Fs::Sys.dev()` (`0x16`). `/sys/block/sda/*` and `/sys/dev/block/8:{0,1}` have no backing `/dev/sda` or `/dev/sda1` nodes in `/dev`.
- **Dynamic vs static `missing_path` & `SysDevBlock`**: `missing_path` skips `cpu<digits>` directly under `devices/system/cpu/` while still recording missing probes *inside* `cpu<n>/` (such as `thermal_throttle`); `SysDevBlock` reports `S_IFLNK` unconditionally in `stat` and re-checks loop existence only on `readlink`.
- **Native vs synthetic CPU ID consistency**: Under `Tier::Native`, `/proc/cpuinfo` `Features` exposes host hardware capabilities while `/proc/cpuinfo` CPU ID fields and sysfs `regs/identification/midr_el1` still emit synthetic `guest_midr()` (`0x000f0000`).

## Confirmed bugs / technical debt

- Because `open_pseudo` eagerly runs `pseudo::content()` at `open()` and `pseudo::gone` covers non-directory `SysBlock` nodes while omitting `SysNet`, `open("/sys/class/net/<iface>/carrier")` on a `!IFF_UP` interface fails at `open()` (`EINVAL`) rather than on `read()`, and an already-open fd on a removed network interface returns its open-time snapshot on its first non-empty offset-0 read before returning `ENODEV` on subsequent offset-0 reads.

## Open questions

- Should `regs/identification/midr_el1` (and `/proc/cpuinfo` CPU identification fields) remain synthetic `guest_midr()` (`0x000f0000`) for `Tier::Native` tasks to keep big.LITTLE SoCs uniform?
- Should `open("/sys/class/net/<iface>/carrier")` on `!IFF_UP` and `pseudo::gone` for removed `SysNet` fds stay eager/open-snapshot or switch to Linux kernfs deferred `read()`/`ENODEV`?

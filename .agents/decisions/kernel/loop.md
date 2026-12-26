# Loop devices (kernel/loop) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/loop"`
>
> Last distilled: 2026-12-27 (HEAD = 4841bd58)
>
> Loop-device decisions made before kernel/loop was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D21.

## Active

### D1: kernel/loop is split out of kernel/vfs
- **What**: kernel/loop owns `syscall/loopdev.rs`: `/dev/loop-control` and `/dev/loop<N>`, openers and exclusive claims, binding, status and capacity requests, I/O at the device offset, block ioctls and the `/sys/block/loop<N>` values, independently source-verified in `.agents/maps/kernel/loop.md` (`f4140be4`), and the store and procfs maps point here for backing files and sysfs.
- **Why**: Loop devices are one file with their own device numbers, ioctls and sysfs values, and the vfs map could no longer be read in one Read.
- **Tradeoffs**: The device-node dispatch that reaches loop devices stays in kernel/vfs.
- **Watch out**: Low risk beyond the small map going stale (the `2026-12-16` full refresh in `f4140be4` replaced the `2026-11-11` split-only baseline).
- **Source**: cc160c1, f4140be4

### D2: Loop backing files retain their mounts

- **What**: Include accessible loop backing descriptions in the mount holder scan.
- **Why**: A mount can remain busy with no installed backing fd.
- **Tradeoffs**: A borrowed loop table can defer collection.
- **Watch out**: Inspect the backing description's mount.
- **Source**: 4e279fa9

### D3: Loop clear advances the disk sequence for explicit and automatic detach

- **What**: Share the disk sequence counter with each loop instance and return conventional non-zoned answers to block ioctls.
- **Why**: Userspace observes media changes after either clear path.
- **Tradeoffs**: Zoned operations remain unsupported.
- **Watch out**: After `LOOP_CLR_FD`, the sequence advances only when the last opener releases the device.
- **Source**: e6495409, ef32d35f

### D4: A single-opener clear puts the loop device into rundown

- **What**: `LOOP_CLR_FD` sets autoclear and, if the caller is the sole opener, starts rundown with capacity and disk sequence intact until final release.
- **Why**: Linux 6.12 lets the last opener close the device before detaching its backing file.
- **Tradeoffs**: Keeping the descriptor open pins the backing file and makes rebinding or removing the device fail with `EBUSY`.
- **Watch out**: During rundown, new opens and loop status, clear or resize requests return `ENXIO`, while reads, writes and `BLKZEROOUT` return `EIO`.
- **Source**: ef32d35f

### D5: `Loops::sysfs_read` returns `Result<String, Errno>` to separate `EISDIR` from `ENOENT`

- **What**: Return `Err(Errno::EISDIR)` for empty or trailing-`/` directory paths and `Err(Errno::ENOENT)` for missing or unbound loop devices and attributes from `Loops::sysfs_read`.
- **Why**: Returning `Option<String>` previously conflated `/sys/block/loop<n>` directories with removed or unbound attributes so `pseudo::content` could not distinguish `EISDIR` from `ENOENT`.
- **Tradeoffs**: Couples `Loops::sysfs_read` directly to kernel `Errno` values rather than `Option`.
- **Watch out**: None known; `pseudo::content` is the sole caller.
- **Source**: efe5bddb

### D6: `loopdev::add_node` invalidates `OverlayStatCache` when dynamically creating `/dev/loop<N>`

- **What**: Call `cx.shared.invalidate_ovl_stat()` inside `loopdev::add_node` when `vfs.store().mknod` succeeds in creating `/dev/loop<N>` on `DEV_MOUNT`.
- **Why**: `openat(O_RDONLY)` is whitelisted by `is_non_fs_mutating_syscall`, yet opening an unused loop minor `(7, N)` dynamically materialized a new device node via `mknod` without invalidating `OverlayStatCache`.
- **Tradeoffs**: Incurs zero hot-path cost on normal `openat(O_RDONLY)` and invalidates only when a brand-new loop device node is created.
- **Watch out**: Any future `O_RDONLY`-whitelisted open path that mutates store or `DEV_MOUNT` entries must similarly invalidate `OverlayStatCache`.
- **Source**: 254f0694

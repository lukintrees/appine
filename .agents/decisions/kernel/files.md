# Open files (kernel/files) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/files"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on open files made before kernel/files was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D5, D11, D17, D22, D24, D26, D27, D29, D33, D34, D41, D44, D45, the owner half of D25, the `open_pseudo` half of D19 and the file I/O halves of D36 and D37; the pre-split fd reservation decision is D55.

## Constraint index (compressed active decisions)

> Full text of D2–D19: `git show 7d5944a3fc6525b64094b83529fe0a48b340a51e:.agents/decisions/kernel/files.md`

- **D2** — `StoreOpen` routes magic-link reopens through normal mount, open, and `IN_OPEN` checks (keeping reopened memfds as writers and truncating deleted/memfd fd links via the open handle), path descriptions pin mqueue/FUSE/PTY/FIFO/deleted regular targets across stat and reopen, and `ETXTBSY` counts writable opens held by FUSE mappings (01bfd882; 20137e4c; d053be24; 39e55b4b, d10f2973, f495f2cc, 515ecd7f, 11816722, 30e5002e, f985c1f8, b421eac0)
- **D3** — Regular-file writes take `pos_busy` before checks and apply `RLIMIT_FSIZE` once per call, rollbacks stay bounded by actual movement, `copy_data` returns partial progress, `ftruncate` waits without holding a borrow, and `make_private` rehomes only held or CoW objects (known `lseek` race outside `pos_busy` remains) (01bfd882; 20137e4c; d053be24; 39e55b4b)
- **D4** — `sendfile` requires a seekable, splice-readable input and a splice-writable output unless the output is a pipe via `kernel/pipe`'s predicates, failing unsupported ends (including `/dev/full` with `EINVAL`) before reading and using the chunked fallback for FUSE inputs (01bfd882; 20137e4c; d053be24; 39e55b4b)
- **D5** — All fd replacement paths (including seccomp ADDFD) must close the replaced descriptor through `close_replaced` in the target table and tgid context so locks, mqueue notifications, FUSE flush ownership, and Unix references release properly (01bfd882; 20137e4c; d053be24; 39e55b4b)
- **D6** — `gpu.rs` and `syscall/gpu.rs` implement the virtio-gpu render ioctl subset with per-open context state, guest resource handles, and capability reporting on the open description, leaving PRIME and kernel syncobj ioctls unimplemented (87c7d9db)
- **D7** — `open_pseudo` pins a weak `Mm` on `FileKind::Proc::mm` for both `Entry::Mem` and `Entry::Pagemap` via `group_of_id` (returning EOF once released), and `close`, `close_range`, `dup3`, and `close_replaced` pass `&Rc<RefCell<ThreadGroup>>` to `mqueue_closed` (b51818cf)
- **D8** — `OpenFile::drop` releases `node.mnt()` when distinct from `self.mnt` and `ANY_MOUNT` when `self.tree` is set, and `open_path_with` sets `file.mnt` for `PseudoNode::Mq` opens so detached or anonymous mounts are collected on close (0e02d7cd)
- **D9** — `kept(flags)` preserves `O_ASYNC | O_DIRECT | O_NOATIME | O_DIRECTORY | O_NOFOLLOW` (and `O_PATH | O_DIRECTORY | O_NOFOLLOW` for `O_PATH`), `F_SETFL` registers fasync on `O_ASYNC`, `CLOSE_RANGE_UNSHARE` checks `nr_open` before cloning, and internal callers must mask specific `f.flags` bits instead of checking full equality (ab694aab)
- **D10** — `open_path_with` shares `resolve_create_parent` for `O_CREAT` parent resolution (coupling its error order to `mkdirat`/`mknodat`/`symlinkat`), and store opens on read-only superblocks check filesystem writability before DAC while read-only binds keep their distinct order (3a90a0ef, e6495409)
- **D11** — Seal queries check recorded memfd seals first and otherwise return `F_SEAL_SEAL` for ordinary regular tmpfs files, rejecting attempts to add valid seals with `EPERM` (48f1c17e, f6a8240a)
- **D12** — Store and tmpfs support `O_TMPFILE` with normal parent/owner/ACL checks, unlinked quota tracking, deleted proc-fd display names, and later linking only when created linkable, while overlay and FUSE return `EOPNOTSUPP` (68b70897, 65e10e36, ab417943)
- **D13** — Fd installation, duplication, and accept/`SCM_RIGHTS` reservations enforce the owning process limit and `nr_open`, preserve rounded allocated capacity across closes, and size copied tables from surviving slots (4309ef58, 576501d3, e6495409, 661d5f01)
- **D14** — Final exit descriptor processing walks the table in descriptor order via a borrowed iterator, cloning only handles retained across exit flushing while still giving duplicated descriptions per-descriptor close processing (865d24c1)
- **D15** — `open_by_handle_at` compares the mount's store root with the handle inode's tree root and rejects mismatched, stale, or unlinked targets with `ESTALE` (6fcaff37)
- **D16** — Nonwrite opens of a thread group's own proc `fd` and `fdinfo` directories use the shared live-group permission helper so nondumpable tasks keep access to their own descriptors while staying distinct from `ns` search (36005e07, 3ad68857)
- **D17** — `open_pseudo` gates ptrace-checked procfs opens on `pseudo::pid_exists_in` while permitting unreaped zombie-leader `Mem`/`Pagemap`/`Environ` opens (`mm = None`, EOF), and `EventFd::id` allocates lowest-free IDs from `Kernel::eventfd_ids` released safely via `Weak::upgrade` in `Drop` (b9497c7e)
- **D18** — Store/overlay and FUSE share `open_char_device` and `open_fifo`, `OpenFile::node()` maps `fuse::id_of(ino)` (requiring store inodes `< 2^62`), non-handle FUSE opens pin via `pin_fuse_path()`, and `open_fuse_snapshot`/`encode_fuse_snapshot_stat` serve deleted FUSE `/proc/<pid>/exe` (7b505898, 263e23bc)
- **D19** — Plain `openat(O_CREAT)` without `RESOLVE_*` resolves parents in one walk (falling back for non-`O_EXCL` symlinks), defers `display_path` until success (overrides must set `display_set = true`), and reads guest paths into a 256-byte stack-inline `PathBytes` buffer (99a9b186)

> Full text of D20–D36: `git show 3aa7faaa4f73c60b387ed94d875cd8b3057a4a7f:.agents/decisions/kernel/files.md`

- **D20** — `openat2` and non-`O_PATH` `openat` reject `O_CREAT|O_DIRECTORY` with `EINVAL` before copying the path (legacy `openat(O_PATH)` ignores creation flags), and tmpfs accepts `O_DIRECT` on named regular files and `O_TMPFILE` opens (9123f950)
- **D21** — `F_DUPFD_QUERY` compares open descriptions using the low 32 bits of the argument as the second fd, and `F_CREATED_QUERY` reads a shared `OpenFile` creation bit set by every named-file creation backend while leaving tmpfiles, memfds, and independent reopens clear (9123f950)
- **D22** — `fsopen` and `fspick` publish an `O_RDWR` mode-0600 `FileKind::FsContext` (`anon_inode:[fscontext]`, handled in all exhaustive `FileKind` matches) whose empty log returns `ENODATA`, writes return `EINVAL`, seeks return `ESPIPE`, and AIO has no iterator (fa4ebff0)
- **D23** — `name_to_handle_at` with `AT_HANDLE_MNT_ID_UNIQUE` (combinable with `AT_HANDLE_FID`) writes the 64-bit little-endian unique mount ID instead of the 4-byte legacy mount ID (fa4ebff0)
- **D24** — Leader pidfds follow the group to its current leader across worker exec (`leader_group`), non-leader pidfds require the original task at its recorded TID (`task`), PID-lifetime operations use `target_pid`, and ioctl dispatch clones the pidfd before releasing the file borrow (b184f51c)
- **D25** — Procfs (`PROCMAP_QUERY` with opener creds, `PAGEMAP_SCAN` with open-time weak `Mm`) and epoll ioctls clone their handles and release the `OpenFile` borrow before calling `pseudo.rs` or accessing guest memory (d72bdef7, 12dc46be, 3dbd72b8)
- **D26** — `memfd_create` enforces the caller's PID-namespace `vm.memfd_noexec` policy (deferring sysctl read generation): defaulting to `MFD_NOEXEC_SEAL` (mode 0666 with `F_SEAL_EXEC`) at scopes 1–2 and rejecting explicit `MFD_EXEC` with `EACCES` before copying the name at scope 2 (c3903020)
- **D27** — `open_by_handle_at` records a connected parent and name (arbitrary connected alias for hard links) via an indexed dentry lookup and passes them to open and `O_TRUNC` inotify delivery (0483e1a0)
- **D28** — `open_pseudo` dispatches via `SysctlKind` to match IPC sysctl ownership against namespace-root UID/GID and grant network sysctl owner access for `CAP_NET_ADMIN` in the pinned or active network namespace's owning user namespace (3dbd72b8)
- **D29** — Descriptor publication captures `OpenFile::f_cred` once (including reserved-slot fills via `record_opener`) and preserves it across `dup` and `pidfd_getfd` for `linkat(AT_EMPTY_PATH)` opener checks (44857822)
- **D30** — `FdTable::next_fd` maintains a guaranteed lower bound on the lowest free slot across all install, reserve, close, and copy transitions (clamping in `copy_slots`), and `OpenFile::store_dir` shares `StoreDirEntries` snapshots cleared alongside `entries` on `lseek(0)` (0dbe5b03)
- **D31** — Virtual ALSA control, PCM playback, and system timer devices (`116:{0,16,33}`) run in-process via `SharedRing`/`AudioCard` behind host-agnostic `AudioBackend`/`AudioStream` traits with all host calls off-BKL (capture added in D37) (becaa503)
- **D32** — ALSA boolean mixer controls (`Master Playback Switch` and future boolean controls) validate `(0..=1).contains(&v)` strictly and return `EINVAL` for out-of-range values (93db6c92)
- **D33** — `FileKind::HostOwned(OwnedFd)` owns host-bridged `SCM_RIGHTS` fds (closed on drop, duplicated via `appine_hal::dup_owned` on `/proc/self/fd` reopen, requiring non-blocking host pipes for off-BKL `POLLOUT` waits) and must be handled in all exhaustive `FileKind` matches (7ed6797e)
- **D34** — `FdTable::pipe_epoch` snapshots fast inet sockets (`FastInetFd` for fds `< 1024`, excluding `hup_after` pipes), and every path mutating `OpenFile::flags` (`O_NONBLOCK` or `O_ASYNC`) must call `OpenFile::sync_fast_flags()` (a956e6b7)
- **D35** — `memfd_create` allocates RAM-backed host memfds through `Store::create_memfd` while preserving `OpenFile::pseudo = true`, `Kernel::seals`, `/proc/self/fd` reopens, and `Opened` tracking so `evict_unlinked_tmpfs` reclaims ephemeral inodes and seals on final close and unmap (3a3fe189)
- **D36** — `openat` and `openat2` route through `install_opened_fd` to record read-only non-pseudo `FileKind::Regular` opens in `Task::last_ro_regular_fd` for glibc canonical library placement (best-effort; overwritten by any intervening read-only regular open) (06556564)

## Active (full detail)

### D1: kernel/files owns fd tables, open descriptions, opening and control

- **What**: kernel/files covers `gpu.rs`, `dmabuf.rs`, `syscall/gpu.rs`, `audio.rs`, `syscall/audio*`, `fd.rs` except eventfd/timerfd and fast-pipe slots, the Opening, closing, duplicating section of `syscall/fs.rs` (excluding `write_at`, `clone_range`, clone/dedupe ioctl arms, overlay, lock and pipe code) and shared helpers `executing` and `open_for_write`, after splitting data I/O, size changes, syncing and object sharing into `kernel/fileio` and refreshing `.agents/maps/kernel/files.md` in place (`f4140be4`, `00d2f8df`, repointing Venus host-side references to `android/gpu`).
- **Why**: `kernel/files.md` reached 79.9% of a single read before the `kernel/fileio` split and later accumulated 28.8% (`f4140be4`) and 75.6% (`00d2f8df`) drift across ALSA capture, dma-buf/PRIME/sync_file, and Mesa 26.2 render-node ioctl changes, while staying at 41.2% of budget without splitting GPU or audio out.
- **Tradeoffs**: Changes spanning `OpenFile` fields (`pos_busy`, `cow`, `retired`), `O_TRUNC`, or `FICLONE` ioctl dispatch read both `kernel/files` and `kernel/fileio`, pre-split decisions remain in `.agents/decisions/kernel/files.md` and `.agents/decisions/kernel/vfs.md`, and `fd.rs`, `gpu.rs`/`dmabuf.rs`, and `audio.rs` stay combined in one map while under half the single-read budget.
- **Watch out**: Open-file changes must stay aligned with `kernel/fileio` (`OpenFile` borrow-across-BKL-release rules, `O_TRUNC` unsharing/truncation hooks, clone ioctl dispatch), `kernel/vfs` (resolution, mount flags, tmpfs accounting), `kernel/cgroup` (device checks and observation), `kernel/procfs` (synthetic opens), and `android/gpu` (Venus host side), and continued GPU/dma-buf growth could eventually warrant splitting GPU/dma-buf out if the map approaches 80%.
- **Source**: ce193253; 20137e4c; cf029f9a; d053be24; 39e55b4b; 4fcd3e13; f4140be4; 00d2f8df

### D37: Virtual ALSA capture PCM `pcmC0D0c` shares card 0 and direction-parameterized ring and PCM paths

- **What**: Expose capture PCM `/dev/snd/pcmC0D0c` (16 substreams) on virtual card 0 alongside `pcmC0D0p`, sharing `hw_params`/`sw_params` and the control device while adding capture-specific `READI`/`read(2)`, `SYNC_PTR`, overrun/freewheel, drain, `POLLIN`, and mock-backend frame production.
- **Why**: Guest audio recorders, PulseAudio, and PipeWire need a virtual ALSA capture source on card 0 where only playback (`pcmC0D0p`) previously existed.
- **Tradeoffs**: `audio.rs` and `syscall/audio/pcm.rs` thread a `Direction` parameter through shared paths instead of splitting out a separate capture module.
- **Watch out**: Capture latency and overrun behavior depend on AAudio's device-specific input burst size, which has only been measured on a moto X70.
- **Source**: 8855e4d1

### D38: Each shareable Venus blob owns one `Arc<DmaBuf>` shared across PRIME exports, re-imports, and Wayland

- **What**: Create one `Arc<DmaBuf>` (carrying inode, host buffer, fence state, and name) per shareable blob at `RESOURCE_CREATE_BLOB`, open a new `ANON_DEV` file (`O_RDWR` with `DRM_RDWR`, else `O_RDONLY`) on each PRIME export, key `RenderFile::handles` by `DmaBuf` inode so re-imports return the same handle, and forward the same `Arc` in `HostFd::DmaBuf`.
- **Why**: Venus expects re-importing an exported dma-buf to return the same GEM handle and the compositor needs the same underlying host buffer regardless of which exported fd arrives.
- **Tradeoffs**: All open files of a buffer share one `DmaBuf` name and fence state, mirroring Linux's single dma-buf per GEM (unverified against Linux source).
- **Watch out**: Because each PRIME export creates a new open file description, guests comparing descriptions with `kcmp` see distinct files where Linux reuses one `struct file`.
- **Source**: f25b5362

### D39: `Renderer::dmabuf()` gates render-node dma-buf and PRIME ABI per open (default off)

- **What**: Expose `Renderer::dmabuf()` (defaulting to `false` and implemented by `AndroidRenderer` from `Service.dmabuf`), snapshot it once when opening each `RenderFile`, and keep PRIME ioctls at `ENOTTY`, blob flags other than `1` at `EINVAL`, and `DRM_CAP_PRIME` at `0` when off.
- **Why**: The render node must preserve its pre-dma-buf ABI whenever the host switch is disabled without requiring `hosts/cli` changes.
- **Tradeoffs**: The dma-buf switch is scoped per renderer (one per machine) rather than configurable per context.
- **Watch out**: Changing the dma-buf setting requires restarting the kernel and decoder before new opens observe it.
- **Source**: f25b5362

### D40: `SYNC_IOC_FILE_INFO` reports host-fd readiness on `GpuFence` when dma-buf is enabled, and fence-free exports return a signaled pipe

- **What**: When the dma-buf switch is on, handle `SYNC_IOC_FILE_INFO` on `GpuFence` by returning one `virtio_gpu` fence whose status reflects host-fd readability (`EINVAL` on nonzero flags or padding, `ENOTTY` when off), and have `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` return an already-signaled pipe when no fence is pending.
- **Why**: Mesa Venus validates every imported sync file—including those exported from dma-bufs—through libsync's `sync_valid_fd` (`SYNC_IOC_FILE_INFO`).
- **Tradeoffs**: Sync-file metadata is limited to a single fence entry with no timestamps.
- **Watch out**: The `SYNC_IOC_FILE_INFO` struct layout and errnos were written from memory rather than verified directly against Linux kernel source.
- **Source**: f25b5362

### D41: `gpu::ioctl` dispatches directly by `ioc_key(request)` with size-bounded `Arg` and pre-checks handle IDs before blob commands

- **What**: Match directly on `ioc_key(request)` (masking `_IOC_DIR` and `_IOC_SIZE`) in `gpu::ioctl` with a per-arm `Arg::new(arg, request, cmd)` that bounds struct reads and writes to the caller's size and direction, and check `file.next.get().checked_add(1)` for `ENOSPC` before reading or submitting an embedded blob command.
- **Why**: Mesa 26.2 Venus sends grown Linux 7.2 ioctl structs (such as 56-byte `RESOURCE_CREATE_BLOB`), while a separate `COMMANDS` lookup table risked drifting from the dispatch match and `create` previously submitted host commands before checking handle-ID availability.
- **Tradeoffs**: Each match arm must pass its canonical command constant to `Arg::new` and access structs only via `Arg::{get, put}`, and `create` checks handle availability both before submission and at `next_id` after re-acquiring the BKL.
- **Watch out**: New ioctl arms must pass the matching canonical constant to `Arg::new` so direction bits stay accurate, and caller bytes past the kernel's struct remain untouched rather than faulting like `drm_ioctl`.
- **Source**: f910029e, 61afa003

### D42: `RESOURCE_CREATE_BLOB` rounds blob sizes up to whole guest pages while leaving `GETPARAM` unchanged

- **What**: Round requested blob sizes up to whole 4096-byte guest pages in `create` (mirroring Linux's `virtio_gpu_vram_create`) and keep `VIRTGPU_GETPARAM` unchanged.
- **Why**: Mesa 26.2 Venus leaves blob-size page alignment to the kernel, so rejecting non-page-multiple sizes failed starting with the instance ring.
- **Tradeoffs**: The host allocates up to one extra guest page per unaligned blob request, matching Linux and pre-26.2 Venus behavior.
- **Watch out**: Rounding uses the 4096-byte guest page size, so hosts with larger page sizes still reject sizes that are not host-page multiples in `appine_gpu_allocate_export`.
- **Source**: 66d8bcfa

### D43: `RESOURCE_CREATE_BLOB` submits its embedded command on ring 0 before creating the blob

- **What**: When `RESOURCE_CREATE_BLOB` carries a command buffer, submit it to the Venus context on ring 0 without a fence or buffer list before creating the blob, matching Linux.
- **Why**: Mesa 26.2 Venus embeds the wait for a queued memory allocation inside `RESOURCE_CREATE_BLOB` instead of issuing a separate `EXECBUFFER`.
- **Tradeoffs**: Blob creation waits synchronously for the embedded host command to run before allocating the blob.
- **Watch out**: A failing embedded command aborts blob creation with the submit error rather than proceeding as Linux does, though Venus only sends allocation waits that fail on context loss.
- **Source**: 45c96c00

### D44: `AlsaPcmFile` rolls back `PAUSE`/`RESUME` state on backend failure and exposes directional `arrivals()`

- **What**: Transition `ring.state().state` with `compare_exchange` in `SNDRV_PCM_IOCTL_PAUSE` and `SNDRV_PCM_IOCTL_RESUME` (rolling back if off-BKL `s.pause(...)` errors) and replace scalar `wake_gen()` with direction-keyed `AlsaPcmFile::arrivals(&self) -> [u64; 2]`.
- **Why**: Failed host `AudioStream::pause` calls previously left PCM ring state mutated, and edge-triggered pollers needed separate read/write arrival counters for capture versus playback substreams.
- **Tradeoffs**: Trigger and status timestamps are now recorded after the unlocked host `s.pause` succeeds rather than before it.
- **Watch out**: Rollback uses `compare_exchange` so an intervening `DROP` or `DISCONNECTED` transition during the unlocked backend call is preserved rather than overwritten.
- **Source**: 4a106a98

### D45: `SharedRing` and `AlsaPcmFile` share clamped transfer and pause helpers with `Release` `hw_ptr` ordering

- **What**: Extract `SharedRing::{ring_spans, running_extra_delay, finish_hw_update, capture_samples}` (clamping transfers to `buffer_frames` and storing `hw_ptr` with `Release` before state transitions) and `AlsaPcmFile::{ring_for_direction, transition_pause}`, while keeping `pcm_write_loop` and `pcm_read_loop` separate.
- **Why**: Playback and capture paths duplicated ring-span, pause-rollback, and hardware-pointer logic while lacking a `buffer_frames` clamp on public transfer slices.
- **Tradeoffs**: Keeping `pcm_write_loop` and `pcm_read_loop` distinct trades minor loop symmetry for clearer direction-specific ALSA state-machine rules.
- **Watch out**: In `render_playback_inner`, `silence_threshold` zeroing must remain before `hw_ptr.store(..., Release)` so guest readers cannot race with zero-fill.
- **Source**: 8626c734

### D46: Shared `dmabuf` fence-lookup and `gpu::install_fd` helpers centralize fence priority and `EFAULT` rollback

- **What**: Factor out `dmabuf::poll_fence` (shared with `gpu::fence_info`), `DmaBuf::clone_pending(include_read)`, `gpu::install_fd`, `i32_at`, and `gpu_tests` sync/fd helpers while simplifying PRIME `import` and blob-flag checks.
- **Why**: Repeated fence-polling, fence-lookup, and fd-reservation writeback blocks across `dmabuf.rs` and `syscall/gpu.rs` duplicated `EFAULT` rollback and fence-pruning logic.
- **Tradeoffs**: Introduces small internal helper functions in `dmabuf.rs` and `syscall/gpu.rs` to maintain a single implementation of fd reservation rollback and fence pruning.
- **Watch out**: `DmaBuf::clone_pending` must keep write fences blocking both `POLLIN` and `POLLOUT` while read fences block only `POLLOUT` and `DMA_BUF_SYNC_WRITE`.
- **Source**: 9c63d02b

### D47: `VIRTGPU_MAP` and `VIRTGPU_RESOURCE_INFO` use separate ioctl arms with `BlobReq` and test-only `set_next_id` coverage

- **What**: Split `VIRTGPU_MAP` and `VIRTGPU_RESOURCE_INFO` into separate `gpu::ioctl` match arms, consolidate `RESOURCE_CREATE_BLOB` test builders into `BlobReq`, and add `#[cfg(test)] RenderFile::set_next_id` to test `ENOSPC` pre-submit handle exhaustion alongside `_IOR` and `EFAULT` copy-out cleanup.
- **Why**: The merged map/info arm had accumulated four `is_map` branches after `mappable` and per-arm `Arg::new` changes, `gpu_tests.rs` duplicated 48-byte blob struct packing, and the `ENOSPC` pre-submit guard lacked unit test coverage.
- **Tradeoffs**: Exposes a narrow `#[cfg(test)]`-only `RenderFile::set_next_id` setter to exercise `u32::MAX` handle exhaustion directly without opening private fields outside `gpu.rs`.
- **Watch out**: Any future change to `RenderFile::next_id` handle-allocation semantics must stay consistent with `set_next_id` in unit tests.
- **Source**: 61ac6013

### D48: Zero-copy `Mapping::backing_fd` enforces host-page alignment/size contracts and `SharedRing` seals its memfd

- **What**: Align `SharedRing::new` `mapped_len` to `appine_hal::page_size().max(4096)` on a memfd created with `MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL` (`EINVAL` fallback without `MFD_NOEXEC_SEAL`), `EINTR`-retried `ftruncate`, and verified `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL`, while enforcing `Mapping::backing_fd`'s 16 KiB host-page contract via `gpu::valid_backing_fd`/`valid_backing_fd_for_page` (`fstat` with `lseek(SEEK_END)` fallback for dma-bufs) and `DmaBuf::mapping`'s validated `Window` wrapper.
- **Why**: Zero-copy GPU, dma-buf, and ALSA ring `Mapping::backing_fd` exports lacked host-page alignment and backing-size validation on 16 KiB hosts, and `SharedRing` memfds were previously unsealed against shrink, grow, or execute changes.
- **Tradeoffs**: Sub-host-page GPU and dma-buf windows decline zero-copy FD export and fall back to standard mapping semantics.
- **Watch out**: Any future `Mapping` implementation exporting a backing fd must honor `valid_backing_fd` or risk host `SIGBUS` or over-mapping on 16 KiB Android devices.
- **Source**: 5fbcb237

### D49: `gpu::submit` preallocates GEM handle buffers and shares stack-threshold constants with `gpu_tests` boundary coverage

- **What**: Replace `Result`-collected handle mapping in `syscall/gpu.rs::submit()` with a `Vec::with_capacity(handles)` loop, expose `pub(super) const STACK_CMD_LEN: usize = 512` and `STACK_HANDLES: usize = 16` from `syscall/gpu.rs`, and cover `read_user_small` stack boundaries and heap fallbacks across `RESOURCE_CREATE_BLOB` and `VIRTGPU_EXECBUFFER` in `gpu_tests.rs::submit_and_create_handle_stack_and_heap_sized_payloads`.
- **Why**: Collecting resolved GEM handles risked intermediate `Vec` reallocations, `read_user_small`'s stack-to-heap boundary lacked end-to-end ioctl test coverage, and hardcoding threshold literals in `gpu_tests.rs` risked silent drift from `syscall/gpu.rs`.
- **Tradeoffs**: Exposes two internal tuning constants at `pub(super)` visibility within `syscall` and exercises `read_user_small` indirectly through ioctl framing.
- **Watch out**: Raising `STACK_CMD_LEN` or `STACK_HANDLES` significantly could push `cmd_addr` plus `ids_addr` past the single test page in `gpu_tests.rs`, causing an immediate test failure rather than silently dropping heap-branch coverage.
- **Source**: 1bec8bac, 93ffda40

### D50: `StoreOpen::Reopened` defers `clone_or_reopen` past VFS checks and writable opens/truncates re-back `PrivateFile` memfds

- **What**: `StoreOpen::Reopened` carries `{ host, writable, memfd }` with `reopen`/`reopen_exe` passing `host.try_clone()` so `open_store_with` invokes `clone_or_reopen` only after mount, permission, busy, lease, and CoW checks pass, while writable opens in `open_store_with` and path truncates before `truncate_regular` call `reback_private_file_memfds`.
- **Why**: Eagerly calling `clone_or_reopen` through `/proc/self/fd` before `open_store_with` ran `EROFS`/`EACCES`/`ETXTBSY` checks turned write reopens of unlinked files on read-only mounts into `ENOENT` on `virtiofs`, and Direct Arena `PrivateFile` memfds must be re-backed before store-file mutations.
- **Tradeoffs**: `reopen` and `reopen_exe` perform one cheap `try_clone` (`dup`) even on failing opens, and writable opens scan live `Mm`s once any `PrivateFile` `memfd` has been created.
- **Watch out**: Reopening an unlinked file for permitted write access on a host filesystem (`virtiofs`) that forbids `/proc/self/fd` write-reopen still fails once VFS validation passes and `clone_or_reopen` runs.
- **Source**: 5fea3e7d

## Superseded

- ~~`kernel/files` combined open descriptions, opening, data I/O, lseek, syncing, truncation, fallocate and shared helpers (D1, ce193253)~~ → replaced by **D1** in 4fcd3e13 (2026-11-23)
- ~~Reporting EINVAL when querying seals on an ordinary tmpfs file~~ → replaced by **D11** in f6a8240a (2026-11-24)
- ~~Rejecting `O_DIRECT` on tmpfs regular files, including `O_TMPFILE` opens (kernel/vfs D36)~~ → replaced by **D20** in 9123f950 (2026-11-29)
- ~~Looking up render-node ioctls by type and number in a separate `COMMANDS` array (`f910029e`)~~ → replaced by **D41** in 61afa003 (2026-12-24)

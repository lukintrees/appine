# kernel/locks Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/kernel/locks.md` for the paired decision history.
>
> Verified: 2026-12-29 (Phase 1 research across flock/LockKey, POSIX/OFD record locks, leases, and procfs; Phase 2 verification 7 confirmed, 2 partial patched, 2 confirmed bugs recorded)

## Responsibilities

Per-kernel in-process advisory file locking and lease management:

- **Unified lock identity & sequencing** (`LockKey`, `NEXT_SEQ`): maps eligible open files across filesystem nodes, anonymous pipes, sockets, and devpts PTYs while excluding `O_PATH` and lock-key-less descriptors, and shares a single monotonic acquisition sequence across flocks, record locks, and leases.
- **Whole-file `flock(2)` locks** (`Flocks`): `LOCK_SH`, `LOCK_EX`, `LOCK_UN`, `LOCK_NB` with drop-before-check mode conversion, `wake::LOCK` blocking (`ERESTARTSYS`), and weak-reference sweeping.
- **Byte-range POSIX and OFD record locks** (`Locks`): `F_GETLK`/`F_SETLK`/`F_SETLKW` (`Owner::Posix`) and `F_OFD_GETLK`/`F_OFD_SETLK`/`F_OFD_SETLKW` (`Owner::Ofd`), range merging/splitting, POSIX-only DFS wait-graph deadlock detection (`EDEADLK`), close/clone/unshare/`execve` cleanup (`locks::closed`), and `FdTable`/`OpenFile` drop wakeups.
- **Regular-file leases** (`syscall::lease`): `F_SETLEASE`/`F_GETLEASE`, `lease::break_leases` (`SIGIO` / `F_SETSIG` `POLL_MSG`, `/proc/sys/fs/lease-break-time` forced downgrade/removal), overlay copy-up key stability, and `F_NOTIFY` (`Stub::Fcntl` -> `EINVAL`).
- **Procfs visibility**: `/proc/locks` and `/proc/<pid>/fdinfo/<n>` formatting with PID-namespace visibility filtering.

## Key types

- `LockKey` (`core/kernel/src/locks.rs`) — `Node(Ino)`, `Pipe(Ino)`, `Socket(Ino)`, `Devpts(u64, Ino)`. Derived by `LockKey::of(&OpenFile) -> Option<Self>`.
- `Flocks` / `FlockHolder` / `FlockWaiter` — Whole-file `flock(2)` table on `Kernel::flocks` storing weak `OpenFile` holders (`pid = tgid`, `seq`) and blocked waiters.
- `Owner` — `Posix(Weak<RefCell<FdTable>>)` vs `Ofd(Weak<RefCell<OpenFile>>)` for record locks.
- `Locks` / `Lock` / `Waiter` — Record-lock table on `Kernel::locks` storing half-open `[start, end)` locks (`u64::MAX` for EOF) and blocked `SETLKW` waiters.
- `Lease` (`core/kernel/src/syscall/lease.rs`) — Regular-file lease in `Kernel::leases` (`Weak<RefCell<OpenFile>>`, `fd`, `ty`, `breaking: Option<(i16, Instant)>`, `pid`, `seq`).
- `OpenFile::holds_locks` / `FdTable::holds_locks` / `PtyEnd::lock_ino` — Sticky wake/fdinfo optimization flags and fallback `136:N` slave PTY lock key.
- `Kernel::lease_break_time` — Default `45` seconds (`u64`), exposed at `/proc/sys/fs/lease-break-time`.

## Public entry points

### Syscalls

- `flock(fd, op)` -> `syscall::fs::flock`.
- `fcntl(fd, cmd, arg)`:
  - `F_GETLK`, `F_SETLK`, `F_SETLKW`, `F_OFD_GETLK`, `F_OFD_SETLK`, `F_OFD_SETLKW` -> `syscall::fs::record_lock`.
  - `F_SETLEASE`, `F_GETLEASE` -> `syscall::lease::{set, get}`.
  - `F_NOTIFY` -> `Stub::Fcntl` (`EINVAL`).

### Internal lifecycle and procfs hooks

- `locks::closed(k, fds, files)` — Called from `close`, `close_range`, `dup3`, `close_replaced` (`seccomp::addfd`), and `execve` `close_on_exec` to drop POSIX record locks of the closing `FdTable`.
- `lease::break_leases` & `lease::key_of` — Called from `open_store_with`, `open_overlay`, `truncate`, and `ftruncate`.
- `locks::next_seq()` — Shared monotonic sequence helper for `Flocks`, `Locks`, and `Lease`.
- `locks::{proc_locks, fd_locks}` — Called by `/proc/locks` and `/proc/<pid>/fdinfo/<n>` (latter gated on `f.holds_locks || fds.holds_locks`).
- `OpenFile::drop` / `FdTable::drop` — Call `request_wake_locks()` when `holds_locks` is true.

## Data flow / lifecycle

### Key resolution

- `LockKey::of` returns `None` if `O_PATH`, then inspects `OpenFile::lock_ino()`: `self.ovl == Some(o)` -> `overlay::key(o)`, else `Node::Fuse` -> `fuse::key(f)`, else `self.ino()` (`Node::Store` only) -> `LockKey::Node(ino)`. This covers regular files (store/overlay/FUSE), store/FUSE directories, store/overlay/FUSE device nodes, named FIFOs, and PTY opens that set `f.ovl` or `end.dev_ino` (`/dev/ptmx`, `/dev/tty`, `/dev/console`).
- Remaining `FileKind`s: anonymous `Pipe` -> `LockKey::Pipe(pipe.ino)`; `Socket` -> `LockKey::Socket(pseudo::socket_ino(s))`; `Pty(end)` -> `LockKey::Node(ino)` if `end.lock_ino` is set (non-devpts `136:N` slave nodes opened via store/overlay/FUSE), else `LockKey::Devpts(tty.fs, devpts_ino)`; all other kinds and overlay directories (`open_path_with` clears `f.ovl` on `FileKind::Directory`, leaving `Node::Overlay` whose `ino()` is `None`) yield `None`.
- `lease::key_of` applies only to `FileKind::Regular`, keying on `overlay::key(o)` for overlay files (stable across copy-up) or store `ino` otherwise (`None` for FUSE, `/proc`/`/sys`, `O_PATH`, and non-regular files).

### Whole-file `flock(2)`

- After rejecting `O_PATH` (`EBADF`), `fs::flock` checks `LockKey::of` **before** validating `op`, returning `Ok(0)` immediately if `None`. Otherwise validates `LOCK_SH`/`LOCK_EX`/`LOCK_UN` (plus optional `LOCK_NB`, `EINVAL` else).
- On same-descriptor mode conversion (`SH <-> EX`), `Flocks::try_lock` drops the existing `FlockHolder` and schedules `request_wake_locks()` **before** checking other holders, so a conflicting `LOCK_NB` conversion leaves the fd unlocked. Blocking loops register `FlockWaiter`, check `cx.interrupted()` (`ERESTARTSYS`), and wait on `wake::LOCK`.

### POSIX and OFD record locks

- `record_lock` validates `l_pid == 0` for OFD (`EINVAL`), `l_type`, `l_whence`, and readable/writable descriptor permission (`EBADF`) before checking `LockKey::of` (returns `F_UNLCK` / `0` if `None`), then translates `(base, l_start, l_len)` into half-open `[start, end)` via `flock64_to_posix_lock` (`SEEK_END` uses `regular_size` for `FileKind::Regular` and `0` otherwise).
- `Locks::set` runs `sweep_dead` at `by_key.len() >= sweep_at.max(256)`, filters dead owners, merges overlapping/adjacent same-owner same-type ranges (keeping the first merged lock's `(file, seq)`), splits conflicting same-owner ranges, sorts by `start`, and triggers `request_wake_locks()`.
- Blocking `F_SETLKW` runs `Locks::deadlock` first: immediate `false` for `Owner::Ofd`, iterative wait-graph DFS across live `Owner::Posix` holders and waiters returning `EDEADLK` on cycle. `F_SETLKW`/`F_OFD_SETLKW` then wait on `wake::LOCK` (`ERESTARTSYS` on signal).
- `FdTable` splits (`fork`, `clone` without `CLONE_FILES`, `unshare(CLONE_FILES)`, shared `execve` or `close_range(CLOSE_RANGE_UNSHARE)` with `Rc::strong_count > 2`) allocate a new `FdTable` with `holds_locks = false`, leaving POSIX locks on the prior table; `locks::closed` prunes POSIX locks per closed file, and `OpenFile`/`FdTable` `Drop` wakes `wake::LOCK` when `holds_locks` is true.

### File leases

- `F_SETLEASE` runs `follow_copy_up`, requires `FileKind::Regular` (`EINVAL`), validates `F_RDLCK`/`F_WRLCK`/`F_UNLCK`, checks `fsuid == st.uid || capable(CAP_LEASE)` (`EACCES`), counts other open descriptors on the key across `Kernel::open_files()`, enforces lease conflict rules (`EAGAIN`), sets `file.holds_locks = true` and default `F_OWNER_PID = tgid`, and clears `breaking` when `arg <= target`.
- `lease::break_leases` notifies non-breaking conflicting holders via `poll::send_to_owner` (`SIGIO` if `sig == 0`, else `Signal(sig)` with `POLL_MSG`, `band = 0x441`, `fd`), returns `EAGAIN` if `nonblock`, or loops on `wake::LOCK` until cleared or `lease_break_time` (clamped at `KTIME_MAX`) expires, forcibly removing (`F_UNLCK`) or downgrading (`F_RDLCK`) expired leases. Both `open_overlay` and overlay `truncate` pin the overlay node with `overlay::Hold` across `break_leases` before `copy_up`.

### Procfs reporting

- `locks::shown` collects live `Flocks`, `Locks`, and `Leases`. `proc_locks` orders newest-first by `seq`, suppresses entries without a `shown_id` (e.g., unmounted FUSE) without advancing line numbers, filters holders and `->` waiters by PID namespace visibility (though invisible holders still advance line numbers and suppress all of their `->` waiters, including `-1` OFD waiters), and prints `EOF` for `u64::MAX` (`i64::MAX + 1..`). `fd_locks` outputs `lock:` lines matching the descriptor's `OpenFile` (and `FdTable` for POSIX) in per-inode order.

## Dependencies (inbound / outbound)

### Inbound

- `kernel/files`, `kernel/fileio`, `kernel/overlay` — `flock`, `fcntl`, `close*`/`dup3`, `open_store_with`, `open_overlay`, `follow_copy_up`, `truncate`/`ftruncate`, `OpenFile`/`FdTable` drop hooks.
- `kernel/process`, `kernel/seccomp` — `clone`, `execve`, `unshare`, `seccomp::addfd` (`close_replaced`).
- `kernel/procfs`, `kernel/sysctl` — `/proc/locks`, `/proc/<pid>/fdinfo/<n>`, `/proc/sys/fs/lease-break-time`.

### Outbound

- `kernel/process`, `kernel/ns`, `kernel/cred` — `Kernel::{flocks, locks, leases, lease_break_time, open_files}`, `Cx::{wait_on, interrupted, pid_out}`, `wake::LOCK`, `request_wake_locks`, `PidNs::vnr`, `cap::LEASE`.
- `kernel/files`, `kernel/vfs`, `kernel/overlay`, `kernel/fuse`, `kernel/store` — `OpenFile`, `FdTable`, `LockKey` helpers, `overlay::{Hold, key, shown_ino}`, `fuse::{get, key}`, `Store::stat_open`, `regular_size`.
- `kernel/pipe`, `kernel/tty`, `kernel/procfs`, `kernel/poll`, `kernel/signal`, `kernel/time` — `Pipe`, `PtyEnd`/`Tty`, `pseudo::{ino_of, socket_ino}`, `poll::send_to_owner`, `SigInfo`/`InfoFields::Poll`, `KTIME_MAX`.

## Invariants and gotchas

- **Strictly in-process & cross-table isolation**: `Flocks`, `Locks`, and `Leases` never touch host locks or conflict with each other; `O_PATH` descriptors never hold locks (`EBADF` in `flock`/`fcntl`).
- **Overlay directory `flock` silent no-op & FUSE PTY keys**: Because `open_path_with` clears `f.ovl` on `FileKind::Directory` leaving `Node::Overlay`, `LockKey::of` yields `None` for overlay directories (unlike store and FUSE directories). Conversely, FUSE PTY device nodes (`syscall/fuse.rs` -> `open_char_device`) set `end.lock_ino` to `fuse::key(id)` on all PTY nodes and `end.dev_ino` to `fuse::key(id)` on masters and `/dev/tty`/`/dev/console` (leaving `dev_ino` as `None` on `136:N` slaves, which key via `end.lock_ino`), keying on `LockKey::Node`.
- **Merged POSIX lock `fdinfo` ownership**: Merging adjacent/overlapping same-type POSIX locks across two fds of the same `FdTable` retains the first lock's `OpenFile` (`fl_file`), so `fdinfo` shows the lock only on that first fd until unlocked or either fd closes.
- **Sticky `holds_locks` & unpruned empty `Vec` buckets**: Neither unlock paths nor failed `getlk`/`SETLK`/`F_SETLEASE` clear `holds_locks`; `Locks::conflict` and failed `lease::set` can leave empty `Vec` entries in `Kernel::locks` / `Kernel::leases` until later `set`/`closed`/`prune`/`sweep_dead` (so `k.leases.is_empty()` / `contains_key` may reflect empty buckets).
- **Dual `break_leases` on overlay copy-up**: Overlay write-open and `truncate` break leases both before `copy_up` (`overlay::key`) and on the store open/copy-up (`store_ino`).
- **Unbounded `lease-break-time` sysctl write & `waits_on_files_only`**: `/proc/sys/fs/lease-break-time` accepts any `u64` (clamped at `KTIME_MAX` on deadline compute). `openat`, `openat2`, `truncate`, and `ftruncate` stay outside `waits_on_files_only` while blocking in `break_leases` with `overlay::Hold` / `&file` pinning.

## Confirmed bugs / technical debt

- Because `open_path_with` clears `f.ovl` on `FileKind::Directory` leaving `Node::Overlay` (`Node::ino() -> None`), `LockKey::of` returns `None` for overlay directories and `flock(2)` silently returns `Ok(0)` without validating `op` or acquiring a lock.
- Unlike `F_RDLCK`, `F_SETLEASE(F_WRLCK)` lacks a `breaking_to_none` check; re-setting `F_WRLCK` during an `F_UNLCK` break clears `l.breaking` without `break_leases` re-arming it inside its wait loop, leaving the waiting breaker blocked with no deadline (`next = None`) until unlock, close, or signal.

## Open questions

- Is `LockKey::of` returning `None` for overlay directories (`FileKind::Directory` with `Node::Overlay` and `ovl == None`) intentional or an oversight in `OpenFile::lock_ino()` (given `shown_id` handles `Node::Overlay`)?

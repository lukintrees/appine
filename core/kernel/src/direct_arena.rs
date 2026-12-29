//! Hardware-sandboxed Direct Arena for 4 KiB-page ARM64 hosts.
//!
//! Lazily reserves power-of-two host VA superblocks (each flanked by outer `64 KiB` `PROT_NONE`
//! guards) and manages them with a buddy allocator (`4 GiB` baseline up to `32 GiB` on 39-bit
//! hosts / `64 GiB` on 48-bit hosts). Each [`ArenaLease`] enforces an unmirrored `64 KiB`
//! shared-boundary guard band at both ends (`[0, 64 KiB)` and `[size - 64 KiB, size)`), so
//! adjacent buddy blocks isolate out-of-bounds inline offsets (`|imm| <= 32 KiB < 64 KiB`) with
//! zero wasted inter-block gaps. Eligible guest processes mirror their fd-backed (`memfd` / file)
//! VMAs 1:1 into `[ARENA_BASE, ARENA_BASE + arena_size)` so Tier 2 translated loads and stores
//! bypass the 4 KiB software TLB.

use std::any::Any;
#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) use appine_engine::{ARENA_SEG_SHIFT, ARENA_SEG_SIZE, ArenaSegTable};
use appine_engine::{ArenaSeg, ArenaSegRev, PAGE_SIZE, prot};

use crate::mm::Mm;

/// Minimum buddy block size (`4 GiB`, order 0).
pub(crate) const MIN_ARENA_SIZE: u64 = 4 << 30;

/// Maximum arena window size on 39-bit hosts (`32 GiB`, order 3).
const MAX_ARENA_SIZE_39BIT: u64 = 32 << 30;

/// Maximum arena window size on 48-bit hosts (`64 GiB`, order 4).
const MAX_ARENA_SIZE: u64 = 64 << 30;

/// Number of buddy orders (`0..=4` -> `4 GiB, 8 GiB, 16 GiB, 32 GiB, 64 GiB`).
const NUM_ORDERS: usize = 5;
const MAX_ORDER_39BIT: usize = 3;
const MAX_ORDER_48BIT: usize = 4;

/// Guard band kept `PROT_NONE` at both ends of every superblock, every Window 0 buddy block
/// (`[0, 64 KiB)` and `[size - 64 KiB, size)`), and outside every Layer 2 `128 MiB` sparse
/// segment slot (`[host_base - 64 KiB, host_base)` and `[host_base + 128 MiB, host_base +
/// 128 MiB + 64 KiB)`). Strictly greater than `ARENA_INLINE_IMM_MAX` (`32 KiB`) so any
/// out-of-bounds inline immediate offset or unaligned access traps cleanly inside the faulting
/// thread's own guard band without crossing into an adjacent buddy block, segment slot, or host
/// VMA.
pub(crate) const GUARD_BYTES: u64 = 64 << 10;

/// Stride of each `128 MiB` sparse segment slot inside one `4 GiB` order-0 [`SegChunk`]:
/// `128 MiB` hole-free mirrorable interior plus `2 * 64 KiB` exclusive outer `PROT_NONE` guards
/// so adjacent slots have zero overlapping guard bands (`128 KiB` `PROT_NONE` separation).
const SEG_STRIDE: u64 = ARENA_SEG_SIZE + 2 * GUARD_BYTES;
/// Number of guarded `128 MiB` sparse segment slots carved from one `4 GiB` [`SegChunk`].
const SLOTS_PER_SEG_CHUNK: usize = 31;
const SEG_CHUNK_ALL_FREE: u32 = (1u32 << SLOTS_PER_SEG_CHUNK) - 1;
const _: () = assert!(
    (SLOTS_PER_SEG_CHUNK as u64) * SEG_STRIDE <= MIN_ARENA_SIZE - GUARD_BYTES,
    "31 guarded 128 MiB segment slots must fit inside one 4 GiB order-0 buddy block"
);

/// Top of the guest user address space for Direct Arena eligible processes (`4 GiB - 64 KiB`),
/// fitting the initial stack cleanly inside the `4 GiB` baseline arena's usable interior.
pub(crate) const STACK_TOP_DIRECT: u64 = MIN_ARENA_SIZE - GUARD_BYTES;

/// High canonical ceiling for host `[vvar]` + `[vdso]` in Direct Arena layout (`128 TiB - 16 MiB`,
/// strictly `< STACK_TOP = 1 << 47` and `>> MAX_ARENA_SIZE = 64 GiB`). Keeping `[vvar]` above
/// `arena_size` routes host vDSO clock reads directly through Hybrid Tier 2's out-of-arena
/// Soft-TLB fallback (`STUB_ARENA_TLB` -> `TO_ARENA_TLB`) with zero host `SIGSEGV`s and zero
/// `exits_svc`.
pub(crate) const VDSO_TOP_DIRECT: u64 = (1 << 47) - (16 << 20);

/// Default load base for `ET_DYN` (PIE) executables in Direct Arena layout (`256 MiB`), leaving
/// `768 MiB` for the main executable and `brk` growth before the canonical `.so` window.
pub(crate) const ET_DYN_BASE_DIRECT: u64 = 256 << 20;

/// Minimum stack-gap clamp in Direct Arena layout (`256 MiB`).
pub(crate) const MIN_GAP_DIRECT: u64 = 256 << 20;

/// Maximum stack-gap clamp in Direct Arena layout (`384 MiB`), keeping `mmap_top >= 3.625 GiB -
/// 64 KiB > 3.5 GiB` even under `RLIMIT_STACK == unlimited` so every canonical `.so` slot fits.
pub(crate) const MAX_GAP_DIRECT: u64 = 384 << 20;

/// Canonical Build-ID `.so` placement window `[1 GiB, 3.5 GiB)` (`2.5 GiB`, 1,280 2 MiB slots),
/// partitioned by mapping size into three disjoint sub-windows so dozens of small libraries
/// cannot fragment the window and evict monolithic libraries (`libxul.so`, Mesa) to `find_free`:
/// - Small (`<= 4 MiB`): `[1.0 GiB, 2.0 GiB)` (`1 GiB`, 512 slots)
/// - Medium (`4 MiB..=32 MiB`): `[2.0 GiB, 2.5 GiB)` (`512 MiB`, 256 slots)
/// - Large (`> 32 MiB`): `[2.5 GiB, 3.5 GiB)` (`1 GiB`, 512 slots)
pub(crate) const CANONICAL_LIB_START_DIRECT: u64 = 1 << 30;
pub(crate) const CANONICAL_MEDIUM_START_DIRECT: u64 = 2 << 30;
pub(crate) const CANONICAL_LARGE_START_DIRECT: u64 = (2 << 30) + (512 << 20);
pub(crate) const CANONICAL_LIB_END_DIRECT: u64 = (3 << 30) + (512 << 20);
pub(crate) const CANONICAL_SMALL_LIB_MAX: u64 = 4 << 20;
pub(crate) const CANONICAL_MEDIUM_LIB_MAX: u64 = 32 << 20;

/// Maximum size of a writable `PrivateFile` VMA eagerly materialized into a `memfd` for mirroring.
pub(crate) const WRITABLE_FILE_MEMFD_MAX: u64 = 64 << 20;

/// Maximum size of an inherited non-`memfd` `Backing::Anonymous` VMA lazily promoted to `memfd`
/// after a forked child enters Tier 2.
pub(crate) const ANON_PROMOTE_MEMFD_MAX: u64 = 64 << 20;

/// Default soft VA budget on 39-bit hosts (`128 GiB`, matching the proven `4 x 32 GiB` footprint
/// while serving up to 32 concurrent `4 GiB` arenas).
const POOL_SOFT_CAP_39BIT: u64 = 128 << 30;

/// Default soft VA budget on 48-bit hosts (`256 GiB`).
const POOL_SOFT_CAP_48BIT: u64 = 256 << 30;

/// Total user VA space on 39-bit ARM64 Android kernels (`512 GiB`).
const HOST_VA_LIMIT_39BIT: u64 = 1 << 39;

/// Minimum host VA headroom kept free on 39-bit hosts before reserving an additional superblock.
const HOST_VA_HEADROOM_FLOOR_39BIT: u64 = 128 << 30;

/// Minimum arena request size (`16 GiB`) that requires a process to be warm before claiming or
/// expanding the buddy pool during initial admission.
const NEWBORN_MAX_IMMEDIATE_SIZE: u64 = 16 << 30;

/// Number of guest-to-kernel exits after which a newborn process counts as warm for Tier 2
/// admission/promotion under pool pressure.
pub(crate) const WARMUP_ACTIVITY_EXITS: u64 = 64;

/// Process age (ms) after which a process with observed guest execution counts as warm for Tier 2
/// admission/promotion under pool pressure.
pub(crate) const WARMUP_AGE_MS: u64 = 200;

/// Number of guest-to-kernel exits after which a forked child promotes lazily from Tier 1 into
/// Tier 2, high enough to exclude short-lived `fork + exec` helpers (`sh`, `make`).
pub(crate) const FORK_PROMOTE_EXITS: u64 = 256;

/// Minimum CPU time (ms) after which a compute-bound forked child promotes lazily from Tier 1 into
/// Tier 2 even if it makes few syscalls.
pub(crate) const FORK_PROMOTE_CPU_MS: u64 = 20;
pub(crate) const FORK_PROMOTE_CPU_NS: u64 = FORK_PROMOTE_CPU_MS * 1_000_000;

/// Minimum backoff (ms) between failed Tier 1 -> Tier 2 re-promotion attempts while the pool is
/// saturated.
pub(crate) const PROMOTE_RETRY_COOLDOWN_MS: u64 = 250;

/// Minimum continuous idle duration (ms) before a warm admission/promotion may evict another
/// sleeping arena owner, preventing thrashing across brief `epoll_wait`/`futex`/VSync sleeps.
pub(crate) const EVICT_MIN_IDLE_MS: u64 = 1_000;

/// Continuous idle duration (ms) after which periodic maintenance reclaims a sleeping owner's
/// Direct Arena to coalesce buddy blocks and shed host VMAs.
pub(crate) const IDLE_RECLAIM_MS: u64 = 45_000;

/// Poll interval for periodic timer promotion checks while an active (in-guest) process is still
/// running on Tier 1 waiting for buddy capacity.
const PROMOTE_TIMER_INTERVAL: Duration = Duration::from_secs(1);

/// Shorter poll interval while an active (in-guest) forked child is awaiting its initial CPU-time
/// promotion threshold so compute-bound `fork()` workers promote promptly without extra idle wakeups.
const FORK_PROMOTE_TIMER_INTERVAL: Duration = Duration::from_millis(50);

/// Monotonic millisecond timestamp (always `>= 1`) relative to process start.
#[inline]
pub(crate) fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = EPOCH.get_or_init(Instant::now).elapsed().as_millis();
    (elapsed.min(u64::MAX as u128 - 1) as u64) + 1
}

/// Lock-free per-`Mm` activity tracker shared with guest threads via [`crate::mm::Generations`] so
/// `task::run` can record execution activity on guest exits without taking the BKL.
pub struct ArenaActivity {
    exits: AtomicU64,
    last_active_ms: AtomicU64,
}

impl ArenaActivity {
    #[inline]
    pub(crate) fn new(now_ms: u64) -> Self {
        Self {
            exits: AtomicU64::new(0),
            last_active_ms: AtomicU64::new(now_ms),
        }
    }

    #[inline]
    pub(crate) fn note(&self, now_ms: u64) {
        self.exits.fetch_add(1, Ordering::Relaxed);
        self.last_active_ms.store(now_ms, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn exits(&self) -> u64 {
        self.exits.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn last_active_ms(&self) -> u64 {
        self.last_active_ms.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_for_test(&self, exits: u64, last_active_ms: u64) {
        self.exits.store(exits, Ordering::Relaxed);
        self.last_active_ms.store(last_active_ms, Ordering::Relaxed);
    }
}

#[inline]
const fn order_size(order: usize) -> u64 {
    MIN_ARENA_SIZE << order
}

#[inline]
fn order_for_size(size: u64) -> Option<usize> {
    if size < MIN_ARENA_SIZE || !size.is_power_of_two() {
        return None;
    }
    let order = (size / MIN_ARENA_SIZE).trailing_zeros() as usize;
    (order < NUM_ORDERS).then_some(order)
}

/// Parses `/proc/self/maps` and returns `(max_end, mapped_bytes_below_39bit)`.
fn parse_proc_self_maps_va(maps: &str) -> (u64, u64) {
    let mut max_end = 0u64;
    let mut prev_hi = 0u64;
    let mut mapped_39 = 0u64;
    for line in maps.lines() {
        let Some(range) = line.split_whitespace().next() else {
            continue;
        };
        let Some((lo_s, hi_s)) = range.split_once('-') else {
            continue;
        };
        let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo_s, 16), u64::from_str_radix(hi_s, 16))
        else {
            continue;
        };
        if hi <= lo {
            continue;
        }
        max_end = max_end.max(hi);
        if lo < HOST_VA_LIMIT_39BIT {
            let clamped_lo = lo.max(prev_hi);
            let clamped_hi = hi.min(HOST_VA_LIMIT_39BIT);
            if clamped_hi > clamped_lo {
                mapped_39 = mapped_39.saturating_add(clamped_hi - clamped_lo);
                prev_hi = clamped_hi;
            }
        }
    }
    (max_end, mapped_39)
}

/// Detects whether the host kernel is limited to a 39-bit (`512 GiB`) user VA space.
fn host_is_39bit() -> bool {
    static IS_39BIT: OnceLock<bool> = OnceLock::new();
    *IS_39BIT.get_or_init(|| {
        if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
            let (max_end, _) = parse_proc_self_maps_va(&maps);
            if max_end > HOST_VA_LIMIT_39BIT {
                return false;
            }
        }
        const MAP_FIXED_NOREPLACE: libc::c_int = 0x10_0000;
        let probe_len = appine_hal::page_size();
        let probe_addr = HOST_VA_LIMIT_39BIT as *mut libc::c_void;
        // SAFETY: `MAP_FIXED_NOREPLACE` fails with `EEXIST` instead of clobbering any mapping,
        // and we immediately unmap the temporary `PROT_NONE` page if it succeeds.
        let ptr = unsafe {
            libc::mmap(
                probe_addr,
                probe_len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if ptr != libc::MAP_FAILED {
            // SAFETY: `ptr` was just mapped with `probe_len` and never exposed.
            unsafe { libc::munmap(ptr, probe_len) };
            return ptr != probe_addr;
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        // `EEXIST` proves a host mapping already exists at/above 512 GiB (> 39-bit VA).
        err != libc::EEXIST
    })
}

/// Estimates contiguous/total free user VA below `512 GiB` on 39-bit hosts via `/proc/self/maps`.
fn probe_free_va_39bit() -> Option<u64> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let (_, mapped_39) = parse_proc_self_maps_va(&maps);
    Some(HOST_VA_LIMIT_39BIT.saturating_sub(mapped_39))
}

/// Maximum Direct Arena window size supported on this host (`32 GiB` on 39-bit, `64 GiB` on 48-bit).
#[inline]
pub(crate) fn max_arena_size() -> u64 {
    if host_is_39bit() {
        MAX_ARENA_SIZE_39BIT
    } else {
        MAX_ARENA_SIZE
    }
}

/// Returns the smallest power-of-two Direct Arena window size in `[MIN_ARENA_SIZE, max_arena_size()]`
/// whose usable interior `[GUARD_BYTES, size - GUARD_BYTES)` covers `end`, or `None` if `end`
/// exceeds the host's maximum Direct Arena size.
#[inline]
pub(crate) fn arena_size_for_end(end: u64) -> Option<u64> {
    let max = max_arena_size();
    let need = end.checked_add(GUARD_BYTES)?;
    if need > max {
        return None;
    }
    if need <= MIN_ARENA_SIZE {
        return Some(MIN_ARENA_SIZE);
    }
    let size = need.next_power_of_two();
    (size <= max).then_some(size)
}

/// Backing ownership for a pooled/unified anonymous `memfd` [`HostRegion`].
pub(crate) enum MemfdBackingOwner {
    /// Sub-allocated extent inside a process-global `16 MiB` [`SlabChunk`].
    Slab(MemfdSlabLease),
    /// 1:1 guest-offset extent inside a per-`(Mm, guest_seg)` `128 MiB` [`SegMemfd`].
    Seg(SegMemfdLease),
}

impl MemfdBackingOwner {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Slab(lease) => lease.len(),
            Self::Seg(lease) => lease.len(),
        }
    }

    /// Hole-punches `[used_start, used_end)` and returns the extent to its slab pool or segment.
    pub(crate) fn release(self, used_start: usize, used_end: usize) {
        match self {
            Self::Slab(lease) => release_memfd_slab(lease, used_start, used_end),
            Self::Seg(lease) => release_seg_memfd_lease(lease, used_start, used_end),
        }
    }
}

/// Backing file descriptor + base offset carried by a mirrorable `HostRegion`.
pub(crate) struct ArenaBacking {
    pub(crate) fd: Arc<OwnedFd>,
    pub(crate) base_offset: u64,
    /// `true` for `memfd` and `MAP_SHARED` files; `false` for read-only `MAP_PRIVATE` files.
    pub(crate) shared: bool,
    /// `true` iff `fd` is an anonymous `memfd` owned by Appine (requires `MADV_REMOVE` /
    /// `FALLOC_FL_PUNCH_HOLE` instead of `MADV_DONTNEED`, `SEEK_DATA`/`SEEK_HOLE` via
    /// `memfd_touched_pages` for fork/CoW touched-page checks, and `mincore` via
    /// `memfd_resident_pages` for RSS accounting).
    pub(crate) is_memfd: bool,
    /// Present when backed by a sub-allocated extent inside a pooled [`SlabChunk`] or unified
    /// `128 MiB` [`SegMemfd`].
    pub(crate) owner: Option<MemfdBackingOwner>,
}

/// Maximum number of concurrent `128 MiB` per-segment unified [`SegMemfd`]s (`32 GiB` host VA
/// cap on 39-bit hosts, `128 GiB` on 48-bit hosts). Above this cap, high-VA anonymous allocations
/// fall back seamlessly to [`MEMFD_SLAB_POOL`] / dedicated `memfd`s.
const SEG_MEMFD_MAX_39BIT: usize = 256;
const SEG_MEMFD_MAX_48BIT: usize = 1024;

#[inline]
fn seg_memfd_max() -> usize {
    if host_is_39bit() {
        SEG_MEMFD_MAX_39BIT
    } else {
        SEG_MEMFD_MAX_48BIT
    }
}

static NEXT_SEG_MEMFD_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_SEG_MEMFDS: AtomicUsize = AtomicUsize::new(0);

/// One `128 MiB` sparse anonymous `memfd` backing guest anonymous VMAs inside a single high-VA
/// `128 MiB` segment `[guest_seg << 27, (guest_seg + 1) << 27)` of one [`Mm`] at exact 1:1 file
/// offsets (`fd_offset == gva - seg_base`).
///
/// Adjacent anonymous commits inside the same segment share the same `(fd, contiguous_offset)`
/// so Linux merges them into one host VMA inside [`SparseSegLease`] and mirrors/unmirrors run
/// via pure `mprotect(2)` instead of `mmap(MAP_FIXED)`.
pub(crate) struct SegMemfd {
    id: u64,
    guest_seg: u64,
    fd: Arc<OwnedFd>,
    base: NonNull<u8>,
    /// Disjoint live `[offset, offset + len)` leases inside `[0, ARENA_SEG_SIZE)`. An extent is
    /// removed only after off-BKL `FALLOC_FL_PUNCH_HOLE` completes, guaranteeing zero aliasing
    /// across CoW borrows, `graveyard`, deferred unmaps, and `mremap`.
    occupied: Mutex<BTreeMap<usize, usize>>,
}

// SAFETY: `SegMemfd` owns a live `128 MiB` `MAP_SHARED` `memfd` mapping until `Drop` unmaps it
// once all `SegMemfdLease`s and `HostRegion`s have dropped.
unsafe impl Send for SegMemfd {}
unsafe impl Sync for SegMemfd {}

impl Drop for SegMemfd {
    fn drop(&mut self) {
        // SAFETY: `self.base..self.base + ARENA_SEG_SIZE` was mapped by `alloc_memfd_region` and
        // no `SegMemfdLease` or `HostRegion` references remain.
        unsafe { appine_hal::unmap(self.base, ARENA_SEG_SIZE as usize) };
        ACTIVE_SEG_MEMFDS.fetch_sub(1, Ordering::Relaxed);
    }
}

impl SegMemfd {
    pub(crate) fn new(guest_seg: u64) -> Option<Arc<Self>> {
        let cap = seg_memfd_max();
        ACTIVE_SEG_MEMFDS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < cap).then_some(n + 1)
            })
            .ok()?;
        let Ok((fd, base)) = alloc_memfd_region(ARENA_SEG_SIZE as usize) else {
            ACTIVE_SEG_MEMFDS.fetch_sub(1, Ordering::Relaxed);
            return None;
        };
        let id = NEXT_SEG_MEMFD_ID.fetch_add(1, Ordering::Relaxed);
        LAYER2_SEG_MEMFDS_CREATED.fetch_add(1, Ordering::Relaxed);
        Some(Arc::new(Self {
            id,
            guest_seg,
            fd,
            base,
            occupied: Mutex::new(BTreeMap::new()),
        }))
    }

    /// Atomically claims `[offset, offset + len)` inside `[0, ARENA_SEG_SIZE)` if no live
    /// [`SegMemfdLease`] currently overlaps it. Returns `None` on overlap so the caller can fall
    /// back safely to [`MEMFD_SLAB_POOL`] without aliasing CoW or in-flight teardown extents.
    pub(crate) fn try_claim(self: &Arc<Self>, offset: usize, len: usize) -> Option<SegMemfdLease> {
        let end = offset.checked_add(len)?;
        if len == 0 || end > ARENA_SEG_SIZE as usize {
            return None;
        }
        let mut occ = self.occupied.lock().unwrap_or_else(|e| e.into_inner());
        if occ
            .range(..=offset)
            .next_back()
            .is_some_and(|(_, &prev_end)| prev_end > offset)
            || occ.range(offset..end).next().is_some()
        {
            return None;
        }
        occ.insert(offset, end);
        Some(SegMemfdLease {
            seg: Arc::clone(self),
            offset,
            len,
        })
    }

    fn release_extent(&self, offset: usize, len: usize) {
        let mut occ = self.occupied.lock().unwrap_or_else(|e| e.into_inner());
        let removed = occ.remove(&offset);
        debug_assert_eq!(removed, Some(offset + len));
    }
}

/// Ownership token for a 1:1 offset-aligned extent `[offset, offset + len)` inside a [`SegMemfd`].
pub(crate) struct SegMemfdLease {
    seg: Arc<SegMemfd>,
    offset: usize,
    len: usize,
}

impl SegMemfdLease {
    #[inline]
    pub(crate) fn seg_id(&self) -> u64 {
        self.seg.id
    }

    #[inline]
    pub(crate) fn guest_seg(&self) -> u64 {
        self.seg.guest_seg
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn fd(&self) -> Arc<OwnedFd> {
        self.seg.fd.clone()
    }

    #[inline]
    pub(crate) fn offset(&self) -> u64 {
        self.offset as u64
    }

    #[inline]
    pub(crate) fn base(&self) -> NonNull<u8> {
        // SAFETY: `self.offset + self.len <= ARENA_SEG_SIZE`.
        unsafe { NonNull::new_unchecked(self.seg.base.as_ptr().add(self.offset)) }
    }
}

#[cfg(test)]
pub(crate) fn active_seg_memfd_count_for_test() -> usize {
    ACTIVE_SEG_MEMFDS.load(Ordering::Acquire)
}

/// Size of each reusable pooled anonymous `memfd` slab chunk (`16 MiB`).
const SLAB_CHUNK_BYTES: usize = 16 << 20;
/// Maximum single allocation served from [`MEMFD_SLAB_POOL`] (`2 MiB`); larger VMAs use a
/// dedicated `memfd` so huge mappings never fragment slab chunks.
const SLAB_MAX_ALLOC: usize = 2 << 20;
/// Initial pooled slab reservation (`512 KiB`) for Direct Arena main stacks (`map_stack`) and
/// initial `brk` heaps (`start_heap`), eliminating two dedicated `memfd_create` + `ftruncate` +
/// `mmap` + `munmap` round trips on every `execve` while fitting 32 reservations per `16 MiB`
/// [`SlabChunk`]. Stacks and heaps that outgrow `512 KiB` fall back to normal chunk growth.
pub(crate) const SLAB_INITIAL_RESERVE: u64 = 512 << 10;
const _: () = assert!(
    SLAB_INITIAL_RESERVE as usize <= SLAB_MAX_ALLOC,
    "SLAB_INITIAL_RESERVE must fit inside MEMFD_SLAB_POOL"
);
/// Maximum number of slab chunks kept in the pool (`64 * 16 MiB = 1 GiB` lazy VA cap on 39-bit
/// hosts — `< 0.2%` of 512 GiB VA, shrinking to `SLAB_MAX_IDLE_CHUNKS = 2` when idle — and
/// `128 * 16 MiB = 2 GiB` on 48-bit hosts) so Layer 2 sparse high-VA segments back multi-process
/// Chromium/Electron heaps in pooled `memfd`s instead of thousands of dedicated fds.
const SLAB_MAX_CHUNKS_39BIT: usize = 64;
const SLAB_MAX_CHUNKS_48BIT: usize = 128;

#[inline]
fn slab_max_chunks() -> usize {
    if host_is_39bit() {
        SLAB_MAX_CHUNKS_39BIT
    } else {
        SLAB_MAX_CHUNKS_48BIT
    }
}

/// Lightweight telemetry counters logged under `APPINE_LOG=1` on `trim_memory`.
static LAYER2_SEG_ATTACHES: AtomicU64 = AtomicU64::new(0);
static LAYER2_SEG_DETACHES: AtomicU64 = AtomicU64::new(0);
static LAYER2_UNMIRRORABLE_DETACHES: AtomicU64 = AtomicU64::new(0);
static LAYER2_DEDICATED_MEMFDS: AtomicU64 = AtomicU64::new(0);
static LAYER2_SEG_MEMFDS_CREATED: AtomicU64 = AtomicU64::new(0);
static LAYER2_UNIFIED_MPROT: AtomicU64 = AtomicU64::new(0);
static LAYER2_EXTERNAL_MMAP: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn note_layer2_seg_attach() {
    LAYER2_SEG_ATTACHES.fetch_add(1, Ordering::Relaxed);
}
#[inline]
pub(crate) fn note_layer2_seg_detach() {
    LAYER2_SEG_DETACHES.fetch_add(1, Ordering::Relaxed);
}
#[inline]
pub(crate) fn note_layer2_unmirrorable_detach() {
    LAYER2_UNMIRRORABLE_DETACHES.fetch_add(1, Ordering::Relaxed);
}
/// Maximum completely idle slab chunks retained (`2 * 16 MiB = 32 MiB` VA, `0 B` RSS since free
/// extents are hole-punched on release).
const SLAB_MAX_IDLE_CHUNKS: usize = 2;

struct SlabChunk {
    id: u64,
    fd: Arc<OwnedFd>,
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: `SlabChunk` owns a live `MAP_SHARED` memfd mapping until `Drop` unmaps it once all
// leases and pool references have dropped.
unsafe impl Send for SlabChunk {}
unsafe impl Sync for SlabChunk {}

impl Drop for SlabChunk {
    fn drop(&mut self) {
        // SAFETY: `self.base..self.base + self.len` was mapped by `appine_hal::map_memfd` and no
        // `MemfdSlabLease` or `HostRegion` references remain.
        unsafe { appine_hal::unmap(self.base, self.len) };
    }
}

/// Ownership token for a sub-allocated page-aligned extent `[offset, offset + len)` inside a
/// pooled [`SlabChunk`]. Returned to [`MEMFD_SLAB_POOL`] when the owning `HostRegion` drops.
pub(crate) struct MemfdSlabLease {
    chunk: Arc<SlabChunk>,
    offset: usize,
    len: usize,
}

impl MemfdSlabLease {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn fd(&self) -> Arc<OwnedFd> {
        self.chunk.fd.clone()
    }

    #[inline]
    pub(crate) fn offset(&self) -> u64 {
        self.offset as u64
    }

    #[inline]
    pub(crate) fn base(&self) -> NonNull<u8> {
        // SAFETY: `self.offset + self.len <= self.chunk.len`.
        unsafe { NonNull::new_unchecked(self.chunk.base.as_ptr().add(self.offset)) }
    }
}

/// Result of allocating anonymous `memfd` backing for a Direct Arena `HostRegion`.
pub(crate) enum MemfdAlloc {
    Slab(MemfdSlabLease),
    Seg(SegMemfdLease),
    Dedicated { fd: Arc<OwnedFd>, base: NonNull<u8> },
}

impl MemfdAlloc {
    #[inline]
    pub(crate) fn base(&self) -> NonNull<u8> {
        match self {
            Self::Slab(lease) => lease.base(),
            Self::Seg(lease) => lease.base(),
            Self::Dedicated { base, .. } => *base,
        }
    }
}

struct SlabChunkEntry {
    chunk: Arc<SlabChunk>,
    /// Disjoint coalesced free extents: `start_offset -> byte_len`.
    free: BTreeMap<usize, usize>,
    free_bytes: usize,
}

impl SlabChunkEntry {
    fn alloc(&mut self, len: usize) -> Option<usize> {
        if self.free_bytes < len {
            return None;
        }
        let (&start, &avail) = self.free.iter().find(|&(_, &avail)| avail >= len)?;
        self.free.remove(&start);
        if avail > len {
            self.free.insert(start + len, avail - len);
        }
        self.free_bytes -= len;
        Some(start)
    }

    fn free_extent(&mut self, mut start: usize, mut len: usize) {
        self.free_bytes += len;
        if let Some((&prev_start, &prev_len)) = self.free.range(..start).next_back()
            && prev_start + prev_len == start
        {
            self.free.remove(&prev_start);
            start = prev_start;
            len += prev_len;
        }
        let end = start + len;
        if let Some(&next_len) = self.free.get(&end) {
            self.free.remove(&end);
            len += next_len;
        }
        self.free.insert(start, len);
    }

    #[inline]
    fn is_idle(&self) -> bool {
        self.free_bytes == self.chunk.len
    }
}

struct MemfdSlabPool {
    next_id: u64,
    chunks: Vec<SlabChunkEntry>,
}

impl MemfdSlabPool {
    fn alloc_existing(&mut self, len: usize) -> Option<MemfdSlabLease> {
        for entry in &mut self.chunks {
            if let Some(offset) = entry.alloc(len) {
                return Some(MemfdSlabLease {
                    chunk: entry.chunk.clone(),
                    offset,
                    len,
                });
            }
        }
        None
    }
}

static MEMFD_SLAB_POOL: Mutex<MemfdSlabPool> = Mutex::new(MemfdSlabPool {
    next_id: 1,
    chunks: Vec::new(),
});

/// Result of attempting to ensure `[addr, addr + PAGE_SIZE)` is mirrored after a page fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArenaMirrorOutcome {
    /// Process does not own a Direct Arena (normal soft-MMU path).
    NotArena,
    /// Page is mirrored in the Direct Arena with the requested permissions.
    Mirrored,
    /// Page is validly mapped in soft-MMU (`Mmu`) but cannot be mirrored into the Direct Arena
    /// (e.g. `[vvar]`, `gpu::Mapping`, FUSE `Fill`, or unbacked region); caller should step one
    /// instruction via Tier 0 and resume Tier 1.
    Unmirrorable,
}

/// Whether this host has 4 KiB pages (the hard requirement for 1:1 Direct Arena mirroring).
#[inline]
pub(crate) fn host_page_eligible() -> bool {
    appine_hal::page_size() == PAGE_SIZE as usize
}

/// Whether this host supports Tier 2 (`Tier::DirectArena`): aarch64 DBT and 4 KiB host pages.
pub fn is_supported() -> bool {
    appine_engine::Dbt::is_supported() && host_page_eligible()
}

const _: () = assert!(
    (1usize << MAX_ORDER_48BIT) <= 16,
    "4 GiB slot bitmask (u16) must cover MAX_ARENA_SIZE (64 GiB = 16 slots)"
);

#[inline]
fn slot_run_mask(start: usize, count: usize) -> u16 {
    debug_assert!(count > 0 && start + count <= 16);
    (((1u32 << count) - 1) << start) as u16
}

struct Superblock {
    id: usize,
    /// Start of the usable interior (flanked by `[base - GUARD_BYTES, base)` and
    /// `[base + size, base + size + GUARD_BYTES)` outer `PROT_NONE` guards).
    base: u64,
    /// Power-of-two size (`order_size(max_order)`).
    size: u64,
    max_order: usize,
    /// Number of `4 GiB` (`MIN_ARENA_SIZE`) slots (`1 << max_order`, at most 16).
    num_slots: usize,
    /// Bitmask of free `4 GiB` slots (`bit i == 1` iff `[base + i*4G, base + (i+1)*4G)` is free
    /// and non-poisoned). Contiguous free slots coalesce automatically with no alignment constraint,
    /// so any lease can grow in place whenever the immediately following slot(s) are free.
    free_mask: u16,
    allocated_bytes: u64,
    poisoned_bytes: u64,
}

impl Superblock {
    fn new(id: usize, base: u64, max_order: usize) -> Self {
        let num_slots = 1usize << max_order;
        Self {
            id,
            base,
            size: order_size(max_order),
            max_order,
            num_slots,
            free_mask: slot_run_mask(0, num_slots),
            allocated_bytes: 0,
            poisoned_bytes: 0,
        }
    }

    /// Returns `(start_slot, run_len)` for the shortest maximal contiguous run of free `4 GiB`
    /// slots with `run_len >= want_slots` (best-fit so larger pristine superblocks stay intact).
    fn smallest_free_run(&self, want_slots: usize) -> Option<(usize, usize)> {
        if want_slots == 0 || want_slots > self.num_slots {
            return None;
        }
        let mut best: Option<(usize, usize)> = None;
        let mut i = 0;
        while i < self.num_slots {
            if (self.free_mask >> i) & 1 == 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < self.num_slots && (self.free_mask >> i) & 1 != 0 {
                i += 1;
            }
            let len = i - start;
            if len >= want_slots && best.is_none_or(|(_, best_len)| len < best_len) {
                best = Some((start, len));
            }
        }
        best
    }

    fn alloc(&mut self, want_order: usize) -> Option<u64> {
        let want_slots = 1usize << want_order;
        let (start, _) = self.smallest_free_run(want_slots)?;
        let mask = slot_run_mask(start, want_slots);
        debug_assert_eq!(self.free_mask & mask, mask);
        self.free_mask &= !mask;
        self.allocated_bytes += order_size(want_order);
        Some(self.base + (start as u64) * MIN_ARENA_SIZE)
    }

    fn release(&mut self, base: u64, order: usize) {
        let size = order_size(order);
        let want_slots = 1usize << order;
        debug_assert!(base >= self.base && base + size <= self.base + self.size);
        debug_assert!(self.allocated_bytes >= size);
        let off = base - self.base;
        debug_assert!(off.is_multiple_of(MIN_ARENA_SIZE));
        let start = (off / MIN_ARENA_SIZE) as usize;
        let mask = slot_run_mask(start, want_slots);
        debug_assert_eq!(
            self.free_mask & mask,
            0,
            "double release of arena block {base:#x}"
        );
        self.free_mask |= mask;
        self.allocated_bytes -= size;
    }

    fn mark_poisoned(&mut self, order: usize) {
        let size = order_size(order);
        debug_assert!(self.allocated_bytes >= size);
        self.allocated_bytes -= size;
        self.poisoned_bytes += size;
    }

    /// Expands an already-allocated block `(base, cur_order)` in place to `target_order` whenever
    /// the immediately following `(1 << target_order) - (1 << cur_order)` `4 GiB` slots in this
    /// superblock are free and non-poisoned.
    fn try_grow_in_place(&mut self, base: u64, cur_order: usize, target_order: usize) -> bool {
        if target_order <= cur_order || target_order > self.max_order {
            return false;
        }
        let Some(off) = base.checked_sub(self.base) else {
            return false;
        };
        if !off.is_multiple_of(MIN_ARENA_SIZE) {
            return false;
        }
        let start = (off / MIN_ARENA_SIZE) as usize;
        let cur_slots = 1usize << cur_order;
        let target_slots = 1usize << target_order;
        if start + target_slots > self.num_slots {
            return false;
        }
        let extra_mask = slot_run_mask(start + cur_slots, target_slots - cur_slots);
        if self.free_mask & extra_mask != extra_mask {
            return false;
        }
        self.free_mask &= !extra_mask;
        self.allocated_bytes += order_size(target_order) - order_size(cur_order);
        true
    }

    #[inline]
    fn is_reclaimable(&self) -> bool {
        self.allocated_bytes == 0 && self.poisoned_bytes == 0
    }
}

struct ArenaPool {
    configured: bool,
    is_39bit: bool,
    host_max_order: usize,
    soft_cap: u64,
    next_sb_id: usize,
    total_reserved: u64,
    superblocks: Vec<Superblock>,
}

static POOL: Mutex<ArenaPool> = Mutex::new(ArenaPool {
    configured: false,
    is_39bit: false,
    host_max_order: MAX_ORDER_39BIT,
    soft_cap: POOL_SOFT_CAP_39BIT,
    next_sb_id: 1,
    total_reserved: 0,
    superblocks: Vec::new(),
});

static LOGGED_FIRST_ACTIVATE: AtomicBool = AtomicBool::new(false);
static ACTIVE_LEASES: AtomicUsize = AtomicUsize::new(0);

/// Whether at least one Direct Arena window is currently leased in this host process.
#[inline]
pub(crate) fn has_active_arenas() -> bool {
    ACTIVE_LEASES.load(Ordering::Relaxed) != 0
}

fn reserve_superblock_raw(sb_size: u64) -> Option<u64> {
    let total = sb_size.checked_add(2 * GUARD_BYTES)? as usize;
    // SAFETY: Unhinted `PROT_NONE | MAP_NORESERVE` reserves contiguous host VA with outer
    // `±GUARD_BYTES` guards without committing RAM or colliding with existing host mappings.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            total,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return None;
    }
    let raw = ptr as u64;
    let base = raw.checked_add(GUARD_BYTES);
    let ok = base.is_some_and(|b| {
        b >= GUARD_BYTES
            && b.is_multiple_of(PAGE_SIZE)
            && b.checked_add(sb_size)
                .and_then(|end| end.checked_add(GUARD_BYTES))
                .is_some()
    });
    if !ok {
        // SAFETY: `ptr` was just returned by `mmap` with length `total` and never exposed.
        unsafe { libc::munmap(ptr, total) };
        return None;
    }
    base
}

fn unmap_superblock_raw(base: u64, sb_size: u64) {
    let total = (sb_size + 2 * GUARD_BYTES) as usize;
    // SAFETY: `[base - GUARD_BYTES, base + sb_size + GUARD_BYTES)` was reserved by
    // `reserve_superblock_raw`, all `ArenaLease`s in it were dropped cleanly (`allocated_bytes ==
    // 0 && poisoned_bytes == 0`), and it has been removed from `ArenaPool::superblocks`.
    unsafe { libc::munmap((base - GUARD_BYTES) as *mut libc::c_void, total) };
}

/// Outcome of a host-VMA Direct Arena operation (`mirror_fd`, `protect`, `unmirror`,
/// `evict_retained_range`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArenaOpResult {
    /// Operation succeeded (or was a no-op).
    Ok,
    /// Range rejected by guard-band / alignment / length preconditions (no host syscall failed).
    OutOfBounds,
    /// A host `mmap`/`mprotect` failed with `ENOMEM` (typically `vm.max_map_count` pressure).
    OutOfMemory,
    /// A host `mmap`/`mprotect` failed with a non-`ENOMEM` errno.
    HostError,
}

#[inline]
fn combine_arena_err(a: ArenaOpResult, b: ArenaOpResult) -> ArenaOpResult {
    match (a, b) {
        (ArenaOpResult::HostError, _) | (_, ArenaOpResult::HostError) => ArenaOpResult::HostError,
        (ArenaOpResult::OutOfMemory, _) | (_, ArenaOpResult::OutOfMemory) => {
            ArenaOpResult::OutOfMemory
        }
        (ArenaOpResult::OutOfBounds, _) | (_, ArenaOpResult::OutOfBounds) => {
            ArenaOpResult::OutOfBounds
        }
        (ArenaOpResult::Ok, ArenaOpResult::Ok) => ArenaOpResult::Ok,
    }
}

#[inline]
fn arena_err_from_os() -> ArenaOpResult {
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ENOMEM) => ArenaOpResult::OutOfMemory,
        _ => ArenaOpResult::HostError,
    }
}

#[cfg(test)]
thread_local! {
    /// Thread-local fault injection counter for testing host `vm.max_map_count` (`ENOMEM`)
    /// recovery without perturbing parallel test threads.
    static INJECT_ENOMEM_COUNT: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn take_injected_enomem() -> bool {
    INJECT_ENOMEM_COUNT.with(|c| {
        let n = c.get();
        if n > 0 {
            c.set(n - 1);
            true
        } else {
            false
        }
    })
}

#[cfg(not(test))]
#[inline]
fn take_injected_enomem() -> bool {
    false
}

/// Overwrites `[addr, addr + len)` inside a reserved Direct Arena window with `PROT_NONE`,
/// bypassing test `ENOMEM` injection (used by whole-arena `unmirror_all` and `evict_all_retained`,
/// which strictly collapse or preserve host VMA count).
fn reset_prot_none_raw(addr: u64, len: u64) -> bool {
    // SAFETY: `[addr, addr + len)` lies within an active `ArenaLease`'s reserved window;
    // `MAP_FIXED` atomically replaces only that slice with `PROT_NONE` without releasing the block.
    let ptr = unsafe {
        libc::mmap(
            addr as *mut libc::c_void,
            len as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    ptr != libc::MAP_FAILED
}

/// Overwrites `[addr, addr + len)` inside a reserved Direct Arena window with `PROT_NONE`,
/// distinguishing host `ENOMEM` (from splitting a mirrored VMA at `vm.max_map_count`) from other
/// OS errors.
fn reset_prot_none_checked(addr: u64, len: u64) -> ArenaOpResult {
    if take_injected_enomem() {
        return ArenaOpResult::OutOfMemory;
    }
    if reset_prot_none_raw(addr, len) {
        ArenaOpResult::Ok
    } else {
        arena_err_from_os()
    }
}

/// Applies `mprotect(target, len, hp)` inside a reserved Direct Arena window, distinguishing host
/// `ENOMEM` from other OS errors.
///
/// # Safety
/// `[target, target + len)` must lie within an active `ArenaLease`'s usable interior and `hp`
/// must never include `PROT_EXEC`.
unsafe fn host_mprotect_checked(
    target: *mut libc::c_void,
    len: usize,
    hp: libc::c_int,
) -> ArenaOpResult {
    if take_injected_enomem() {
        return ArenaOpResult::OutOfMemory;
    }
    if unsafe { libc::mprotect(target, len, hp) } == 0 {
        ArenaOpResult::Ok
    } else {
        arena_err_from_os()
    }
}

impl ArenaPool {
    #[cfg(test)]
    fn new_for_test(is_39bit: bool, soft_cap: u64) -> Self {
        Self {
            configured: true,
            is_39bit,
            host_max_order: if is_39bit {
                MAX_ORDER_39BIT
            } else {
                MAX_ORDER_48BIT
            },
            soft_cap,
            next_sb_id: 1,
            total_reserved: 0,
            superblocks: Vec::new(),
        }
    }

    fn ensure_configured(&mut self) {
        if self.configured {
            return;
        }
        self.configured = true;
        self.is_39bit = host_is_39bit();
        if self.is_39bit {
            self.host_max_order = MAX_ORDER_39BIT;
            self.soft_cap = POOL_SOFT_CAP_39BIT;
        } else {
            self.host_max_order = MAX_ORDER_48BIT;
            self.soft_cap = POOL_SOFT_CAP_48BIT;
        }
    }

    fn try_acquire_existing(&mut self, want_order: usize) -> Option<(usize, u64)> {
        // Best-fit across superblocks: prefer the shortest contiguous free run >= want_slots so
        // larger pristine superblocks stay intact for elastic growth and idle reclamation.
        let want_slots = 1usize << want_order;
        let (sb_idx, _) = self
            .superblocks
            .iter()
            .enumerate()
            .filter_map(|(i, sb)| {
                sb.smallest_free_run(want_slots)
                    .map(|(_, run_len)| (i, run_len))
            })
            .min_by_key(|&(_, run_len)| run_len)?;
        let sb = &mut self.superblocks[sb_idx];
        let base = sb.alloc(want_order)?;
        Some((sb.id, base))
    }

    fn try_acquire_with<F, H>(
        &mut self,
        size: u64,
        reserve_fn: F,
        free_va_39bit_fn: H,
    ) -> Option<(usize, u64, usize)>
    where
        F: Fn(u64) -> Option<u64>,
        H: FnOnce() -> Option<u64>,
    {
        self.ensure_configured();
        let want_order = order_for_size(size)?;
        if want_order > self.host_max_order {
            return None;
        }
        if let Some((sb_id, base)) = self.try_acquire_existing(want_order) {
            return Some((sb_id, base, want_order));
        }

        // Lazy superblock reservation on demand within soft cap and host VA headroom floor.
        let remaining = self.soft_cap.saturating_sub(self.total_reserved);
        if remaining < size {
            return None;
        }
        let max_sb_bytes = if self.is_39bit {
            let headroom_cap = free_va_39bit_fn().map_or(remaining, |free_va| {
                free_va.saturating_sub(HOST_VA_HEADROOM_FLOOR_39BIT + 2 * GUARD_BYTES)
            });
            remaining.min(headroom_cap)
        } else {
            remaining
        };
        if max_sb_bytes < size {
            return None;
        }

        for ord in (want_order..=self.host_max_order).rev() {
            let sb_size = order_size(ord);
            if sb_size > max_sb_bytes {
                continue;
            }
            if let Some(sb_base) = reserve_fn(sb_size) {
                let id = self.next_sb_id;
                self.next_sb_id += 1;
                let mut sb = Superblock::new(id, sb_base, ord);
                let base = sb.alloc(want_order)?;
                self.superblocks.push(sb);
                self.total_reserved += sb_size;
                crate::debug::log(format_args!(
                    "direct_arena pool reserved {} GiB superblock #{id} at {sb_base:#x} (total {} GiB / {} GiB)",
                    sb_size >> 30,
                    self.total_reserved >> 30,
                    self.soft_cap >> 30,
                ));
                return Some((id, base, want_order));
            }
        }
        None
    }

    fn try_acquire(&mut self, size: u64) -> Option<(usize, u64, usize)> {
        if !host_page_eligible() {
            return None;
        }
        self.try_acquire_with(size, reserve_superblock_raw, probe_free_va_39bit)
    }

    /// Whether admitting a newborn process for `size` bytes leaves comfortable (`>= 25%` of
    /// `soft_cap`) free pool budget without consuming scarce headroom needed by warm or growing
    /// processes.
    fn has_newborn_headroom(&mut self, size: u64) -> bool {
        if size >= NEWBORN_MAX_IMMEDIATE_SIZE {
            return false;
        }
        self.ensure_configured();
        let Some(want_order) = order_for_size(size) else {
            return false;
        };
        if want_order > self.host_max_order {
            return false;
        }
        let in_use: u64 = self
            .superblocks
            .iter()
            .map(|sb| sb.allocated_bytes + sb.poisoned_bytes)
            .sum();
        let remaining_after = self.soft_cap.saturating_sub(in_use.saturating_add(size));
        remaining_after >= self.soft_cap / 4
    }

    fn try_grow_in_place(
        &mut self,
        sb_id: usize,
        base: u64,
        cur_order: usize,
        target_size: u64,
    ) -> Option<usize> {
        self.ensure_configured();
        let target_order = order_for_size(target_size)?;
        if target_order <= cur_order || target_order > self.host_max_order {
            return None;
        }
        let sb = self.superblocks.iter_mut().find(|sb| sb.id == sb_id)?;
        sb.try_grow_in_place(base, cur_order, target_order)
            .then_some(target_order)
    }

    fn release(&mut self, sb_id: usize, base: u64, order: usize) {
        if let Some(sb) = self.superblocks.iter_mut().find(|sb| sb.id == sb_id) {
            sb.release(base, order);
        }
    }

    fn mark_poisoned(&mut self, sb_id: usize, order: usize) {
        if let Some(sb) = self.superblocks.iter_mut().find(|sb| sb.id == sb_id) {
            sb.mark_poisoned(order);
        }
    }

    /// Detaches completely idle secondary superblocks for off-lock `munmap`. Retains all in-use
    /// or poisoned superblocks, or one primary (largest) superblock if all are idle so the next
    /// `execve` hits the pool immediately without a host `mmap`.
    fn take_idle_secondary_superblocks(&mut self) -> Vec<(u64, u64)> {
        if self.superblocks.len() <= 1 {
            return Vec::new();
        }
        let has_active = self.superblocks.iter().any(|sb| !sb.is_reclaimable());
        let keep_id = if has_active {
            None
        } else {
            self.superblocks
                .iter()
                .max_by(|a, b| a.size.cmp(&b.size).then_with(|| b.id.cmp(&a.id)))
                .map(|sb| sb.id)
        };
        let mut unmap = Vec::new();
        let mut retained = Vec::with_capacity(self.superblocks.len());
        for sb in self.superblocks.drain(..) {
            if sb.is_reclaimable() && keep_id != Some(sb.id) {
                self.total_reserved -= sb.size;
                unmap.push((sb.base, sb.size));
            } else {
                retained.push(sb);
            }
        }
        self.superblocks = retained;
        unmap
    }
}

/// Releases completely idle secondary Direct Arena superblocks back to the host OS.
/// Called during [`crate::Machine::trim_memory`] outside the BKL.
pub(crate) fn trim_idle_superblocks() -> usize {
    let to_unmap = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.take_idle_secondary_superblocks()
    };
    let count = to_unmap.len();
    for (base, size) in to_unmap {
        unmap_superblock_raw(base, size);
    }
    if count > 0 {
        crate::debug::log(format_args!(
            "direct_arena: reclaimed {count} idle secondary superblock(s)"
        ));
    }
    count
}

struct SegChunk {
    id: usize,
    sb_id: usize,
    base: u64,
    free_mask: u32,
    poisoned_mask: u32,
}

impl SegChunk {
    fn new(id: usize, sb_id: usize, base: u64) -> Self {
        Self {
            id,
            sb_id,
            base,
            free_mask: SEG_CHUNK_ALL_FREE,
            poisoned_mask: 0,
        }
    }

    #[inline]
    fn slot_host_base(&self, slot: u8) -> u64 {
        self.base + GUARD_BYTES + (slot as u64) * SEG_STRIDE
    }

    fn alloc_slot(&mut self) -> Option<(u8, u64)> {
        if self.free_mask == 0 {
            return None;
        }
        let slot = self.free_mask.trailing_zeros() as u8;
        self.free_mask &= !(1u32 << slot);
        Some((slot, self.slot_host_base(slot)))
    }

    fn release_slot(&mut self, slot: u8, poisoned: bool) -> bool {
        let bit = 1u32 << slot;
        debug_assert!(self.free_mask & bit == 0 && self.poisoned_mask & bit == 0);
        if poisoned {
            self.poisoned_mask |= bit;
        } else {
            self.free_mask |= bit;
        }
        self.free_mask == SEG_CHUNK_ALL_FREE && self.poisoned_mask == 0
    }
}

struct SegPool {
    next_id: usize,
    chunks: Vec<SegChunk>,
}

impl SegPool {
    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            next_id: 1,
            chunks: Vec::new(),
        }
    }

    fn alloc_existing(&mut self) -> Option<(usize, u8, u64)> {
        for chunk in &mut self.chunks {
            if let Some((slot, host_base)) = chunk.alloc_slot() {
                return Some((chunk.id, slot, host_base));
            }
        }
        None
    }

    fn insert_and_alloc(&mut self, sb_id: usize, base: u64) -> (usize, u8, u64) {
        let id = self.next_id;
        self.next_id += 1;
        let mut chunk = SegChunk::new(id, sb_id, base);
        let (slot, host_base) = chunk
            .alloc_slot()
            .expect("fresh SegChunk has 31 free slots");
        self.chunks.push(chunk);
        (id, slot, host_base)
    }

    fn release_slot(&mut self, chunk_id: usize, slot: u8, poisoned: bool) -> Option<(usize, u64)> {
        let idx = self.chunks.iter().position(|c| c.id == chunk_id)?;
        if self.chunks[idx].release_slot(slot, poisoned) {
            let chunk = self.chunks.swap_remove(idx);
            Some((chunk.sb_id, chunk.base))
        } else {
            None
        }
    }
}

static SEG_POOL: Mutex<SegPool> = Mutex::new(SegPool {
    next_id: 1,
    chunks: Vec::new(),
});

/// Acquires one `128 MiB` guarded host segment slot from [`SEG_POOL`], lazily carving an order-0
/// `4 GiB` [`SegChunk`] from [`POOL`] when all existing chunks are full. Never holds [`POOL`]
/// while locking [`SEG_POOL`].
fn seg_pool_acquire() -> Option<(usize, u8, u64)> {
    {
        let mut sp = SEG_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = sp.alloc_existing() {
            return Some(slot);
        }
    }
    let (sb_id, chunk_base) = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let (sb_id, base, _order) = pool.try_acquire(MIN_ARENA_SIZE)?;
        (sb_id, base)
    };
    let mut sp = SEG_POOL.lock().unwrap_or_else(|e| e.into_inner());
    Some(sp.insert_and_alloc(sb_id, chunk_base))
}

/// Releases one `128 MiB` sparse segment slot back to [`SEG_POOL`], returning completely idle
/// non-poisoned `4 GiB` [`SegChunk`]s back to [`POOL`] for buddy coalescing and `trim_memory`
/// superblock reclamation.
fn seg_pool_release(chunk_id: usize, slot: u8, poisoned: bool) {
    let empty_chunk = {
        let mut sp = SEG_POOL.lock().unwrap_or_else(|e| e.into_inner());
        sp.release_slot(chunk_id, slot, poisoned)
    };
    if let Some((sb_id, chunk_base)) = empty_chunk {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.release(sb_id, chunk_base, 0);
    }
}

#[cfg(test)]
fn seg_pool_stats_for_test() -> (usize, usize) {
    let sp = SEG_POOL.lock().unwrap_or_else(|e| e.into_inner());
    let in_use: usize = sp
        .chunks
        .iter()
        .map(|c| SLOTS_PER_SEG_CHUNK - (c.free_mask.count_ones() as usize))
        .sum();
    (sp.chunks.len(), in_use)
}

/// Whether the buddy pool currently has enough free VA budget (`>= 25%` of `soft_cap` after
/// `size`, and `size < NEWBORN_MAX_IMMEDIATE_SIZE`) to admit a newborn process immediately.
pub(crate) fn has_newborn_headroom(size: u64) -> bool {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.has_newborn_headroom(size)
}

#[cfg(test)]
static FORK_PROMOTIONS_FOR_TEST: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn note_fork_promotion_for_test() {
    FORK_PROMOTIONS_FOR_TEST.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
fn fork_promotions_for_test() -> u64 {
    FORK_PROMOTIONS_FOR_TEST.load(Ordering::Relaxed)
}

#[cfg(test)]
fn pool_stats_for_test() -> (usize, u64, u64) {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.ensure_configured();
    let allocated: u64 = pool.superblocks.iter().map(|s| s.allocated_bytes).sum();
    (pool.superblocks.len(), pool.total_reserved, allocated)
}

#[cfg(test)]
fn pool_soft_cap_for_test() -> u64 {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.ensure_configured();
    pool.soft_cap
}

/// Maximum size of a single retained slab arena mapping (`256 KiB` = 64 host pages).
pub(crate) const RETAINED_MAX_ENTRY_LEN: u64 = 256 * 1024;
/// Maximum number of retained `PROT_NONE` slab arena mappings per `ArenaLease`.
const RETAINED_MAX_ENTRIES: usize = 32;
/// Maximum total bytes of retained `PROT_NONE` slab arena mappings per `ArenaLease` (`2 MiB`).
const RETAINED_MAX_BYTES: u64 = 2 * 1024 * 1024;

struct RetainedArenaSlab {
    len: u64,
    fd: i32,
    fd_offset: u64,
    seq: u64,
    owner: Arc<dyn Any + Send + Sync>,
}

/// Shared interval tracker for non-`PROT_NONE` mirrored sub-ranges inside either Window 0
/// (`[GUARD_BYTES, size - GUARD_BYTES)`) or a `128 MiB` [`SparseSegLease`] (`[0, 128 MiB)`).
#[derive(Default)]
struct MirrorMap {
    intervals: RefCell<BTreeMap<u64, (u64, libc::c_int)>>,
}

impl MirrorMap {
    #[inline]
    fn len(&self) -> usize {
        self.intervals.borrow().len()
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.intervals.borrow().is_empty()
    }

    #[inline]
    fn clear(&self) {
        self.intervals.borrow_mut().clear();
    }

    fn note(&self, mut lo: u64, mut hi: u64, hp: libc::c_int) {
        let mut map = self.intervals.borrow_mut();
        let first = map.range(..lo).next_back().map_or(lo, |(&s, _)| s);
        let overlaps: Vec<(u64, u64, libc::c_int)> = map
            .range(first..=hi)
            .filter(|&(&s, &(e, _))| e >= lo && s <= hi)
            .map(|(&s, &(e, old_hp))| (s, e, old_hp))
            .collect();
        for (s, e, old_hp) in overlaps {
            if (e == lo || s == hi) && old_hp != hp {
                continue;
            }
            map.remove(&s);
            if old_hp == hp {
                lo = lo.min(s);
                hi = hi.max(e);
            } else {
                if s < lo {
                    map.insert(s, (lo, old_hp));
                }
                if hi < e {
                    map.insert(hi, (e, old_hp));
                }
            }
        }
        map.insert(lo, (hi, hp));
    }

    fn remove(&self, lo: u64, hi: u64) {
        let mut map = self.intervals.borrow_mut();
        let first = map.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
        let overlaps: Vec<(u64, u64, libc::c_int)> = map
            .range(first..hi)
            .filter(|&(&s, &(e, _))| e > lo && s < hi)
            .map(|(&s, &(e, hp))| (s, e, hp))
            .collect();
        for (s, e, hp) in overlaps {
            map.remove(&s);
            let cut_lo = lo.max(s);
            let cut_hi = hi.min(e);
            if s < cut_lo {
                map.insert(s, (cut_lo, hp));
            }
            if cut_hi < e {
                map.insert(cut_hi, (e, hp));
            }
        }
    }

    fn is_covered(&self, lo: u64, end: u64, need_hp: libc::c_int) -> bool {
        let map = self.intervals.borrow();
        let mut cur = lo;
        let first = map.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
        for (&s, &(e, hp)) in map.range(first..end) {
            if e <= cur {
                continue;
            }
            if s > cur || (hp & need_hp) != need_hp {
                return false;
            }
            cur = e;
            if cur >= end {
                return true;
            }
        }
        cur >= end
    }

    fn protect_range(&self, host_base: u64, lo: u64, end: u64, hp: libc::c_int) -> ArenaOpResult {
        /// Maximum contiguous already-matching mirrored gap bridged into a single `mprotect`
        /// syscall so sparse CoW upgrades collapse without walking huge unchanged regions or
        /// ever crossing unmirrored `PROT_NONE` holes.
        const PROTECT_BRIDGE_MAX: u64 = 64 * 1024;
        /// Pending contiguous `mprotect` span `[lo, dirty_hi)` plus the contiguous mirrored
        /// frontier `contig_hi` (which may extend past `dirty_hi` across already-`hp` intervals).
        #[derive(Clone, Copy)]
        struct ProtectBatch {
            lo: u64,
            dirty_hi: u64,
            contig_hi: u64,
        }
        let mut updated = Vec::new();
        let mut err = ArenaOpResult::Ok;
        {
            let map = self.intervals.borrow();
            let first = map.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
            let mut batch: Option<ProtectBatch> = None;
            let mut flush_batch = |batch: &mut Option<ProtectBatch>| -> bool {
                let Some(b) = batch.take() else {
                    return true;
                };
                // SAFETY: `[host_base + b.lo, host_base + b.dirty_hi)` consists solely of currently
                // mirrored contiguous sub-intervals inside an active window/segment and `hp`
                // never grants EXEC.
                let res = unsafe {
                    host_mprotect_checked(
                        (host_base + b.lo) as *mut libc::c_void,
                        (b.dirty_hi - b.lo) as usize,
                        hp,
                    )
                };
                if res == ArenaOpResult::Ok {
                    updated.push((b.lo, b.dirty_hi));
                    true
                } else {
                    err = combine_arena_err(err, res);
                    res != ArenaOpResult::OutOfMemory
                }
            };
            for (&s, &(e, old_hp)) in map.range(first..end) {
                let sub_lo = lo.max(s);
                let sub_hi = end.min(e);
                if sub_lo >= sub_hi {
                    continue;
                }
                if old_hp == hp {
                    if let Some(mut b) = batch {
                        if sub_lo == b.contig_hi && sub_hi - b.dirty_hi <= PROTECT_BRIDGE_MAX {
                            b.contig_hi = sub_hi;
                            batch = Some(b);
                        } else if !flush_batch(&mut batch) {
                            break;
                        }
                    }
                    continue;
                }
                match batch {
                    Some(mut b) if sub_lo == b.contig_hi => {
                        b.dirty_hi = sub_hi;
                        b.contig_hi = sub_hi;
                        batch = Some(b);
                    }
                    Some(_) => {
                        if !flush_batch(&mut batch) {
                            break;
                        }
                        batch = Some(ProtectBatch {
                            lo: sub_lo,
                            dirty_hi: sub_hi,
                            contig_hi: sub_hi,
                        });
                    }
                    None => {
                        batch = Some(ProtectBatch {
                            lo: sub_lo,
                            dirty_hi: sub_hi,
                            contig_hi: sub_hi,
                        });
                    }
                }
            }
            let _ = flush_batch(&mut batch);
        }
        for (sub_lo, sub_hi) in updated {
            self.note(sub_lo, sub_hi, hp);
        }
        err
    }

    fn unmirror_range(&self, host_base: u64, lo_bound: u64, end: u64) -> ArenaOpResult {
        self.unmirror_with(lo_bound, end, |lo, hi| {
            reset_prot_none_checked(host_base + lo, hi - lo)
        })
    }

    fn unmirror_with(
        &self,
        lo_bound: u64,
        end: u64,
        mut clear_span: impl FnMut(u64, u64) -> ArenaOpResult,
    ) -> ArenaOpResult {
        let mut err = ArenaOpResult::Ok;
        let mut map = self.intervals.borrow_mut();
        let first = map
            .range(..=lo_bound)
            .next_back()
            .map_or(lo_bound, |(&s, _)| s);
        let overlaps: Vec<(u64, u64, libc::c_int)> = map
            .range(first..end)
            .filter(|&(&s, &(e, _))| e > lo_bound && s < end)
            .map(|(&s, &(e, hp))| (s, e, hp))
            .collect();
        for (s, e, hp) in overlaps {
            let lo = lo_bound.max(s);
            let hi = end.min(e);
            if lo < hi {
                let res = clear_span(lo, hi);
                if res != ArenaOpResult::Ok {
                    err = combine_arena_err(err, res);
                    if res == ArenaOpResult::OutOfMemory {
                        break;
                    }
                    continue;
                }
            }
            map.remove(&s);
            if s < lo {
                map.insert(s, (lo, hp));
            }
            if hi < e {
                map.insert(hi, (e, hp));
            }
        }
        err
    }

    /// Ensures `[lo, end)` is mirrored with at least host protection `hp`: skips sub-intervals
    /// already covering `hp` (`(old_hp & hp) == hp`, never downgrading existing RW mirrors on read
    /// faults), upgrades existing `shared` mirrors in-place via `mprotect` (falling back to
    /// `map_gap` on `HostError`), and calls `map_gap` only for unmirrored holes (or non-shared
    /// upgrades). Caller guarantees `[host_base + lo, host_base + end)` lies inside the active
    /// window/segment and the underlying VMA backing has not been replaced without a prior
    /// `unmirror`.
    fn ensure_mirrored_range(
        &self,
        host_base: u64,
        lo: u64,
        end: u64,
        hp: libc::c_int,
        shared: bool,
        mut map_gap: impl FnMut(u64, u64) -> ArenaOpResult,
    ) -> ArenaOpResult {
        let overlaps: Vec<(u64, u64, libc::c_int)> = {
            let map = self.intervals.borrow();
            let first = map.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
            map.range(first..end)
                .filter(|&(&s, &(e, _))| e > lo && s < end)
                .map(|(&s, &(e, old_hp))| (s, e, old_hp))
                .collect()
        };
        let mut cur = lo;
        let mut err = ArenaOpResult::Ok;
        for (s, e, old_hp) in overlaps {
            let ov_lo = cur.max(s);
            let ov_hi = end.min(e);
            if cur < ov_lo {
                let res = map_gap(cur, ov_lo);
                if res == ArenaOpResult::OutOfMemory {
                    return ArenaOpResult::OutOfMemory;
                }
                err = combine_arena_err(err, res);
            }
            if ov_lo < ov_hi && (old_hp & hp) != hp {
                let res = if shared {
                    // SAFETY: `[host_base + ov_lo, host_base + ov_hi)` is a currently mirrored
                    // sub-interval inside this active window/segment and `hp` never grants EXEC.
                    let pr = unsafe {
                        host_mprotect_checked(
                            (host_base + ov_lo) as *mut libc::c_void,
                            (ov_hi - ov_lo) as usize,
                            hp,
                        )
                    };
                    match pr {
                        ArenaOpResult::Ok => {
                            self.note(ov_lo, ov_hi, hp);
                            ArenaOpResult::Ok
                        }
                        ArenaOpResult::HostError => map_gap(ov_lo, ov_hi),
                        other => other,
                    }
                } else {
                    map_gap(ov_lo, ov_hi)
                };
                if res == ArenaOpResult::OutOfMemory {
                    return ArenaOpResult::OutOfMemory;
                }
                err = combine_arena_err(err, res);
            }
            cur = cur.max(ov_hi);
        }
        if cur < end {
            let res = map_gap(cur, end);
            if res == ArenaOpResult::OutOfMemory {
                return ArenaOpResult::OutOfMemory;
            }
            err = combine_arena_err(err, res);
        }
        err
    }
}

/// Disjoint coalesced `[lo, hi)` byte-offset intervals inside `[0, ARENA_SEG_SIZE)`.
#[derive(Default)]
struct IntervalSet {
    ranges: BTreeMap<u64, u64>,
}

impl IntervalSet {
    #[inline]
    fn overlaps(&self, lo: u64, hi: u64) -> bool {
        if self.ranges.is_empty() || lo >= hi {
            return false;
        }
        self.ranges
            .range(..hi)
            .next_back()
            .is_some_and(|(_, &e)| e > lo)
    }

    fn insert(&mut self, mut lo: u64, mut hi: u64) {
        if lo >= hi {
            return;
        }
        let first = self.ranges.range(..lo).next_back().map_or(lo, |(&s, _)| s);
        let overlaps: Vec<(u64, u64)> = self
            .ranges
            .range(first..=hi)
            .filter(|&(&s, &e)| e >= lo && s <= hi)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in overlaps {
            self.ranges.remove(&s);
            lo = lo.min(s);
            hi = hi.max(e);
        }
        self.ranges.insert(lo, hi);
    }

    fn remove(&mut self, lo: u64, hi: u64) {
        if self.ranges.is_empty() || lo >= hi {
            return;
        }
        let first = self.ranges.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
        let overlaps: Vec<(u64, u64)> = self
            .ranges
            .range(first..hi)
            .filter(|&(&s, &e)| e > lo && s < hi)
            .map(|(&s, &e)| (s, e))
            .collect();
        for (s, e) in overlaps {
            self.ranges.remove(&s);
            if s < lo {
                self.ranges.insert(s, lo);
            }
            if hi < e {
                self.ranges.insert(hi, e);
            }
        }
    }
}

/// Unified `128 MiB` `SegMemfd` pre-mapped as `PROT_NONE` across a [`SparseSegLease`], allowing
/// 1:1 offset-aligned anonymous VMAs to mirror and unmirror via pure `mprotect(2)` and merge
/// into contiguous host VMAs.
struct UnifiedSegMap {
    seg_id: u64,
    /// Pins the `memfd` inode alive while `[host_base, host_base + ARENA_SEG_SIZE)` is mapped.
    _fd: Arc<OwnedFd>,
    /// Sub-intervals currently NOT backed by `(seg_id, rel)` (overwritten by external `mmap`s
    /// such as CoW borrows, shared files, or `mremap`-shifted VMAs). Empty in the common case.
    non_unified: IntervalSet,
}

/// Host fd-mirroring parameters shared across Window 0 and Layer 2 sparse segment helpers.
#[derive(Clone, Copy)]
struct FdMirror<'a> {
    fd: i32,
    offset: u64,
    hp: libc::c_int,
    shared: bool,
    /// Present when backed by a 1:1 offset-aligned [`SegMemfd`] (`(seg_id, fd)`).
    unified: Option<(u64, &'a Arc<OwnedFd>)>,
}

impl<'a> FdMirror<'a> {
    #[inline]
    fn at_delta(self, delta: u64) -> Self {
        Self {
            offset: self.offset + delta,
            ..self
        }
    }

    #[inline]
    fn mmap_flags(self) -> libc::c_int {
        if self.shared {
            libc::MAP_SHARED | libc::MAP_FIXED
        } else {
            libc::MAP_PRIVATE | libc::MAP_FIXED
        }
    }
}

/// One leased `128 MiB` host segment slot (flanked by exclusive `±64 KiB` `PROT_NONE` guards
/// inside a `4 GiB` [`SegChunk`]) mirroring `[guest_seg << 27, (guest_seg + 1) << 27)`.
struct SparseSegLease {
    chunk_id: usize,
    slot_idx: u8,
    guest_seg: u64,
    host_base: u64,
    /// Relative `[0, ARENA_SEG_SIZE)` mirrored sub-intervals.
    mirrored: MirrorMap,
    /// Optional unified `128 MiB` `SegMemfd` backing mapped over `[host_base, host_base + 128 MiB)`.
    unified: RefCell<Option<UnifiedSegMap>>,
}

impl SparseSegLease {
    fn unmirror_all(&self) -> bool {
        if self.mirrored.is_empty() && self.unified.borrow().is_none() {
            return true;
        }
        if !reset_prot_none_raw(self.host_base, ARENA_SEG_SIZE) {
            return false;
        }
        self.mirrored.clear();
        *self.unified.borrow_mut() = None;
        true
    }

    /// Lazily maps `fd` across `[host_base, host_base + ARENA_SEG_SIZE)` as `PROT_NONE` once
    /// when `self.mirrored` is empty, enabling zero-`mmap` `mprotect` mirroring for all 1:1
    /// anonymous VMAs in this segment.
    fn bind_unified_if_ready(&self, seg_id: u64, fd: &Arc<OwnedFd>) -> ArenaOpResult {
        if self
            .unified
            .borrow()
            .as_ref()
            .is_some_and(|u| u.seg_id == seg_id)
        {
            return ArenaOpResult::Ok;
        }
        if !self.mirrored.is_empty() {
            return ArenaOpResult::Ok;
        }
        if take_injected_enomem() {
            return ArenaOpResult::OutOfMemory;
        }
        // SAFETY: `[self.host_base, self.host_base + ARENA_SEG_SIZE)` is this leased `128 MiB`
        // slot, `self.mirrored` is empty, and `fd` is a valid `128 MiB` `SegMemfd`.
        let ptr = unsafe {
            libc::mmap(
                self.host_base as *mut libc::c_void,
                ARENA_SEG_SIZE as usize,
                libc::PROT_NONE,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return arena_err_from_os();
        }
        *self.unified.borrow_mut() = Some(UnifiedSegMap {
            seg_id,
            _fd: Arc::clone(fd),
            non_unified: IntervalSet::default(),
        });
        ArenaOpResult::Ok
    }

    fn mirror_fd_rel(&self, rel_lo: u64, len: u64, spec: FdMirror<'_>) -> ArenaOpResult {
        let rel_hi = rel_lo + len;
        let target = (self.host_base + rel_lo) as *mut libc::c_void;
        let mut is_unified_match = false;
        if spec.shared
            && let Some((seg_id, ufd)) = spec.unified
            && spec.offset == rel_lo
        {
            let bind_res = self.bind_unified_if_ready(seg_id, ufd);
            if bind_res != ArenaOpResult::Ok {
                return bind_res;
            }
            let unified = self.unified.borrow();
            if let Some(u) = unified.as_ref()
                && u.seg_id == seg_id
            {
                if !u.non_unified.overlaps(rel_lo, rel_hi) {
                    // SAFETY: `[target, target + len)` is mapped 1:1 to `u._fd` at `rel_lo` and
                    // `spec.hp` never grants EXEC.
                    let res = unsafe { host_mprotect_checked(target, len as usize, spec.hp) };
                    if res == ArenaOpResult::Ok {
                        LAYER2_UNIFIED_MPROT.fetch_add(1, Ordering::Relaxed);
                        self.mirrored.note(rel_lo, rel_hi, spec.hp);
                    }
                    return res;
                }
                is_unified_match = true;
            }
        }
        if take_injected_enomem() {
            return ArenaOpResult::OutOfMemory;
        }
        // SAFETY: `[self.host_base + rel_lo, self.host_base + rel_hi)` lies inside this `128 MiB`
        // segment slot, `spec.fd` is valid, and `spec.hp` never grants EXEC.
        let ptr = unsafe {
            libc::mmap(
                target,
                len as usize,
                spec.hp,
                spec.mmap_flags(),
                spec.fd,
                spec.offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return arena_err_from_os();
        }
        if let Some(u) = self.unified.borrow_mut().as_mut() {
            if is_unified_match {
                // Restored unified backing over a sub-range previously overwritten externally.
                u.non_unified.remove(rel_lo, rel_hi);
            } else {
                u.non_unified.insert(rel_lo, rel_hi);
            }
        }
        LAYER2_EXTERNAL_MMAP.fetch_add(1, Ordering::Relaxed);
        self.mirrored.note(rel_lo, rel_hi, spec.hp);
        ArenaOpResult::Ok
    }

    fn ensure_mirrored_fd_rel(&self, rel_lo: u64, len: u64, spec: FdMirror<'_>) -> ArenaOpResult {
        self.mirrored.ensure_mirrored_range(
            self.host_base,
            rel_lo,
            rel_lo + len,
            spec.hp,
            spec.shared,
            |a, b| self.mirror_fd_rel(a, b - a, spec.at_delta(a - rel_lo)),
        )
    }

    fn unmirror_rel(&self, lo_bound: u64, end: u64) -> ArenaOpResult {
        let mut unified = self.unified.borrow_mut();
        self.mirrored.unmirror_with(lo_bound, end, |lo, hi| {
            let use_mprotect = unified
                .as_ref()
                .is_some_and(|u| !u.non_unified.overlaps(lo, hi));
            if use_mprotect {
                // SAFETY: `[host_base + lo, host_base + hi)` is backed by `u._fd` at `lo`.
                let r = unsafe {
                    host_mprotect_checked(
                        (self.host_base + lo) as *mut libc::c_void,
                        (hi - lo) as usize,
                        libc::PROT_NONE,
                    )
                };
                if r == ArenaOpResult::Ok {
                    LAYER2_UNIFIED_MPROT.fetch_add(1, Ordering::Relaxed);
                }
                r
            } else {
                let r = reset_prot_none_checked(self.host_base + lo, hi - lo);
                if r == ArenaOpResult::Ok
                    && let Some(u) = unified.as_mut()
                {
                    u.non_unified.insert(lo, hi);
                }
                r
            }
        })
    }
}

impl Drop for SparseSegLease {
    fn drop(&mut self) {
        let ok = self.unmirror_all();
        if !ok {
            crate::debug::log(format_args!(
                "direct_arena: sparse seg unmirror_all failed for chunk #{} slot {} ({:#x}); poisoning slot",
                self.chunk_id, self.slot_idx, self.host_base
            ));
        }
        seg_pool_release(self.chunk_id, self.slot_idx, !ok);
    }
}

/// Exclusive ownership of one power-of-two buddy-allocated Direct Arena Window 0 (`[base, base +
/// size)` with usable mirror interior `[GUARD_BYTES, size - GUARD_BYTES)`) plus optional Layer 2
/// `128 MiB` sparse high-VA segments backed by [`SEG_POOL`].
///
/// Tracks mirrored `[start, end)` guest VA intervals so teardown (`Drop`) and `unmirror` only
/// remap intervals that were actually mirrored back to `PROT_NONE`, never `munmap`ping the
/// reserved superblock. Also holds a small bounded cache of recently unmapped slab-backed
/// `PROT_NONE` mappings in Window 0 so hot `mmap`/`munmap` churn reuses the existing host VMA via
/// `mprotect(2)` instead of `mmap(MAP_FIXED)` + `fallocate(FALLOC_FL_PUNCH_HOLE)`.
pub(crate) struct ArenaLease {
    sb_id: usize,
    base: u64,
    size: u64,
    order: usize,
    /// Window 0 disjoint sorted `[start, end)` guest VA intervals currently mapped non-`PROT_NONE`.
    mirrored: MirrorMap,
    /// Disjoint from `mirrored`: recently unmapped slab-backed `MAP_SHARED` `PROT_NONE` mappings
    /// (already zeroed) ready for O(1) `mprotect` reuse at the same guest VA in Window 0.
    retained: RefCell<BTreeMap<u64, RetainedArenaSlab>>,
    retained_bytes: RefCell<u64>,
    retained_seq: RefCell<u64>,
    /// Active Layer 2 sparse `128 MiB` high-VA segments keyed by hash slot `0..ARENA_SEG_SLOTS`.
    sparse_segs: RefCell<HashMap<usize, SparseSegLease>>,
    /// Pinned heap-allocated C-ABI sparse segment table exposed to JIT threads and `guard.c`.
    /// Lazily allocated on the first sparse segment and mutated only while sibling threads are
    /// quiesced.
    seg_table: Option<Box<ArenaSegTable>>,
}

impl ArenaLease {
    pub(crate) fn try_acquire(size: u64) -> Option<Self> {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let (sb_id, base, order) = pool.try_acquire(size)?;
        if !LOGGED_FIRST_ACTIVATE.swap(true, Ordering::Relaxed) {
            crate::debug::log(format_args!(
                "direct_arena=1 ARENA_BASE={base:#x} size={} GiB sb={sb_id}",
                size >> 30
            ));
        }
        ACTIVE_LEASES.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            sb_id,
            base,
            size,
            order,
            mirrored: MirrorMap::default(),
            retained: RefCell::new(BTreeMap::new()),
            retained_bytes: RefCell::new(0),
            retained_seq: RefCell::new(0),
            sparse_segs: RefCell::new(HashMap::new()),
            seg_table: None,
        })
    }

    #[inline]
    pub(crate) fn base(&self) -> u64 {
        self.base
    }

    #[inline]
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Attempts to expand this Window 0 lease in place to `target_size` by claiming contiguous
    /// trailing free `4 GiB` slots in the same superblock. Preserves `self.base` and all existing
    /// mirrored/retained Window 0 mappings with zero `unmirror_all` or re-mirroring syscalls.
    pub(crate) fn try_grow_in_place(&mut self, target_size: u64) -> bool {
        if target_size <= self.size || !self.sparse_segs.borrow().is_empty() {
            return false;
        }
        let target_order = {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            pool.try_grow_in_place(self.sb_id, self.base, self.order, target_size)
        };
        let Some(target_order) = target_order else {
            return false;
        };
        self.size = target_size;
        self.order = target_order;
        true
    }

    /// Raw pointer to this lease's pinned [`ArenaSegTable`], or null when no sparse segments have
    /// been allocated yet.
    #[inline]
    pub(crate) fn seg_table_ptr(&self) -> *const ArenaSegTable {
        self.seg_table
            .as_deref()
            .map_or(std::ptr::null(), |t| t as *const ArenaSegTable)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn sparse_seg_count(&self) -> usize {
        self.sparse_segs.borrow().len()
    }

    /// Returns the guest segment tag currently occupying hash slot `idx`, if any.
    #[inline]
    pub(crate) fn sparse_seg_at_slot(&self, idx: usize) -> Option<u64> {
        self.sparse_segs.borrow().get(&idx).map(|s| s.guest_seg)
    }

    /// Whether high-VA `128 MiB` guest segment `guest_seg` (`gva >> 27`) is currently leased.
    #[inline]
    pub(crate) fn has_sparse_seg(&self, guest_seg: u64) -> bool {
        let idx = ArenaSegTable::hash_index(guest_seg);
        self.sparse_segs
            .borrow()
            .get(&idx)
            .is_some_and(|s| s.guest_seg == guest_seg)
    }

    /// Fast check for whether `[lo, hi)` overlaps any currently leased sparse high-VA segment.
    pub(crate) fn has_any_sparse_seg_in(&self, lo: u64, hi: u64) -> bool {
        let segs = self.sparse_segs.borrow();
        if segs.is_empty() || lo >= hi {
            return false;
        }
        let first_seg = lo.max(self.size) >> ARENA_SEG_SHIFT;
        let last_seg = (hi - 1) >> ARENA_SEG_SHIFT;
        if first_seg > last_seg {
            return false;
        }
        // When the range is huge (e.g. a 1 TiB reservation), scan active segments (<= ARENA_SEG_SLOTS) instead.
        if last_seg - first_seg > segs.len() as u64 {
            return segs
                .values()
                .any(|s| s.guest_seg >= first_seg && s.guest_seg <= last_seg);
        }
        (first_seg..=last_seg).any(|seg| {
            let idx = ArenaSegTable::hash_index(seg);
            segs.get(&idx).is_some_and(|s| s.guest_seg == seg)
        })
    }

    fn rebuild_seg_table(&mut self) {
        let Some(table) = self.seg_table.as_deref_mut() else {
            return;
        };
        let segs = self.sparse_segs.borrow();
        let mut rev: Vec<ArenaSegRev> = Vec::with_capacity(segs.len());
        for s in segs.values() {
            let guest_base = s.guest_seg << ARENA_SEG_SHIFT;
            let delta = s.host_base.wrapping_sub(guest_base);
            rev.push(ArenaSegRev {
                host_base: s.host_base,
                delta,
            });
        }
        rev.sort_unstable_by_key(|r| r.host_base);
        table.active = rev.len() as u32;
        for (dst, src) in table.rev.iter_mut().zip(rev) {
            *dst = src;
        }
    }

    /// Attaches a `128 MiB` sparse high-VA segment for `guest_seg = gva >> 27` (replacing any
    /// dead occupant already verified empty by the caller).
    ///
    /// Caller MUST have already quiesced all sibling threads of the owning `Mm`.
    /// Returns `Some(true)` if this allocated `seg_table` for the first time (caller must bump
    /// `arena_generation`), `Some(false)` if attached using an existing `seg_table` (or already
    /// attached), or `None` if `SEG_POOL`/`POOL` had no capacity.
    pub(crate) fn attach_sparse_seg(&mut self, guest_seg: u64) -> Option<bool> {
        if (guest_seg << ARENA_SEG_SHIFT) < self.size
            || (guest_seg << ARENA_SEG_SHIFT) >= (1u64 << appine_engine::VA_BITS)
        {
            return None;
        }
        let idx = ArenaSegTable::hash_index(guest_seg);
        if self
            .sparse_segs
            .borrow()
            .get(&idx)
            .is_some_and(|s| s.guest_seg == guest_seg)
        {
            return Some(false);
        }
        // If replacing a dead occupant in the same hash slot, reuse its host slot directly if
        // `unmirror_all` succeeds (zero SEG_POOL round-trip); otherwise drop/poison it and acquire
        // a fresh slot.
        let reused = {
            let mut segs = self.sparse_segs.borrow_mut();
            if let Some(old) = segs.remove(&idx) {
                if old.unmirror_all() {
                    let reused = (old.chunk_id, old.slot_idx, old.host_base);
                    std::mem::forget(old);
                    Some(reused)
                } else {
                    drop(old);
                    None
                }
            } else {
                None
            }
        };
        let (chunk_id, slot_idx, host_base) = match reused {
            Some(r) => r,
            None => seg_pool_acquire()?,
        };
        let guest_base = guest_seg << ARENA_SEG_SHIFT;
        let delta = host_base.wrapping_sub(guest_base);
        self.sparse_segs.borrow_mut().insert(
            idx,
            SparseSegLease {
                chunk_id,
                slot_idx,
                guest_seg,
                host_base,
                mirrored: MirrorMap::default(),
                unified: RefCell::new(None),
            },
        );
        let first_table = self.seg_table.is_none();
        let table = self
            .seg_table
            .get_or_insert_with(|| Box::new(ArenaSegTable::new()));
        table.slots[idx] = ArenaSeg {
            tag: guest_seg,
            delta,
        };
        self.rebuild_seg_table();
        Some(first_table)
    }

    /// Detaches and releases sparse segment `guest_seg` (e.g. on persistent `ENOMEM` VMA pressure).
    /// Caller MUST have already quiesced all sibling threads of the owning `Mm`.
    pub(crate) fn detach_sparse_seg(&mut self, guest_seg: u64) -> bool {
        let idx = ArenaSegTable::hash_index(guest_seg);
        let removed = {
            let mut segs = self.sparse_segs.borrow_mut();
            if segs.get(&idx).is_some_and(|s| s.guest_seg == guest_seg) {
                segs.remove(&idx)
            } else {
                None
            }
        };
        let Some(old) = removed else {
            return false;
        };
        if let Some(table) = self.seg_table.as_deref_mut() {
            table.slots[idx] = ArenaSeg { tag: 0, delta: 0 };
        }
        self.rebuild_seg_table();
        drop(old);
        true
    }

    /// Exclusive upper bound of Window 0's mirrorable guest VA interior (`size - GUARD_BYTES`).
    #[inline]
    pub(crate) fn usable_end(&self) -> u64 {
        self.size - GUARD_BYTES
    }

    /// Converts guest `prot` into host `PROT_*` for the arena (never `PROT_EXEC`).
    #[inline]
    fn host_prot(p: u32) -> libc::c_int {
        let mut hp = 0;
        if p & prot::READ != 0 {
            hp |= libc::PROT_READ;
        }
        if p & prot::WRITE != 0 {
            hp |= libc::PROT_READ | libc::PROT_WRITE;
        }
        hp
    }

    /// Number of non-`PROT_NONE` mirrored intervals (Window 0 + all sparse segments) plus retained
    /// `PROT_NONE` slab mappings held by this lease (each consumes at least one distinct host VMA).
    #[inline]
    pub(crate) fn host_vma_count(&self) -> usize {
        let sparse: usize = self
            .sparse_segs
            .borrow()
            .values()
            .map(|s| s.mirrored.len())
            .sum();
        self.mirrored.len() + self.retained.borrow().len() + sparse
    }

    /// Flushes all cached `PROT_NONE` retained slab mappings back to anonymous `PROT_NONE` so
    /// they coalesce with adjacent arena holes, freeing up to `RETAINED_MAX_ENTRIES` host VMAs
    /// without affecting any other process. Returns the number of retained slabs freed.
    pub(crate) fn evict_all_retained(&self) -> usize {
        let evicted: Vec<(u64, RetainedArenaSlab)> = {
            let mut ret = self.retained.borrow_mut();
            if ret.is_empty() {
                return 0;
            }
            *self.retained_bytes.borrow_mut() = 0;
            std::mem::take(&mut *ret).into_iter().collect()
        };
        let mut freed = 0usize;
        for (s, entry) in evicted {
            if reset_prot_none_raw(self.base + s, entry.len) {
                drop(entry.owner);
                freed += 1;
            } else {
                *self.retained_bytes.borrow_mut() += entry.len;
                self.retained.borrow_mut().insert(s, entry);
            }
        }
        freed
    }

    /// Mirrors `[gva, gva + len)` from `fd` at `fd_offset` into Window 0 (`[GUARD_BYTES, size -
    /// GUARD_BYTES)`) or any active Layer 2 `128 MiB` sparse high-VA segment (`gva >= size`).
    /// Always overwrites the target range (safe even when replacing a different `(fd, offset)`).
    /// Returns [`ArenaOpResult::OutOfMemory`] when host `mmap` fails with `ENOMEM` so the caller
    /// can relieve `vm.max_map_count` pressure and retry.
    #[cfg(test)]
    pub(crate) fn mirror_fd(
        &self,
        gva: u64,
        len: u64,
        fd: i32,
        fd_offset: u64,
        guest_prot: u32,
        shared: bool,
    ) -> ArenaOpResult {
        let hp = Self::host_prot(guest_prot);
        let spec = FdMirror {
            fd,
            offset: fd_offset,
            hp,
            shared,
            unified: None,
        };
        self.mirror_fd_impl(gva, len, spec, false)
    }

    /// Ensures `[gva, gva + len)` of an unchanged VMA backing `(fd, fd_offset)` is mirrored with
    /// at least `guest_prot`: skips sub-intervals already covering `guest_prot`, upgrades `shared`
    /// mirrors in-place via `mprotect`, and calls `mmap(MAP_FIXED)` (or `mprotect` on a unified
    /// `SegMemfd` segment) only on unmirrored gaps. Caller must have already `unmirror`ed any
    /// prior backing at `[gva, gva + len)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_mirrored_fd(
        &self,
        gva: u64,
        len: u64,
        fd: i32,
        fd_offset: u64,
        guest_prot: u32,
        shared: bool,
        unified: Option<(u64, &Arc<OwnedFd>)>,
    ) -> ArenaOpResult {
        let hp = Self::host_prot(guest_prot);
        let spec = FdMirror {
            fd,
            offset: fd_offset,
            hp,
            shared,
            unified,
        };
        self.mirror_fd_impl(gva, len, spec, true)
    }

    fn mirror_fd_impl(
        &self,
        gva: u64,
        len: u64,
        spec: FdMirror<'_>,
        incremental: bool,
    ) -> ArenaOpResult {
        if len == 0 || !gva.is_multiple_of(PAGE_SIZE) || !len.is_multiple_of(PAGE_SIZE) {
            return ArenaOpResult::OutOfBounds;
        }
        let Some(end) = gva.checked_add(len) else {
            return ArenaOpResult::OutOfBounds;
        };
        if spec.hp == 0 {
            return self.unmirror(gva, len);
        }
        if gva >= self.size {
            return self.mirror_fd_sparse(gva, end, spec, incremental);
        }
        if gva < GUARD_BYTES || end > self.usable_end() {
            return ArenaOpResult::OutOfBounds;
        }
        if incremental {
            self.mirrored.ensure_mirrored_range(
                self.base,
                gva,
                end,
                spec.hp,
                spec.shared,
                |a, b| self.mirror_fd_win0(a, b, spec.at_delta(a - gva)),
            )
        } else {
            self.mirror_fd_win0(gva, end, spec)
        }
    }

    fn mirror_fd_win0(&self, gva: u64, end: u64, spec: FdMirror<'_>) -> ArenaOpResult {
        let len = end - gva;
        let target = (self.base + gva) as *mut libc::c_void;
        if spec.shared {
            let is_hit = self
                .retained
                .borrow()
                .get(&gva)
                .is_some_and(|e| e.len == len && e.fd == spec.fd && e.fd_offset == spec.offset);
            if is_hit {
                // Keep the entry tracked in `retained` until `mprotect` succeeds; on failure we
                // fall through to `evict_retained_overlapping` so the mapping is never left
                // untracked in the arena.
                // SAFETY: `[target, target + len)` is a live retained `MAP_SHARED` mapping inside
                // this lease's usable interior and `spec.hp` never grants EXEC.
                let rc = unsafe { libc::mprotect(target, len as usize, spec.hp) };
                if rc == 0 {
                    let removed = self.retained.borrow_mut().remove(&gva).unwrap();
                    *self.retained_bytes.borrow_mut() -= removed.len;
                    drop(removed.owner);
                    self.mirrored.note(gva, end, spec.hp);
                    return ArenaOpResult::Ok;
                }
            }
        }
        let evict_res = self.evict_retained_overlapping(gva, end);
        if evict_res != ArenaOpResult::Ok {
            return evict_res;
        }
        if take_injected_enomem() {
            return ArenaOpResult::OutOfMemory;
        }
        // SAFETY: `[self.base + gva, self.base + end)` lies within this lease's usable interior,
        // `spec.fd` is a valid descriptor supplied by the caller, and `spec.hp` never grants EXEC.
        let ptr = unsafe {
            libc::mmap(
                target,
                len as usize,
                spec.hp,
                spec.mmap_flags(),
                spec.fd,
                spec.offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return arena_err_from_os();
        }
        self.mirrored.note(gva, end, spec.hp);
        ArenaOpResult::Ok
    }

    fn mirror_fd_sparse(
        &self,
        gva: u64,
        end: u64,
        spec: FdMirror<'_>,
        incremental: bool,
    ) -> ArenaOpResult {
        let segs = self.sparse_segs.borrow();
        if segs.is_empty() {
            return ArenaOpResult::OutOfBounds;
        }
        let mut any = false;
        let mut err = ArenaOpResult::Ok;
        let mut cur = gva;
        while cur < end {
            let seg_tag = cur >> ARENA_SEG_SHIFT;
            let seg_base = seg_tag << ARENA_SEG_SHIFT;
            let chunk_end = end.min(seg_base.saturating_add(ARENA_SEG_SIZE));
            let idx = ArenaSegTable::hash_index(seg_tag);
            if let Some(seg) = segs.get(&idx).filter(|s| s.guest_seg == seg_tag) {
                let sub = spec.at_delta(cur - gva);
                let res = if incremental {
                    seg.ensure_mirrored_fd_rel(cur - seg_base, chunk_end - cur, sub)
                } else {
                    seg.mirror_fd_rel(cur - seg_base, chunk_end - cur, sub)
                };
                if res == ArenaOpResult::Ok {
                    any = true;
                } else {
                    err = combine_arena_err(err, res);
                    if res == ArenaOpResult::OutOfMemory {
                        return ArenaOpResult::OutOfMemory;
                    }
                }
            }
            cur = chunk_end;
        }
        if err != ArenaOpResult::Ok {
            err
        } else if any {
            ArenaOpResult::Ok
        } else {
            ArenaOpResult::OutOfBounds
        }
    }

    /// Returns whether `[gva, gva + len)` is completely covered by mirrored mappings (eligible for
    /// `mprotect(PROT_NONE)` retention on `munmap`).
    pub(crate) fn is_exact_mirrored(&self, gva: u64, len: u64) -> bool {
        if len == 0 || gva < GUARD_BYTES {
            return false;
        }
        let Some(end) = gva.checked_add(len) else {
            return false;
        };
        if end > self.usable_end() {
            return false;
        }
        self.is_mirrored_with_host_prot(gva, len, libc::PROT_READ)
    }

    /// Returns the most recently retained `PROT_NONE` slab guest VA whose length equals `len` and
    /// satisfies `fits(gva, len)`, letting unhinted `mmap(0, len)` reuse an existing host VMA via
    /// `mprotect(2)` even across interleaved allocation sizes.
    pub(crate) fn find_retained_by_len(
        &self,
        len: u64,
        fits: impl Fn(u64, u64) -> bool,
    ) -> Option<u64> {
        let ret = self.retained.borrow();
        if ret.is_empty() {
            return None;
        }
        ret.iter()
            .filter(|&(&gva, e)| e.len == len && fits(gva, len))
            .max_by_key(|(_, e)| e.seq)
            .map(|(&gva, _)| gva)
    }

    /// Clones the retained slab owner for an exact `[gva, gva + len)` `PROT_NONE` arena mapping
    /// without removing it from `retained` yet (the entry is promoted via `mprotect` and dropped
    /// from `retained` by the subsequent `mirror_fd` call, keeping error paths 100% leak-free).
    pub(crate) fn peek_retained_exact<T: Any + Send + Sync>(
        &self,
        gva: u64,
        len: u64,
    ) -> Option<Arc<T>> {
        let ret = self.retained.borrow();
        let entry = ret.get(&gva)?;
        if entry.len != len {
            return None;
        }
        Arc::clone(&entry.owner).downcast::<T>().ok()
    }

    /// Parks an unmapped, exclusively owned slab-backed mapping `[gva, gva + len)` as `PROT_NONE`
    /// in the arena after zeroing its non-hole (in-RAM or swapped) pages, avoiding
    /// `mmap(MAP_FIXED)` and `fallocate(FALLOC_FL_PUNCH_HOLE)` on immediate same-address reuse.
    /// On failure, returns `Err(owner)` so the caller can unmirror `[gva, gva + len)` before
    /// dropping the underlying `HostRegion`.
    ///
    /// # Safety
    /// No thread may still hold a soft-MMU TLB translation to `[host_base, host_base + len)`, and
    /// `owner` must be the sole reference to the underlying `HostRegion`.
    pub(crate) unsafe fn retain_slab(
        &self,
        gva: u64,
        len: u64,
        host_base: NonNull<u8>,
        fd: i32,
        fd_offset: u64,
        owner: Arc<dyn Any + Send + Sync>,
    ) -> Result<(), Arc<dyn Any + Send + Sync>> {
        if len == 0
            || gva < GUARD_BYTES
            || len > RETAINED_MAX_ENTRY_LEN
            || !gva.is_multiple_of(PAGE_SIZE)
            || !len.is_multiple_of(PAGE_SIZE)
        {
            return Err(owner);
        }
        let Some(end) = gva.checked_add(len) else {
            return Err(owner);
        };
        if end > self.usable_end() {
            return Err(owner);
        }
        // Evict overlapping/budget entries BEFORE mprotect(PROT_NONE) and removing `[gva, end)`
        // from `mirrored`, so any error returns with `[gva, end)` still tracked for `unmirror`.
        if self.evict_retained_overlapping(gva, end) != ArenaOpResult::Ok
            || self.evict_retained_for_budget(len) != ArenaOpResult::Ok
        {
            return Err(owner);
        }
        // SAFETY: `[self.base + gva, self.base + end)` lies within this lease's usable interior.
        let rc = unsafe {
            libc::mprotect(
                (self.base + gva) as *mut libc::c_void,
                len as usize,
                libc::PROT_NONE,
            )
        };
        if rc != 0 {
            return Err(owner);
        }
        // Remove [gva, end) from `mirrored` (it is now PROT_NONE in the hardware MMU).
        self.mirrored.remove(gva, end);
        // SAFETY: arena PROT_NONE mprotect completed (TLBs flushed) and caller shot down soft-MMU.
        unsafe {
            appine_hal::zero_memfd_data_pages(fd, fd_offset, host_base.as_ptr(), len as usize)
        };
        let seq = {
            let mut s = self.retained_seq.borrow_mut();
            *s += 1;
            *s
        };
        self.retained.borrow_mut().insert(
            gva,
            RetainedArenaSlab {
                len,
                fd,
                fd_offset,
                seq,
                owner,
            },
        );
        *self.retained_bytes.borrow_mut() += len;
        Ok(())
    }

    /// Evicts any retained `PROT_NONE` slab mappings overlapping `[gva, gva + len)`.
    /// Returns [`ArenaOpResult::OutOfMemory`] on host `ENOMEM` so callers can relieve VMA
    /// pressure and retry; on persistent failure, callers must demote the arena.
    pub(crate) fn evict_retained_range(&self, gva: u64, len: u64) -> ArenaOpResult {
        if len == 0 {
            return ArenaOpResult::Ok;
        }
        let lo = gva.max(GUARD_BYTES);
        let Some(end) = gva.checked_add(len).map(|e| e.min(self.usable_end())) else {
            return ArenaOpResult::Ok;
        };
        if lo < end {
            return self.evict_retained_overlapping(lo, end);
        }
        ArenaOpResult::Ok
    }

    fn finish_evict_retained(&self, evicted: Vec<(u64, RetainedArenaSlab)>) -> ArenaOpResult {
        let mut err = ArenaOpResult::Ok;
        let mut iter = evicted.into_iter();
        while let Some((s, entry)) = iter.next() {
            let res = reset_prot_none_checked(self.base + s, entry.len);
            if res == ArenaOpResult::Ok {
                drop(entry.owner);
            } else {
                err = combine_arena_err(err, res);
                *self.retained_bytes.borrow_mut() += entry.len;
                self.retained.borrow_mut().insert(s, entry);
                if res == ArenaOpResult::OutOfMemory {
                    // Preserve remaining entries so a retry after VMA-pressure relief evicts them.
                    for (rem_s, rem_entry) in iter {
                        *self.retained_bytes.borrow_mut() += rem_entry.len;
                        self.retained.borrow_mut().insert(rem_s, rem_entry);
                    }
                    break;
                }
            }
        }
        err
    }

    fn evict_retained_overlapping(&self, lo: u64, hi: u64) -> ArenaOpResult {
        let evicted: Vec<(u64, RetainedArenaSlab)> = {
            let mut ret = self.retained.borrow_mut();
            if ret.is_empty() {
                return ArenaOpResult::Ok;
            }
            let first = ret.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
            let keys: Vec<u64> = ret
                .range(first..hi)
                .filter(|&(&s, e)| s + e.len > lo && s < hi)
                .map(|(&s, _)| s)
                .collect();
            let mut out = Vec::with_capacity(keys.len());
            let mut bytes = self.retained_bytes.borrow_mut();
            for k in keys {
                if let Some(entry) = ret.remove(&k) {
                    *bytes -= entry.len;
                    out.push((k, entry));
                }
            }
            out
        };
        self.finish_evict_retained(evicted)
    }

    fn evict_retained_for_budget(&self, incoming_len: u64) -> ArenaOpResult {
        let mut evicted = Vec::new();
        {
            let mut ret = self.retained.borrow_mut();
            let mut bytes = self.retained_bytes.borrow_mut();
            while ret.len() >= RETAINED_MAX_ENTRIES || *bytes + incoming_len > RETAINED_MAX_BYTES {
                let Some((&oldest_k, _)) = ret.iter().min_by_key(|(_, e)| e.seq) else {
                    break;
                };
                if let Some(entry) = ret.remove(&oldest_k) {
                    *bytes -= entry.len;
                    evicted.push((oldest_k, entry));
                }
            }
        }
        self.finish_evict_retained(evicted)
    }

    #[cfg(test)]
    pub(crate) fn retained_count(&self) -> usize {
        self.retained.borrow().len()
    }

    /// Changes host protection on **already-mirrored** sub-intervals of `[gva, gva + len)` across
    /// Window 0 and any active Layer 2 sparse high-VA segments. Unmirrored (`PROT_NONE`)
    /// sub-intervals are left untouched so anonymous guard pages are never accidentally exposed
    /// without backing!
    ///
    /// Returns [`ArenaOpResult::OutOfMemory`] on host `ENOMEM` (preserving already-completed
    /// sub-interval updates so retrying after VMA-pressure relief is idempotent), or
    /// [`ArenaOpResult::HostError`] on other failures (caller must demote the arena if relief
    /// cannot resolve it).
    pub(crate) fn protect(&self, gva: u64, len: u64, guest_prot: u32) -> ArenaOpResult {
        if len == 0 {
            return ArenaOpResult::Ok;
        }
        let hp = Self::host_prot(guest_prot);
        if hp == 0 {
            return self.unmirror(gva, len);
        }
        let raw_end = gva.saturating_add(len);
        let mut err = ArenaOpResult::Ok;
        let lo0 = gva.max(GUARD_BYTES);
        let hi0 = raw_end.min(self.usable_end());
        if lo0 < hi0 {
            err = self.mirrored.protect_range(self.base, lo0, hi0, hp);
            if err == ArenaOpResult::OutOfMemory {
                return err;
            }
        }
        let hi_start = gva.max(self.size);
        if hi_start < raw_end {
            let segs = self.sparse_segs.borrow();
            if !segs.is_empty() {
                for seg in segs.values() {
                    let seg_base = seg.guest_seg << ARENA_SEG_SHIFT;
                    let seg_end = seg_base.saturating_add(ARENA_SEG_SIZE);
                    let sub_lo = hi_start.max(seg_base);
                    let sub_hi = raw_end.min(seg_end);
                    if sub_lo < sub_hi {
                        let r = seg.mirrored.protect_range(
                            seg.host_base,
                            sub_lo - seg_base,
                            sub_hi - seg_base,
                            hp,
                        );
                        err = combine_arena_err(err, r);
                        if r == ArenaOpResult::OutOfMemory {
                            return ArenaOpResult::OutOfMemory;
                        }
                    }
                }
            }
        }
        err
    }

    /// Unmaps mirrored sub-intervals of `[gva, gva + len)` back to `PROT_NONE` across Window 0
    /// and any active Layer 2 sparse high-VA segments, preserving the underlying reservations.
    ///
    /// Any interval whose `mmap(MAP_FIXED)` fails is kept in `mirrored` so retrying after
    /// `ENOMEM` VMA-pressure relief is idempotent; on persistent failure, callers must demote.
    pub(crate) fn unmirror(&self, gva: u64, len: u64) -> ArenaOpResult {
        if len == 0 {
            return ArenaOpResult::Ok;
        }
        let raw_end = gva.saturating_add(len);
        let mut err = ArenaOpResult::Ok;
        let lo0 = gva.max(GUARD_BYTES);
        let hi0 = raw_end.min(self.usable_end());
        if lo0 < hi0 {
            err = self.evict_retained_overlapping(lo0, hi0);
            if err == ArenaOpResult::OutOfMemory {
                return err;
            }
            let r = self.mirrored.unmirror_range(self.base, lo0, hi0);
            err = combine_arena_err(err, r);
            if r == ArenaOpResult::OutOfMemory {
                return ArenaOpResult::OutOfMemory;
            }
        }
        let hi_start = gva.max(self.size);
        if hi_start < raw_end {
            let segs = self.sparse_segs.borrow();
            if !segs.is_empty() {
                for seg in segs.values() {
                    let seg_base = seg.guest_seg << ARENA_SEG_SHIFT;
                    let seg_end = seg_base.saturating_add(ARENA_SEG_SIZE);
                    let sub_lo = hi_start.max(seg_base);
                    let sub_hi = raw_end.min(seg_end);
                    if sub_lo < sub_hi {
                        let r = seg.unmirror_rel(sub_lo - seg_base, sub_hi - seg_base);
                        err = combine_arena_err(err, r);
                        if r == ArenaOpResult::OutOfMemory {
                            return ArenaOpResult::OutOfMemory;
                        }
                    }
                }
            }
        }
        err
    }

    /// Resets the usable Window 0 interior `[GUARD_BYTES, size - GUARD_BYTES)` back to a single
    /// `PROT_NONE` mapping (merging with the untouched `64 KiB` guard bands to collapse host VMA
    /// count to 1) and wipes all Window 0 mirrored and retained mappings.
    ///
    /// Returns `true` on success; on `MAP_FAILED`, leaves `self.mirrored` and `self.retained`
    /// intact and returns `false` so `Drop` leaks the poisoned block rather than recycling it.
    fn unmirror_all(&self) -> bool {
        if self.mirrored.is_empty() && self.retained.borrow().is_empty() {
            return true;
        }
        if !reset_prot_none_raw(self.base + GUARD_BYTES, self.size - 2 * GUARD_BYTES) {
            return false;
        }
        let retained = {
            let mut ret = self.retained.borrow_mut();
            *self.retained_bytes.borrow_mut() = 0;
            std::mem::take(&mut *ret)
        };
        drop(retained);
        self.mirrored.clear();
        true
    }

    /// Whether `[gva, gva + len)` is completely covered by currently mirrored ranges.
    #[cfg(test)]
    pub(crate) fn is_mirrored(&self, gva: u64, len: u64) -> bool {
        self.is_mirrored_with_host_prot(gva, len, 0)
    }

    /// Whether `[gva, gva + len)` is completely covered by mirrored ranges granting at least
    /// `guest_prot`.
    pub(crate) fn is_mirrored_with_prot(&self, gva: u64, len: u64, guest_prot: u32) -> bool {
        let need_hp = Self::host_prot(guest_prot);
        need_hp != 0 && self.is_mirrored_with_host_prot(gva, len, need_hp)
    }

    fn is_mirrored_with_host_prot(&self, gva: u64, len: u64, need_hp: libc::c_int) -> bool {
        if len == 0 {
            return true;
        }
        let Some(end) = gva.checked_add(len) else {
            return false;
        };
        if end <= self.usable_end() {
            return self.mirrored.is_covered(gva, end, need_hp);
        }
        if gva < self.size {
            return false;
        }
        let segs = self.sparse_segs.borrow();
        if segs.is_empty() {
            return false;
        }
        let mut cur = gva;
        while cur < end {
            let seg_tag = cur >> ARENA_SEG_SHIFT;
            let seg_base = seg_tag << ARENA_SEG_SHIFT;
            let chunk_end = end.min(seg_base.saturating_add(ARENA_SEG_SIZE));
            let idx = ArenaSegTable::hash_index(seg_tag);
            let Some(seg) = segs.get(&idx).filter(|s| s.guest_seg == seg_tag) else {
                return false;
            };
            if !seg
                .mirrored
                .is_covered(cur - seg_base, chunk_end - seg_base, need_hp)
            {
                return false;
            }
            cur = chunk_end;
        }
        true
    }
}

impl Drop for ArenaLease {
    fn drop(&mut self) {
        ACTIVE_LEASES.fetch_sub(1, Ordering::Relaxed);
        // Release all Layer 2 sparse segments first so empty 4 GiB SegChunks return to POOL
        // before (or alongside) Window 0.
        self.sparse_segs.borrow_mut().clear();
        self.seg_table = None;
        if self.unmirror_all() {
            let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
            pool.release(self.sb_id, self.base, self.order);
        } else {
            // Leak retained slab owners along with the poisoned block so their `MemfdSlabLease`
            // extents are never returned to `MEMFD_SLAB_POOL` while live `MAP_SHARED` mappings
            // remain in this block, and prevent its enclosing superblock from being unmapped.
            {
                let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
                pool.mark_poisoned(self.sb_id, self.order);
            }
            let leaked = std::mem::take(&mut *self.retained.borrow_mut());
            *self.retained_bytes.borrow_mut() = 0;
            std::mem::forget(leaked);
            crate::debug::log(format_args!(
                "direct_arena: unmirror_all failed for sb #{} ({:#x}, {} GiB); leaking poisoned block",
                self.sb_id,
                self.base,
                self.size >> 30,
            ));
        }
    }
}

/// Admission and eviction policy for [`ArenaOwners::acquire_with_policy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcquirePolicy {
    /// Initial attachment or re-promotion from Tier 1 to Tier 2.
    ///
    /// - `warm == false` (newborn): admits immediately only while the pool has comfortable
    ///   headroom (`>= 25%` free and `size < 16 GiB`) and **never** evicts existing owners.
    /// - `warm == true` (established / previously attached): may claim any free block and evict
    ///   cold sleeping owners idle for at least [`EVICT_MIN_IDLE_MS`] in LRU order.
    Admit { warm: bool },
    /// Live elastic growth of an already-attached Tier 2 owner (`ensure_arena_covers`).
    /// Prefers sleeping victims idle `>= EVICT_MIN_IDLE_MS`, falling back to the coldest sleeping
    /// owner overall before giving up.
    Grow,
}

/// Minimum forked child Tier 2 promotions (with zero `fork + exec` children) before a Tier 2
/// parent is recognized as a Zygote / ForkServer and fast-tracks subsequent children directly into
/// `direct_arena_eligible`.
const FORK_FAST_TRACK_MIN_PROMOTES: u32 = 2;

/// Per-parent tracker distinguishing pure Zygote / ForkServer parents (whose forked children
/// promote to Tier 2 without `execve`) from `fork + exec` parents (`sh`, `make`). Once a Tier 2
/// parent has promoted at least [`FORK_FAST_TRACK_MIN_PROMOTES`] forked children and observed zero
/// `fork + exec` children, new non-`vfork` children fast-track directly into
/// `direct_arena_eligible` when pool headroom is available—joining the parent's warm Tier 2
/// `CodeGroup` without a Tier 1 bridge.
pub(crate) struct ForkArenaStats {
    promoted: AtomicU32,
    execed: AtomicU32,
}

impl ForkArenaStats {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            promoted: AtomicU32::new(0),
            execed: AtomicU32::new(0),
        }
    }

    #[inline]
    pub(crate) fn note_promoted(&self) {
        self.promoted.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn note_execed(&self) {
        self.execed.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn should_fast_track(&self) -> bool {
        self.promoted.load(Ordering::Relaxed) >= FORK_FAST_TRACK_MIN_PROMOTES
            && self.execed.load(Ordering::Relaxed) == 0
    }
}

/// Consecutive short-lived exits of the same `(exe_ino, argv_hash)` command required before
/// subsequent `execve`s defer Direct Arena acquisition (staying on Tier 1 with `compact_layout`
/// and promoting automatically if a later invocation does real work).
const EXEC_SHORT_MIN_EXITS: u8 = 2;
/// Maximum guest-to-kernel exits for a single-threaded `execve`d process to count as short-lived.
const EXEC_SHORT_MAX_EXITS: u64 = 64;
/// Maximum CPU time (ns) for a single-threaded `execve`d process to count as short-lived (`5 ms`).
const EXEC_SHORT_MAX_CPU_NS: u64 = 5 * 1_000_000;
/// Maximum tracked `(exe_ino, argv_hash)` entries per [`ArenaOwners`].
const EXEC_SHORT_CAP: usize = 64;

/// Compact per-command key `(exe_inode, argv_hash)` separating multi-call binaries (`busybox`)
/// by applet name when tracking short-lived `execve` commands.
pub(crate) type ExecArenaKey = (u64, u64);

/// Exit summary of a finished `execve`d address space used by [`ArenaOwners::record_exec_exit`].
pub(crate) struct ExecExitStats {
    pub(crate) key: ExecArenaKey,
    pub(crate) exits: u64,
    pub(crate) multithreaded: bool,
    pub(crate) grew_arena: bool,
}

#[derive(Clone, Copy)]
struct ShortExecEntry {
    count: u8,
    last_seq: u64,
}

/// Computes a stable 64-bit FNV-1a hash of `argv[0]`'s basename (plus `argv[1]` when `argv[0]` is
/// `busybox`) so symlinked applets (`/bin/true` vs `/bin/gzip`) track independently.
pub(crate) fn exec_argv_hash(argv: &[Vec<u8>]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let feed = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    if let Some(a0) = argv.first() {
        let base = a0.rsplit(|&b| b == b'/').next().unwrap_or(a0.as_slice());
        feed(&mut h, base);
        if base == b"busybox"
            && let Some(a1) = argv.get(1)
        {
            feed(&mut h, b"\0");
            feed(&mut h, a1);
        }
    }
    h
}

/// Per-`Kernel` (BKL-only) tracker of live `Mm`s currently holding Direct Arena leases, enabling
/// true activity-based LRU eviction, long-idle reclaim, and `trim_memory` reclamation.
#[derive(Default)]
pub(crate) struct ArenaOwners {
    owners: Vec<OwnerEntry>,
    short_execs: HashMap<ExecArenaKey, ShortExecEntry>,
}

struct OwnerEntry {
    mm_id: u64,
    mm: Weak<crate::cell::RefCell<Mm>>,
    seq: u64,
}

static OWNER_SEQ: AtomicU64 = AtomicU64::new(1);

impl ArenaOwners {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    pub(crate) fn record(&mut self, mm_id: u64, mm: Weak<crate::cell::RefCell<Mm>>) {
        let seq = OWNER_SEQ.fetch_add(1, Ordering::Relaxed);
        self.owners
            .retain(|e| e.mm_id != mm_id && e.mm.strong_count() > 0);
        self.owners.push(OwnerEntry { mm_id, mm, seq });
    }

    pub(crate) fn touch(&mut self, mm_id: u64) {
        let seq = OWNER_SEQ.fetch_add(1, Ordering::Relaxed);
        if let Some(e) = self.owners.iter_mut().find(|e| e.mm_id == mm_id) {
            e.seq = seq;
        }
    }

    pub(crate) fn remove(&mut self, mm_id: u64) {
        self.owners
            .retain(|e| e.mm_id != mm_id && e.mm.strong_count() > 0);
    }

    /// Whether `key` has exited short-lived at least [`EXEC_SHORT_MIN_EXITS`] consecutive times,
    /// indicating subsequent `execve`s should start on Tier 1 (`arena_promotable`) and promote
    /// lazily only if an invocation does substantial work.
    pub(crate) fn is_short_lived_exec(&self, key: ExecArenaKey) -> bool {
        self.short_execs
            .get(&key)
            .is_some_and(|e| e.count >= EXEC_SHORT_MIN_EXITS)
    }

    /// Clears any short-lived hint for `key` (called when a deferred `execve` promotes to Tier 2
    /// or exits after exceeding the short-lived threshold).
    pub(crate) fn clear_short_lived_exec(&mut self, key: ExecArenaKey) {
        self.short_execs.remove(&key);
    }

    /// Records the exit of an `execve`d address space identified by `stats.key`.
    pub(crate) fn record_exec_exit(&mut self, stats: ExecExitStats, cpu_ns: u64) {
        if !stats.multithreaded
            && !stats.grew_arena
            && stats.exits < EXEC_SHORT_MAX_EXITS
            && cpu_ns < EXEC_SHORT_MAX_CPU_NS
        {
            let last_seq = OWNER_SEQ.fetch_add(1, Ordering::Relaxed);
            if let Some(entry) = self.short_execs.get_mut(&stats.key) {
                entry.count = entry.count.saturating_add(1).min(EXEC_SHORT_MIN_EXITS);
                entry.last_seq = last_seq;
            } else {
                if self.short_execs.len() >= EXEC_SHORT_CAP
                    && let Some(&oldest_key) = self
                        .short_execs
                        .iter()
                        .min_by_key(|(_, e)| e.last_seq)
                        .map(|(k, _)| k)
                {
                    self.short_execs.remove(&oldest_key);
                }
                self.short_execs
                    .insert(stats.key, ShortExecEntry { count: 1, last_seq });
            }
        } else {
            self.short_execs.remove(&stats.key);
        }
    }

    /// Prunes dropped `Mm`s and entries that no longer hold a live `ArenaLease`.
    fn prune(&mut self) {
        self.owners.retain(|e| {
            let Some(rc) = e.mm.upgrade() else {
                return false;
            };
            rc.try_borrow()
                .map_or(true, |mm| mm.direct_arena_base() != 0)
        });
    }

    /// Acquires a `size`-byte buddy arena lease under `policy`, reversibly evicting cold sleeping
    /// (`!any_user_in_guest`) owners via [`Mm::evict_direct_arena`] in true LRU (`last_active_ms`)
    /// order when permitted.
    pub(crate) fn acquire_with_policy(
        &mut self,
        requester_id: u64,
        size: u64,
        policy: AcquirePolicy,
        now_ms: u64,
    ) -> Option<ArenaLease> {
        self.prune();
        if matches!(policy, AcquirePolicy::Admit { warm: false }) {
            if !has_newborn_headroom(size) {
                return None;
            }
            return ArenaLease::try_acquire(size);
        }
        loop {
            if let Some(lease) = ArenaLease::try_acquire(size) {
                return Some(lease);
            }
            let victim_pos = self
                .owners
                .iter()
                .enumerate()
                .filter(|(_, e)| e.mm_id != requester_id)
                .filter_map(|(i, e)| {
                    let rc = e.mm.upgrade()?;
                    let mm = rc.try_borrow().ok()?;
                    if mm.direct_arena_base() == 0 || mm.any_user_in_guest() {
                        return None;
                    }
                    let last_ms = mm.arena_last_active_ms();
                    let idle_ms = now_ms.saturating_sub(last_ms);
                    match policy {
                        AcquirePolicy::Admit { warm: true } => {
                            (idle_ms >= EVICT_MIN_IDLE_MS).then_some((i, 0u8, last_ms, e.seq))
                        }
                        AcquirePolicy::Grow => {
                            let tier = u8::from(idle_ms < EVICT_MIN_IDLE_MS);
                            Some((i, tier, last_ms, e.seq))
                        }
                        AcquirePolicy::Admit { warm: false } => None,
                    }
                })
                .min_by_key(|&(_, tier, last_ms, seq)| (tier, last_ms, seq))
                .map(|(i, _, _, _)| i)?;
            let victim = self.owners.remove(victim_pos);
            if let Some(rc) = victim.mm.upgrade()
                && let Ok(mut mm) = rc.try_borrow_mut()
            {
                mm.evict_direct_arena();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn acquire_or_evict(&mut self, requester_id: u64, size: u64) -> Option<ArenaLease> {
        self.acquire_with_policy(requester_id, size, AcquirePolicy::Grow, monotonic_ms())
    }

    /// Removes and returns sleeping owners idle for at least `idle_threshold_ms`, along with the
    /// soonest remaining idle duration (ms) among surviving owners (or `None` if no owners remain).
    fn take_idle_victims(
        &mut self,
        now_ms: u64,
        idle_threshold_ms: u64,
    ) -> (Vec<Rc<crate::cell::RefCell<Mm>>>, Option<u64>) {
        let mut victims = Vec::new();
        let mut soonest: Option<u64> = None;
        let mut kept = Vec::with_capacity(self.owners.len());
        for entry in self.owners.drain(..) {
            let Some(rc) = entry.mm.upgrade() else {
                continue;
            };
            let decision = match rc.try_borrow() {
                Ok(mm) => {
                    if mm.direct_arena_base() == 0 {
                        None
                    } else if mm.any_user_in_guest() {
                        Some(Err(idle_threshold_ms))
                    } else {
                        let idle_ms = now_ms.saturating_sub(mm.arena_last_active_ms());
                        if idle_ms >= idle_threshold_ms {
                            Some(Ok(()))
                        } else {
                            Some(Err(idle_threshold_ms - idle_ms))
                        }
                    }
                }
                Err(_) => Some(Err(idle_threshold_ms)),
            };
            match decision {
                None => {}
                Some(Ok(())) => victims.push(rc),
                Some(Err(rem_ms)) => {
                    soonest = Some(soonest.map_or(rem_ms, |s| s.min(rem_ms)));
                    kept.push(entry);
                }
            }
        }
        self.owners = kept;
        (victims, soonest)
    }

    /// Removes and returns all currently sleeping (`!any_user_in_guest`) owners.
    fn take_all_sleeping(&mut self) -> Vec<Rc<crate::cell::RefCell<Mm>>> {
        let mut victims = Vec::new();
        let mut kept = Vec::with_capacity(self.owners.len());
        for entry in self.owners.drain(..) {
            let Some(rc) = entry.mm.upgrade() else {
                continue;
            };
            let sleeping = match rc.try_borrow() {
                Ok(mm) => {
                    if mm.direct_arena_base() == 0 {
                        continue;
                    }
                    !mm.any_user_in_guest()
                }
                Err(_) => false,
            };
            if sleeping {
                victims.push(rc);
            } else {
                kept.push(entry);
            }
        }
        self.owners = kept;
        victims
    }
}

/// Reversibly evicts each still-sleeping victim, re-registering any owner whose thread entered
/// guest mode lock-free after `take_*` so no live arena is ever orphaned from [`ArenaOwners`].
fn evict_sleeping_victims(
    owners: &Rc<crate::cell::RefCell<ArenaOwners>>,
    victims: Vec<Rc<crate::cell::RefCell<Mm>>>,
) -> usize {
    let mut evicted = 0usize;
    for rc in victims {
        if let Ok(mut mm) = rc.try_borrow_mut()
            && mm.direct_arena_base() != 0
        {
            if !mm.any_user_in_guest() {
                mm.evict_direct_arena();
                evicted += 1;
            } else {
                owners.borrow_mut().record(mm.id, Rc::downgrade(&rc));
            }
        }
    }
    evicted
}

/// Reversibly evicts the coldest sleeping (`!any_user_in_guest`) Direct Arena owner other than
/// `requester_id` that currently holds mirrored or retained host VMAs (`arena_host_vma_count() >
/// 0`), collapsing its arena back to a single `PROT_NONE` VMA to relieve host `vm.max_map_count`
/// (`ENOMEM`) pressure.
///
/// Prefers sleeping owners idle `>= EVICT_MIN_IDLE_MS` in true `last_active_ms` LRU order before
/// falling back to the coldest sleeping owner overall. Re-registers any candidate that entered
/// guest mode lock-free before eviction so no live arena is ever orphaned.
pub(crate) fn evict_for_vma_pressure(
    owners: &Rc<crate::cell::RefCell<ArenaOwners>>,
    requester_id: u64,
    now_ms: u64,
) -> bool {
    loop {
        let victim = {
            let Ok(mut o) = owners.try_borrow_mut() else {
                return false;
            };
            o.prune();
            let pos = o
                .owners
                .iter()
                .enumerate()
                .filter(|(_, e)| e.mm_id != requester_id)
                .filter_map(|(i, e)| {
                    let rc = e.mm.upgrade()?;
                    let mm = rc.try_borrow_mut().ok()?;
                    if mm.direct_arena_base() == 0
                        || mm.any_user_in_guest()
                        || mm.arena_host_vma_count() == 0
                    {
                        return None;
                    }
                    let last_ms = mm.arena_last_active_ms();
                    let idle_ms = now_ms.saturating_sub(last_ms);
                    let tier = u8::from(idle_ms < EVICT_MIN_IDLE_MS);
                    Some((i, tier, last_ms, e.seq))
                })
                .min_by_key(|&(_, tier, last_ms, seq)| (tier, last_ms, seq))
                .map(|(i, _, _, _)| i);
            let Some(pos) = pos else {
                return false;
            };
            o.owners.remove(pos)
        };
        let Some(rc) = victim.mm.upgrade() else {
            continue;
        };
        let Ok(mut mm) = rc.try_borrow_mut() else {
            if let Ok(mut o) = owners.try_borrow_mut() {
                o.record(victim.mm_id, victim.mm);
            }
            return false;
        };
        if mm.direct_arena_base() == 0 {
            continue;
        }
        if mm.any_user_in_guest() || mm.arena_host_vma_count() == 0 {
            if let Ok(mut o) = owners.try_borrow_mut() {
                o.record(mm.id, Rc::downgrade(&rc));
            }
            continue;
        }
        let victim_id = mm.id;
        let vmas = mm.arena_host_vma_count();
        mm.evict_direct_arena();
        crate::debug::log(format_args!(
            "direct_arena: evicted mm={victim_id} ({vmas} host VMAs) under ENOMEM pressure (requester mm={requester_id})"
        ));
        return true;
    }
}

/// Reversibly evicts sleeping Direct Arena owners idle for at least `idle_threshold_ms` as of
/// `now_ms`, trims newly idle secondary superblocks, and returns `(evicted_count,
/// soonest_remaining_ms)`.
pub(crate) fn reclaim_idle_at(
    owners: &Rc<crate::cell::RefCell<ArenaOwners>>,
    now_ms: u64,
    idle_threshold_ms: u64,
) -> (usize, Option<u64>) {
    let (victims, soonest) = owners
        .borrow_mut()
        .take_idle_victims(now_ms, idle_threshold_ms);
    let evicted = evict_sleeping_victims(owners, victims);
    if evicted > 0 {
        trim_idle_superblocks();
        crate::debug::log(format_args!(
            "direct_arena: reclaimed {evicted} idle owner(s) (threshold={} ms)",
            idle_threshold_ms
        ));
    }
    (evicted, soonest)
}

/// Reversibly evicts all currently sleeping (`!any_user_in_guest`) Direct Arena owners under the
/// BKL (invoked from [`crate::Machine::trim_memory`] before trimming the DBT pool and idle
/// superblocks).
pub(crate) fn reclaim_all_sleeping(owners: &Rc<crate::cell::RefCell<ArenaOwners>>) -> usize {
    let victims = owners.borrow_mut().take_all_sleeping();
    let evicted = evict_sleeping_victims(owners, victims);
    if evicted > 0 {
        crate::debug::log(format_args!(
            "direct_arena: trim_memory evicted {evicted} sleeping owner(s) \
             (l2_attach={} l2_detach={} l2_unmirrorable={} dedicated_memfd={} \
             seg_memfds={} active_seg_memfds={} unified_mprot={} ext_mmap={})",
            LAYER2_SEG_ATTACHES.load(Ordering::Relaxed),
            LAYER2_SEG_DETACHES.load(Ordering::Relaxed),
            LAYER2_UNMIRRORABLE_DETACHES.load(Ordering::Relaxed),
            LAYER2_DEDICATED_MEMFDS.load(Ordering::Relaxed),
            LAYER2_SEG_MEMFDS_CREATED.load(Ordering::Relaxed),
            ACTIVE_SEG_MEMFDS.load(Ordering::Relaxed),
            LAYER2_UNIFIED_MPROT.load(Ordering::Relaxed),
            LAYER2_EXTERNAL_MMAP.load(Ordering::Relaxed),
        ));
    }
    evicted
}

/// Periodic timer-thread Direct Arena maintenance: reclaims long-idle sleeping arenas and
/// promotes active (`in_guest`) Tier 2-eligible processes currently running on Tier 1 when buddy
/// capacity becomes available. Returns `None` once no arenas are held and no active process is
/// waiting to promote so an idle machine incurs zero wakeups.
pub(crate) fn check_maintenance(k: &mut crate::kernel::Kernel) -> Option<Instant> {
    if !k.tier.uses_direct_arena() || k.shutting_down || k.stopping {
        return None;
    }
    let now_ms = monotonic_ms();
    let owners = Rc::clone(&k.direct_arenas);
    let (_, mut soonest_ms) = reclaim_idle_at(&owners, now_ms, IDLE_RECLAIM_MS);

    struct PromoteCandidate {
        mm: Rc<crate::cell::RefCell<Mm>>,
        cpu_ns: u64,
        has_vfork: bool,
    }
    let mut candidates: HashMap<*const crate::cell::RefCell<Mm>, PromoteCandidate> = HashMap::new();
    for task in k.tasks.values() {
        let Ok(res) = task.res.try_borrow() else {
            continue;
        };
        let mm = Rc::clone(&res.mm);
        drop(res);
        let key = Rc::as_ptr(&mm);
        let is_vfork = task.vfork.get();
        if let Some(entry) = candidates.get_mut(&key) {
            entry.cpu_ns = entry.cpu_ns.saturating_add(task.cpu_ns());
            entry.has_vfork |= is_vfork;
            continue;
        }
        let Ok(mm_ref) = mm.try_borrow() else {
            continue;
        };
        if mm_ref.needs_arena_promotion_check() && mm_ref.any_user_in_guest() {
            drop(mm_ref);
            candidates.insert(
                key,
                PromoteCandidate {
                    mm,
                    cpu_ns: task.cpu_ns(),
                    has_vfork: is_vfork,
                },
            );
        }
    }

    let mut promote_interval: Option<Duration> = None;
    let mut promoted_any = false;
    for (_, cand) in candidates {
        if cand.has_vfork {
            continue;
        }
        if let Ok(mut mm) = cand.mm.try_borrow_mut()
            && mm.needs_arena_promotion_check()
        {
            if mm.maybe_promote_direct_arena_at(&owners, None, now_ms, || cand.cpu_ns) {
                promoted_any = true;
            } else if mm.needs_arena_promotion_check() && mm.any_user_in_guest() {
                let step =
                    if mm.is_fork_promotion_pending() && !mm.in_arena_promote_cooldown(now_ms) {
                        FORK_PROMOTE_TIMER_INTERVAL
                    } else {
                        PROMOTE_TIMER_INTERVAL
                    };
                promote_interval = Some(promote_interval.map_or(step, |cur| cur.min(step)));
            }
        }
    }
    if promoted_any && soonest_ms.is_none() && !owners.borrow().is_empty() {
        soonest_ms = Some(IDLE_RECLAIM_MS);
    }

    let idle_due = soonest_ms.map(|ms| Instant::now() + Duration::from_millis(ms.max(1_000)));
    let promote_due = promote_interval.map(|d| Instant::now() + d);
    match (idle_due, promote_due) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Allocates a dedicated `memfd`-backed `HostRegion` buffer of `len` bytes (`ftruncate` + `MAP_SHARED`).
pub(crate) fn alloc_memfd_region(len: usize) -> Result<(Arc<OwnedFd>, NonNull<u8>), i32> {
    let file = appine_hal::memfd(c"appine-arena")?;
    let fd: OwnedFd = file.into();
    let ptr = appine_hal::map_memfd(fd.as_raw_fd(), len)?;
    Ok((Arc::new(fd), ptr))
}

fn alloc_dedicated_memfd(len: usize) -> Result<MemfdAlloc, i32> {
    LAYER2_DEDICATED_MEMFDS.fetch_add(1, Ordering::Relaxed);
    let (fd, base) = alloc_memfd_region(len)?;
    Ok(MemfdAlloc::Dedicated { fd, base })
}

/// Allocates anonymous `memfd` backing for `len` bytes, sub-allocating from [`MEMFD_SLAB_POOL`]
/// when `len <= SLAB_MAX_ALLOC` (0 syscalls on pool hit) and falling back to a dedicated `memfd`
/// for larger mappings or when the pool hits its VA cap.
pub(crate) fn alloc_memfd_region_pooled(len: usize) -> Result<MemfdAlloc, i32> {
    let page = appine_hal::page_size();
    if len == 0 || len > SLAB_MAX_ALLOC || !len.is_multiple_of(page) {
        return alloc_dedicated_memfd(len);
    }
    let max_chunks = slab_max_chunks();
    {
        let mut pool = MEMFD_SLAB_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lease) = pool.alloc_existing(len) {
            return Ok(MemfdAlloc::Slab(lease));
        }
        if pool.chunks.len() >= max_chunks {
            drop(pool);
            return alloc_dedicated_memfd(len);
        }
    }
    let (fd, base) = alloc_memfd_region(SLAB_CHUNK_BYTES)?;
    let mut pool = MEMFD_SLAB_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.chunks.len() >= max_chunks {
        let reused = pool.alloc_existing(len);
        drop(pool);
        // SAFETY: newly allocated chunk was never inserted into the pool or shared.
        unsafe { appine_hal::unmap(base, SLAB_CHUNK_BYTES) };
        drop(fd);
        return match reused {
            Some(lease) => Ok(MemfdAlloc::Slab(lease)),
            None => alloc_dedicated_memfd(len),
        };
    }
    let id = pool.next_id;
    pool.next_id += 1;
    let chunk = Arc::new(SlabChunk {
        id,
        fd,
        base,
        len: SLAB_CHUNK_BYTES,
    });
    let mut free = BTreeMap::new();
    if SLAB_CHUNK_BYTES > len {
        free.insert(len, SLAB_CHUNK_BYTES - len);
    }
    pool.chunks.push(SlabChunkEntry {
        chunk: chunk.clone(),
        free,
        free_bytes: SLAB_CHUNK_BYTES - len,
    });
    Ok(MemfdAlloc::Slab(MemfdSlabLease {
        chunk,
        offset: 0,
        len,
    }))
}

/// Reclaims pages in `[used_start, used_end)` of an exclusively owned `memfd` extent via
/// `FALLOC_FL_PUNCH_HOLE` (with `MADV_REMOVE` and zero-fill fallbacks).
///
/// # Safety
/// `[base, base + len)` must map `[file_off_base, file_off_base + len)` of `fd` exclusively with
/// no concurrent guest or host readers/writers.
unsafe fn reclaim_memfd_extent(
    fd: std::os::fd::RawFd,
    file_off_base: usize,
    base: NonNull<u8>,
    len: usize,
    used_start: usize,
    used_end: usize,
) {
    let page = appine_hal::page_size();
    if used_start >= used_end {
        return;
    }
    let end = used_end.min(len);
    let start = used_start.min(end) & !(page - 1);
    let aligned_end = end.next_multiple_of(page).min(len);
    if start >= aligned_end {
        return;
    }
    let discard_len = aligned_end - start;
    let file_off = (file_off_base + start) as u64;
    let punched = appine_hal::punch_hole(fd, file_off, discard_len as u64).is_ok()
        // SAFETY: caller guarantees exclusive ownership of `[base, base + len)` and page alignment.
        || unsafe {
            let ptr = NonNull::new_unchecked(base.as_ptr().add(start));
            appine_hal::remove(ptr, discard_len).is_ok()
        };
    if !punched {
        // SAFETY: caller guarantees exclusive ownership of `[base, base + len)`.
        unsafe {
            std::ptr::write_bytes(base.as_ptr().add(start), 0, discard_len);
        }
    }
}

/// Reclaims pages in `[used_start, used_end)` of a released slab extent via `FALLOC_FL_PUNCH_HOLE`
/// (with `MADV_REMOVE` and zero-fill fallbacks) and returns the extent to [`MEMFD_SLAB_POOL`].
fn release_memfd_slab(lease: MemfdSlabLease, used_start: usize, used_end: usize) {
    // SAFETY: `lease` owns `[lease.offset, lease.offset + lease.len)` exclusively.
    unsafe {
        reclaim_memfd_extent(
            lease.chunk.fd.as_raw_fd(),
            lease.offset,
            lease.base(),
            lease.len,
            used_start,
            used_end,
        );
    }

    let mut dropped_chunks: Vec<Arc<SlabChunk>> = Vec::new();
    {
        let mut pool = MEMFD_SLAB_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = pool
            .chunks
            .iter_mut()
            .find(|e| e.chunk.id == lease.chunk.id)
        {
            entry.free_extent(lease.offset, lease.len);
        }
        let mut idle_count = pool.chunks.iter().filter(|e| e.is_idle()).count();
        if idle_count > SLAB_MAX_IDLE_CHUNKS {
            let mut i = pool.chunks.len();
            while i > 0 && idle_count > SLAB_MAX_IDLE_CHUNKS {
                i -= 1;
                if pool.chunks[i].is_idle() {
                    let removed = pool.chunks.swap_remove(i);
                    dropped_chunks.push(removed.chunk);
                    idle_count -= 1;
                }
            }
        }
    }
    drop(lease);
    drop(dropped_chunks);
}

/// Reclaims pages in `[used_start, used_end)` of a released [`SegMemfdLease`] via
/// `FALLOC_FL_PUNCH_HOLE` **before** clearing the extent from [`SegMemfd::occupied`], ensuring
/// any subsequent reuse of the same guest offset sees guaranteed zeros and never aliases an
/// in-flight teardown.
fn release_seg_memfd_lease(lease: SegMemfdLease, used_start: usize, used_end: usize) {
    // SAFETY: `lease` owns `[lease.offset, lease.offset + lease.len)` exclusively.
    unsafe {
        reclaim_memfd_extent(
            lease.seg.fd.as_raw_fd(),
            lease.offset,
            lease.base(),
            lease.len,
            used_start,
            used_end,
        );
    }
    lease.seg.release_extent(lease.offset, lease.len);
    drop(lease);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::flags;
    use crate::uaccess::UserSlice;

    /// Serialize arena pool tests since `POOL` is process-global.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Creates a shared `Mm` with Direct Arena layout enabled and a live `4 GiB` buddy lease.
    fn new_arena_mm(
        owners: &std::rc::Rc<crate::cell::RefCell<ArenaOwners>>,
    ) -> (std::rc::Rc<crate::cell::RefCell<Mm>>, u64) {
        new_arena_mm_sized(owners, MIN_ARENA_SIZE)
    }

    /// Creates a shared `Mm` with Direct Arena layout enabled and a live `size`-byte buddy lease.
    fn new_arena_mm_sized(
        owners: &std::rc::Rc<crate::cell::RefCell<ArenaOwners>>,
        size: u64,
    ) -> (std::rc::Rc<crate::cell::RefCell<Mm>>, u64) {
        let mm_rc = Mm::new().into_shared();
        let base = {
            let mut mm = mm_rc.borrow_mut();
            mm.enable_direct_arena_layout();
            let lease = owners
                .borrow_mut()
                .acquire_or_evict(mm.id, size)
                .expect("arena lease");
            let (base, got_size) = (lease.base(), lease.size());
            assert_eq!(got_size, size);
            owners
                .borrow_mut()
                .record(mm.id, std::rc::Rc::downgrade(&mm_rc));
            // Attach lease directly to verify mirroring on x86_64 as well as aarch64.
            mm.attach_direct_arena_for_test(lease, Some(std::rc::Rc::clone(owners)));
            base
        };
        (mm_rc, base)
    }

    fn new_owners() -> std::rc::Rc<crate::cell::RefCell<ArenaOwners>> {
        std::rc::Rc::new(crate::cell::RefCell::new(ArenaOwners::default()))
    }

    #[test]
    fn tier_capabilities_match_execution_modes() {
        use crate::process::Tier;

        assert!(!Tier::Interpreter.uses_dbt());
        assert!(!Tier::Interpreter.uses_direct_arena());
        assert!(!Tier::Interpreter.uses_native());
        assert!(Tier::Dbt.uses_dbt());
        assert!(!Tier::Dbt.uses_direct_arena());
        assert!(!Tier::Dbt.uses_native());
        assert!(Tier::DirectArena.uses_dbt());
        assert!(Tier::DirectArena.uses_direct_arena());
        assert!(!Tier::DirectArena.uses_native());
        assert!(Tier::Native.uses_dbt());
        assert!(!Tier::Native.uses_direct_arena());
        assert!(Tier::Native.uses_native());
        assert_eq!(
            is_supported(),
            appine_engine::Dbt::is_supported() && host_page_eligible()
        );
    }

    #[test]
    fn pool_reserves_splits_coalesces_and_trims_cleanly() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let max_sz = max_arena_size();
        let cap = pool_soft_cap_for_test();
        let max_blocks = (cap / max_sz) as usize;
        assert!(max_blocks >= 2, "expected soft cap >= 2 * max_arena_size");

        // 1. Split 4 GiB / 8 GiB / 16 GiB blocks and verify buddy coalescing back up to max_sz.
        let l4a = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("4 GiB a");
        let l4b = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("4 GiB b");
        let l8 = ArenaLease::try_acquire(8 << 30).expect("8 GiB");
        assert_eq!(l4a.size(), MIN_ARENA_SIZE);
        assert_eq!(l4b.size(), MIN_ARENA_SIZE);
        assert_eq!(l8.size(), 8 << 30);
        // Buddies must be disjoint.
        assert!(l4a.base() + l4a.size() <= l4b.base() || l4b.base() + l4b.size() <= l4a.base());
        drop(l4a);
        drop(l4b);
        drop(l8);

        // 2. Exhaust the pool using max-order leases, verify exhaustion, then release and trim.
        let mut leases = Vec::new();
        for _ in 0..max_blocks {
            let lease = ArenaLease::try_acquire(max_sz).expect("max-order lease");
            assert_eq!(lease.size(), max_sz);
            leases.push(lease);
        }
        assert!(
            ArenaLease::try_acquire(MIN_ARENA_SIZE).is_none(),
            "pool should be exhausted at soft cap"
        );
        let freed_base = leases.pop().unwrap().base();
        let reacquired = ArenaLease::try_acquire(max_sz).expect("released block reused");
        assert_eq!(reacquired.base(), freed_base);
        drop(reacquired);
        drop(leases);

        // 3. Reclaim idle secondary superblocks back to 1 primary superblock.
        let reclaimed = trim_idle_superblocks();
        let (sb_count, reserved, allocated) = pool_stats_for_test();
        assert_eq!(allocated, 0);
        assert_eq!(sb_count, 1, "trim should keep exactly 1 primary superblock");
        assert!(reserved >= max_sz);
        assert!(reclaimed >= max_blocks - 1 || max_blocks == 1);
        // Subsequent acquisition succeeds immediately from the retained primary superblock.
        let fresh = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("post-trim acquire");
        assert_eq!(fresh.size(), MIN_ARENA_SIZE);
    }

    #[test]
    fn buddy_pool_split_coalesce_poison_and_headroom_unit() {
        // 1. 39-bit buddy split/coalesce, best-fit, headroom floor, fragmented fallback, poison,
        //    and idle secondary superblock trim.
        let mut pool = ArenaPool::new_for_test(true, POOL_SOFT_CAP_39BIT);
        let next_base = std::cell::Cell::new(0x10_0000_0000u64);
        let reserve_ok = |sz: u64| -> Option<u64> {
            let b = next_base.get();
            next_base.set(b + sz + 0x1000_0000);
            Some(b)
        };

        // Acquire 8 x 4 GiB blocks -> all come from one 32 GiB superblock.
        let mut blocks = Vec::new();
        for _ in 0..8 {
            let b = pool
                .try_acquire_with(MIN_ARENA_SIZE, reserve_ok, || Some(394 << 30))
                .expect("4G block");
            blocks.push(b);
        }
        assert_eq!(pool.superblocks.len(), 1);
        assert_eq!(pool.total_reserved, 32 << 30);

        // Acquire a 9th 4 GiB block -> lazily reserves a second 32 GiB superblock.
        let ninth = pool
            .try_acquire_with(MIN_ARENA_SIZE, reserve_ok, || Some(362 << 30))
            .expect("9th 4G block");
        assert_eq!(pool.superblocks.len(), 2);
        assert_eq!(pool.total_reserved, 64 << 30);

        // Release blocks 0..7 in sb #1 -> must coalesce cleanly back into a single 32 GiB block.
        for &(sb_id, base, ord) in &blocks {
            pool.release(sb_id, base, ord);
        }
        assert_eq!(pool.superblocks[0].allocated_bytes, 0);
        assert_eq!(pool.superblocks[0].free_mask, 0x00ff);

        // Best-fit check: allocating 4 GiB should take from sb #2 (already split to 7 free slots)
        // rather than splitting sb #1's pristine 32 GiB (8 free slots) superblock!
        let tenth = pool
            .try_acquire_with(MIN_ARENA_SIZE, reserve_ok, || Some(362 << 30))
            .expect("best-fit 4G");
        assert_eq!(
            tenth.0, ninth.0,
            "best-fit must reuse already-split superblock #2"
        );
        assert_eq!(
            pool.superblocks[0].free_mask, 0x00ff,
            "sb #1 must stay unsplit 32 GiB"
        );

        // Trim while sb #2 is active and sb #1 is completely idle -> sb #1 is reclaimed!
        let unmapped = pool.take_idle_secondary_superblocks();
        assert_eq!(unmapped.len(), 1);
        assert_eq!(unmapped[0].1, 32 << 30);
        assert_eq!(pool.superblocks.len(), 1);
        assert_eq!(pool.total_reserved, 32 << 30);

        // Poison `ninth` (4 GiB) in sb #2, release `tenth`: sb #2 must NOT be reclaimable,
        // while the non-poisoned upper half (16 GiB) remains usable!
        pool.mark_poisoned(ninth.0, ninth.2);
        pool.release(tenth.0, tenth.1, tenth.2);
        assert!(!pool.superblocks[0].is_reclaimable());
        let b16 = pool
            .try_acquire_with(16 << 30, reserve_ok, || Some(362 << 30))
            .expect("upper 16 GiB buddy still usable alongside poisoned 4 GiB block");
        assert_eq!(b16.0, ninth.0);
        pool.release(b16.0, b16.1, b16.2);

        // Fragmented 39-bit fallback: fail 32 GiB reservation, succeed on 16 GiB.
        let b16_frag = pool
            .try_acquire_with(
                16 << 30,
                |sz| (sz <= (16 << 30)).then(|| reserve_ok(sz)).flatten(),
                || Some(300 << 30),
            )
            .expect("existing sb #2 serves 16 GiB");
        let b16_new = pool
            .try_acquire_with(
                16 << 30,
                |sz| (sz <= (16 << 30)).then(|| reserve_ok(sz)).flatten(),
                || Some(300 << 30),
            )
            .expect("fragmented host falls back to 16 GiB superblock");
        assert_eq!(pool.superblocks.len(), 2);
        assert_eq!(pool.superblocks[1].size, 16 << 30);

        // 39-bit headroom floor: with only 136 GiB free VA, reserving 16 GiB would breach the
        // 128 GiB headroom floor -> must step down / refuse!
        assert!(
            pool.try_acquire_with(16 << 30, reserve_ok, || Some(136 << 30))
                .is_none(),
            "must refuse 16 GiB superblock when headroom floor would be breached"
        );
        // 4 GiB still fits inside (136 GiB - 128 GiB - 128 KiB > 4 GiB).
        let b4_tight = pool
            .try_acquire_with(MIN_ARENA_SIZE, reserve_ok, || Some(136 << 30))
            .expect("4 GiB fits within remaining headroom above floor");
        pool.release(b4_tight.0, b4_tight.1, b4_tight.2);
        pool.release(b16_frag.0, b16_frag.1, b16_frag.2);
        pool.release(b16_new.0, b16_new.1, b16_new.2);

        // Trim: poisoned sb #2 stays pinned, idle 16 GiB secondary superblock is reclaimed!
        let unmapped2 = pool.take_idle_secondary_superblocks();
        assert_eq!(unmapped2.len(), 1);
        assert_eq!(unmapped2[0].1, 16 << 30);
        assert_eq!(pool.superblocks.len(), 1);
        assert_eq!(pool.superblocks[0].id, ninth.0);

        // 2. `/proc/self/maps` parser sanity check (39-bit vs 48-bit + overlap handling).
        let sample_39 = "00100000-00200000 r-xp 00000000 00:00 0\n\
                         637c93a000-6380000000 rw-p 00000000 00:00 0\n";
        let (max_end, mapped_39) = parse_proc_self_maps_va(sample_39);
        assert!(max_end < HOST_VA_LIMIT_39BIT);
        assert_eq!(mapped_39, 0x10_0000 + (0x63_8000_0000 - 0x63_7c93_a000));

        let sample_48 = "7fff00000000-7fff00020000 rw-p 00000000 00:00 0 [stack]\n";
        let (max_end_48, mapped_48_in_39) = parse_proc_self_maps_va(sample_48);
        assert!(max_end_48 > HOST_VA_LIMIT_39BIT);
        assert_eq!(mapped_48_in_39, 0);
    }

    #[test]
    fn shared_boundary_guard_band_invariants() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let f = filled_memfd(c"direct-arena-guard-test", 0x5a, 4);
        let raw = f.as_raw_fd();
        let lease = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("4 GiB lease");
        assert_eq!(lease.usable_end(), MIN_ARENA_SIZE - GUARD_BYTES);

        // Low guard [0, GUARD_BYTES) must be rejected by mirror_fd.
        assert_eq!(
            lease.mirror_fd(0, PAGE_SIZE, raw, 0, prot::READ, false),
            ArenaOpResult::OutOfBounds
        );
        assert_eq!(
            lease.mirror_fd(
                GUARD_BYTES - PAGE_SIZE,
                PAGE_SIZE,
                raw,
                0,
                prot::READ,
                false
            ),
            ArenaOpResult::OutOfBounds
        );
        // High guard [size - GUARD_BYTES, size) must be rejected by mirror_fd.
        assert_eq!(
            lease.mirror_fd(
                MIN_ARENA_SIZE - GUARD_BYTES,
                PAGE_SIZE,
                raw,
                0,
                prot::READ,
                false
            ),
            ArenaOpResult::OutOfBounds
        );
        assert_eq!(
            lease.mirror_fd(
                MIN_ARENA_SIZE - GUARD_BYTES - PAGE_SIZE,
                2 * PAGE_SIZE,
                raw,
                0,
                prot::READ,
                false
            ),
            ArenaOpResult::OutOfBounds
        );
        // Exact interior edges must succeed.
        assert_eq!(
            lease.mirror_fd(GUARD_BYTES, PAGE_SIZE, raw, 0, prot::READ, false),
            ArenaOpResult::Ok
        );
        assert_eq!(
            lease.mirror_fd(
                MIN_ARENA_SIZE - GUARD_BYTES - PAGE_SIZE,
                PAGE_SIZE,
                raw,
                0,
                prot::READ,
                false
            ),
            ArenaOpResult::Ok
        );
        drop(lease);

        // End-to-end Mm check: mapping straddling GUARD_BYTES ([32 KiB, 128 KiB)) keeps
        // [32 KiB, 64 KiB) unmirrored while mirroring [64 KiB, 128 KiB) coherently, and mapping
        // into [4 GiB - 64 KiB, 4 GiB) triggers elastic growth 4 GiB -> 8 GiB.
        let owners = new_owners();
        let (mm_rc, base0) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            let low_start = GUARD_BYTES - 8 * PAGE_SIZE; // 32 KiB
            let low_len = 24 * PAGE_SIZE; // 96 KiB -> [32 KiB, 128 KiB)
            let mapped = mm
                .mmap(
                    low_start,
                    low_len,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mapped, low_start);
            assert_eq!(mm.direct_arena_size(), MIN_ARENA_SIZE);
            assert!(!mm.arena_is_mirrored_for_test(low_start, 8 * PAGE_SIZE));
            assert_eq!(
                mm.ensure_arena_mirrored(low_start, prot::WRITE),
                ArenaMirrorOutcome::Unmirrorable,
                "pages below GUARD_BYTES must stay unmirrored and step via Tier 0"
            );
            assert_eq!(
                mm.ensure_arena_mirrored(GUARD_BYTES, prot::WRITE),
                ArenaMirrorOutcome::Mirrored,
                "pages at/above GUARD_BYTES in the same VMA must mirror coherently"
            );
            unsafe { ((base0 + GUARD_BYTES) as *mut u64).write_volatile(0x1357_2468_abcd_ef00) };
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(GUARD_BYTES, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1357_2468_abcd_ef00);

            // Mapping into the 4 GiB high guard band [4 GiB - 64 KiB, 4 GiB) grows to 8 GiB.
            let guard_map = mm
                .mmap(
                    MIN_ARENA_SIZE - GUARD_BYTES,
                    GUARD_BYTES,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(guard_map, MIN_ARENA_SIZE - GUARD_BYTES);
            assert_eq!(mm.direct_arena_size(), 8 << 30);
            let base1 = mm.direct_arena_base();
            assert_eq!(
                mm.ensure_arena_mirrored(guard_map, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe { ((base1 + guard_map) as *mut u64).write_volatile(0x9988_7766_5544_3322) };
            mm.read(UserSlice::new(guard_map, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x9988_7766_5544_3322);
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn elastic_growth_across_mmap_mremap_and_brk_preserves_code_space() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let groups = crate::mm::CodeGroups::default();
        let mm_rc = Mm::new().into_shared();
        let rw = prot::READ | prot::WRITE;

        let (low_addr, pf_addr, code_space_ptr) = {
            let mut mm = mm_rc.borrow_mut();
            mm.enable_direct_arena_layout();
            let low_addr = mm
                .mmap(
                    0,
                    4 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert!(low_addr + 4 * PAGE_SIZE <= MIN_ARENA_SIZE - GUARD_BYTES);
            let f = filled_memfd(c"direct-arena-grow-pf", 0x3c, 2);
            let pf_addr = mm
                .mmap(
                    0,
                    2 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((f.as_raw_fd(), 0, true)),
                )
                .unwrap();
            if appine_engine::Dbt::is_supported() {
                let cs = mm
                    .code_space_with_arenas(&groups, None, Some(&owners))
                    .expect("Tier 2 CodeSpace");
                assert!(cs.space.uses_arena());
                assert_eq!(mm.direct_arena_size(), MIN_ARENA_SIZE);
                (low_addr, pf_addr, Some(Arc::as_ptr(&cs) as usize))
            } else {
                let lease = owners
                    .borrow_mut()
                    .acquire_or_evict(mm.id, MIN_ARENA_SIZE)
                    .expect("4 GiB lease");
                owners
                    .borrow_mut()
                    .record(mm.id, std::rc::Rc::downgrade(&mm_rc));
                mm.attach_direct_arena_for_test(lease, Some(std::rc::Rc::clone(&owners)));
                (low_addr, pf_addr, None)
            }
        };

        let gens = mm_rc.borrow().generations();
        let space_gen0 = gens.space.load(Ordering::SeqCst);
        let arena_gen0 = gens.arena.load(Ordering::SeqCst);

        // Seed data through the initial 4 GiB arena window.
        {
            let mut mm = mm_rc.borrow_mut();
            let base0 = mm.direct_arena_base();
            assert_eq!(
                mm.ensure_arena_mirrored(low_addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert_eq!(
                mm.ensure_arena_mirrored(pf_addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base0 + low_addr) as *mut u64).write_volatile(0x1111_2222_3333_4444);
                ((base0 + pf_addr) as *mut u64).write_volatile(0xaaaa_bbbb_cccc_dddd);
            }
        }

        // 1. mmap at 4 GiB triggers elastic growth 4 GiB -> 8 GiB without replacing code_space.
        let addr_4g = 4u64 << 30;
        {
            let mut mm = mm_rc.borrow_mut();
            let mapped = mm
                .mmap(
                    addr_4g,
                    4 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mapped, addr_4g);
            assert_eq!(mm.direct_arena_size(), 8 << 30);
            assert_eq!(gens.space.load(Ordering::SeqCst), space_gen0);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 1);
            assert_eq!(mm.code_space_ptr_for_test(), code_space_ptr);

            let base1 = mm.direct_arena_base();
            // Prior < 4 GiB mappings must stay immediately readable at the new base.
            assert_eq!(
                unsafe { ((base1 + low_addr) as *const u64).read_volatile() },
                0x1111_2222_3333_4444
            );
            assert_eq!(
                unsafe { ((base1 + pf_addr) as *const u64).read_volatile() },
                0xaaaa_bbbb_cccc_dddd
            );
            assert_eq!(
                mm.ensure_arena_mirrored(addr_4g, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe { ((base1 + addr_4g) as *mut u64).write_volatile(0x4000_4000_4000_4000) };
        }

        // 1b. Pure `PROT_NONE` reservations crossing 8 GiB - 64 KiB (via `mmap` or `mremap`
        //     `grow_tail`) do NOT trigger premature arena growth until made accessible via
        //     `mprotect`, which then grows 8 GiB -> 16 GiB without dropping `code_space`.
        let grow_base = (8u64 << 30) - GUARD_BYTES - 2 * PAGE_SIZE;
        {
            let mut mm = mm_rc.borrow_mut();
            let a = mm
                .mmap(
                    grow_base,
                    2 * PAGE_SIZE,
                    0,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(a, grow_base);
            assert_eq!(mm.direct_arena_size(), 8 << 30);
            let grown = mm
                .mremap(a, 2 * PAGE_SIZE, 4 * PAGE_SIZE, false, None)
                .unwrap();
            assert_eq!(grown, grow_base);
            // Still `PROT_NONE`: arena remains at 8 GiB with zero wasted growth.
            assert_eq!(mm.direct_arena_size(), 8 << 30);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 1);
            // Making the grown slice accessible triggers 8 GiB -> 16 GiB growth in place.
            mm.mprotect(grow_base, 4 * PAGE_SIZE, prot::READ | prot::WRITE)
                .unwrap();
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            assert_eq!(gens.space.load(Ordering::SeqCst), space_gen0);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 2);
            assert_eq!(mm.code_space_ptr_for_test(), code_space_ptr);
            mm.munmap(grow_base, 4 * PAGE_SIZE).unwrap();
        }

        // 2. mremap move to 17 GiB triggers 16 GiB -> 32 GiB growth without replacing code_space.
        let addr_17g = 17u64 << 30;
        {
            let mut mm = mm_rc.borrow_mut();
            let moved = mm
                .mremap(addr_4g, 4 * PAGE_SIZE, 4 * PAGE_SIZE, true, Some(addr_17g))
                .unwrap();
            assert_eq!(moved, addr_17g);
            assert_eq!(mm.direct_arena_size(), 32 << 30);
            assert_eq!(gens.space.load(Ordering::SeqCst), space_gen0);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 3);
            assert_eq!(mm.code_space_ptr_for_test(), code_space_ptr);

            let base2 = mm.direct_arena_base();
            assert_eq!(
                unsafe { ((base2 + low_addr) as *const u64).read_volatile() },
                0x1111_2222_3333_4444
            );
            assert_eq!(
                mm.ensure_arena_mirrored(addr_17g, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert_eq!(
                unsafe { ((base2 + addr_17g) as *const u64).read_volatile() },
                0x4000_4000_4000_4000
            );
        }

        // 3. brk crossing 16 GiB - 64 KiB on a fresh 16 GiB arena triggers 16 GiB -> 32 GiB via
        //    `grow_heap` without replacing code_space.
        {
            let (brk_mm_rc, _) = new_arena_mm_sized(&owners, 16 << 30);
            let brk_gens = brk_mm_rc.borrow().generations();
            let brk_space0 = brk_gens.space.load(Ordering::SeqCst);
            let brk_arena0 = brk_gens.arena.load(Ordering::SeqCst);
            let mut mm = brk_mm_rc.borrow_mut();
            let brk0 = (16u64 << 30) - GUARD_BYTES - PAGE_SIZE;
            mm.set_brk(brk0);
            assert_eq!(mm.brk(brk0 + PAGE_SIZE, false), brk0 + PAGE_SIZE);
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            let brk_hi = brk0 + 4 * PAGE_SIZE; // crosses 16 GiB - 64 KiB via grow_heap
            assert_eq!(mm.brk(brk_hi, false), brk_hi);
            assert_eq!(mm.direct_arena_size(), 32 << 30);
            assert_eq!(brk_gens.space.load(Ordering::SeqCst), brk_space0);
            assert_eq!(brk_gens.arena.load(Ordering::SeqCst), brk_arena0 + 1);

            let base3 = mm.direct_arena_base();
            assert_eq!(
                mm.ensure_arena_mirrored(brk0 + 2 * PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base3 + brk0 + 2 * PAGE_SIZE) as *mut u64).write_volatile(0x1616_3232_0000_7777);
            }
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(brk0 + 2 * PAGE_SIZE, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1616_3232_0000_7777);
            drop(mm);
            owners.borrow_mut().remove(brk_mm_rc.borrow().id);
        }

        // 3b. Unhinted bottom-up spillover > 4 GiB from a 4 GiB arena stays 4 GiB while `PROT_NONE`
        //     and grows elastically (4G -> 16G) once a sub-range past 8 GiB - 64 KiB becomes
        //     accessible.
        {
            let (spill_rc, _) = new_arena_mm(&owners);
            let mut mm = spill_rc.borrow_mut();
            let spill = mm
                .mmap(
                    0,
                    4u64 << 30,
                    0,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE,
                    None,
                )
                .unwrap();
            assert_eq!(spill, MIN_ARENA_SIZE);
            assert_eq!(mm.direct_arena_size(), MIN_ARENA_SIZE);
            // Making the top page of [4 GiB, 8 GiB) accessible needs 8 GiB + 64 KiB guard -> 16 GiB.
            mm.mprotect(spill + (4u64 << 30) - PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            drop(mm);
            owners.borrow_mut().remove(spill_rc.borrow().id);
        }

        // 4. Mapping past max_arena_size() - GUARD_BYTES enters Hybrid Tier 2 sparse-high-VA mode
        //    without demoting or disturbing existing Window 0 data.
        {
            let mut mm = mm_rc.borrow_mut();
            let too_high = max_arena_size();
            let mapped = mm
                .mmap(
                    too_high,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mapped, too_high);
            assert_ne!(mm.direct_arena_base(), 0);
            assert!(mm.is_arena_sparse_high_va());
            assert_eq!(gens.space.load(Ordering::SeqCst), space_gen0);
            // Existing low data remains intact in Window 0 and high data is readable/writable.
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(low_addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1111_2222_3333_4444);
            assert!(mm.fault_in(too_high, prot::WRITE));
            mm.write_kernel(too_high, &0x5555_6666_7777_8888u64.to_le_bytes())
                .unwrap();
            mm.read(UserSlice::new(too_high, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x5555_6666_7777_8888);
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn elastic_growth_evicts_sleeping_owners_when_pool_full() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;

        // Grower holds a 4 GiB lease; fill the rest of the pool with sleeping owners.
        let (grower_rc, base0) = new_arena_mm(&owners);
        let addr_low = {
            let mut mm = grower_rc.borrow_mut();
            let a = mm
                .mmap(
                    0,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert_eq!(
                mm.ensure_arena_mirrored(a, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe { ((base0 + a) as *mut u64).write_volatile(0xcafe_babe_0000_1234) };
            a
        };

        let mut sleepers = Vec::new();
        // Fill remaining pool capacity using largest blocks that still fit down to 4 GiB.
        for sz in [
            max_arena_size(),
            32 << 30,
            16 << 30,
            8 << 30,
            MIN_ARENA_SIZE,
        ] {
            while let Some(lease) = ArenaLease::try_acquire(sz) {
                let s_rc = Mm::new().into_shared();
                {
                    let mut smm = s_rc.borrow_mut();
                    smm.enable_direct_arena_layout();
                    owners
                        .borrow_mut()
                        .record(smm.id, std::rc::Rc::downgrade(&s_rc));
                    smm.attach_direct_arena_for_test(lease, Some(std::rc::Rc::clone(&owners)));
                }
                sleepers.push(s_rc);
            }
        }
        assert!(
            ArenaLease::try_acquire(MIN_ARENA_SIZE).is_none(),
            "pool must be full before triggering growth"
        );

        // Mapping at 5 GiB forces grower to evict sleeping owner(s) and grow 4 GiB -> 8 GiB.
        let addr_5g = 5u64 << 30;
        {
            let mut mm = grower_rc.borrow_mut();
            let mapped = mm
                .mmap(
                    addr_5g,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mapped, addr_5g);
            assert_eq!(mm.direct_arena_size(), 8 << 30);
            let base1 = mm.direct_arena_base();
            assert_eq!(
                unsafe { ((base1 + addr_low) as *const u64).read_volatile() },
                0xcafe_babe_0000_1234
            );
        }
        assert!(
            sleepers.iter().any(|s| s.borrow().direct_arena_base() == 0),
            "at least one sleeping owner must have been evicted to satisfy 8 GiB growth"
        );
        drop(sleepers);
        drop(grower_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn multithreaded_tier2_live_relocation_coherence_end_to_end() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        // Build a self-contained AArch64 guest program running on Tier 2 (`Tier::DirectArena`)
        // that spawns a peer thread spinning in Tier 2 JIT code, grows its arena live from 4 GiB
        // to 8 GiB via `mmap(0x1_0000_0000, ...)`, and verifies both threads seamlessly reload
        // `(ARENA_BASE, ARENA_MASK)` via `arena_generation` and observe coherent `< 4 GiB` and
        // `>= 4 GiB` memory without demoting or re-attaching `DbtSpace`.
        let movz = |d: u32, imm16: u32, shift: u32| 0xd280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movk = |d: u32, imm16: u32, shift: u32| 0xf280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movn = |d: u32, imm16: u32, shift: u32| 0x9280_0000 | (shift << 21) | (imm16 << 5) | d;
        let add_imm = |d: u32, n: u32, imm12: u32| 0x9100_0000 | (imm12 << 10) | (n << 5) | d;
        let add_reg = |d: u32, n: u32, m: u32| 0x8b00_0000 | (m << 16) | (n << 5) | d;
        let ldr = |t: u32, n: u32, off8: u32| 0xf940_0000 | (off8 << 10) | (n << 5) | t;
        let str_ = |t: u32, n: u32, off8: u32| 0xf900_0000 | (off8 << 10) | (n << 5) | t;
        let ldar = |t: u32, n: u32| 0xc8df_fc00 | (n << 5) | t;
        let stlr = |t: u32, n: u32| 0xc89f_fc00 | (n << 5) | t;
        let cmp_imm = |n: u32, imm12: u32| 0xf100_001f | (imm12 << 10) | (n << 5);
        let cmp_reg = |n: u32, m: u32| 0xeb00_001f | (m << 16) | (n << 5);
        let cbz = |t: u32, rel: i32| 0xb400_0000 | (((rel as u32) & 0x7ffff) << 5) | t;
        let b_ne = |rel: i32| 0x5400_0001 | (((rel as u32) & 0x7ffff) << 5);
        let b_eq = |rel: i32| 0x5400_0000 | (((rel as u32) & 0x7ffff) << 5);
        const SVC: u32 = 0xd400_0001;

        // Shared VA constants:
        //   x19 = 0x2000_0000 (low page: [0]=val_low, [8]=ready, [16]=phase)
        //   x20 = 0x1_0000_0000 (4 GiB page: [0]=val_4g, [8]=sum_out)
        let mut w: Vec<u32> = vec![
            // x19 = 0x2000_0000, x20 = 0x1_0000_0000
            movz(19, 0x2000, 1),
            movz(20, 0x0001, 2),
            // mmap(0x2000_0000, 0x4000, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS, -1, 0)
            // Maps [0x2000_0000, 0x2000_4000): page 0 = shared state, pages 1..4 = child stack.
            add_imm(0, 19, 0),
            movz(1, 0x4000, 0),
            movz(2, 3, 0),
            movz(3, 0x32, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // [x19 + 0] = 0x11223344
            movz(10, 0x3344, 0),
            movk(10, 0x1122, 1),
            str_(10, 19, 0),
            // clone(CLONE_VM|CLONE_FS|CLONE_FILES|CLONE_SIGHAND|CLONE_THREAD = 0x10f00,
            //       stack = 0x2000_4000, 0, 0, 0)
            movz(0, 0x0f00, 0),
            movk(0, 0x0001, 1),
            movz(1, 0x4000, 0),
            add_reg(1, 19, 1),
            movz(2, 0, 0),
            movz(3, 0, 0),
            movz(4, 0, 0),
            movz(8, 220, 0),
            SVC,
        ];

        // cbz x0, child_entry (patch offset after parent code)
        let cbz_idx = w.len();
        w.push(0);

        // --- Parent ---
        // Wait until child signals ready: spin on [x19 + 8] == 1
        w.push(add_imm(11, 19, 8));
        let wait_ready = w.len();
        w.push(ldar(12, 11));
        w.push(cmp_imm(12, 1));
        w.push(b_ne(wait_ready as i32 - w.len() as i32));

        // Grow arena live 4 GiB -> 8 GiB via mmap(0x1_0000_0000, 0x1000, RW, MAP_PRIVATE|MAP_FIXED|MAP_ANON, -1, 0)
        w.push(add_imm(0, 20, 0));
        w.push(movz(1, 0x1000, 0));
        w.push(movz(2, 3, 0));
        w.push(movz(3, 0x32, 0));
        w.push(movn(4, 0, 0));
        w.push(movz(5, 0, 0));
        w.push(movz(8, 222, 0));
        w.push(SVC);

        // [x20 + 0] = 0x55667788
        w.push(movz(10, 0x7788, 0));
        w.push(movk(10, 0x5566, 1));
        w.push(str_(10, 20, 0));

        // Release child: stlr [x19 + 16] = 1
        w.push(add_imm(13, 19, 16));
        w.push(movz(14, 1, 0));
        w.push(stlr(14, 13));

        // Wait until child finishes: spin on [x19 + 16] == 2
        let wait_done = w.len();
        w.push(ldar(12, 13));
        w.push(cmp_imm(12, 2));
        w.push(b_ne(wait_done as i32 - w.len() as i32));

        // Verify [x20 + 8] == 0x11223344 + 0x55667788 == 0x6688aacc
        w.push(ldr(10, 20, 1));
        w.push(movz(11, 0xaacc, 0));
        w.push(movk(11, 0x6688, 1));
        w.push(cmp_reg(10, 11));
        w.push(b_eq(3)); // skip fail exit -> ok exit
        w.push(movz(0, 1, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        // --- Child ---
        let child_idx = w.len();
        w[cbz_idx] = cbz(0, child_idx as i32 - cbz_idx as i32);
        // Signal ready: stlr [x19 + 8] = 1
        w.push(add_imm(11, 19, 8));
        w.push(movz(12, 1, 0));
        w.push(stlr(12, 11));
        // Spin actively in Tier 2 JIT code until parent sets [x19 + 16] == 1
        w.push(add_imm(13, 19, 16));
        let child_spin = w.len();
        w.push(ldar(12, 13));
        w.push(cmp_imm(12, 1));
        w.push(b_ne(child_spin as i32 - w.len() as i32));
        // Read both `< 4 GiB` and `>= 4 GiB` via relocated 8 GiB Direct Arena window!
        w.push(ldr(10, 19, 0));
        w.push(ldr(11, 20, 0));
        w.push(add_reg(10, 10, 11));
        w.push(str_(10, 20, 1));
        // Signal done: stlr [x19 + 16] = 2
        w.push(movz(12, 2, 0));
        w.push(stlr(12, 13));
        // exit(0)
        w.push(movz(0, 0, 0));
        w.push(movz(8, 93, 0));
        w.push(SVC);

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);

        let dir = std::env::temp_dir().join(format!("appine-da-mt-reloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::create(&dir).unwrap());
        crate::write_file(&dir, "/prog", &elf, 0o755, true, 0, 0).unwrap();
        let machine = crate::Machine::start(&crate::MachineOptions {
            tier: crate::Tier::DirectArena,
            rootfs: Some(dir.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        let status = machine.wait(pid);
        machine.trim_memory();
        drop(machine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            status,
            crate::ExitStatus::Exited(0),
            "multithreaded Tier 2 live 4 GiB -> 8 GiB relocation failed: {status:?}"
        );
    }

    #[test]
    fn vma_mirroring_brk_mprotect_mremap_munmap_and_discard() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();

            // 1. Anonymous mmap mirrored coherently between ARENA_BASE+gva and kernel read/write.
            let rw = prot::READ | prot::WRITE;
            let addr = mm
                .mmap(
                    0,
                    4 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert!(addr + 4 * PAGE_SIZE <= MIN_ARENA_SIZE - GUARD_BYTES);
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                let p = (base + addr) as *mut u64;
                p.write_volatile(0x1122_3344_5566_7788);
            }
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1122_3344_5566_7788);
            mm.write_kernel(addr + 8, &0xdead_beef_cafe_babeu64.to_le_bytes())
                .unwrap();
            let got = unsafe { ((base + addr + 8) as *const u64).read_volatile() };
            assert_eq!(got, 0xdead_beef_cafe_babe);

            // 2. discard_range (MADV_DONTNEED) zeroes memfd-backed pages across both views!
            let (_, res) = mm.discard_range(addr, PAGE_SIZE, false);
            res.unwrap();
            let zeroed = unsafe { ((base + addr) as *const u64).read_volatile() };
            assert_eq!(zeroed, 0, "MADV_DONTNEED on memfd must punch hole and zero");
            mm.read(UserSlice::new(addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0);

            // 3. brk grow, write, shrink, regrow must zero reclaimed tail.
            let brk0 = 0x2000_0000;
            mm.set_brk(brk0);
            assert_eq!(mm.brk(brk0 + 4 * PAGE_SIZE, false), brk0 + 4 * PAGE_SIZE);
            assert_eq!(
                mm.ensure_arena_mirrored(brk0, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base + brk0 + 2 * PAGE_SIZE) as *mut u64).write_volatile(0x5a5a_a5a5_1234_5678);
            }
            assert_eq!(mm.brk(brk0 + PAGE_SIZE, false), brk0 + PAGE_SIZE);
            assert_eq!(mm.brk(brk0 + 4 * PAGE_SIZE, false), brk0 + 4 * PAGE_SIZE);
            assert_eq!(
                mm.ensure_arena_mirrored(brk0 + 2 * PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let regrown = unsafe { ((base + brk0 + 2 * PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(regrown, 0, "shrunk+regrown brk page must read zero");

            // 4. mprotect RW -> PROT_NONE unmirrors, PROT_NONE -> RW remirrors same data.
            unsafe {
                ((base + addr + PAGE_SIZE) as *mut u64).write_volatile(0xfeed_face_0000_0042);
            }
            mm.mprotect(addr + PAGE_SIZE, PAGE_SIZE, 0).unwrap();
            assert!(!mm.arena_is_mirrored_for_test(addr + PAGE_SIZE, PAGE_SIZE));
            mm.mprotect(addr + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                mm.ensure_arena_mirrored(addr + PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let kept = unsafe { ((base + addr + PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(kept, 0xfeed_face_0000_0042);

            // 5. mremap move unmirrors old VA and mirrors new VA with intact data.
            let moved = mm
                .mremap(addr, 4 * PAGE_SIZE, 4 * PAGE_SIZE, true, None)
                .unwrap();
            if moved != addr {
                assert!(!mm.arena_is_mirrored_for_test(addr, 4 * PAGE_SIZE));
            }
            assert_eq!(
                mm.ensure_arena_mirrored(moved + PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let moved_val = unsafe { ((base + moved + PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(moved_val, 0xfeed_face_0000_0042);

            // 6. munmap unmirrors cleanly.
            mm.munmap(moved, 4 * PAGE_SIZE).unwrap();
            assert!(!mm.arena_is_mirrored_for_test(moved, 4 * PAGE_SIZE));
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn fork_cow_isolates_parent_arena_and_child_soft_mmu() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let len = 256 * 1024; // > LEND_ALL_MAX (64 KiB): exercises memfd_touched_pages!
        let (parent_rc, base) = new_arena_mm(&owners);
        let addr = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(0, len, rw, flags::MAP_PRIVATE | flags::MAP_ANONYMOUS, None)
                .unwrap();
            assert_eq!(
                parent.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // Write ONLY through H_BASE + addr (never touching region.base directly!).
            for page in 0..(len / PAGE_SIZE) {
                unsafe {
                    ((base + addr + page * PAGE_SIZE) as *mut u64)
                        .write_volatile(0xaa00_0000_0000_0000 | page);
                }
            }
            addr
        };

        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        assert_eq!(
            child_rc.borrow().direct_arena_base(),
            0,
            "forked child starts on soft-MMU"
        );

        // Child must see every page parent wrote via H_BASE + addr.
        for page in 0..(len / PAGE_SIZE) {
            let mut buf = [0u8; 8];
            child_rc
                .borrow()
                .read(UserSlice::new(addr + page * PAGE_SIZE, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0xaa00_0000_0000_0000 | page);
        }

        // Child CoW break on page 1 must not corrupt parent's arena view.
        child_rc
            .borrow_mut()
            .write_kernel(addr + PAGE_SIZE, &0xbb11_2233_4455_6677u64.to_le_bytes())
            .unwrap();
        let parent_p1 = unsafe { ((base + addr + PAGE_SIZE) as *const u64).read_volatile() };
        assert_eq!(parent_p1, 0xaa00_0000_0000_0001);

        // Parent CoW break on page 2 -> write through H_BASE must not corrupt child.
        assert!(parent_rc.borrow().cow_break(addr + 2 * PAGE_SIZE));
        unsafe {
            ((base + addr + 2 * PAGE_SIZE) as *mut u64).write_volatile(0xcc99_8877_6655_4433);
        }
        let mut buf = [0u8; 8];
        child_rc
            .borrow()
            .read(UserSlice::new(addr + 2 * PAGE_SIZE, 8), &mut buf)
            .unwrap();
        assert_eq!(u64::from_le_bytes(buf), 0xaa00_0000_0000_0002);
    }

    #[test]
    fn mapping_above_max_arena_stays_hybrid_and_idle_eviction_reclaims_block() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, _) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            assert_ne!(mm.direct_arena_base(), 0);
            let gen_before = mm.generations().space.load(Ordering::SeqCst);

            // Mapping past max_arena_size() keeps the compact 4 GiB Window 0 in Hybrid Tier 2
            // sparse-high-VA mode instead of demoting off Direct Arena.
            let high = max_arena_size() + (4u64 << 30);
            let mapped = mm
                .mmap(
                    high,
                    PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mapped, high);
            assert_ne!(mm.direct_arena_base(), 0);
            assert_eq!(mm.direct_arena_size(), MIN_ARENA_SIZE);
            assert!(mm.is_arena_sparse_high_va());
            assert_eq!(mm.generations().space.load(Ordering::SeqCst), gen_before);
        }
        drop(mm_rc);
        trim_idle_superblocks();

        // Fill the entire soft cap with max-order sleeping Mms and verify eviction succeeds.
        let max_sz = max_arena_size();
        let n = (pool_soft_cap_for_test() / max_sz) as usize;
        let mut sleepers = Vec::new();
        for _ in 0..n {
            let (s_rc, _) = new_arena_mm_sized(&owners, max_sz);
            sleepers.push(s_rc);
        }
        let first_base = sleepers[0].borrow().direct_arena_base();
        let newcomer = Mm::new().into_shared();
        let evicted_lease = owners
            .borrow_mut()
            .acquire_or_evict(newcomer.borrow().id, max_sz)
            .expect("evicting oldest sleeping owner should yield a block");
        assert_eq!(evicted_lease.base(), first_base);
        assert_eq!(
            sleepers[0].borrow().direct_arena_base(),
            0,
            "oldest sleeping owner must be demoted"
        );
        drop(evicted_lease);
        drop(sleepers);
        trim_idle_superblocks();
    }

    #[test]
    fn large_private_anon_fault_per_leaf_span_survives_fork() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let len = 8 * crate::mm::LEAF_SPAN;
        let num_pages = len / PAGE_SIZE;

        let (parent_rc, base) = new_arena_mm(&owners);
        let (addr, fault_count) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(0, len, rw, flags::MAP_PRIVATE | flags::MAP_ANONYMOUS, None)
                .unwrap();

            let mut fault_count = 0u64;
            for page in 0..num_pages {
                let gva = addr + page * PAGE_SIZE;
                if !parent.arena_is_mirrored_with_prot_for_test(gva, PAGE_SIZE, prot::WRITE) {
                    assert_eq!(parent.try_fault_in(gva, prot::WRITE), Ok(true));
                    assert_eq!(
                        parent.ensure_arena_mirrored(gva, prot::WRITE),
                        ArenaMirrorOutcome::Mirrored
                    );
                    fault_count += 1;
                }
                unsafe {
                    ((base + gva) as *mut u64).write_volatile(0xA500_0000_0000_0000 | page);
                }
            }
            (addr, fault_count)
        };

        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        let mut mismatches = 0usize;
        let mut first_bad = None;
        for page in 0..num_pages {
            let mut buf = [0u8; 8];
            child_rc
                .borrow()
                .read(UserSlice::new(addr + page * PAGE_SIZE, 8), &mut buf)
                .unwrap();
            let got = u64::from_le_bytes(buf);
            let want = 0xA500_0000_0000_0000 | page;
            if got != want {
                mismatches += 1;
                if first_bad.is_none() {
                    first_bad = Some((page, got, want));
                }
            }
        }
        assert_eq!(
            mismatches, 0,
            "child lost pages after fork (first_bad={first_bad:?}, faults={fault_count}, base={base:#x})"
        );
        assert_eq!(
            fault_count,
            len / crate::mm::LEAF_SPAN,
            "expected exactly one fault per 2 MiB LEAF_SPAN window"
        );
        owners.borrow_mut().remove(parent_rc.borrow().id);
    }

    #[test]
    fn large_private_anon_mprotect_cycle_keeps_unfaulted_pages_trapping() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let len = 8 * crate::mm::LEAF_SPAN;
        let page512_off = crate::mm::LEAF_SPAN;

        let (parent_rc, base) = new_arena_mm(&owners);
        let addr = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(0, len, rw, flags::MAP_PRIVATE | flags::MAP_ANONYMOUS, None)
                .unwrap();

            assert_eq!(parent.try_fault_in(addr, prot::WRITE), Ok(true));
            assert_eq!(
                parent.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base + addr) as *mut u64).write_volatile(0x1111_2222_3333_0000);
            }

            parent.mprotect(addr, len, prot::READ).unwrap();
            parent.mprotect(addr, len, rw).unwrap();

            assert!(
                !parent.arena_is_mirrored_for_test(addr + page512_off, PAGE_SIZE),
                "unfaulted page 512 (2 MiB) must remain PROT_NONE after mprotect cycle"
            );

            assert_eq!(
                parent.try_fault_in(addr + page512_off, prot::WRITE),
                Ok(true)
            );
            assert_eq!(
                parent.ensure_arena_mirrored(addr + page512_off, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(
                parent
                    .mmu()
                    .translate(addr + page512_off, prot::WRITE)
                    .is_some(),
                "page 512 must have a writable soft-MMU entry before fork"
            );
            unsafe {
                ((base + addr + page512_off) as *mut u64).write_volatile(0x4444_5555_6666_0200);
            }
            addr
        };

        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        let mut buf0 = [0u8; 8];
        let mut buf512 = [0u8; 8];
        child_rc
            .borrow()
            .read(UserSlice::new(addr, 8), &mut buf0)
            .unwrap();
        child_rc
            .borrow()
            .read(UserSlice::new(addr + page512_off, 8), &mut buf512)
            .unwrap();
        assert_eq!(u64::from_le_bytes(buf0), 0x1111_2222_3333_0000);
        assert_eq!(
            u64::from_le_bytes(buf512),
            0x4444_5555_6666_0200,
            "page 512 must survive fork (base={base:#x})"
        );

        parent_rc.borrow_mut().mprotect(addr, len, rw).unwrap();
        assert!(
            parent_rc
                .borrow()
                .mmu()
                .translate(addr, prot::WRITE)
                .is_none(),
            "CoW-lent page 0 must stay read-only in soft-MMU after mprotect(RW)"
        );
        assert!(
            !parent_rc
                .borrow()
                .arena_is_mirrored_with_prot_for_test(addr, PAGE_SIZE, prot::WRITE),
            "CoW-lent page 0 must not be tracked writable in Direct Arena after mprotect(RW)"
        );
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        let arena_p0 = base + addr;
        let perms = maps
            .lines()
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let range = parts.next()?;
                let perms = parts.next()?;
                let (lo, hi) = range.split_once('-')?;
                let lo = u64::from_str_radix(lo, 16).ok()?;
                let hi = u64::from_str_radix(hi, 16).ok()?;
                (lo <= arena_p0 && arena_p0 < hi).then(|| perms.to_string())
            })
            .expect("arena page 0 VMA in /proc/self/maps");
        assert!(
            !perms.contains('w'),
            "CoW-lent page 0 in Direct Arena must remain non-writable after mprotect(RW), got {perms}"
        );

        owners.borrow_mut().remove(parent_rc.borrow().id);
    }

    #[test]
    fn private_file_memfd_discard_release_and_refresh_extent() {
        use std::io::Write;
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let mut file = appine_hal::memfd(c"direct-arena-pf").unwrap();
        let orig = vec![0x42u8; PAGE_SIZE as usize];
        file.write_all(&orig).unwrap();
        let raw = file.as_raw_fd();

        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();

            // Map 2 pages RW PrivateFile over a 1-page file -> converted to memfd.
            let rw = prot::READ | prot::WRITE;
            let addr = mm
                .mmap(
                    0,
                    2 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((raw, 0, true)),
                )
                .unwrap();
            assert!(
                mm.vma_is_memfd_for_test(addr),
                "writable PrivateFile should use memfd backing in Direct Arena"
            );
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // Dirty page 0 through the Direct Arena mirror.
            unsafe {
                ((base + addr) as *mut u8).write_volatile(0x99);
            }
            let mut b = [0u8; 1];
            mm.read(UserSlice::new(addr, 1), &mut b).unwrap();
            assert_eq!(b[0], 0x99);

            // 1. MADV_DONTNEED (`discard_range`) must return a Reread for memfd PrivateFile
            //    instead of running a no-op `discard_file_host`.
            let (rereads, res) = mm.discard_range(addr, PAGE_SIZE, false);
            res.unwrap();
            assert_eq!(rereads.len(), 1);
            assert_eq!(rereads[0].addr, addr);
            assert_eq!(rereads[0].len, PAGE_SIZE);
            mm.fill_private(addr, &orig);
            let restored = unsafe { ((base + addr) as *const u8).read_volatile() };
            assert_eq!(restored, 0x42, "fill_private must restore arena mirror too");

            // 2. Grow the underlying file to 2 pages -> `fault_past_eof` / `refresh_file_extent`
            //    must split and map the newly grown tail instead of exposing memfd zeros.
            let page1_data = vec![0x7au8; PAGE_SIZE as usize];
            file.write_all(&page1_data).unwrap();
            assert_eq!(mm.fault_past_eof(addr + PAGE_SIZE, prot::READ), Some(false));
            mm.read(UserSlice::new(addr + PAGE_SIZE, 1), &mut b)
                .unwrap();
            assert_eq!(b[0], 0x7a, "grown file tail must reflect real file bytes");

            // 3. `Mm::release` (process_mrelease) must punch-hole / zero memfd-backed PrivateFile
            //    pages rather than calling no-op `discard_whole_host_pages`.
            mm.release();
            let after_release = unsafe { ((base + addr) as *const u8).read_volatile() };
            assert_eq!(
                after_release, 0,
                "Mm::release must discard memfd-backed PrivateFile"
            );
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn write_force_unmirrors_read_only_non_memfd_private_file() {
        use std::io::Write;
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let mut file = appine_hal::memfd(c"direct-arena-ro-pf").unwrap();
        let orig = vec![0x11u8; PAGE_SIZE as usize];
        file.write_all(&orig).unwrap();
        let raw = file.as_raw_fd();

        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();

            let addr = mm
                .mmap(
                    0,
                    PAGE_SIZE,
                    prot::READ,
                    flags::MAP_PRIVATE,
                    Some((raw, 0, false)),
                )
                .unwrap();
            assert!(!mm.vma_is_memfd_for_test(addr));
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.arena_is_mirrored_for_test(addr, PAGE_SIZE));
            let before = unsafe { ((base + addr) as *const u8).read_volatile() };
            assert_eq!(before, 0x11);

            // SAFETY: `mm` outlives `cpu` in this scope.
            let cpu = unsafe { appine_engine::Cpu::new(mm.mmu()) };
            let sync = Arc::new(crate::task::TaskSync {
                in_guest: AtomicBool::new(false),
                kicker: cpu.kicker(),
                entry: crate::task::KernelEntry::default(),
                native_host_ids: std::sync::atomic::AtomicU64::new(0),
            });
            mm.write_force(addr, &[0x55, 0x66, 0x77, 0x88], &sync)
                .unwrap();
            assert!(
                !mm.arena_is_mirrored_for_test(addr, PAGE_SIZE),
                "write_force on non-memfd RO PrivateFile must unmirror stale MAP_PRIVATE view"
            );
            // Subsequent Direct Arena fault promotes the eligible written PrivateFile to a
            // coherent pooled memfd rather than re-mirroring stale raw-fd bytes.
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.vma_is_memfd_for_test(addr));
            assert!(mm.arena_is_mirrored_for_test(addr, PAGE_SIZE));
            let mirrored_after =
                unsafe { std::slice::from_raw_parts((base + addr) as *const u8, 4).to_vec() };
            assert_eq!(
                mirrored_after,
                vec![0x55, 0x66, 0x77, 0x88],
                "promoted memfd mirror must expose the patched bytes, not stale file contents"
            );
            let mut got = [0u8; 4];
            mm.read(UserSlice::new(addr, 4), &mut got).unwrap();
            assert_eq!(got, [0x55, 0x66, 0x77, 0x88]);
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn oversized_private_file_shrunk_promotes_to_memfd_on_demand() {
        use std::io::Write;
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        // Mimics musl loading libscudo.so: a writable PT_LOAD segment with a huge `.bss` tail
        // (`len > WRITABLE_FILE_MEMFD_MAX`, `file_len = 2 * PAGE_SIZE`), immediately followed by
        // `MAP_ANONYMOUS | MAP_FIXED` overwriting `.bss` and `mprotect(PROT_READ)` for GNU_RELRO.
        let mut file = appine_hal::memfd(c"direct-arena-scudo-like").unwrap();
        let mut content = vec![0x22u8; PAGE_SIZE as usize];
        content.extend(vec![0x33u8; PAGE_SIZE as usize]);
        file.write_all(&content).unwrap();
        let raw = file.as_raw_fd();

        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            let oversized_len = WRITABLE_FILE_MEMFD_MAX + 2 * PAGE_SIZE;
            let addr = mm
                .mmap(
                    0,
                    oversized_len,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE,
                    Some((raw, 0, true)),
                )
                .unwrap();
            assert!(
                !mm.vma_is_memfd_for_test(addr),
                "oversized PrivateFile mapping should skip eager memfd allocation"
            );

            // Carve away the past-EOF `.bss` tail with MAP_ANONYMOUS | MAP_FIXED, leaving 8 KiB.
            let bss_start = addr + 2 * PAGE_SIZE;
            let bss_len = oversized_len - 2 * PAGE_SIZE;
            let bss = mm
                .mmap(
                    bss_start,
                    bss_len,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(bss, bss_start);

            // Simulate dynamic linker relocations to the GOT page (page 0) and globals (page 1),
            // then GNU_RELRO mprotect(PROT_READ) on page 0.
            mm.write(UserSlice::new(addr, 4), &[0xde, 0xad, 0xbe, 0xef])
                .unwrap();
            mm.write(
                UserSlice::new(addr + PAGE_SIZE, 4),
                &[0xca, 0xfe, 0xba, 0xbe],
            )
            .unwrap();
            mm.mprotect(addr, PAGE_SIZE, prot::READ).unwrap();

            assert!(!mm.vma_is_memfd_for_test(addr));
            assert!(!mm.vma_is_memfd_for_test(addr + PAGE_SIZE));

            // First Direct Arena fault on each shrunk slice promotes it to a coherent pooled memfd.
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.vma_is_memfd_for_test(addr));
            assert!(mm.arena_is_mirrored_for_test(addr, PAGE_SIZE));
            let relro =
                unsafe { std::slice::from_raw_parts((base + addr) as *const u8, 4).to_vec() };
            assert_eq!(relro, vec![0xde, 0xad, 0xbe, 0xef]);

            assert_eq!(
                mm.ensure_arena_mirrored(addr + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.vma_is_memfd_for_test(addr + PAGE_SIZE));
            assert!(mm.arena_is_mirrored_for_test(addr + PAGE_SIZE, PAGE_SIZE));
            let data = unsafe {
                std::slice::from_raw_parts((base + addr + PAGE_SIZE) as *const u8, 4).to_vec()
            };
            assert_eq!(data, vec![0xca, 0xfe, 0xba, 0xbe]);
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn tmpfs_private_file_is_never_converted_to_memfd() {
        use crate::mm::FileSource;
        use crate::vfs::TmpfsMapping;
        use std::rc::Rc;

        let (vfs, mount, _dir) = crate::vfs::tests::tmpfs_at_root_dev_boundary("arena-tmpfs-pf");
        let vfs = Rc::new(vfs);
        let (dev, root) = (mount.dev, mount.root.ino().unwrap());
        let (ino, file) = vfs
            .store()
            .create_file(root, b"tmpfs-pf", 0o600, 0, 0)
            .unwrap();
        file.set_len(PAGE_SIZE).unwrap();
        let mapping = TmpfsMapping::new(vfs.clone(), dev, ino, file.as_raw_fd()).unwrap();

        let mut mm = Mm::new();
        mm.enable_direct_arena_layout();

        // Direct writable PrivateFile tmpfs mmap must stay file-backed, not memfd.
        let rw_addr = mm
            .map(
                0,
                PAGE_SIZE,
                prot::READ | prot::WRITE,
                flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, true)),
                Some(FileSource::Tmpfs(mapping.clone())),
            )
            .unwrap();
        assert!(!mm.vma_is_memfd_for_test(rw_addr));

        // Read-only tmpfs PrivateFile upgraded via mprotect(RW) must also stay non-memfd.
        let ro_addr = mm
            .map(
                0,
                PAGE_SIZE,
                prot::READ,
                flags::MAP_PRIVATE,
                Some((file.as_raw_fd(), 0, true)),
                Some(FileSource::Tmpfs(mapping)),
            )
            .unwrap();
        assert!(!mm.vma_is_memfd_for_test(ro_addr));
        mm.mprotect(ro_addr, PAGE_SIZE, prot::READ | prot::WRITE)
            .unwrap();
        assert!(!mm.vma_is_memfd_for_test(ro_addr));
    }

    #[test]
    fn shared_tmpfs_mirrors_on_demand_and_unmirrors_on_punch() {
        use crate::mm::FileSource;
        use crate::vfs::TmpfsMapping;
        use std::rc::Rc;

        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let (vfs, mount, _dir) = crate::vfs::tests::tmpfs_at_root_dev_boundary("arena-tmpfs-sh");
        let vfs = Rc::new(vfs);
        let (dev, root) = (mount.dev, mount.root.ino().unwrap());
        let (ino, file) = vfs
            .store()
            .create_file(root, b"shm-buf", 0o600, 0, 0)
            .unwrap();
        file.set_len(2 * PAGE_SIZE).unwrap();
        let mapping = TmpfsMapping::new(vfs.clone(), dev, ino, file.as_raw_fd()).unwrap();

        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            let addr = mm
                .map(
                    0,
                    2 * PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_SHARED,
                    Some((file.as_raw_fd(), 0, true)),
                    Some(FileSource::Tmpfs(mapping)),
                )
                .unwrap();
            // Untouched shared tmpfs pages are not eagerly mirrored (quota is charged on fault).
            assert!(!mm.arena_is_mirrored_for_test(addr, PAGE_SIZE));

            // Read fault mirrors strictly RO so subsequent writes still charge tmpfs quota.
            assert!(mm.try_fault_in(addr, prot::READ).unwrap());
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.arena_is_mirrored_with_prot_for_test(addr, PAGE_SIZE, prot::READ));
            assert!(!mm.arena_is_mirrored_with_prot_for_test(addr, PAGE_SIZE, prot::WRITE));

            // Write fault charges quota and upgrades the Window 0 mirror to RW (zero-copy!).
            assert!(mm.try_fault_in(addr, prot::WRITE).unwrap());
            assert_eq!(
                mm.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(mm.arena_is_mirrored_with_prot_for_test(addr, PAGE_SIZE, prot::WRITE));
            assert!(!mm.arena_is_mirrored_for_test(addr + PAGE_SIZE, PAGE_SIZE));
            unsafe { ((base + addr) as *mut u64).write_volatile(0x1234_5678_9abc_def0) };
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1234_5678_9abc_def0);

            // Hole punch revokes both soft-MMU PTEs and the Direct Arena mirror.
            assert!(mm.punch_tmpfs(ino, 0, PAGE_SIZE));
            assert!(!mm.arena_is_mirrored_for_test(addr, PAGE_SIZE));
            assert!(mm.mmu().translate(addr, prot::READ).is_none());
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn demote_and_fork_keep_compact_mmap_top_and_grow_bottom_up_above_4g() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let parent_rc = Mm::new().into_shared();
        {
            let mut parent = parent_rc.borrow_mut();
            parent.enable_direct_arena_layout();
            // Even with RLIMIT_STACK == unlimited, mmap_top stays above CANONICAL_LIB_END_DIRECT.
            parent.set_layout(u64::MAX);
            assert!(parent.mmap_top_for_test() > CANONICAL_LIB_END_DIRECT);
            assert!(parent.mmap_top_for_test() <= STACK_TOP_DIRECT);
        }

        // 1. Forked child keeps compact < 4 GiB mmap_top & canonical slots (avoiding a 128 TiB
        //    gap for allocators like Scudo), while giant mappings grow bottom-up from 4 GiB.
        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        {
            let child = child_rc.borrow();
            assert!(
                child.mmap_top_for_test() <= STACK_TOP_DIRECT,
                "forked child must preserve compact <4 GiB mmap_top"
            );
            let canon = child
                .find_canonical_free(0x1234_5678, 2 << 20)
                .expect("canonical library slot in compact [1 GiB, 3.5 GiB) window");
            assert!((CANONICAL_LIB_START_DIRECT..CANONICAL_LIB_END_DIRECT).contains(&canon));
            let small = child
                .find_free(4 * PAGE_SIZE)
                .expect("small free below 4 GiB");
            assert!(small < MIN_ARENA_SIZE);
            let giant = child
                .find_free(6 << 30)
                .expect("giant >4 GiB allocation grows bottom-up from MIN_ARENA_SIZE");
            assert_eq!(giant, MIN_ARENA_SIZE);
        }

        // 2. Demoting parent preserves compact < 4 GiB mmap_top too, and grows > 4 GiB bottom-up.
        {
            let mut parent = parent_rc.borrow_mut();
            parent.demote_direct_arena();
            assert!(
                parent.mmap_top_for_test() <= STACK_TOP_DIRECT,
                "demoted parent must preserve compact <4 GiB mmap_top"
            );
            let canon = parent
                .find_canonical_free(0x1234_5678, 2 << 20)
                .expect("canonical library slot after demotion");
            assert!((CANONICAL_LIB_START_DIRECT..CANONICAL_LIB_END_DIRECT).contains(&canon));
            let small = parent
                .find_free(4 * PAGE_SIZE)
                .expect("small free below 4 GiB after demotion");
            assert!(small < MIN_ARENA_SIZE);
            let giant = parent
                .find_free(6 << 30)
                .expect("giant >4 GiB allocation grows bottom-up from MIN_ARENA_SIZE");
            assert_eq!(giant, MIN_ARENA_SIZE);
            // Explicit non-fixed hint above max_arena_size() still works after demotion.
            let hint_addr = 64 << 30;
            let got_addr = parent
                .mmap(
                    hint_addr,
                    PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .expect("explicit hint above arena after demotion");
            assert_eq!(got_addr, hint_addr);
        }
    }

    #[test]
    fn note_mirrored_coalesces_left_adjacent_same_prot() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let lease = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("arena lease");
        let a = GUARD_BYTES;
        let b = GUARD_BYTES + PAGE_SIZE;
        let c = GUARD_BYTES + 2 * PAGE_SIZE;
        lease.mirrored.note(a, b, libc::PROT_READ);
        lease
            .mirrored
            .note(b, c, libc::PROT_READ | libc::PROT_WRITE);
        assert_eq!(lease.mirrored.len(), 2);

        // Downgrading [b, c) to PROT_READ must coalesce with left-adjacent [a, b).
        lease.mirrored.note(b, c, libc::PROT_READ);
        let map = lease.mirrored.intervals.borrow();
        assert_eq!(map.len(), 1, "left-adjacent same-prot intervals must merge");
        assert_eq!(map.get(&a), Some(&(c, libc::PROT_READ)));
    }

    #[test]
    fn arena_owners_prunes_self_demoted_entries_before_evicting() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let owners = new_owners();
        let max_sz = max_arena_size();
        let n = (pool_soft_cap_for_test() / max_sz) as usize;
        let mut live = Vec::new();
        for _ in 0..n {
            let (mm_rc, _) = new_arena_mm_sized(&owners, max_sz);
            live.push(mm_rc);
        }
        // Self-demote the oldest owner WITHOUT removing via owners (detach direct_arenas first so
        // this specifically tests stale-entry pruning inside acquire_or_evict).
        let demoted_id = live[0].borrow().id;
        live[0].borrow_mut().demote_direct_arena();
        // Re-record a stale entry to exercise acquire_or_evict's defensive pruning path.
        owners
            .borrow_mut()
            .record(demoted_id, std::rc::Rc::downgrade(&live[0]));
        assert_eq!(live[0].borrow().direct_arena_base(), 0);

        // Re-occupy that freed block with an external lease so the pool is full again.
        let blocker = ArenaLease::try_acquire(max_sz).expect("block freed by self-demotion");
        let newcomer = Mm::new().into_shared();
        if n >= 2 {
            // `acquire_or_evict` must prune `demoted_id` and evict `live[1]` instead of picking
            // the already self-demoted `live[0]` and returning None!
            let acquired = owners
                .borrow_mut()
                .acquire_or_evict(newcomer.borrow().id, max_sz)
                .expect("should skip self-demoted entry and evict live sleeping owner");
            assert_eq!(live[1].borrow().direct_arena_base(), 0);
            assert!(!owners.borrow().owners.iter().any(|e| e.mm_id == demoted_id));
            drop(acquired);
        } else {
            assert!(
                owners
                    .borrow_mut()
                    .acquire_or_evict(newcomer.borrow().id, max_sz)
                    .is_none()
            );
            assert!(!owners.borrow().owners.iter().any(|e| e.mm_id == demoted_id));
        }
        drop(blocker);
        drop(live);
        trim_idle_superblocks();
    }

    /// Collects `/proc/self/maps` regions overlapping `[addr, addr + len)`.
    fn regions_in(mm: &Mm, addr: u64, len: u64) -> Vec<(u64, u64)> {
        mm.regions()
            .into_iter()
            .filter(|r| r.end > addr && r.start < addr + len)
            .map(|r| (r.start, r.end))
            .collect()
    }

    /// Creates a `memfd` filled with `pages` pages of `byte`.
    fn filled_memfd(name: &std::ffi::CStr, byte: u8, pages: usize) -> std::fs::File {
        use std::io::Write;
        let mut f = appine_hal::memfd(name).unwrap();
        f.write_all(&vec![byte; pages * PAGE_SIZE as usize])
            .unwrap();
        f
    }

    #[test]
    fn private_file_memfd_fork_vma_merge_tracks_actual_writes() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let rw = prot::READ | prot::WRITE;

        // 1. Untouched writable PrivateFile (memfd): split via mprotect(PROT_READ), fork, then
        //    restore RW in child and parent -> both MUST merge back into one 2-page VMA
        //    (reproduces starnix MMapProcTest.PrivateFileMappingCowModifiedIndependentAcrossFork).
        let f1 = filled_memfd(c"direct-arena-pf-untouched", 0u8, 2);
        let owners = new_owners();
        let (parent_rc, base) = new_arena_mm(&owners);
        let (addr1, child1_rc) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(
                    0,
                    2 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((f1.as_raw_fd(), 0, true)),
                )
                .unwrap();
            assert!(parent.vma_is_memfd_for_test(addr));
            // Before any write, both soft-MMU and Direct Arena stay read-only.
            assert!(parent.translate(addr, prot::READ).is_some());
            assert_eq!(
                parent.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            parent
                .mprotect(addr + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            let child = parent.fork().unwrap();
            (addr, child)
        };
        {
            let mut child = child1_rc.borrow_mut();
            child.mprotect(addr1 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                regions_in(&child, addr1, 2 * PAGE_SIZE),
                vec![(addr1, addr1 + 2 * PAGE_SIZE)],
                "untouched memfd PrivateFile must merge in child after mprotect(RW)"
            );
            // Writing in child after fork must stay independent from parent.
            child.write(UserSlice::new(addr1, 1), &[0x55]).unwrap();
        }
        {
            let mut parent = parent_rc.borrow_mut();
            parent.mprotect(addr1 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                regions_in(&parent, addr1, 2 * PAGE_SIZE),
                vec![(addr1, addr1 + 2 * PAGE_SIZE)],
                "untouched memfd PrivateFile must merge in parent after mprotect(RW)"
            );
            let mut b = [0u8; 1];
            parent.read(UserSlice::new(addr1, 1), &mut b).unwrap();
            assert_eq!(b[0], 0, "child write must not leak into parent");

            // 2. Sibling-piece write upgrade: split an untouched 2-page memfd PrivateFile, write
            //    to piece 1 (marking the shared HostRegion written), then write-fault on piece 0
            //    and confirm piece 0 upgrades cleanly in both soft-MMU and Direct Arena.
            parent
                .mprotect(addr1 + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            parent.mprotect(addr1 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert!(parent.try_fault_in(addr1 + PAGE_SIZE, prot::WRITE).unwrap());
            assert_eq!(
                parent.ensure_arena_mirrored(addr1 + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // SAFETY: `ensure_arena_mirrored(..., prot::WRITE)` just mirrored this page RW.
            unsafe {
                ((base + addr1 + PAGE_SIZE) as *mut u8).write_volatile(0xaa);
            }
            assert!(parent.try_fault_in(addr1, prot::WRITE).unwrap());
            assert_eq!(
                parent.ensure_arena_mirrored(addr1, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // SAFETY: `ensure_arena_mirrored(..., prot::WRITE)` just mirrored this page RW.
            unsafe {
                ((base + addr1) as *mut u8).write_volatile(0xbb);
            }
            parent.read(UserSlice::new(addr1, 1), &mut b).unwrap();
            assert_eq!(b[0], 0xbb);
            parent
                .read(UserSlice::new(addr1 + PAGE_SIZE, 1), &mut b)
                .unwrap();
            assert_eq!(b[0], 0xaa);
        }

        // 3. CoW-modified 3-page PrivateFile (written before mprotect + fork): child MUST keep
        //    3 separate VMAs after restoring RW, while parent merges back into 1 VMA
        //    (matches starnix MMapProcTest.PrivateFileMappingCowModifiedPreservedAcrossFork).
        let f2 = filled_memfd(c"direct-arena-pf-modified", 0x11u8, 3);
        let (addr2, child2_rc) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(
                    0,
                    3 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((f2.as_raw_fd(), 0, true)),
                )
                .unwrap();
            assert!(parent.vma_is_memfd_for_test(addr));
            assert!(parent.try_fault_in(addr, prot::WRITE).unwrap());
            assert_eq!(
                parent.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // SAFETY: `ensure_arena_mirrored(..., prot::WRITE)` just mirrored this page RW.
            unsafe {
                ((base + addr) as *mut u8).write_volatile(0x22);
            }
            parent
                .mprotect(addr + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            let child = parent.fork().unwrap();
            (addr, child)
        };
        {
            let mut child = child2_rc.borrow_mut();
            child.mprotect(addr2 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                regions_in(&child, addr2, 3 * PAGE_SIZE),
                vec![
                    (addr2, addr2 + PAGE_SIZE),
                    (addr2 + PAGE_SIZE, addr2 + 2 * PAGE_SIZE),
                    (addr2 + 2 * PAGE_SIZE, addr2 + 3 * PAGE_SIZE),
                ],
                "CoW-modified memfd PrivateFile must retain distinct child anon_vmas across fork"
            );
            let mut b = [0u8; 1];
            child.read(UserSlice::new(addr2, 1), &mut b).unwrap();
            assert_eq!(
                b[0], 0x22,
                "child must observe parent's pre-fork private write"
            );
        }
        {
            let mut parent = parent_rc.borrow_mut();
            parent.mprotect(addr2 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                regions_in(&parent, addr2, 3 * PAGE_SIZE),
                vec![(addr2, addr2 + 3 * PAGE_SIZE)],
                "parent must still merge back its own split pieces"
            );
        }

        // 4. RO -> RW unshare into memfd on an untouched PrivateFile must still stay unwritten
        //    until an actual write occurs.
        let f3 = filled_memfd(c"direct-arena-pf-unshare", 0x33u8, 2);
        let (addr3, child3_rc) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(
                    0,
                    2 * PAGE_SIZE,
                    prot::READ,
                    flags::MAP_PRIVATE,
                    Some((f3.as_raw_fd(), 0, true)),
                )
                .unwrap();
            parent.mprotect(addr, PAGE_SIZE, rw).unwrap();
            assert!(parent.vma_is_memfd_for_test(addr));
            let child = parent.fork().unwrap();
            (addr, child)
        };
        {
            let mut child = child3_rc.borrow_mut();
            child.mprotect(addr3 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert_eq!(
                regions_in(&child, addr3, 2 * PAGE_SIZE),
                vec![(addr3, addr3 + 2 * PAGE_SIZE)],
                "untouched RO->RW unshared memfd PrivateFile must merge in child"
            );
        }

        owners.borrow_mut().remove(parent_rc.borrow().id);
    }

    #[test]
    fn private_file_memfd_with_file_pages_tracks_writes_across_fork() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let rw = prot::READ | prot::WRITE;

        let owners = new_owners();
        let (parent_rc, base) = new_arena_mm(&owners);

        // 1. Write via `Mm::write` (`for_each_page` -> `v.pages` -> `fault_range`) on a
        //    software-tracked `memfd` PrivateFile (simulating `!pagemap_readable()` Android).
        let f1 = filled_memfd(c"direct-arena-pf-pages-write", 0x11u8, 3);
        let (addr1, child1_rc) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(
                    0,
                    3 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((f1.as_raw_fd(), 0, true)),
                )
                .unwrap();
            assert!(parent.vma_is_memfd_for_test(addr));
            parent.enable_file_pages_for_test(addr);
            parent.write(UserSlice::new(addr, 1), &[0x77]).unwrap();
            parent
                .mprotect(addr + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            let child = parent.fork().unwrap();
            (addr, child)
        };
        {
            let mut child = child1_rc.borrow_mut();
            child.mprotect(addr1 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            let mut b = [0u8; 1];
            child.read(UserSlice::new(addr1, 1), &mut b).unwrap();
            assert_eq!(
                b[0], 0x77,
                "child must preserve Mm::write bytes on FilePages memfd PrivateFile"
            );
            assert_eq!(
                regions_in(&child, addr1, 3 * PAGE_SIZE),
                vec![
                    (addr1, addr1 + PAGE_SIZE),
                    (addr1 + PAGE_SIZE, addr1 + 2 * PAGE_SIZE),
                    (addr1 + 2 * PAGE_SIZE, addr1 + 3 * PAGE_SIZE),
                ],
                "Mm::write on FilePages memfd PrivateFile must produce distinct child VMAs"
            );
        }

        // 2. Write via `try_fault_in(prot::WRITE)` (Tier 0 / unattached-arena / futex path) +
        //    store on a software-tracked `memfd` PrivateFile.
        let f2 = filled_memfd(c"direct-arena-pf-pages-fault", 0x22u8, 3);
        let (addr2, child2_rc) = {
            let mut parent = parent_rc.borrow_mut();
            let addr = parent
                .mmap(
                    0,
                    3 * PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE,
                    Some((f2.as_raw_fd(), 0, true)),
                )
                .unwrap();
            assert!(parent.vma_is_memfd_for_test(addr));
            parent.enable_file_pages_for_test(addr);
            assert!(parent.try_fault_in(addr, prot::WRITE).unwrap());
            assert_eq!(
                parent.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            // SAFETY: `ensure_arena_mirrored(..., prot::WRITE)` just mirrored this page RW.
            unsafe {
                ((base + addr) as *mut u8).write_volatile(0x88);
            }
            parent
                .mprotect(addr + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            let child = parent.fork().unwrap();
            (addr, child)
        };
        {
            let mut child = child2_rc.borrow_mut();
            child.mprotect(addr2 + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            let mut b = [0u8; 1];
            child.read(UserSlice::new(addr2, 1), &mut b).unwrap();
            assert_eq!(
                b[0], 0x88,
                "child must preserve try_fault_in write bytes on FilePages memfd PrivateFile"
            );
            assert_eq!(
                regions_in(&child, addr2, 3 * PAGE_SIZE),
                vec![
                    (addr2, addr2 + PAGE_SIZE),
                    (addr2 + PAGE_SIZE, addr2 + 2 * PAGE_SIZE),
                    (addr2 + 2 * PAGE_SIZE, addr2 + 3 * PAGE_SIZE),
                ],
                "try_fault_in write on FilePages memfd PrivateFile must produce distinct child VMAs"
            );
        }

        owners.borrow_mut().remove(parent_rc.borrow().id);
    }

    #[test]
    fn pooled_memfd_slab_reuses_zeroed_extents_and_preserves_cow() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        // 1. Direct slab allocation, dirtying, release (hole punch), and exact reuse as zeroed.
        let alloc1 = alloc_memfd_region_pooled(64 * 1024).expect("slab alloc1");
        let (chunk_id1, off1) = match &alloc1 {
            MemfdAlloc::Slab(l) => (l.chunk.id, l.offset),
            MemfdAlloc::Seg(_) | MemfdAlloc::Dedicated { .. } => {
                panic!("64 KiB should allocate from slab pool")
            }
        };
        unsafe {
            let p = alloc1.base().as_ptr() as *mut u64;
            p.write_volatile(0xdead_beef_cafe_1234);
            p.add(4096).write_volatile(0xfeed_face_5678_9abc);
        }
        if let MemfdAlloc::Slab(lease) = alloc1 {
            release_memfd_slab(lease, 0, 64 * 1024);
        }

        let alloc2 = alloc_memfd_region_pooled(64 * 1024).expect("slab alloc2");
        let (chunk_id2, off2) = match &alloc2 {
            MemfdAlloc::Slab(l) => (l.chunk.id, l.offset),
            MemfdAlloc::Seg(_) | MemfdAlloc::Dedicated { .. } => {
                panic!("64 KiB should reuse slab pool")
            }
        };
        assert_eq!(chunk_id2, chunk_id1, "slab pool should reuse same chunk");
        assert_eq!(off2, off1, "coalesced extent should be reused immediately");
        unsafe {
            let p = alloc2.base().as_ptr() as *const u64;
            assert_eq!(p.read_volatile(), 0, "recycled slab page 0 must be zeroed");
            assert_eq!(
                p.add(4096).read_volatile(),
                0,
                "recycled slab page 8 must be zeroed"
            );
        }
        if let MemfdAlloc::Slab(lease) = alloc2 {
            release_memfd_slab(lease, 0, 64 * 1024);
        }

        // 2. End-to-end Mm churn (mmap -> touch -> munmap -> realloc) + split + mremap + CoW fork.
        let owners = new_owners();
        let (parent_rc, base) = new_arena_mm(&owners);
        let rw = prot::READ | prot::WRITE;
        let addr_cow = {
            let mut parent = parent_rc.borrow_mut();

            // Repeated 64 KiB churn exercises slab recycling and zeroing across Direct Arena.
            for iter in 0u64..16 {
                let a = parent
                    .mmap(
                        0,
                        64 * 1024,
                        rw,
                        flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                        None,
                    )
                    .unwrap();
                assert_eq!(parent.try_fault_in(a, prot::WRITE), Ok(true));
                assert_eq!(
                    parent.ensure_arena_mirrored(a, prot::WRITE),
                    ArenaMirrorOutcome::Mirrored
                );
                unsafe {
                    let p = (base + a) as *mut u64;
                    assert_eq!(p.read_volatile(), 0, "iter {iter} page 0 must start zeroed");
                    assert_eq!(
                        p.add(4096).read_volatile(),
                        0,
                        "iter {iter} page 8 must start zeroed"
                    );
                    p.write_volatile(0xaa00_0000 | iter);
                    p.add(4096).write_volatile(0xbb00_0000 | iter);
                }
                parent.munmap(a, 64 * 1024).unwrap();
            }

            // Split a 128 KiB slab VMA by unmapping the first half and mprotecting the second.
            let a_split = parent
                .mmap(
                    0,
                    128 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert_eq!(parent.try_fault_in(a_split, prot::WRITE), Ok(true));
            assert_eq!(
                parent.ensure_arena_mirrored(a_split + 64 * 1024, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base + a_split + 64 * 1024) as *mut u64).write_volatile(0x5555_6666_7777_8888);
            }
            parent.munmap(a_split, 64 * 1024).unwrap();
            let mut buf = [0u8; 8];
            parent
                .read(UserSlice::new(a_split + 64 * 1024, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x5555_6666_7777_8888);
            parent
                .mprotect(a_split + 64 * 1024, 64 * 1024, prot::READ)
                .unwrap();
            parent.mprotect(a_split + 64 * 1024, 64 * 1024, rw).unwrap();
            let got = unsafe { ((base + a_split + 64 * 1024) as *const u64).read_volatile() };
            assert_eq!(got, 0x5555_6666_7777_8888);
            parent.munmap(a_split + 64 * 1024, 64 * 1024).unwrap();

            // CoW fork over a 256 KiB slab-backed VMA: parent unmaps after fork while child reads.
            let a_cow = parent
                .mmap(
                    0,
                    256 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert_eq!(parent.try_fault_in(a_cow, prot::WRITE), Ok(true));
            assert_eq!(
                parent.ensure_arena_mirrored(a_cow, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            for page in 0..(256 * 1024 / PAGE_SIZE) {
                unsafe {
                    ((base + a_cow + page * PAGE_SIZE) as *mut u64)
                        .write_volatile(0xc000_0000_0000_0000 | page);
                }
            }
            a_cow
        };

        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        // Parent unmaps its VMA immediately; child's CoW loan must keep the slab extent intact!
        parent_rc.borrow_mut().munmap(addr_cow, 256 * 1024).unwrap();
        // Even after a fresh slab allocation in the parent, child's lent pages must remain intact.
        {
            let mut parent = parent_rc.borrow_mut();
            let a_new = parent
                .mmap(
                    0,
                    256 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert_eq!(parent.try_fault_in(a_new, prot::WRITE), Ok(true));
            assert_eq!(
                parent.ensure_arena_mirrored(a_new, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((base + a_new) as *mut u64).write_volatile(0x9999_9999_9999_9999);
            }
            parent.munmap(a_new, 256 * 1024).unwrap();
        }
        let child = child_rc.borrow();
        let mut buf = [0u8; 8];
        for page in 0..(256 * 1024 / PAGE_SIZE) {
            child
                .read(UserSlice::new(addr_cow + page * PAGE_SIZE, 8), &mut buf)
                .unwrap();
            assert_eq!(
                u64::from_le_bytes(buf),
                0xc000_0000_0000_0000 | page,
                "child lent slab page {page} corrupted after parent munmap + realloc"
            );
        }
        drop(child);
        owners.borrow_mut().remove(parent_rc.borrow().id);
    }

    #[test]
    fn pooled_memfd_slab_large_alloc_uses_dedicated_fallback() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let large_len = SLAB_MAX_ALLOC + PAGE_SIZE as usize;
        let alloc = alloc_memfd_region_pooled(large_len).expect("large fallback alloc");
        match alloc {
            MemfdAlloc::Dedicated { base, .. } => {
                unsafe { appine_hal::unmap(base, large_len) };
            }
            MemfdAlloc::Slab(_) | MemfdAlloc::Seg(_) => {
                panic!("allocation > SLAB_MAX_ALLOC must use dedicated memfd")
            }
        }
    }

    #[test]
    fn retained_slab_reuses_zeroed_mapping_and_preserves_cow_parity() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let rw = prot::READ | prot::WRITE;
        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        assert_ne!(base, 0);

        // 1. Eager RW mirroring via probe_writes + retained slab reuse on hot mmap/munmap churn:
        //    zero try_fault_in calls needed, and every iteration starts strictly zeroed!
        let mut prev_addr = 0u64;
        for iter in 0..64u64 {
            let mut mm = mm_rc.borrow_mut();
            let a = mm
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            if iter > 0 {
                assert_eq!(
                    a, prev_addr,
                    "VA allocator should hand back same 64 KiB slot"
                );
                assert_eq!(
                    mm.arena_retained_count_for_test(),
                    0,
                    "retained slab entry must be consumed by mirror_fd on reuse"
                );
            }
            prev_addr = a;
            // Must already be RW-mirrored eagerly (no SIGSEGV / fault_range needed!).
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(a, 64 * 1024, rw),
                "eager slab VMA must be mirrored RW immediately on mmap"
            );
            let p0 = (base + a) as *mut u64;
            let p8 = (base + a + 8 * PAGE_SIZE) as *mut u64;
            let v0 = unsafe { p0.read_volatile() };
            let v8 = unsafe { p8.read_volatile() };
            assert_eq!(
                (v0, v8),
                (0, 0),
                "reused retained slab not zeroed on iter {iter}"
            );
            unsafe {
                p0.write_volatile(0x1111_0000 | iter);
                p8.write_volatile(0x2222_0000 | iter);
            }
            mm.munmap(a, 64 * 1024).unwrap();
            assert_eq!(
                mm.arena_retained_count_for_test(),
                1,
                "single-VMA slab munmap should park mapping in retained cache"
            );
            assert!(
                !mm.arena_is_mirrored_for_test(a, 64 * 1024),
                "retained mapping must be removed from mirrored (PROT_NONE in hardware)"
            );
        }

        // 2. Overlap eviction: mapping a different size at the same address evicts cleanly.
        {
            let mut mm = mm_rc.borrow_mut();
            let a = mm
                .mmap(
                    prev_addr,
                    128 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(a, prev_addr);
            assert_eq!(mm.arena_retained_count_for_test(), 0);
            assert_eq!(unsafe { ((base + a) as *const u64).read_volatile() }, 0);
            mm.munmap(a, 128 * 1024).unwrap();
        }

        // 3. Fork CoW parity for BOTH written and untouched eager probe_writes VMAs!
        //    Separate them by a PROT_NONE guard page so join_anon_vmas_at does not merge them
        //    and freeze their write probes before the direct arena write.
        let (addr_written, addr_untouched) = {
            let mut mm = mm_rc.borrow_mut();
            let a_w = mm
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            let _guard = mm
                .mmap(
                    0,
                    PAGE_SIZE,
                    0,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            let a_u = mm
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(a_w, 64 * 1024, rw),
                "isolated a_w must start RW in Direct Arena"
            );
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(a_u, 64 * 1024, rw),
                "isolated a_u must start RW in Direct Arena"
            );
            // Direct arena store WITHOUT calling try_fault_in (tests host_write_observed via
            // lseek(SEEK_DATA)).
            unsafe {
                ((base + a_w) as *mut u64).write_volatile(0xfeed_face_cafe_beef);
                ((base + a_w + 15 * PAGE_SIZE) as *mut u64).write_volatile(0x1234_5678_9abc_def0);
            }
            (a_w, a_u)
        };
        let child_rc = mm_rc.borrow_mut().fork().expect("fork");
        {
            let mm = mm_rc.borrow();
            // Written VMA must have been demoted to RO in BOTH soft-MMU and Direct Arena!
            assert!(
                !mm.arena_is_mirrored_with_prot_for_test(addr_written, PAGE_SIZE, rw),
                "written eager VMA must be demoted to RO in Direct Arena on fork"
            );
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(addr_written, PAGE_SIZE, prot::READ),
                "written eager VMA must remain readable in Direct Arena on fork"
            );
            // Untouched VMA's finish_write_probe must ALSO have demoted Direct Arena to RO
            // without marking it written or attaching an anon_vma!
            assert!(
                !mm.arena_is_mirrored_with_prot_for_test(addr_untouched, PAGE_SIZE, rw),
                "untouched probe_writes VMA must be demoted to RO in Direct Arena on fork"
            );
        }
        // Untouched fresh VMA must preserve Linux anon_vma merge parity in the child.
        {
            let mut child = child_rc.borrow_mut();
            child
                .mprotect(addr_untouched + PAGE_SIZE, PAGE_SIZE, prot::READ)
                .unwrap();
            child
                .mprotect(addr_untouched + PAGE_SIZE, PAGE_SIZE, rw)
                .unwrap();
            let ranges: Vec<(u64, u64)> = child
                .regions()
                .into_iter()
                .filter(|r| r.start < addr_untouched + 64 * 1024 && r.end > addr_untouched)
                .map(|r| (r.start, r.end))
                .collect();
            assert_eq!(
                ranges,
                vec![(addr_untouched, addr_untouched + 64 * 1024)],
                "untouched fresh memfd VMA must merge cleanly in forked child"
            );
        }
        // Parent writes to addr_written after fork -> must break CoW without corrupting child.
        {
            let mm = mm_rc.borrow();
            assert!(mm.cow_break(addr_written));
            unsafe { ((base + addr_written) as *mut u64).write_volatile(0xdead_beef_dead_beef) };
        }
        {
            let child = child_rc.borrow();
            let mut buf = [0u8; 8];
            child
                .read(UserSlice::new(addr_written, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0xfeed_face_cafe_beef);
            child
                .read(UserSlice::new(addr_written + 15 * PAGE_SIZE, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1234_5678_9abc_def0);
        }
        drop(child_rc);
        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn retained_slab_lru_budget_and_non_eager_eviction() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let rw = prot::READ | prot::WRITE;
        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        assert_ne!(base, 0);

        {
            let mut mm = mm_rc.borrow_mut();

            // 1. Entry-count cap (RETAINED_MAX_ENTRIES) using RETAINED_MAX_ENTRIES + 2 distinct
            //    16 KiB VMAs separated by guard pages so each maps at a distinct address.
            let mut addrs = Vec::new();
            for _ in 0..(RETAINED_MAX_ENTRIES + 2) {
                let a = mm
                    .mmap(
                        0,
                        16 * 1024,
                        rw,
                        flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                        None,
                    )
                    .unwrap();
                let _guard = mm
                    .mmap(
                        0,
                        PAGE_SIZE,
                        0,
                        flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                        None,
                    )
                    .unwrap();
                addrs.push(a);
            }
            for &a in &addrs {
                mm.munmap(a, 16 * 1024).unwrap();
            }
            assert_eq!(
                mm.arena_retained_count_for_test(),
                RETAINED_MAX_ENTRIES,
                "retained cache must cap entry count at RETAINED_MAX_ENTRIES"
            );

            // 2. Byte budget cap (RETAINED_MAX_BYTES): parking max_big + 1 isolated 256 KiB slabs
            //    at disjoint addresses evicts all smaller entries + the oldest 256 KiB slab,
            //    leaving exactly `max_big` entries (`RETAINED_MAX_BYTES`).
            let max_big = (RETAINED_MAX_BYTES / RETAINED_MAX_ENTRY_LEN) as usize;
            let mut big = Vec::new();
            for i in 0..=(max_big as u64) {
                let a = mm
                    .mmap(
                        0x4000_0000 + i * 0x10_0000,
                        RETAINED_MAX_ENTRY_LEN,
                        rw,
                        flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                        None,
                    )
                    .unwrap();
                assert!(mm.arena_is_mirrored_with_prot_for_test(a, RETAINED_MAX_ENTRY_LEN, rw));
                big.push(a);
            }
            for &a in &big {
                mm.munmap(a, RETAINED_MAX_ENTRY_LEN).unwrap();
            }
            assert_eq!(
                mm.arena_retained_count_for_test(),
                max_big,
                "max_big + 1 slabs must evict oldest to stay within RETAINED_MAX_BYTES cap"
            );

            // 3. PROT_EXEC-only mmap over a retained VA must evict it rather than leaving it pinned.
            let target = big[max_big];
            let exec_addr = mm
                .mmap(
                    target,
                    RETAINED_MAX_ENTRY_LEN,
                    prot::EXEC,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(exec_addr, target);
            assert_eq!(
                mm.arena_retained_count_for_test(),
                max_big - 1,
                "PROT_EXEC-only mmap over retained VA must evict retained entry"
            );

            // 4. mremap(..., MREMAP_FIXED, retained_va) must evict the retained entry at dst.
            let src = mm
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            unsafe { ((base + src) as *mut u64).write_volatile(0x1234_5678_abcd_ef01) };
            let dst = big[1];
            let moved = mm
                .mremap(src, 64 * 1024, 64 * 1024, true, Some(dst))
                .unwrap();
            assert_eq!(moved, dst);
            assert_eq!(
                mm.arena_retained_count_for_test(),
                max_big - 2,
                "mremap MREMAP_FIXED over retained VA must evict retained entry"
            );
            assert_eq!(
                unsafe { ((base + dst) as *const u64).read_volatile() },
                0x1234_5678_abcd_ef01
            );

            // 5. Short file mapping (file_len < v.len) over a retained VA must evict the tail.
            let short_target = mm
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            mm.munmap(short_target, 64 * 1024).unwrap();
            assert_eq!(mm.arena_retained_count_for_test(), max_big - 1);
            let f = appine_hal::memfd(c"short-retained-test").unwrap();
            let _ = unsafe { libc::ftruncate(f.as_raw_fd(), PAGE_SIZE as libc::off_t) };
            let mapped = mm
                .mmap(
                    short_target,
                    64 * 1024,
                    prot::READ,
                    flags::MAP_PRIVATE | flags::MAP_FIXED,
                    Some((f.as_raw_fd(), 0, false)),
                )
                .unwrap();
            assert_eq!(mapped, short_target);
            assert_eq!(
                mm.arena_retained_count_for_test(),
                max_big - 2,
                "short file mapping must evict retained entry across full VMA length"
            );
        }

        owners.borrow_mut().remove(mm_rc.borrow().id);
    }

    #[test]
    fn tier2_code_group_shares_space_memops_relro_and_isolates_tier1() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;
        use appine_engine::{Cpu, Dbt, DbtMemop, DbtRegs, Exit, MEMOP_MEMCPY, MEMOP_MEMSET};

        // 3-page ELF-like image:
        //   page 0 (TEXT_VA):  adrp x0, RELRO_VA; ldr x1, [x0]; svc #0
        //   page 1 (RO_VA):    immutable .rodata
        //   page 2 (RELRO_VA): writable GNU_RELRO protected to PROT_READ after relocation
        const TEXT_VA: u64 = 0x1000_0000;
        const RO_VA: u64 = 0x1000_1000;
        const RELRO_VA: u64 = 0x1000_2000;
        const FILE_LEN: u64 = 3 * PAGE_SIZE;
        const EXE_INO: u64 = 0x7201;

        let f = appine_hal::memfd(c"tier2-code-group-elf").unwrap();
        let mut img = vec![0u8; FILE_LEN as usize];
        // adrp x0, +0x2000 (immlo=2 in bits[30:29], immhi=0) -> 0xd000_0000
        let adrp_x0_relro: u32 = 0xd000_0000;
        let ldr_x1_x0: u32 = 0xf940_0001; // ldr x1, [x0]
        let svc_0: u32 = 0xd400_0001; // svc #0
        img[0..4].copy_from_slice(&adrp_x0_relro.to_le_bytes());
        img[4..8].copy_from_slice(&ldr_x1_x0.to_le_bytes());
        img[8..12].copy_from_slice(&svc_0.to_le_bytes());
        img[PAGE_SIZE as usize..PAGE_SIZE as usize + 8]
            .copy_from_slice(&0x1122_3344_5566_7788_u64.to_le_bytes());
        assert_eq!(
            appine_hal::pwrite(f.as_raw_fd(), &img, 0).unwrap(),
            img.len()
        );

        let map_elf = |mm: &mut Mm, ino: u64| {
            let fixed = flags::MAP_PRIVATE | flags::MAP_FIXED;
            mm.mmap(
                TEXT_VA,
                PAGE_SIZE,
                prot::READ | prot::EXEC,
                fixed,
                Some((f.as_raw_fd(), 0, false)),
            )
            .unwrap();
            mm.mmap(
                RO_VA,
                PAGE_SIZE,
                prot::READ,
                fixed,
                Some((f.as_raw_fd(), PAGE_SIZE, false)),
            )
            .unwrap();
            mm.mmap(
                RELRO_VA,
                PAGE_SIZE,
                prot::READ | prot::WRITE,
                fixed,
                Some((f.as_raw_fd(), 2 * PAGE_SIZE, false)),
            )
            .unwrap();
            for (va, off) in [(TEXT_VA, 0), (RO_VA, PAGE_SIZE), (RELRO_VA, 2 * PAGE_SIZE)] {
                mm.set_vma_trust_for_test(va, (88, ino, off), (1234, FILE_LEN));
            }
        };

        let groups: CodeGroups = crate::cell::RefCell::new(Vec::new());
        let owners = new_owners();

        // 1. First Tier 2 process: relocates GNU_RELRO, publishes RO/RELRO + memop, translates block.
        let mm1_rc = Mm::new().into_shared();
        let cs1 = {
            let mut mm1 = mm1_rc.borrow_mut();
            mm1.exe = Some(EXE_INO);
            mm1.enable_direct_arena_layout();
            map_elf(&mut mm1, EXE_INO);
            mm1.push_memop_for_test(DbtMemop {
                pc: TEXT_VA + 0x100,
                kind: MEMOP_MEMCPY,
                reserved: 0,
            });
            let cs = mm1
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("Tier 2 CodeSpace 1");
            assert!(cs.space.uses_arena());
            assert_ne!(mm1.direct_arena_base(), 0);
            assert_eq!(mm1.code_group_members_for_test(), Some(1));
            assert_eq!(mm1.code_group_memops_len_for_test(), Some(1));

            mm1.write(
                UserSlice::new(RELRO_VA, 8),
                &0xaaaa_bbbb_cccc_dddd_u64.to_le_bytes(),
            )
            .unwrap();
            mm1.mprotect(RELRO_VA, PAGE_SIZE, prot::READ).unwrap();
            mm1.sync_except(None);
            assert_eq!(
                mm1.code_group_ro_ranges_len_for_test(),
                Some(2),
                "both .rodata and GNU_RELRO must be published to the Tier 2 CodeGroup"
            );

            let (base1, size1) = mm1.direct_arena_window().unwrap();
            let mut dbt1 = Dbt::attach(&cs.space, cs.tag).unwrap();
            assert!(unsafe { dbt1.set_arena(base1, size1) });
            let mut cpu1 = unsafe { Cpu::new(mm1.mmu()) };
            cpu1.state_mut().pc = TEXT_VA;
            assert_eq!(dbt1.run(&mut cpu1), Exit::Svc { imm: 0 });
            assert_eq!(cpu1.state().x[1], 0xaaaa_bbbb_cccc_dddd);
            assert_eq!(cs.space.block_count(), 1);
            cs
        };

        // 2. Second Tier 2 process with writable GNU_RELRO joins mm1's Tier 2 CodeGroup in
        //    `private_only` mode (with a distinct arena base), executes its own GOT value safely,
        //    then promotes to shared tag-0 once RELRO is protected PROT_READ, and merges a second
        //    memop into the shared Tier 2 CodeGroup.
        let mm2_rc = Mm::new().into_shared();
        let cs2 = {
            let mut mm2 = mm2_rc.borrow_mut();
            mm2.exe = Some(EXE_INO);
            mm2.enable_direct_arena_layout();
            map_elf(&mut mm2, EXE_INO);
            let cs2_priv = mm2
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("Tier 2 CodeSpace 2 (private_only)");
            assert!(cs2_priv.space.uses_arena());
            assert!(
                Arc::ptr_eq(&cs1.space, &cs2_priv.space),
                "second Tier 2 process must share first process's Tier 2 CodeGroup"
            );
            assert!(cs2_priv.private_only);
            assert!(mm2.has_deferred_relro_for_test());
            assert_eq!(mm2.code_group_members_for_test(), Some(2));
            assert_ne!(mm1_rc.borrow().direct_arena_base(), mm2.direct_arena_base());

            // While RELRO is writable and holds a distinct GOT value, private_only runs safely.
            mm2.write(
                UserSlice::new(RELRO_VA, 8),
                &0xdead_beef_0000_2222_u64.to_le_bytes(),
            )
            .unwrap();
            assert_eq!(
                mm2.ensure_arena_mirrored(RELRO_VA, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            {
                let (base2, size2) = mm2.direct_arena_window().unwrap();
                let mut dbt2_priv = Dbt::attach_private(&cs2_priv.space, cs2_priv.tag).unwrap();
                assert!(unsafe { dbt2_priv.set_arena(base2, size2) });
                let mut cpu2 = unsafe { Cpu::new(mm2.mmu()) };
                cpu2.state_mut().pc = TEXT_VA;
                assert_eq!(dbt2_priv.run(&mut cpu2), Exit::Svc { imm: 0 });
                assert_eq!(cpu2.state().x[1], 0xdead_beef_0000_2222);
            }

            // Finish relocation -> promote out of private_only into shared Tier 2 CodeGroup.
            mm2.write(
                UserSlice::new(RELRO_VA, 8),
                &0xaaaa_bbbb_cccc_dddd_u64.to_le_bytes(),
            )
            .unwrap();
            mm2.mprotect(RELRO_VA, PAGE_SIZE, prot::READ).unwrap();
            mm2.push_memop_for_test(DbtMemop {
                pc: TEXT_VA + 0x200,
                kind: MEMOP_MEMSET,
                reserved: 0,
            });
            mm2.sync_except(None);
            assert!(!mm2.has_deferred_relro_for_test());
            assert_eq!(mm2.code_group_memops_len_for_test(), Some(2));
            let cs2_shared = mm2
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("Tier 2 CodeSpace 2 (shared)");
            assert!(!cs2_shared.private_only);
            assert!(Arc::ptr_eq(&cs1.space, &cs2_shared.space));

            // Running mm2 on shared tag-0 reuses mm1's compiled block without retranslating!
            let blocks_before = cs1.space.block_count();
            let (base2, size2) = mm2.direct_arena_window().unwrap();
            let mut dbt2 = Dbt::attach(&cs2_shared.space, cs2_shared.tag).unwrap();
            assert!(unsafe { dbt2.set_arena(base2, size2) });
            let mut cpu2 = unsafe { Cpu::new(mm2.mmu()) };
            cpu2.state_mut().pc = TEXT_VA;
            assert_eq!(dbt2.run(&mut cpu2), Exit::Svc { imm: 0 });
            assert_eq!(cpu2.state().x[1], 0xaaaa_bbbb_cccc_dddd);
            assert_eq!(
                cs1.space.block_count(),
                blocks_before,
                "mm2 must execute mm1's shared Tier 2 block with zero new compilations"
            );
            cs2_shared
        };
        assert!(Arc::ptr_eq(&cs1.space, &cs2.space));

        // 3. Tier 1 soft-MMU process and GoArena process on the EXACT SAME exe inode must stay
        //    isolated in their own CodeGroups partitioned by `(exe, regs)`.
        let mm_t1_rc = Mm::new().into_shared();
        {
            let mut mm_t1 = mm_t1_rc.borrow_mut();
            mm_t1.exe = Some(EXE_INO);
            map_elf(&mut mm_t1, EXE_INO);
            let cs_t1 = mm_t1
                .code_space_with_arenas(&groups, None, None)
                .expect("Tier 1 CodeSpace");
            assert!(!cs_t1.space.uses_arena());
            assert!(
                !Arc::ptr_eq(&cs1.space, &cs_t1.space),
                "Tier 1 process must never join a Tier 2 CodeGroup on the same inode"
            );
            assert_eq!(mm_t1.code_group_members_for_test(), Some(1));
            assert_eq!(mm1_rc.borrow().code_group_members_for_test(), Some(2));
        }

        let mm_go_rc = Mm::new().into_shared();
        {
            let mut mm_go = mm_go_rc.borrow_mut();
            mm_go.exe = Some(EXE_INO);
            mm_go.dbt_regs = DbtRegs::Go;
            mm_go.enable_direct_arena_layout();
            map_elf(&mut mm_go, EXE_INO);
            let cs_go = mm_go
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("Tier 2 GoArena CodeSpace");
            assert!(cs_go.space.uses_arena());
            assert!(
                !Arc::ptr_eq(&cs1.space, &cs_go.space),
                "GoArena must stay isolated from DefaultArena on the same inode"
            );
            assert_eq!(mm_go.code_group_members_for_test(), Some(1));
        }

        // 4. Reversibly evicting mm2 decrements the Tier 2 CodeGroup cleanly without dropping
        //    shared translations, and re-attaching rejoins the exact same Tier 2 CodeGroup.
        let blocks_before_evict = cs1.space.block_count();
        mm2_rc.borrow_mut().evict_direct_arena();
        assert_eq!(mm2_rc.borrow().direct_arena_base(), 0);
        assert!(mm2_rc.borrow().is_direct_arena_eligible());
        assert_eq!(mm1_rc.borrow().code_group_members_for_test(), Some(1));
        assert_eq!(cs1.space.block_count(), blocks_before_evict);

        let cs2_rejoined = mm2_rc
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .expect("rejoined Tier 2 CodeSpace");
        assert!(cs2_rejoined.space.uses_arena());
        assert!(Arc::ptr_eq(&cs1.space, &cs2_rejoined.space));
        assert_eq!(mm1_rc.borrow().code_group_members_for_test(), Some(2));

        drop(mm_go_rc);
        drop(mm_t1_rc);
        drop(mm2_rc);
        drop(mm1_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn admission_gating_lru_eviction_and_reversible_repromotion() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;

        let groups: CodeGroups = crate::cell::RefCell::new(Vec::new());
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let t0 = monotonic_ms().saturating_add(100_000);

        // 1. Newborn requesting >= 16 GiB (NEWBORN_MAX_IMMEDIATE_SIZE) starts on Tier 1 even when
        //    the pool is completely empty.
        {
            let big_nb = Mm::new().into_shared();
            let mut mm = big_nb.borrow_mut();
            mm.enable_direct_arena_layout();
            mm.mmap(
                10u64 << 30,
                PAGE_SIZE,
                rw,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .unwrap();
            let cs = mm
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("Tier 1 fallback for newborn >= 16 GiB");
            assert!(!cs.space.uses_arena());
            assert_eq!(mm.direct_arena_base(), 0);
            assert!(mm.is_direct_arena_eligible());
        }

        // 2. Create foreground process FIRST (lowest birth seq, fresh last_active_ms), then fill
        //    the rest of the buddy pool with sleeping owners including one cold owner born LATER
        //    with an older `last_active_ms` (to prove true LRU rather than FIFO).
        let fg_rc = Mm::new().into_shared();
        {
            let mut fg = fg_rc.borrow_mut();
            fg.exe = Some(0x7301);
            fg.enable_direct_arena_layout();
            fg.set_arena_activity_for_test(WARMUP_ACTIVITY_EXITS, t0 - 100, t0 - 10_000);
            let cs = fg
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("foreground Tier 2");
            assert!(cs.space.uses_arena());
            assert_ne!(fg.direct_arena_base(), 0);
        }

        let cold_rc = Mm::new().into_shared();
        {
            let mut cold = cold_rc.borrow_mut();
            cold.exe = Some(0x7302);
            cold.enable_direct_arena_layout();
            cold.set_arena_activity_for_test(10, t0 - 5_000, t0 - 8_000);
            let cs = cold
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("cold Tier 2");
            assert!(cs.space.uses_arena());
            assert_ne!(cold.direct_arena_base(), 0);
        }

        let mut fillers = Vec::new();
        for sz in [
            max_arena_size(),
            32 << 30,
            16 << 30,
            8 << 30,
            MIN_ARENA_SIZE,
        ] {
            while let Some(lease) = ArenaLease::try_acquire(sz) {
                let f_rc = Mm::new().into_shared();
                {
                    let mut fmm = f_rc.borrow_mut();
                    fmm.enable_direct_arena_layout();
                    fmm.set_arena_activity_for_test(10, t0 - 100, t0 - 500);
                    owners
                        .borrow_mut()
                        .record(fmm.id, std::rc::Rc::downgrade(&f_rc));
                    fmm.attach_direct_arena_for_test(lease, Some(std::rc::Rc::clone(&owners)));
                }
                fillers.push(f_rc);
            }
        }
        assert!(
            ArenaLease::try_acquire(MIN_ARENA_SIZE).is_none(),
            "pool must be saturated before contention burst"
        );

        // 3. Burst of 40 short-lived newborn processes under saturation: every newborn starts on
        //    Tier 1 and NEVER evicts the sleeping foreground process or any existing owner.
        let fg_base_before = fg_rc.borrow().direct_arena_base();
        let fg_cs_before = fg_rc.borrow().code_space_ptr_for_test();
        for i in 0..40u64 {
            let nb_rc = Mm::new().into_shared();
            let mut nb = nb_rc.borrow_mut();
            nb.exe = Some(0x7400 + i);
            nb.enable_direct_arena_layout();
            let cs = nb
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("newborn Tier 1");
            assert!(!cs.space.uses_arena());
            assert_eq!(nb.direct_arena_base(), 0);
            assert!(nb.is_direct_arena_eligible());
        }
        assert_eq!(fg_rc.borrow().direct_arena_base(), fg_base_before);
        assert_eq!(fg_rc.borrow().code_space_ptr_for_test(), fg_cs_before);
        assert_ne!(cold_rc.borrow().direct_arena_base(), 0);

        // 4. Warm contender under saturation evicts `cold_rc` (true LRU, idle 5s >= 1s) instead of
        //    older-born `fg_rc` (idle 100ms < 1s), and `cold_rc` stays reversibly eligible!
        let warm_rc = Mm::new().into_shared();
        let warm_lease = owners
            .borrow_mut()
            .acquire_with_policy(
                warm_rc.borrow().id,
                MIN_ARENA_SIZE,
                AcquirePolicy::Admit { warm: true },
                t0,
            )
            .expect("warm contender must evict cold LRU owner");
        assert_eq!(
            cold_rc.borrow().direct_arena_base(),
            0,
            "cold LRU owner must be evicted first"
        );
        assert!(
            cold_rc.borrow().is_direct_arena_eligible(),
            "evicted owner must stay eligible for reversible re-promotion"
        );
        assert_eq!(
            fg_rc.borrow().direct_arena_base(),
            fg_base_before,
            "recently active foreground owner must not be evicted"
        );
        {
            let mut wmm = warm_rc.borrow_mut();
            wmm.enable_direct_arena_layout();
            wmm.set_arena_activity_for_test(WARMUP_ACTIVITY_EXITS, t0 - 50, t0 - 500);
            owners
                .borrow_mut()
                .record(wmm.id, std::rc::Rc::downgrade(&warm_rc));
            wmm.attach_direct_arena_for_test(warm_lease, Some(std::rc::Rc::clone(&owners)));
        }

        // 5. With all remaining owners idle < EVICT_MIN_IDLE_MS (50-100ms), another warm contender
        //    must NOT thrash by evicting active/recently-active owners.
        let contender2 = Mm::new().into_shared();
        assert!(
            owners
                .borrow_mut()
                .acquire_with_policy(
                    contender2.borrow().id,
                    MIN_ARENA_SIZE,
                    AcquirePolicy::Admit { warm: true },
                    t0,
                )
                .is_none(),
            "owners idle < EVICT_MIN_IDLE_MS must be protected against anti-thrashing eviction"
        );

        // 6. Explicitly evict `fg_rc` while the pool stays saturated (plug the freed block with
        //    `contender2`), let `fg_rc` fall back to a Tier 1 CodeSpace, then free a block and
        //    verify `fg_rc` cleanly re-promotes back to Tier 2 once cooldown passes!
        fg_rc.borrow_mut().evict_direct_arena();
        assert_eq!(fg_rc.borrow().direct_arena_base(), 0);
        assert!(fg_rc.borrow().is_direct_arena_eligible());
        let plug = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("plug freed fg block");
        let fg_t1_cs = fg_rc
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .expect("fg Tier 1 fallback while pool saturated");
        assert!(!fg_t1_cs.space.uses_arena());
        assert!(fg_rc.borrow().needs_arena_promotion_check());

        // Still saturated -> promotion returns false and sets cooldown.
        assert!(!fg_rc.borrow_mut().maybe_promote_direct_arena_at(
            &owners,
            None,
            t0 + PROMOTE_RETRY_COOLDOWN_MS + 1,
            || 0,
        ));
        assert_eq!(fg_rc.borrow().direct_arena_base(), 0);

        // Free capacity -> still respects cooldown until t0 + 2*COOLDOWN + 1, then promotes!
        drop(plug);
        let sp_gen_before = fg_rc.borrow().generations().space.load(Ordering::SeqCst);
        assert!(
            fg_rc.borrow_mut().maybe_promote_direct_arena_at(
                &owners,
                None,
                t0 + 2 * PROMOTE_RETRY_COOLDOWN_MS + 10,
                || 0,
            ),
            "evicted foreground process must re-promote to Tier 2 once capacity frees up"
        );
        assert_ne!(fg_rc.borrow().direct_arena_base(), 0);
        assert_eq!(
            fg_rc.borrow().generations().space.load(Ordering::SeqCst),
            sp_gen_before + 1
        );
        let fg_t2_cs = fg_rc
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .expect("fg re-promoted Tier 2 CodeSpace");
        assert!(fg_t2_cs.space.uses_arena());
        assert!(!fg_rc.borrow().needs_arena_promotion_check());

        drop(warm_rc);
        drop(fillers);
        drop(cold_rc);
        drop(fg_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn idle_reclaim_and_trim_memory_coalesce_and_preserve_tier2_code_group() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;
        use crate::task::TaskSync;
        use appine_engine::Cpu;

        let groups: CodeGroups = crate::cell::RefCell::new(Vec::new());
        let owners = new_owners();
        let now_ms = monotonic_ms().saturating_add(200_000);

        // Shared executable mapping so all 4 owners join one Tier 2 CodeGroup.
        const TEXT_VA: u64 = 0x1000_0000;
        const EXE_INO: u64 = 0x7501;
        let f = appine_hal::memfd(c"idle-reclaim-elf").unwrap();
        let mut page = vec![0u8; PAGE_SIZE as usize];
        page[0..4].copy_from_slice(&0xd400_0001_u32.to_le_bytes()); // svc #0
        assert_eq!(
            appine_hal::pwrite(f.as_raw_fd(), &page, 0).unwrap(),
            page.len()
        );

        let make_owner = |last_active_ms: u64| {
            let rc = Mm::new().into_shared();
            {
                let mut mm = rc.borrow_mut();
                mm.exe = Some(EXE_INO);
                mm.enable_direct_arena_layout();
                mm.mmap(
                    TEXT_VA,
                    PAGE_SIZE,
                    prot::READ | prot::EXEC,
                    flags::MAP_PRIVATE | flags::MAP_FIXED,
                    Some((f.as_raw_fd(), 0, false)),
                )
                .unwrap();
                mm.set_vma_trust_for_test(TEXT_VA, (99, EXE_INO, 0), (5555, PAGE_SIZE));
                mm.set_arena_activity_for_test(WARMUP_ACTIVITY_EXITS, last_active_ms, 1);
                let cs = mm
                    .code_space_with_arenas(&groups, None, Some(&owners))
                    .expect("Tier 2 CodeSpace");
                assert!(cs.space.uses_arena());
                assert_ne!(mm.direct_arena_base(), 0);
            }
            rc
        };

        // A: actively in_guest (must never be reclaimed even if last_active_ms is old).
        let owner_a = make_owner(now_ms - IDLE_RECLAIM_MS - 10_000);
        let cpu_a = unsafe { Cpu::new(owner_a.borrow().mmu()) };
        let sync_a = Arc::new(TaskSync {
            in_guest: AtomicBool::new(true),
            kicker: cpu_a.kicker(),
            entry: Default::default(),
            native_host_ids: AtomicU64::new(0),
        });
        owner_a.borrow_mut().add_user(sync_a.clone());

        // B: sleeping 10 s (< IDLE_RECLAIM_MS, must survive idle reclaim).
        let owner_b = make_owner(now_ms - 10_000);
        // C & D: sleeping 50 s (>= IDLE_RECLAIM_MS, must be reclaimed and coalesce their buddy pair).
        let owner_c = make_owner(now_ms - IDLE_RECLAIM_MS - 5_000);
        let owner_d = make_owner(now_ms - IDLE_RECLAIM_MS - 10_000);

        let cs_a = owner_a
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .unwrap();
        assert_eq!(owner_a.borrow().code_group_members_for_test(), Some(4));

        // Populate 1 compiled block in the shared Tier 2 CodeGroup via owner_a.
        {
            let mm_a = owner_a.borrow();
            let (base_a, size_a) = mm_a.direct_arena_window().unwrap();
            let mut dbt_a = appine_engine::Dbt::attach(&cs_a.space, cs_a.tag).unwrap();
            assert!(unsafe { dbt_a.set_arena(base_a, size_a) });
            let mut run_cpu = unsafe { Cpu::new(mm_a.mmu()) };
            run_cpu.state_mut().pc = TEXT_VA;
            assert_eq!(dbt_a.run(&mut run_cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cs_a.space.block_count(), 1);
        }

        // 1. Periodic idle reclaim sweeps C and D while sparing active A and recently-active B.
        let (_, reserved_before, alloc_before) = pool_stats_for_test();
        let (evicted, soonest) = reclaim_idle_at(&owners, now_ms, IDLE_RECLAIM_MS);
        assert_eq!(evicted, 2, "only long-idle C and D must be reclaimed");
        assert_eq!(soonest, Some(IDLE_RECLAIM_MS - 10_000));
        assert_ne!(owner_a.borrow().direct_arena_base(), 0);
        assert_ne!(owner_b.borrow().direct_arena_base(), 0);
        assert_eq!(owner_c.borrow().direct_arena_base(), 0);
        assert_eq!(owner_d.borrow().direct_arena_base(), 0);
        assert!(owner_c.borrow().is_direct_arena_eligible());
        assert!(owner_d.borrow().is_direct_arena_eligible());
        assert_eq!(owner_a.borrow().code_group_members_for_test(), Some(2));
        assert_eq!(cs_a.space.block_count(), 1);

        let (_, reserved_after_reclaim, alloc_after) = pool_stats_for_test();
        assert_eq!(alloc_after, alloc_before - 2 * MIN_ARENA_SIZE);
        assert!(reserved_after_reclaim <= reserved_before);

        // C & D's freed 4 GiB buddy blocks coalesced into >= 8 GiB without growing total_reserved.
        let coalesced_8g = ArenaLease::try_acquire(8 << 30).expect("coalesced 8 GiB block");
        let (_, reserved_after_8g, _) = pool_stats_for_test();
        assert_eq!(reserved_after_8g, reserved_after_reclaim);
        drop(coalesced_8g);

        // 2. Waking C seamlessly re-acquires Tier 2 and rejoins A & B's Tier 2 CodeGroup with 0
        //    recompilation.
        let cs_c_rejoined = owner_c
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .expect("C re-acquired Tier 2");
        assert!(cs_c_rejoined.space.uses_arena());
        assert_ne!(owner_c.borrow().direct_arena_base(), 0);
        assert!(Arc::ptr_eq(&cs_a.space, &cs_c_rejoined.space));
        assert_eq!(cs_a.space.block_count(), 1);
        assert_eq!(owner_a.borrow().code_group_members_for_test(), Some(3));

        // 3. `reclaim_all_sleeping` (called by `Machine::trim_memory`) evicts all sleeping owners
        //    (B and C) regardless of idle age while keeping `in_guest` A untouched.
        let trim_evicted = reclaim_all_sleeping(&owners);
        assert_eq!(trim_evicted, 2);
        assert_ne!(owner_a.borrow().direct_arena_base(), 0);
        assert_eq!(owner_b.borrow().direct_arena_base(), 0);
        assert_eq!(owner_c.borrow().direct_arena_base(), 0);
        assert_eq!(owner_a.borrow().code_group_members_for_test(), Some(1));

        // Waking B after trim_memory rejoins A's Tier 2 CodeGroup cleanly.
        let cs_b_rejoined = owner_b
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .expect("B re-acquired Tier 2 after trim_memory");
        assert!(cs_b_rejoined.space.uses_arena());
        assert!(Arc::ptr_eq(&cs_a.space, &cs_b_rejoined.space));

        sync_a.in_guest.store(false, Ordering::SeqCst);
        owner_a.borrow_mut().remove_user(&sync_a);
        drop(cpu_a);
        drop(owner_d);
        drop(owner_c);
        drop(owner_b);
        drop(owner_a);
        trim_idle_superblocks();
    }

    #[test]
    fn tier2_machine_shared_code_group_survives_trim_memory_end_to_end() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        // Two concurrent Tier 2 processes run the same AArch64 binary, sleep in `nanosleep` while
        // the host invokes `Machine::trim_memory()` (reversibly evicting both sleeping Direct
        // Arenas), then wake up, seamlessly re-attach Tier 2 arenas, verify their prior memory
        // stayed intact, and exit 0.
        let movz = |d: u32, imm16: u32, shift: u32| 0xd280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movk = |d: u32, imm16: u32, shift: u32| 0xf280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movn = |d: u32, imm16: u32, shift: u32| 0x9280_0000 | (shift << 21) | (imm16 << 5) | d;
        let add_imm = |d: u32, n: u32, imm12: u32| 0x9100_0000 | (imm12 << 10) | (n << 5) | d;
        let ldr = |t: u32, n: u32, off8: u32| 0xf940_0000 | (off8 << 10) | (n << 5) | t;
        let str_ = |t: u32, n: u32, off8: u32| 0xf900_0000 | (off8 << 10) | (n << 5) | t;
        let cmp_reg = |n: u32, m: u32| 0xeb00_001f | (m << 16) | (n << 5);
        let b_eq = |rel: i32| 0x5400_0000 | (((rel as u32) & 0x7ffff) << 5);
        const SVC: u32 = 0xd400_0001;

        // 150_000_000 ns = 0x08f0_d180
        let w: Vec<u32> = vec![
            // x19 = 0x2000_0000
            movz(19, 0x2000, 1),
            // mmap(0x2000_0000, 0x1000, RW, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS, -1, 0)
            add_imm(0, 19, 0),
            movz(1, 0x1000, 0),
            movz(2, 3, 0),
            movz(3, 0x32, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // [x19 + 0] = 0x5a5a_1234 (pre-trim sentinel)
            movz(10, 0x1234, 0),
            movk(10, 0x5a5a, 1),
            str_(10, 19, 0),
            // [x19 + 16] = tv_sec = 0, [x19 + 24] = tv_nsec = 150_000_000 (0x08f0_d180)
            movz(11, 0, 0),
            str_(11, 19, 2),
            movz(11, 0xd180, 0),
            movk(11, 0x08f0, 1),
            str_(11, 19, 3),
            // nanosleep(x19 + 16, NULL) (syscall 101)
            add_imm(0, 19, 16),
            movz(1, 0, 0),
            movz(8, 101, 0),
            SVC,
            // Verify [x19 + 0] == 0x5a5a_1234 after trim_memory eviction + Tier 2 re-attach.
            ldr(12, 19, 0),
            movz(13, 0x1234, 0),
            movk(13, 0x5a5a, 1),
            cmp_reg(12, 13),
            b_eq(4),
            movz(0, 1, 0),
            movz(8, 94, 0),
            SVC,
            // Write and read back post-wakeup value at [x19 + 8]
            movz(14, 0x5432, 0),
            movk(14, 0x9876, 1),
            str_(14, 19, 1),
            ldr(15, 19, 1),
            cmp_reg(14, 15),
            b_eq(4),
            movz(0, 2, 0),
            movz(8, 94, 0),
            SVC,
            // exit_group(0)
            movz(0, 0, 0),
            movz(8, 94, 0),
            SVC,
        ];

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);

        let dir = std::env::temp_dir().join(format!("appine-da-trim-cg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::create(&dir).unwrap());
        crate::write_file(&dir, "/prog", &elf, 0o755, true, 0, 0).unwrap();
        let machine = crate::Machine::start(&crate::MachineOptions {
            tier: crate::Tier::DirectArena,
            rootfs: Some(dir.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid1 = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        let pid2 = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        // Let both processes enter `nanosleep`, then trigger `trim_memory()` to evict both
        // sleeping arenas and trim idle superblocks while both are asleep.
        std::thread::sleep(Duration::from_millis(40));
        machine.trim_memory();
        let st1 = machine.wait(pid1);
        let st2 = machine.wait(pid2);
        drop(machine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st1, crate::ExitStatus::Exited(0), "pid1 failed: {st1:?}");
        assert_eq!(st2, crate::ExitStatus::Exited(0), "pid2 failed: {st2:?}");
    }

    #[test]
    fn fork_child_lazy_promotion_cow_coherence_and_shared_tier2_code_group() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;
        use appine_engine::Cpu;

        const EXE_INO: u64 = 0x4444_0001;
        const TEXT_VA: u64 = 0x0010_0000;
        let rw = prot::READ | prot::WRITE;

        let groups = CodeGroups::default();
        let owners = new_owners();
        let f = appine_hal::memfd(c"da-fork-promo-exe").unwrap();
        let mut text_page = vec![0u8; PAGE_SIZE as usize];
        text_page[0..4].copy_from_slice(&0xd400_0001u32.to_le_bytes()); // svc #0
        assert_eq!(
            appine_hal::pwrite(f.as_raw_fd(), &text_page, 0).unwrap(),
            text_page.len()
        );

        let parent_rc = Mm::new().into_shared();
        let (parent_base, cs_parent, carved_addr, large_addr, huge_addr) = {
            let mut p = parent_rc.borrow_mut();
            p.exe = Some(EXE_INO);
            p.enable_direct_arena_layout();
            p.mmap(
                TEXT_VA,
                PAGE_SIZE,
                prot::READ | prot::EXEC,
                flags::MAP_PRIVATE | flags::MAP_FIXED,
                Some((f.as_raw_fd(), 0, false)),
            )
            .unwrap();
            p.set_vma_trust_for_test(TEXT_VA, (77, EXE_INO, 0), (8888, PAGE_SIZE));
            let cs = p
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("parent Tier 2 CodeSpace");
            assert!(cs.space.uses_arena());
            let base = p.direct_arena_base();
            assert_ne!(base, 0);

            // Compile 1 block in parent's Tier 2 CodeGroup so we can prove zero retranslation.
            let (p_base, p_size) = p.direct_arena_window().unwrap();
            let mut dbt = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            assert!(unsafe { dbt.set_arena(p_base, p_size) });
            let mut cpu = unsafe { Cpu::new(p.mmu()) };
            cpu.state_mut().pc = TEXT_VA;
            assert_eq!(dbt.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
            assert_eq!(cs.space.block_count(), 1);

            // 1) Carved-sized (64 KiB <= FORK_PIECE_MAX) anonymous VMA.
            let carved_addr = p
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            // 2) Larger (256 KiB > LEND_ALL_MAX) anonymous VMA.
            let large_addr = p
                .mmap(
                    0,
                    256 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            // 3) Oversized (> ANON_PROMOTE_MEMFD_MAX) anonymous VMA.
            let huge_addr = p
                .mmap(
                    0,
                    ANON_PROMOTE_MEMFD_MAX + PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            for addr in [carved_addr, large_addr, huge_addr] {
                assert_eq!(p.try_fault_in(addr, prot::WRITE), Ok(true));
                assert_eq!(
                    p.ensure_arena_mirrored(addr, prot::WRITE),
                    ArenaMirrorOutcome::Mirrored
                );
            }

            // Write distinct markers exclusively through parent's Direct Arena.
            unsafe {
                ((base + carved_addr) as *mut u64).write_volatile(0x1111_0000_0000_0000);
                ((base + carved_addr + PAGE_SIZE) as *mut u64)
                    .write_volatile(0x1111_0000_0000_0001);
                ((base + large_addr) as *mut u64).write_volatile(0x2222_0000_0000_0000);
                ((base + large_addr + PAGE_SIZE) as *mut u64).write_volatile(0x2222_0000_0000_0001);
                ((base + huge_addr) as *mut u64).write_volatile(0x3333_0000_0000_0000);
            }
            (base, cs, carved_addr, large_addr, huge_addr)
        };

        // Fork child: starts on Tier 1 (`direct_arena_eligible == false`, `arena_promotable == true`).
        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        {
            let mut c = child_rc.borrow_mut();
            assert_eq!(c.direct_arena_base(), 0);
            assert!(!c.is_direct_arena_eligible());
            assert!(c.is_arena_promotable());
            let cs_t1 = c
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("child initial Tier 1 CodeSpace");
            assert!(!cs_t1.space.uses_arena());
            assert!(c.needs_arena_promotion_check());

            // Below threshold (simulates short-lived `fork + exec` like `sh -c true`) -> no promote.
            let t0 = 50_000u64;
            c.set_arena_activity_for_test(15, t0 + 2, t0);
            assert!(!c.maybe_promote_direct_arena_at(&owners, None, t0 + 2, || 1_000_000));
            // Wall time >= 20 ms while sleeping (low CPU time) -> still must NOT promote!
            assert!(!c.maybe_promote_direct_arena_at(
                &owners,
                None,
                t0 + FORK_PROMOTE_CPU_MS + 100,
                || 500_000,
            ));
            assert_eq!(c.direct_arena_base(), 0);

            // Cross FORK_PROMOTE_EXITS -> promotes cleanly to Tier 2!
            let sp_gen_before = c.generations().space.load(Ordering::SeqCst);
            c.set_arena_activity_for_test(FORK_PROMOTE_EXITS, t0 + 5, t0);
            assert!(c.maybe_promote_direct_arena_at(&owners, None, t0 + 5, || 0));
            assert_ne!(c.direct_arena_base(), 0);
            assert!(c.is_direct_arena_eligible());
            assert!(!c.is_arena_promotable());
            assert_eq!(
                c.generations().space.load(Ordering::SeqCst),
                sp_gen_before + 1
            );

            // Re-attaching CodeSpace immediately joins parent's Tier 2 CodeGroup with 0 retranslation.
            let cs_t2 = c
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("child Tier 2 CodeSpace");
            assert!(cs_t2.space.uses_arena());
            assert!(Arc::ptr_eq(&cs_parent.space, &cs_t2.space));
            assert_eq!(cs_parent.space.block_count(), 1);
            assert_eq!(c.code_group_members_for_test(), Some(2));
        }

        let child_base = child_rc.borrow().direct_arena_base();

        // 1. Reading borrowed pages mirrors RO directly from parent's memfd with zero CoW break!
        {
            let mut c = child_rc.borrow_mut();
            assert!(!c.vma_is_memfd_for_test(carved_addr));
            assert_eq!(
                c.ensure_arena_mirrored(carved_addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.arena_is_mirrored_with_prot_for_test(carved_addr, PAGE_SIZE, prot::READ));
            assert!(!c.arena_is_mirrored_with_prot_for_test(carved_addr, PAGE_SIZE, rw));
            assert!(
                !c.vma_is_memfd_for_test(carved_addr),
                "read of borrowed page must not eagerly copy/promote VMA"
            );
            let v0 = unsafe { ((child_base + carved_addr) as *const u64).read_volatile() };
            let v1 =
                unsafe { ((child_base + carved_addr + PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(v0, 0x1111_0000_0000_0000);
            assert_eq!(v1, 0x1111_0000_0000_0001);

            // 2. Child CoW break on page 1 -> promotes carved VMA to pooled memfd and mirrors RW,
            //    while keeping untouched sibling page 0 borrowed RO!
            assert!(c.cow_break(carved_addr + PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(carved_addr + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.vma_is_memfd_for_test(carved_addr));
            assert!(c.arena_is_mirrored_with_prot_for_test(carved_addr + PAGE_SIZE, PAGE_SIZE, rw));
            assert!(!c.arena_is_mirrored_with_prot_for_test(carved_addr, PAGE_SIZE, rw));
            assert!(c.arena_is_mirrored_with_prot_for_test(carved_addr, PAGE_SIZE, prot::READ));
            unsafe {
                ((child_base + carved_addr + PAGE_SIZE) as *mut u64)
                    .write_volatile(0xcccc_0000_0000_0001);
            }
        }
        // Parent's page 1 must remain completely untouched.
        let p_carved_1 =
            unsafe { ((parent_base + carved_addr + PAGE_SIZE) as *const u64).read_volatile() };
        assert_eq!(p_carved_1, 0x1111_0000_0000_0001);

        // 3. Owner recall on page 0 while child holds RO borrowed mirror:
        //    parent.cow_break must unmirror child's RO mirror before parent writes!
        assert!(parent_rc.borrow().cow_break(carved_addr));
        assert!(
            !child_rc
                .borrow()
                .arena_is_mirrored_for_test(carved_addr, PAGE_SIZE),
            "owner recall must unmirror child's RO borrowed mirror before owner gains write access"
        );
        unsafe {
            ((parent_base + carved_addr) as *mut u64).write_volatile(0xdddd_0000_0000_0000);
        }
        {
            let mut c = child_rc.borrow_mut();
            assert_eq!(
                c.ensure_arena_mirrored(carved_addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let c_p0 = unsafe { ((child_base + carved_addr) as *const u64).read_volatile() };
            assert_eq!(
                c_p0, 0x1111_0000_0000_0000,
                "child must observe its own pre-recall copy, never parent's post-recall store"
            );
        }

        // 4. Large (256 KiB) VMA: read borrowed page 0 RO, then break CoW on page 1 -> memfd RW.
        {
            let mut c = child_rc.borrow_mut();
            assert_eq!(
                c.ensure_arena_mirrored(large_addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let lv0 = unsafe { ((child_base + large_addr) as *const u64).read_volatile() };
            assert_eq!(lv0, 0x2222_0000_0000_0000);
            assert!(c.cow_break(large_addr + PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(large_addr + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.vma_is_memfd_for_test(large_addr));
            unsafe {
                ((child_base + large_addr + PAGE_SIZE) as *mut u64)
                    .write_volatile(0xeeee_0000_0000_0001);
            }
            let p_large_1 =
                unsafe { ((parent_base + large_addr + PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(p_large_1, 0x2222_0000_0000_0001);
        }

        // 5. Oversized (> ANON_PROMOTE_MEMFD_MAX) VMA: borrowed read mirrors RO, but post-CoW
        //    write stays safely Unmirrorable (Tier 0 single-step) without copying 64+ MiB.
        {
            let mut c = child_rc.borrow_mut();
            assert_eq!(
                c.ensure_arena_mirrored(huge_addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let hv0 = unsafe { ((child_base + huge_addr) as *const u64).read_volatile() };
            assert_eq!(hv0, 0x3333_0000_0000_0000);
            assert!(c.cow_break(huge_addr));
            assert!(!c.arena_is_mirrored_for_test(huge_addr, PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(huge_addr, prot::WRITE),
                ArenaMirrorOutcome::Unmirrorable
            );
            assert!(!c.vma_is_memfd_for_test(huge_addr));
        }

        // 6. CPU-time promotion path (`exits == 0`, `cpu_ns >= FORK_PROMOTE_CPU_NS`) and
        //    grandchild inheritance (`child.fork()`).
        let grandchild_rc = child_rc.borrow_mut().fork().expect("grandchild fork");
        {
            let mut gc = grandchild_rc.borrow_mut();
            assert!(gc.is_arena_promotable());
            assert!(!gc.is_direct_arena_eligible());
            let _ = gc.code_space_with_arenas(&groups, None, Some(&owners));
            let t0 = 80_000u64;
            gc.set_arena_activity_for_test(0, t0, t0);
            assert!(!gc.maybe_promote_direct_arena_at(
                &owners,
                None,
                t0 + FORK_PROMOTE_CPU_MS,
                || FORK_PROMOTE_CPU_NS - 1,
            ));
            assert!(gc.maybe_promote_direct_arena_at(
                &owners,
                None,
                t0 + FORK_PROMOTE_CPU_MS,
                || FORK_PROMOTE_CPU_NS,
            ));
            let cs_gc = gc
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("grandchild Tier 2 CodeSpace");
            assert!(Arc::ptr_eq(&cs_parent.space, &cs_gc.space));
            assert_eq!(gc.code_group_members_for_test(), Some(3));
        }

        drop(grandchild_rc);
        drop(child_rc);
        drop(parent_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn promoted_fork_anon_vma_madvise_dontneed_and_munmap() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;

        let groups = CodeGroups::default();
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let (parent_rc, parent_base) = new_arena_mm(&owners);
        let (small_a, small_b, med_a) = {
            let mut p = parent_rc.borrow_mut();
            let small_a = p
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            let small_b = p
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            let med_a = p
                .mmap(
                    0,
                    256 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            for addr in [small_a, small_b, med_a] {
                assert_eq!(
                    p.ensure_arena_mirrored(addr, prot::WRITE),
                    ArenaMirrorOutcome::Mirrored
                );
                for pg in 0..4u64 {
                    unsafe {
                        ((parent_base + addr + pg * PAGE_SIZE) as *mut u64)
                            .write_volatile(0xaa55_0000_0000_0000 | pg);
                    }
                }
            }
            (small_a, small_b, med_a)
        };

        let child_rc = parent_rc.borrow_mut().fork().expect("fork");
        {
            let mut c = child_rc.borrow_mut();
            let _ = c.code_space_with_arenas(&groups, None, Some(&owners));
            assert!(c.try_promote_direct_arena(&owners, None, monotonic_ms()));
        }
        let child_base = child_rc.borrow().direct_arena_base();

        // Promote small_a via CoW break on page 1 (leaving page 0 borrowed), then MADV_DONTNEED
        // both page 0 (borrowed) and page 1 (own memfd) under pagemap=true and pagemap=false.
        {
            let mut c = child_rc.borrow_mut();
            assert_eq!(
                c.ensure_arena_mirrored(small_a, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.cow_break(small_a + PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(small_a + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.vma_is_memfd_for_test(small_a));
            unsafe {
                ((child_base + small_a + PAGE_SIZE) as *mut u64)
                    .write_volatile(0x1234_5678_9abc_def0);
            }

            // pagemap = true discard across borrowed page 0 + own page 1.
            let (_, res) = c.discard_with_pagemap(small_a, 2 * PAGE_SIZE, false, true);
            res.unwrap();
            for pg in 0..2u64 {
                let mut buf = [0xffu8; 8];
                c.read(UserSlice::new(small_a + pg * PAGE_SIZE, 8), &mut buf)
                    .unwrap();
                assert_eq!(u64::from_le_bytes(buf), 0);
                assert_eq!(
                    c.ensure_arena_mirrored(small_a + pg * PAGE_SIZE, prot::READ),
                    ArenaMirrorOutcome::Mirrored
                );
                let mirrored = unsafe {
                    ((child_base + small_a + pg * PAGE_SIZE) as *const u64).read_volatile()
                };
                assert_eq!(mirrored, 0, "MADV_DONTNEED page {pg} must read 0 in arena");
            }

            // pagemap = false discard (Android path) on promoted med_a page 1.
            assert!(c.cow_break(med_a + PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(med_a + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            unsafe {
                ((child_base + med_a + PAGE_SIZE) as *mut u64)
                    .write_volatile(0xdead_beef_cafe_babe);
            }
            let (_, res) = c.discard_with_pagemap(med_a + PAGE_SIZE, PAGE_SIZE, false, false);
            res.unwrap();
            assert!(!c.arena_is_mirrored_for_test(med_a + PAGE_SIZE, PAGE_SIZE));
            assert_eq!(c.try_fault_in(med_a + PAGE_SIZE, prot::READ), Ok(true));
            assert_eq!(
                c.ensure_arena_mirrored(med_a + PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let mirrored =
                unsafe { ((child_base + med_a + PAGE_SIZE) as *const u64).read_volatile() };
            assert_eq!(mirrored, 0);

            // munmap small_b while it is a promoted slab memfd STILL holding borrowed pages
            // (page 0 borrowed RO, page 1 own memfd): must NOT retain mixed slab and must return
            // the loan cleanly to parent!
            assert_eq!(
                c.ensure_arena_mirrored(small_b, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.cow_break(small_b + PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(small_b + PAGE_SIZE, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.vma_is_memfd_for_test(small_b));
            c.munmap(small_b, 64 * 1024).unwrap();
            assert!(!c.arena_is_mirrored_for_test(small_b, 64 * 1024));

            // munmap fully-settled small_a and med_a cleanly.
            c.munmap(small_a, 64 * 1024).unwrap();
            c.munmap(med_a, 256 * 1024).unwrap();
            assert!(!c.arena_is_mirrored_for_test(small_a, 64 * 1024));
            assert!(!c.arena_is_mirrored_for_test(med_a, 256 * 1024));
        }

        // Parent's pages must still hold their original data and small_b page 0 is repossessed RW!
        {
            let p = parent_rc.borrow();
            assert!(
                p.arena_is_mirrored_with_prot_for_test(small_b, PAGE_SIZE, rw),
                "munmap in child must return loan so parent regains RW in Direct Arena"
            );
            for addr in [small_a, small_b, med_a] {
                for pg in 0..4u64 {
                    let val = unsafe {
                        ((parent_base + addr + pg * PAGE_SIZE) as *const u64).read_volatile()
                    };
                    assert_eq!(val, 0xaa55_0000_0000_0000 | pg);
                }
            }
        }

        drop(child_rc);
        drop(parent_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn promoted_fork_cow_kernel_write_mprotect_and_release_coherence() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;

        let groups = CodeGroups::default();
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let (parent_rc, parent_base) = new_arena_mm(&owners);
        let addr = {
            let mut p = parent_rc.borrow_mut();
            let addr = p
                .mmap(
                    0,
                    64 * 1024,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                    None,
                )
                .unwrap();
            assert_eq!(
                p.ensure_arena_mirrored(addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            for pg in 0..3u64 {
                unsafe {
                    ((parent_base + addr + pg * PAGE_SIZE) as *mut u64)
                        .write_volatile(0x7777_0000_0000_0000 | pg);
                }
            }
            addr
        };

        // Case A: kernel write (`Mm::write` -> `cow_break`) on RO-mirrored borrowed page + mprotect.
        let child_a = parent_rc.borrow_mut().fork().expect("fork A");
        {
            let mut c = child_a.borrow_mut();
            let _ = c.code_space_with_arenas(&groups, None, Some(&owners));
            assert!(c.try_promote_direct_arena(&owners, None, monotonic_ms()));
            let c_base = c.direct_arena_base();

            assert_eq!(
                c.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.arena_is_mirrored_with_prot_for_test(addr, PAGE_SIZE, prot::READ));

            // Kernel syscall write into borrowed page 0 must unmirror the stale RO borrowed mirror!
            c.write(
                UserSlice::new(addr, 8),
                &0x9999_8888_7777_6666u64.to_le_bytes(),
            )
            .unwrap();
            assert!(!c.arena_is_mirrored_for_test(addr, PAGE_SIZE));
            assert_eq!(
                c.ensure_arena_mirrored(addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            let got = unsafe { ((c_base + addr) as *const u64).read_volatile() };
            assert_eq!(got, 0x9999_8888_7777_6666);

            // mprotect PROT_NONE -> PROT_READ|PROT_WRITE on remaining borrowed page 1 must never
            // expose borrowed page 1 as RW!
            assert_eq!(
                c.ensure_arena_mirrored(addr + PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            c.mprotect(addr + PAGE_SIZE, PAGE_SIZE, 0).unwrap();
            assert!(!c.arena_is_mirrored_for_test(addr + PAGE_SIZE, PAGE_SIZE));
            c.mprotect(addr + PAGE_SIZE, PAGE_SIZE, rw).unwrap();
            assert!(!c.arena_is_mirrored_with_prot_for_test(addr + PAGE_SIZE, PAGE_SIZE, rw));

            // `Mm::release` (process_mrelease) must unmirror borrowed page 2 before returning loans.
            assert_eq!(
                c.ensure_arena_mirrored(addr + 2 * PAGE_SIZE, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            c.release();
            assert!(!c.arena_is_mirrored_for_test(addr + 2 * PAGE_SIZE, PAGE_SIZE));
        }

        // Case B: unpromoted forked child mapping past `max_arena_size() - GUARD_BYTES` switches
        // into sparse-high-VA mode while remaining `arena_promotable` so it still promotes into
        // Hybrid Tier 2 with a compact 4 GiB Window 0.
        let child_b = parent_rc.borrow_mut().fork().expect("fork B");
        {
            let mut c = child_b.borrow_mut();
            assert!(c.is_arena_promotable());
            let too_high = max_arena_size();
            let _ = c
                .mmap(
                    too_high,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert!(c.is_arena_sparse_high_va());
            assert!(c.is_arena_promotable());
            assert!(c.is_fork_promotion_pending());
        }

        drop(child_b);
        drop(child_a);
        drop(parent_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn fork_child_promotes_to_tier2_machine_end_to_end() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        // Real AArch64 guest running on `Machine` (`Tier::DirectArena`):
        // 1. Parent maps a 64 KiB anonymous buffer at 0x2000_0000 and writes sentinels on pages 0/1.
        // 2. Parent invokes `clone(SIGCHLD, 0, 0, 0, 0)` (real `fork()`).
        // 3. Child loops `close(-1)` 300 times (> FORK_PROMOTE_EXITS = 256) so `task::run`
        //    lazily promotes the child into Tier 2 and joins parent's Tier 2 CodeGroup.
        // 4. Child verifies borrowed page 0 (Tier 2 RO mirror), writes page 1 (Tier 2 CoW break
        //    + lazy memfd promotion), verifies page 1, runs `madvise(MADV_DONTNEED)` on page 1,
        //    verifies zero-fill in Tier 2, and exits 0.
        // 5. Parent `wait4`s child, confirms child exited 0 and parent's pages 0/1 are untouched,
        //    and exits 0.
        let movz = |d: u32, imm16: u32, shift: u32| 0xd280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movk = |d: u32, imm16: u32, shift: u32| 0xf280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movn = |d: u32, imm16: u32, shift: u32| 0x9280_0000 | (shift << 21) | (imm16 << 5) | d;
        let add_imm = |d: u32, n: u32, imm12: u32| 0x9100_0000 | (imm12 << 10) | (n << 5) | d;
        let sub_imm = |d: u32, n: u32, imm12: u32| 0xd100_0000 | (imm12 << 10) | (n << 5) | d;
        let ldr = |t: u32, n: u32, off8: u32| 0xf940_0000 | (off8 << 10) | (n << 5) | t;
        let str_ = |t: u32, n: u32, off8: u32| 0xf900_0000 | (off8 << 10) | (n << 5) | t;
        let cmp_reg = |n: u32, m: u32| 0xeb00_001f | (m << 16) | (n << 5);
        let cbz = |t: u32, rel: i32| 0xb400_0000 | (((rel as u32) & 0x7ffff) << 5) | t;
        let cbnz = |t: u32, rel: i32| 0xb500_0000 | (((rel as u32) & 0x7ffff) << 5) | t;
        let b_eq = |rel: i32| 0x5400_0000 | (((rel as u32) & 0x7ffff) << 5);
        const SVC: u32 = 0xd400_0001;

        let mut w: Vec<u32> = vec![
            // x19 = 0x2000_0000 (page 0), x20 = 0x2000_1000 (page 1)
            movz(19, 0x2000, 1),
            movz(20, 0x2000, 1),
            movk(20, 0x1000, 0),
            // mmap(0x2000_0000, 0x10000, RW, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS, -1, 0)
            add_imm(0, 19, 0),
            movz(1, 0x0001, 1), // 64 KiB
            movz(2, 3, 0),
            movz(3, 0x32, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // x21 = 0x55aa_1234_5678_9abc (parent sentinel)
            movz(21, 0x9abc, 0),
            movk(21, 0x5678, 1),
            movk(21, 0x1234, 2),
            movk(21, 0x55aa, 3),
            str_(21, 19, 0), // page 0
            str_(21, 20, 0), // page 1
            // clone(SIGCHLD=17, 0, 0, 0, 0) (syscall 220)
            movz(0, 17, 0),
            movz(1, 0, 0),
            movz(2, 0, 0),
            movz(3, 0, 0),
            movz(4, 0, 0),
            movz(8, 220, 0),
            SVC,
        ];
        let branch_to_child_idx = w.len();
        w.push(0); // patched: cbz x0, child

        // --- Parent path ---
        // x22 = child pid
        w.push(add_imm(22, 0, 0));
        // wait4(child_pid, x19 + 0x2000 (status word), 0, 0) (syscall 260)
        w.push(movz(23, 0x2000, 1));
        w.push(movk(23, 0x2000, 0));
        w.push(add_imm(0, 22, 0));
        w.push(add_imm(1, 23, 0));
        w.push(movz(2, 0, 0));
        w.push(movz(3, 0, 0));
        w.push(movz(8, 260, 0));
        w.push(SVC);
        // Check status == 0 (child exited 0)
        w.push(ldr(10, 23, 0));
        w.push(movz(11, 0, 0));
        w.push(cmp_reg(10, 11));
        w.push(b_eq(4));
        w.push(movz(0, 10, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // Check parent page 0 and page 1 still equal x21!
        w.push(ldr(12, 19, 0));
        w.push(cmp_reg(12, 21));
        w.push(b_eq(4));
        w.push(movz(0, 11, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(ldr(13, 20, 0));
        w.push(cmp_reg(13, 21));
        w.push(b_eq(4));
        w.push(movz(0, 12, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // Parent exit_group(0)
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        // --- Child path ---
        let child_idx = w.len();
        w[branch_to_child_idx] = cbz(0, (child_idx - branch_to_child_idx) as i32);
        // Loop 300 BKL syscalls `close(-1)` (syscall 57) to cross FORK_PROMOTE_EXITS (256).
        w.push(movz(24, 300, 0));
        let loop_idx = w.len();
        w.push(movn(0, 0, 0)); // fd = -1
        w.push(movz(8, 57, 0)); // close
        w.push(SVC);
        w.push(sub_imm(24, 24, 1));
        w.push(cbnz(24, -((w.len() - loop_idx) as i32)));

        // Child is now promoted to Tier 2!
        // 1. Read borrowed page 0 -> must match x21.
        w.push(ldr(10, 19, 0));
        w.push(cmp_reg(10, 21));
        w.push(b_eq(4));
        w.push(movz(0, 20, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // 2. Write distinct value to page 1 (Tier 2 CoW break + lazy memfd promotion) and read back.
        w.push(movz(25, 0xfeed, 0));
        w.push(movk(25, 0xface, 1));
        w.push(movk(25, 0xcafe, 2));
        w.push(movk(25, 0xbabe, 3));
        w.push(str_(25, 20, 0));
        w.push(ldr(11, 20, 0));
        w.push(cmp_reg(11, 25));
        w.push(b_eq(4));
        w.push(movz(0, 21, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // 3. madvise(0x2000_1000, 0x1000, MADV_DONTNEED=4) (syscall 233) -> must read 0!
        w.push(add_imm(0, 20, 0));
        w.push(movz(1, 0x1000, 0));
        w.push(movz(2, 4, 0));
        w.push(movz(8, 233, 0));
        w.push(SVC);
        w.push(ldr(12, 20, 0));
        w.push(cbz(12, 4));
        w.push(movz(0, 22, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // 4. Re-check borrowed page 0 still equals x21.
        w.push(ldr(13, 19, 0));
        w.push(cmp_reg(13, 21));
        w.push(b_eq(4));
        w.push(movz(0, 23, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // Child exit_group(0)
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);

        let dir = std::env::temp_dir().join(format!("appine-da-fork-promo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::create(&dir).unwrap());
        crate::write_file(&dir, "/prog", &elf, 0o755, true, 0, 0).unwrap();

        let promos_before = fork_promotions_for_test();
        let machine = crate::Machine::start(&crate::MachineOptions {
            tier: crate::Tier::DirectArena,
            rootfs: Some(dir.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        let st = machine.wait(pid);
        drop(machine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st, crate::ExitStatus::Exited(0), "guest failed: {st:?}");
        assert!(
            fork_promotions_for_test() > promos_before,
            "forked child must actually promote to Tier 2 during execution"
        );
    }

    #[test]
    fn compact_canonical_bands_and_find_free_isolation() {
        use crate::mm::LEAF_SPAN;

        let setup_mm = |stack_limit: u64| {
            let mut mm = Mm::new();
            mm.enable_direct_arena_layout();
            mm.set_layout(stack_limit);
            // Simulate a PIE main executable at ET_DYN_BASE_DIRECT (256 MiB..260 MiB) + brk.
            let exe_len = 4 << 20;
            mm.mmap(
                ET_DYN_BASE_DIRECT,
                exe_len,
                prot::READ | prot::EXEC,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
            mm.set_brk(ET_DYN_BASE_DIRECT + exe_len);
            mm
        };

        let map_canon = |mm: &mut Mm, key: u64, len: u64| -> u64 {
            let slot = mm
                .find_canonical_free(key, len)
                .unwrap_or_else(|| panic!("canonical slot for key={key:#x} len={len:#x}"));
            assert_eq!(slot % LEAF_SPAN, 0);
            mm.mmap(
                slot,
                len,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
            slot
        };

        // 1. Realistic Firefox + Mesa workload: 120 small (<= 4 MiB) + 12 medium (6..=28 MiB)
        //    libraries must not fragment the Large (> 32 MiB) band or displace huge monoliths
        //    (libxul ~200 MiB, Mesa ~166 MiB, libLLVM ~120 MiB, libgallium ~80 MiB).
        let mut mm_a = setup_mm(8 << 20);
        for i in 0..120u64 {
            let len = if i < 105 { 2 << 20 } else { 4 << 20 };
            let key = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1111_2222_3333_4444;
            let addr = map_canon(&mut mm_a, key, len);
            assert!(
                (CANONICAL_LIB_START_DIRECT..CANONICAL_MEDIUM_START_DIRECT).contains(&addr),
                "small lib {i} landed at {addr:#x} outside [1 GiB, 2 GiB)"
            );
        }
        let medium_mib = [6u64, 6, 8, 8, 10, 10, 12, 16, 18, 20, 24, 28];
        for (i, &mib) in medium_mib.iter().enumerate() {
            let key = (i as u64 + 1).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            let addr = map_canon(&mut mm_a, key, mib << 20);
            assert!(
                (CANONICAL_MEDIUM_START_DIRECT..CANONICAL_LARGE_START_DIRECT).contains(&addr),
                "medium lib {i} ({mib} MiB) landed at {addr:#x} outside [2 GiB, 2.5 GiB)"
            );
        }
        let libxul_key = 0xdead_beef_cafe_1600u64;
        let mesa_key = 0xfeed_face_babe_2400u64;
        let llvm_key = 0x0123_4567_89ab_cdefu64;
        let gallium_key = 0x7777_8888_9999_aaaau64;
        let libxul_a = map_canon(&mut mm_a, libxul_key, 200 << 20);
        let mesa_a = map_canon(&mut mm_a, mesa_key, 166 << 20);
        let llvm_a = map_canon(&mut mm_a, llvm_key, 120 << 20);
        let gallium_a = map_canon(&mut mm_a, gallium_key, 80 << 20);
        for (name, addr, len) in [
            ("libxul", libxul_a, 200 << 20),
            ("mesa", mesa_a, 166 << 20),
            ("llvm", llvm_a, 120 << 20),
            ("gallium", gallium_a, 80 << 20),
        ] {
            assert!(
                addr >= CANONICAL_LARGE_START_DIRECT && addr + len <= CANONICAL_LIB_END_DIRECT,
                "{name} landed at {addr:#x}..{:#x} outside [2.5 GiB, 3.5 GiB)",
                addr + len
            );
        }

        // 2. Heavy anonymous allocations (~1.5 GiB) must stay outside [1 GiB, 3.5 GiB), outside
        //    [0, GUARD_BYTES), and outside brk's 256 MiB headroom, spilling bottom-up to >= 4 GiB
        //    so late dlopen of libxul + Mesa lands at the exact same canonical VAs as mm_a.
        let mut mm_b = setup_mm(u64::MAX);
        let mut saw_upper = false;
        let mut saw_lower_above_brk = false;
        let mut saw_below_exe = false;
        let mut saw_spill_4g = false;
        let brk_base = ET_DYN_BASE_DIRECT + (4 << 20);
        let brk_reserve_end = brk_base + (256 << 20);
        for _ in 0..24 {
            let addr = mm_b
                .mmap(
                    0,
                    64 << 20,
                    0,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE,
                    None,
                )
                .unwrap();
            let end = addr + (64 << 20);
            assert!(
                end <= CANONICAL_LIB_START_DIRECT || addr >= CANONICAL_LIB_END_DIRECT,
                "anonymous find_free encroached into canonical window: {addr:#x}..{end:#x}"
            );
            assert!(
                addr >= GUARD_BYTES,
                "anonymous find_free entered low guard: {addr:#x}"
            );
            assert!(
                end <= brk_base || addr >= brk_reserve_end,
                "anonymous find_free encroached into brk headroom: {addr:#x}..{end:#x}"
            );
            if addr >= CANONICAL_LIB_END_DIRECT && end <= MIN_ARENA_SIZE {
                saw_upper = true;
            } else if addr >= brk_reserve_end && end <= CANONICAL_LIB_START_DIRECT {
                saw_lower_above_brk = true;
            } else if end <= ET_DYN_BASE_DIRECT {
                saw_below_exe = true;
            } else if addr >= MIN_ARENA_SIZE {
                saw_spill_4g = true;
            }
        }
        assert!(
            saw_upper && saw_lower_above_brk && saw_below_exe && saw_spill_4g,
            "expected all non-canonical zones used (upper={saw_upper} lower={saw_lower_above_brk} below_exe={saw_below_exe} spill={saw_spill_4g})"
        );
        // brk still expands cleanly into its preserved 256 MiB headroom.
        assert_eq!(
            mm_b.brk(brk_base + (16 << 20), false),
            brk_base + (16 << 20)
        );
        // Late dlopen in mm_b (with different small-lib order and 1.5 GiB anon mapped) places
        // libxul and Mesa at bit-identical VAs to mm_a!
        assert_eq!(map_canon(&mut mm_b, libxul_key, 200 << 20), libxul_a);
        assert_eq!(map_canon(&mut mm_b, mesa_key, 166 << 20), mesa_a);

        // 3. Coprime stride avoids short cycles when natural step divides `slots`
        //    (342 MiB in 1 GiB band -> step=171, slots=342, gcd=171), and deterministic
        //    wrap-around gap scan finds a narrow straddling hole missed by coarse stride.
        let mut mm_c = setup_mm(8 << 20);
        let a1 = map_canon(&mut mm_c, 5, 342 << 20);
        let a2 = map_canon(&mut mm_c, 5, 342 << 20);
        assert_ne!(a1, a2);
        assert!(a1 >= CANONICAL_LARGE_START_DIRECT && a2 >= CANONICAL_LARGE_START_DIRECT);

        // Pack the Large band leaving one 180 MiB hole [2.5 GiB + 280 MiB, 2.5 GiB + 460 MiB)
        // that straddles pivot = 2.5 GiB + 320 MiB (slot 160) for a 170 MiB library.
        let mut mm_gap = setup_mm(8 << 20);
        let block = |mm: &mut Mm, start: u64, len: u64| {
            mm.mmap(
                start,
                len,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
        };
        let hole_start = CANONICAL_LARGE_START_DIRECT + (280 << 20);
        let hole_end = CANONICAL_LARGE_START_DIRECT + (460 << 20);
        block(&mut mm_gap, CANONICAL_LARGE_START_DIRECT, 280 << 20);
        block(&mut mm_gap, hole_end, CANONICAL_LIB_END_DIRECT - hole_end);
        let got = mm_gap
            .find_canonical_free(160, 170 << 20)
            .expect("wrap-around gap scan finds narrow straddling hole");
        assert!(
            got >= hole_start && got + (170 << 20) <= hole_end,
            "got {got:#x} outside hole {hole_start:#x}..{hole_end:#x}"
        );

        // 4. Oversized > 1 GiB library falls back to full [1 GiB, 3.5 GiB) window cleanly.
        let mm_huge = setup_mm(8 << 20);
        let huge = mm_huge
            .find_canonical_free(0x5555, 1200 << 20)
            .expect("> 1 GiB library fits full canonical window");
        assert!(
            huge >= CANONICAL_LIB_START_DIRECT && huge + (1200 << 20) <= CANONICAL_LIB_END_DIRECT
        );

        // 5. `search_below` and `find_free_above` both respect `STACK_GUARD_GAP` below a
        //    `MAP_GROWSDOWN` VMA sitting right at a zone boundary (`CANONICAL_LIB_START_DIRECT`).
        let mut mm_gd = setup_mm(8 << 20);
        mm_gd
            .mmap(
                CANONICAL_LIB_START_DIRECT,
                PAGE_SIZE,
                prot::READ | prot::WRITE,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED | flags::MAP_GROWSDOWN,
                None,
            )
            .unwrap();
        // Fill upper zone [3.5 GiB, mmap_top) so find_free descends into Zone 2 (< 1 GiB).
        let upper_len = mm_gd.mmap_top_for_test() - CANONICAL_LIB_END_DIRECT;
        block(&mut mm_gd, CANONICAL_LIB_END_DIRECT, upper_len);
        let below_gd = mm_gd.find_free(PAGE_SIZE).unwrap();
        assert!(
            below_gd + PAGE_SIZE <= CANONICAL_LIB_START_DIRECT - (256 * PAGE_SIZE),
            "find_free violated STACK_GUARD_GAP below growsdown VMA at 1 GiB: {below_gd:#x}"
        );
    }

    struct EnomemInjectGuard;

    impl EnomemInjectGuard {
        fn new(count: usize) -> Self {
            INJECT_ENOMEM_COUNT.with(|c| c.set(count));
            Self
        }
    }

    impl Drop for EnomemInjectGuard {
        fn drop(&mut self) {
            INJECT_ENOMEM_COUNT.with(|c| c.set(0));
        }
    }

    #[test]
    fn enomem_vma_pressure_relief_eviction_and_clean_demotion() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        use crate::mm::CodeGroups;
        use crate::task::TaskSync;
        use crate::uaccess::UserSlice;
        use appine_engine::Cpu;

        let groups: CodeGroups = crate::cell::RefCell::new(Vec::new());
        let owners = new_owners();
        let rw = prot::READ | prot::WRITE;
        let now = monotonic_ms();

        let make_owner = |last_active_ms: u64, with_mirror: bool| {
            let rc = Mm::new().into_shared();
            {
                let mut mm = rc.borrow_mut();
                mm.enable_direct_arena_layout();
                mm.set_arena_activity_for_test(WARMUP_ACTIVITY_EXITS, last_active_ms, 1);
                let cs = mm
                    .code_space_with_arenas(&groups, None, Some(&owners))
                    .expect("Tier 2 CodeSpace");
                assert!(cs.space.uses_arena());
                assert_ne!(mm.direct_arena_base(), 0);
                if with_mirror {
                    let va = mm
                        .mmap(
                            0x2000_0000,
                            PAGE_SIZE,
                            rw,
                            flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                            None,
                        )
                        .unwrap();
                    mm.write(UserSlice::new(va, 8), &[0x5a; 8]).unwrap();
                    assert_eq!(
                        mm.ensure_arena_mirrored(va, rw),
                        ArenaMirrorOutcome::Mirrored
                    );
                    assert!(mm.arena_host_vma_count() > 0);
                } else {
                    assert_eq!(mm.arena_host_vma_count(), 0);
                }
            }
            rc
        };

        // Peers with distinct states:
        // - active: in_guest=true, oldest timestamp, holds mirrored VMA (must NEVER be evicted)
        // - empty_sleeper: sleeping, oldest timestamp, 0 host VMAs (must be skipped)
        // - cold_sleeper / warm_sleeper / hot_sleeper: sleeping, hold mirrored VMAs (LRU order)
        let active_rc = make_owner(now.saturating_sub(60_000), true);
        let cpu_active = unsafe { Cpu::new(active_rc.borrow().mmu()) };
        let sync_active = Arc::new(TaskSync {
            in_guest: AtomicBool::new(true),
            kicker: cpu_active.kicker(),
            entry: Default::default(),
            native_host_ids: AtomicU64::new(0),
        });
        active_rc.borrow_mut().add_user(sync_active.clone());

        let empty_sleeper = make_owner(now.saturating_sub(50_000), false);
        let cold_sleeper = make_owner(now.saturating_sub(40_000), true);
        let warm_sleeper = make_owner(now.saturating_sub(20_000), true);
        let hot_sleeper = make_owner(now.saturating_sub(5_000), true);

        let req_rc = make_owner(now, true);

        // 1. Self-retained slab flush resolves ENOMEM BEFORE evicting any peer owner.
        {
            let mut req = req_rc.borrow_mut();
            let slab_va = req
                .mmap(
                    0x2200_0000,
                    64 << 10,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            req.write(UserSlice::new(slab_va, 16), &[0x11; 16]).unwrap();
            assert_eq!(
                req.ensure_arena_mirrored(slab_va, rw),
                ArenaMirrorOutcome::Mirrored
            );
            req.munmap(slab_va, 64 << 10).unwrap();
            assert_eq!(req.arena_retained_count_for_test(), 1);

            let _inj = EnomemInjectGuard::new(1);
            let other_va = req
                .mmap(
                    0x2300_0000,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            req.write(UserSlice::new(other_va, 8), &[0x22; 8]).unwrap();
            assert_eq!(
                req.ensure_arena_mirrored(other_va, rw),
                ArenaMirrorOutcome::Mirrored
            );
            assert_eq!(
                req.arena_retained_count_for_test(),
                0,
                "self retained slabs must be flushed first on ENOMEM"
            );
        }
        assert_ne!(
            cold_sleeper.borrow().direct_arena_base(),
            0,
            "cold sleeper must not be evicted when self retained flush relieved ENOMEM"
        );

        // 2. ENOMEM on demand mirror_fd inside ensure_arena_mirrored evicts cold_sleeper
        //    (reversibly), skipping active and empty_sleeper, and keeps requester on Tier 2.
        let demand_va = 0x2400_0000;
        {
            let mut req = req_rc.borrow_mut();
            req.mmap(
                demand_va,
                2 << 20,
                rw,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .unwrap();
            // Fault read-only first so the page is mirrored RO; then demand-upgrade to RW under
            // injected ENOMEM to exercise ensure_arena_mirrored's mirror_fd relief path.
            assert!(req.try_fault_in(demand_va, prot::READ).unwrap());
            assert!(!req.arena_is_mirrored_with_prot_for_test(demand_va, PAGE_SIZE, rw));
            let _inj = EnomemInjectGuard::new(1);
            assert_eq!(
                req.ensure_arena_mirrored(demand_va, rw),
                ArenaMirrorOutcome::Mirrored
            );
            assert_ne!(req.direct_arena_base(), 0);
            assert!(req.arena_is_mirrored_with_prot_for_test(demand_va, PAGE_SIZE, rw));
        }
        assert_eq!(cold_sleeper.borrow().direct_arena_base(), 0);
        assert!(cold_sleeper.borrow().is_direct_arena_eligible());
        assert_ne!(active_rc.borrow().direct_arena_base(), 0);
        assert_ne!(empty_sleeper.borrow().direct_arena_base(), 0);
        assert_ne!(warm_sleeper.borrow().direct_arena_base(), 0);
        assert_ne!(hot_sleeper.borrow().direct_arena_base(), 0);

        // 3. ENOMEM on mprotect (arena_protect) evicts warm_sleeper and completes protection
        //    without demoting requester.
        {
            let mut req = req_rc.borrow_mut();
            let _inj = EnomemInjectGuard::new(1);
            req.mprotect(demand_va, PAGE_SIZE, prot::READ).unwrap();
            assert_ne!(req.direct_arena_base(), 0);
            assert!(req.arena_is_mirrored_with_prot_for_test(demand_va, PAGE_SIZE, prot::READ));
            assert!(!req.arena_is_mirrored_with_prot_for_test(demand_va, PAGE_SIZE, rw));
        }
        assert_eq!(warm_sleeper.borrow().direct_arena_base(), 0);
        assert!(warm_sleeper.borrow().is_direct_arena_eligible());
        assert_ne!(hot_sleeper.borrow().direct_arena_base(), 0);

        // 4. ENOMEM on munmap (arena_unmirror) evicts hot_sleeper and completes unmirror without
        //    demoting requester.
        {
            let mut req = req_rc.borrow_mut();
            let _inj = EnomemInjectGuard::new(1);
            req.munmap(demand_va, PAGE_SIZE).unwrap();
            assert_ne!(req.direct_arena_base(), 0);
            assert!(!req.arena_is_mirrored_for_test(demand_va, PAGE_SIZE));
        }
        assert_eq!(hot_sleeper.borrow().direct_arena_base(), 0);
        assert!(hot_sleeper.borrow().is_direct_arena_eligible());
        assert_ne!(active_rc.borrow().direct_arena_base(), 0);
        assert_ne!(empty_sleeper.borrow().direct_arena_base(), 0);

        // 5. Persistent ENOMEM with no remaining sleeping peers holding host VMAs cleanly demotes
        //    only requester to Tier 1, preserving guest memory coherence and sparing active +
        //    empty_sleeper.
        let sentinel = 0xdead_beef_cafe_1234_u64.to_le_bytes();
        {
            let mut req = req_rc.borrow_mut();
            req.write(UserSlice::new(0x2000_0000, sentinel.len()), &sentinel)
                .unwrap();
            let unmirrored_va = 0x2600_0000;
            req.mmap(
                unmirrored_va,
                2 << 20,
                rw,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .unwrap();
            let sp_gen_before = req.generations().space.load(Ordering::SeqCst);

            // Mirror real `task::handle` flow: `try_fault_in` populates the soft-MMU PTE (its
            // best-effort arena mirror hits persistent ENOMEM and leaves the page unmirrored),
            // and `ensure_arena_mirrored` then demotes requester cleanly to Tier 1.
            let _inj = EnomemInjectGuard::new(100);
            assert!(req.try_fault_in(unmirrored_va, rw).unwrap());
            assert_eq!(
                req.ensure_arena_mirrored(unmirrored_va, rw),
                ArenaMirrorOutcome::NotArena
            );
            assert_eq!(req.direct_arena_base(), 0);
            assert!(!req.is_direct_arena_eligible());
            assert!(req.needs_sync());
            assert_eq!(
                req.generations().space.load(Ordering::SeqCst),
                sp_gen_before + 1
            );
            let mut buf = [0u8; 8];
            req.read(UserSlice::new(0x2000_0000, buf.len()), &mut buf)
                .unwrap();
            assert_eq!(buf, sentinel);
        }
        assert_ne!(active_rc.borrow().direct_arena_base(), 0);
        assert_ne!(empty_sleeper.borrow().direct_arena_base(), 0);

        // 6. Persistent ENOMEM during eager mmap (insert_vma) demotes cleanly while keeping the
        //    guest mapping intact on soft-MMU.
        let eager_rc = make_owner(now, false);
        {
            let mut mm = eager_rc.borrow_mut();
            let _inj = EnomemInjectGuard::new(100);
            let va = mm
                .mmap(
                    0x2800_0000,
                    PAGE_SIZE,
                    prot::READ,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert_eq!(mm.direct_arena_base(), 0);
            assert!(!mm.is_direct_arena_eligible());
            let mut zero = [0xffu8; 8];
            mm.read(UserSlice::new(va, zero.len()), &mut zero).unwrap();
            assert_eq!(zero, [0u8; 8]);
        }

        // 7. Persistent ENOMEM during try_promote_direct_arena (arena_mirror_all_vmas) first
        //    evicts sleeping peers with host VMAs (parent_rc), then fails cleanly and demotes
        //    child without leaking a buddy lease.
        let parent_rc = make_owner(now, true);
        let child_rc = parent_rc.borrow_mut().fork().unwrap();
        let ro_file = appine_hal::memfd(c"promo-enomem-file").unwrap();
        assert_eq!(
            appine_hal::pwrite(ro_file.as_raw_fd(), &vec![0x33u8; PAGE_SIZE as usize], 0).unwrap(),
            PAGE_SIZE as usize
        );
        {
            let mut child = child_rc.borrow_mut();
            child.set_arena_activity_for_test(FORK_PROMOTE_EXITS, now, 1);
            let t1_cs = child
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("fork child starts on Tier 1");
            assert!(!t1_cs.space.uses_arena());
            // Map a mirrorable RO file VMA (eagerly filled by mmap) so `arena_mirror_all_vmas`
            // issues `mirror_fd_checked` during promotion.
            child
                .mmap(
                    0x2c00_0000,
                    PAGE_SIZE,
                    prot::READ,
                    flags::MAP_PRIVATE | flags::MAP_FIXED,
                    Some((ro_file.as_raw_fd(), 0, false)),
                )
                .unwrap();

            let _inj = EnomemInjectGuard::new(100);
            assert!(
                !child.try_promote_direct_arena(&owners, None, now),
                "promotion hitting persistent ENOMEM in arena_mirror_all_vmas must fail cleanly"
            );
            assert_eq!(child.direct_arena_base(), 0);
            assert!(!child.is_direct_arena_eligible());
            assert!(!child.is_arena_promotable());
        }
        assert_eq!(
            parent_rc.borrow().direct_arena_base(),
            0,
            "sleeping parent with mirrored VMAs should have been reversibly evicted under ENOMEM"
        );
        assert!(parent_rc.borrow().is_direct_arena_eligible());
        drop(child_rc);
        drop(parent_rc);
        drop(ro_file);

        // 8. Persistent ENOMEM during elastic growth (4 GiB -> 8 GiB): old lease drops first,
        //    re-mirror fails cleanly and demotes to Tier 1 while preserving < 4 GiB and >= 4 GiB
        //    guest data.
        let grow_rc = make_owner(now, true);
        {
            let mut mm = grow_rc.borrow_mut();
            mm.write(UserSlice::new(0x2000_0000, sentinel.len()), &sentinel)
                .unwrap();
            let _inj = EnomemInjectGuard::new(100);
            let high_va = mm
                .mmap(
                    MIN_ARENA_SIZE,
                    PAGE_SIZE,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            mm.write(UserSlice::new(high_va, 8), &[0x77; 8]).unwrap();
            assert_eq!(mm.direct_arena_base(), 0);
            assert!(!mm.is_direct_arena_eligible());
            let mut lo_buf = [0u8; 8];
            let mut hi_buf = [0u8; 8];
            mm.read(UserSlice::new(0x2000_0000, lo_buf.len()), &mut lo_buf)
                .unwrap();
            mm.read(UserSlice::new(high_va, hi_buf.len()), &mut hi_buf)
                .unwrap();
            assert_eq!(lo_buf, sentinel);
            assert_eq!(hi_buf, [0x77; 8]);
        }

        // Cleanup active_rc user before dropping cpu_active.
        active_rc.borrow_mut().remove_user(&sync_active);
        drop(cpu_active);
        drop(grow_rc);
        drop(eager_rc);
        drop(req_rc);
        drop(hot_sleeper);
        drop(warm_sleeper);
        drop(cold_sleeper);
        drop(empty_sleeper);
        drop(active_rc);
        trim_idle_superblocks();
    }

    /// Builds a minimal static `ET_DYN` AArch64 ELF (single RX `PT_LOAD` containing `ret`) for
    /// loader + Direct Arena vDSO tests.
    fn minimal_dyn_elf() -> Vec<u8> {
        let mut elf = vec![0u8; 4096];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // 64-bit
        elf[5] = 1; // little-endian
        elf[6] = 1;
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&0x100u64.to_le_bytes()); // e_entry
        elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let ph = &mut elf[64..120];
        ph[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        ph[4..8].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        ph[32..40].copy_from_slice(&4096u64.to_le_bytes()); // p_filesz
        ph[40..48].copy_from_slice(&4096u64.to_le_bytes()); // p_memsz
        ph[48..56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
        elf[0x100..0x104].copy_from_slice(&0xd65f_03c0u32.to_le_bytes()); // ret
        elf
    }

    #[test]
    fn direct_arena_loader_uses_high_va_native_vdso_and_shares_code_group() {
        use crate::loader::{self, Args, Executable};
        use crate::mm::CodeGroups;
        use crate::uaccess::UserSlice;

        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }

        let exe = Executable::from_bytes(minimal_dyn_elf());
        let argv = [b"vdso-t2".to_vec()];
        let args = Args {
            argv: &argv,
            envp: &[],
            execfn: b"/vdso-t2",
            ids: [0; 4],
            secure: false,
            stack_limit: 8 * 1024 * 1024,
            arg_limit: 2 * 1024 * 1024,
        };

        // Tier 1 load: uses host vDSO (`vdso_svc == !vdso::host()`).
        let mut mm_t1 = Mm::new();
        loader::load_with_arena(&mut mm_t1, &exe, &args, false, &mut |_| {
            Err(crate::errno::Errno::ENOENT)
        })
        .unwrap();
        assert_eq!(mm_t1.vdso_svc, !crate::vdso::host());

        // Tier 2 load: when `vdso::host()` is available, maps native host `[vvar]` + `[vdso]` at a
        // fixed high VA (`VDSO_TOP_DIRECT`, above `max_arena_size()`) so `STUB_ARENA_TLB` resolves
        // `[vvar]` loads with 0 host SIGSEGVs and 0 `exits_svc` without triggering sparse-high-VA.
        let load_t2 = || {
            let mut mm = Mm::new();
            loader::load_with_arena(&mut mm, &exe, &args, true, &mut |_| {
                Err(crate::errno::Errno::ENOENT)
            })
            .unwrap();
            assert!(mm.is_direct_arena_eligible());
            assert!(!mm.is_arena_sparse_high_va());
            assert_eq!(mm.vdso_svc, !crate::vdso::host());
            let expected_img = if crate::vdso::host() {
                assert!(mm.vdso >= max_arena_size());
                assert!(mm.vdso < (1u64 << 47));
                crate::vdso::image()
            } else {
                crate::vdso::svc_image()
            };
            let mut got = vec![0u8; expected_img.len()];
            mm.read(UserSlice::new(mm.vdso, expected_img.len()), &mut got)
                .unwrap();
            assert_eq!(got, expected_img);
            if let Some(v) = crate::vdso::vvar() {
                assert!(mm.is_mapped(mm.vdso - v.len));
            }
            mm
        };

        let mut mm1 = load_t2();
        let mm2 = load_t2();
        assert_eq!(mm1.vdso, mm2.vdso);

        // Fork preserves `vdso_svc` and high-VA `[vdso]` address.
        let child = mm1.fork().unwrap();
        assert_eq!(child.borrow().vdso_svc, mm1.vdso_svc);
        assert_eq!(child.borrow().vdso, mm1.vdso);
        drop(child);

        // Both Tier 2 address spaces share one `CodeGroup` including their high-VA `[vdso]`.
        let groups = CodeGroups::default();
        let owners = Rc::new(crate::cell::RefCell::new(ArenaOwners::default()));
        let mm1_rc = mm1.into_shared();
        let mm2_rc = mm2.into_shared();
        mm1_rc.borrow_mut().exe = Some(1001);
        mm2_rc.borrow_mut().exe = Some(1001);
        let cs1 = mm1_rc
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .unwrap();
        let cs2 = mm2_rc
            .borrow_mut()
            .code_space_with_arenas(&groups, None, Some(&owners))
            .unwrap();
        assert!(Arc::ptr_eq(&cs1.space, &cs2.space));
        drop(cs1);
        drop(cs2);
        drop(mm1_rc);
        drop(mm2_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn prot_none_reservations_skip_growth_within_cap_and_stay_hybrid_past_cap() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = Rc::new(crate::cell::RefCell::new(ArenaOwners::default()));
        let (mm_rc, _groups) = new_arena_mm_sized(&owners, MIN_ARENA_SIZE);
        let gens = mm_rc.borrow().generations();
        let arena_gen0 = gens.arena.load(Ordering::SeqCst);

        // 1. A `PROT_NONE` reservation fitting within `max_arena_size() - GUARD_BYTES` (e.g. a
        //    PartitionAlloc 16 GiB pool below the cap) does NOT trigger premature arena growth and
        //    still allows `fork()` to inherit `arena_promotable = true`.
        let r16 = mm_rc
            .borrow_mut()
            .mmap(
                8u64 << 30,
                16u64 << 30,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE | flags::MAP_FIXED,
                None,
            )
            .unwrap();
        assert_eq!(r16, 8u64 << 30);
        let child = {
            let mut mm = mm_rc.borrow_mut();
            assert!(mm.is_direct_arena_eligible());
            assert!(!mm.is_arena_sparse_high_va());
            assert_eq!(mm.direct_arena_size(), MIN_ARENA_SIZE);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0);
            mm.fork().unwrap()
        };
        assert!(child.borrow().is_fork_promotion_pending());
        drop(child);

        // 2. Committing a sub-range at 8 GiB via `mprotect(RW)` elastically grows 4 GiB -> 16 GiB
        //    and mirrors it coherently.
        {
            let mut mm = mm_rc.borrow_mut();
            mm.mprotect(r16, PAGE_SIZE, prot::READ | prot::WRITE)
                .unwrap();
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 1);
            assert!(mm.fault_in(r16, prot::WRITE));
            assert_eq!(
                mm.ensure_arena_mirrored(r16, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            let base = mm.direct_arena_base();
            unsafe { ((base + r16) as *mut u64).write_volatile(0x8888_1616_aaaa_bbbb) };
            let mut got = [0u8; 8];
            mm.read(UserSlice::new(r16, 8), &mut got).unwrap();
            assert_eq!(u64::from_le_bytes(got), 0x8888_1616_aaaa_bbbb);
        }

        // 3. A `PROT_NONE` reservation exceeding `max_arena_size() - GUARD_BYTES` (e.g. V8's 1 TiB
        //    sandbox) locks into Hybrid Tier 2 (`arena_sparse_high_va = true`) without demoting or
        //    growing Window 0 further, and forked children inherit `arena_sparse_high_va` +
        //    `arena_promotable` so they promote into a compact 4 GiB Window 0.
        let r1t = mm_rc
            .borrow_mut()
            .mmap(
                1u64 << 40,
                1u64 << 40,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE | flags::MAP_FIXED,
                None,
            )
            .unwrap();
        assert_eq!(r1t, 1u64 << 40);
        let child = {
            let mut mm = mm_rc.borrow_mut();
            assert!(mm.is_direct_arena_eligible());
            assert!(mm.is_arena_sparse_high_va());
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            assert_eq!(gens.arena.load(Ordering::SeqCst), arena_gen0 + 1);
            mm.mprotect(r1t, PAGE_SIZE, prot::READ | prot::WRITE)
                .unwrap();
            assert!(mm.fault_in(r1t, prot::WRITE));
            mm.write_kernel(r1t, &0x1111_2222_3333_4444u64.to_le_bytes())
                .unwrap();
            let mut got = [0u8; 8];
            mm.read(UserSlice::new(r1t, 8), &mut got).unwrap();
            assert_eq!(u64::from_le_bytes(got), 0x1111_2222_3333_4444);
            // Low Window 0 data remains intact and mirrored.
            mm.read(UserSlice::new(r16, 8), &mut got).unwrap();
            assert_eq!(u64::from_le_bytes(got), 0x8888_1616_aaaa_bbbb);
            // Forked child inherits sparse-high-VA and remains promotable (4 GiB Window 0).
            mm.fork().unwrap()
        };
        assert!(child.borrow().is_arena_sparse_high_va());
        assert!(child.borrow().is_fork_promotion_pending());
        drop(child);
        drop(mm_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn high_va_vdso_stays_native_across_eviction_demotion_and_timens_override() {
        use crate::loader::{self, Args, Executable};
        use crate::uaccess::UserSlice;

        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let exe = Executable::from_bytes(minimal_dyn_elf());
        let argv = [b"vdso-hybrid".to_vec()];
        let args = Args {
            argv: &argv,
            envp: &[],
            execfn: b"/vdso-hybrid",
            ids: [0; 4],
            secure: false,
            stack_limit: 8 * 1024 * 1024,
            arg_limit: 2 * 1024 * 1024,
        };
        let load_t2 = || {
            let mut mm = Mm::new();
            loader::load_with_arena(&mut mm, &exe, &args, true, &mut |_| {
                Err(crate::errno::Errno::ENOENT)
            })
            .unwrap();
            assert_eq!(mm.vdso_svc, !crate::vdso::host());
            mm
        };

        // 1. Eviction and explicit demotion preserve the native host `[vdso]` without patching.
        let mut mm = load_t2();
        mm.evict_direct_arena();
        assert_eq!(mm.vdso_svc, !crate::vdso::host());
        mm.demote_direct_arena();
        assert_eq!(mm.vdso_svc, !crate::vdso::host());
        let expected = if crate::vdso::host() {
            crate::vdso::image()
        } else {
            crate::vdso::svc_image()
        };
        let mut got = vec![0u8; expected.len()];
        mm.read(UserSlice::new(mm.vdso, expected.len()), &mut got)
            .unwrap();
        assert_eq!(got, expected);

        // 2. Time namespace (`vdso_syscalls`) switches `[vdso]` to the `svc` image and keeps it
        //    across `Mm::fork` and demotion.
        let mut mm_ns = load_t2();
        mm_ns.vdso_syscalls().unwrap();
        assert!(mm_ns.vdso_svc);
        let child_ns = mm_ns.fork().unwrap();
        mm_ns.demote_direct_arena();
        assert!(mm_ns.vdso_svc);
        child_ns.borrow_mut().demote_direct_arena();
        assert!(child_ns.borrow().vdso_svc);
        trim_idle_superblocks();
    }

    #[test]
    fn hybrid_tier2_sparse_high_va_machine_end_to_end() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        // Real AArch64 guest on `Machine` (`Tier::DirectArena`):
        // 1. Maps a low 4 KiB RW page at 0x2000_0000 and writes a sentinel (Window 0).
        // 2. Maps a 1 TiB `PROT_NONE` reservation at 0x100_0000_0000 (1 TiB, V8 sandbox shape),
        //    which switches the process into Hybrid Tier 2 (`arena_sparse_high_va = true`) with a
        //    compact 4 GiB Window 0 instead of demoting.
        // 3. Commits 2 RW pages at 0x100_0000_0000 via `mprotect(RW)` and writes sentinels via
        //    `STUB_ARENA_TLB`.
        // 4. Forks (`clone(SIGCHLD)`), child loops 300 `close(-1)` to cross `FORK_PROMOTE_EXITS`
        //    and promote lazily into Hybrid Tier 2 (`fork_promotions_for_test()` increments!),
        //    verifies both low and 1 TiB sentinels, performs a CoW write at 1 TiB + 0x1000, and
        //    exits 0.
        // 5. Parent `wait4`s child and verifies both low and 1 TiB pages remain intact.
        let movz = |d: u32, imm16: u32, shift: u32| 0xd280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movk = |d: u32, imm16: u32, shift: u32| 0xf280_0000 | (shift << 21) | (imm16 << 5) | d;
        let movn = |d: u32, imm16: u32, shift: u32| 0x9280_0000 | (shift << 21) | (imm16 << 5) | d;
        let add_imm = |d: u32, n: u32, imm12: u32| 0x9100_0000 | (imm12 << 10) | (n << 5) | d;
        let sub_imm = |d: u32, n: u32, imm12: u32| 0xd100_0000 | (imm12 << 10) | (n << 5) | d;
        let ldr = |t: u32, n: u32, off8: u32| 0xf940_0000 | (off8 << 10) | (n << 5) | t;
        let str_ = |t: u32, n: u32, off8: u32| 0xf900_0000 | (off8 << 10) | (n << 5) | t;
        let cmp_reg = |n: u32, m: u32| 0xeb00_001f | (m << 16) | (n << 5);
        let cbz = |t: u32, rel: i32| 0xb400_0000 | (((rel as u32) & 0x7ffff) << 5) | t;
        let cbnz = |t: u32, rel: i32| 0xb500_0000 | (((rel as u32) & 0x7ffff) << 5) | t;
        let b_eq = |rel: i32| 0x5400_0000 | (((rel as u32) & 0x7ffff) << 5);
        const SVC: u32 = 0xd400_0001;

        let mut w: Vec<u32> = vec![
            // x19 = 0x2000_0000 (low page), x20 = 0x100_0000_0000 (1 TiB), x26 = 0x100_0000_1000
            movz(19, 0x2000, 1),
            movz(20, 0x0100, 2),
            movz(26, 0x0100, 2),
            movk(26, 0x1000, 0),
            // mmap(0x2000_0000, 0x2000, RW, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS, -1, 0)
            add_imm(0, 19, 0),
            movz(1, 0x2000, 0),
            movz(2, 3, 0),
            movz(3, 0x32, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // x21 = 0x1122_3344_5566_7788 (low sentinel)
            movz(21, 0x7788, 0),
            movk(21, 0x5566, 1),
            movk(21, 0x3344, 2),
            movk(21, 0x1122, 3),
            str_(21, 19, 0),
            // mmap(1 TiB, 1 TiB, PROT_NONE, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS|MAP_NORESERVE, -1, 0)
            // MAP_NORESERVE = 0x4000 -> flags = 0x4032
            add_imm(0, 20, 0),
            add_imm(1, 20, 0),
            movz(2, 0, 0),
            movz(3, 0x4032, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // mprotect(1 TiB, 0x2000, RW) (syscall 226)
            add_imm(0, 20, 0),
            movz(1, 0x2000, 0),
            movz(2, 3, 0),
            movz(8, 226, 0),
            SVC,
            // x27 = 0xdead_beef_cafe_babe (high sentinel)
            movz(27, 0xbabe, 0),
            movk(27, 0xcafe, 1),
            movk(27, 0xbeef, 2),
            movk(27, 0xdead, 3),
            str_(27, 20, 0),
            str_(27, 26, 0),
            // Verify immediate readback of both low and 1 TiB pages.
            ldr(10, 19, 0),
            cmp_reg(10, 21),
            b_eq(4),
            movz(0, 1, 0),
            movz(8, 94, 0),
            SVC,
            ldr(11, 20, 0),
            cmp_reg(11, 27),
            b_eq(4),
            movz(0, 2, 0),
            movz(8, 94, 0),
            SVC,
            // clone(SIGCHLD=17, 0, 0, 0, 0) (syscall 220)
            movz(0, 17, 0),
            movz(1, 0, 0),
            movz(2, 0, 0),
            movz(3, 0, 0),
            movz(4, 0, 0),
            movz(8, 220, 0),
            SVC,
        ];
        let branch_to_child_idx = w.len();
        w.push(0); // patched: cbz x0, child

        // --- Parent path ---
        w.push(add_imm(22, 0, 0)); // child pid
        w.push(movz(23, 0x2000, 1));
        w.push(movk(23, 0x1000, 0)); // status slot at 0x2000_1000
        w.push(add_imm(0, 22, 0));
        w.push(add_imm(1, 23, 0));
        w.push(movz(2, 0, 0));
        w.push(movz(3, 0, 0));
        w.push(movz(8, 260, 0)); // wait4
        w.push(SVC);
        w.push(ldr(10, 23, 0));
        w.push(cbz(10, 4));
        w.push(movz(0, 10, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // Verify parent low and 1 TiB + 0x1000 pages are untouched by child CoW write.
        w.push(ldr(12, 19, 0));
        w.push(cmp_reg(12, 21));
        w.push(b_eq(4));
        w.push(movz(0, 11, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(ldr(13, 26, 0));
        w.push(cmp_reg(13, 27));
        w.push(b_eq(4));
        w.push(movz(0, 12, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        // --- Child path ---
        let child_idx = w.len();
        w[branch_to_child_idx] = cbz(0, (child_idx - branch_to_child_idx) as i32);
        // Cross FORK_PROMOTE_EXITS (256) so child promotes lazily into Hybrid Tier 2!
        w.push(movz(24, 300, 0));
        let loop_idx = w.len();
        w.push(movn(0, 0, 0));
        w.push(movz(8, 57, 0)); // close(-1)
        w.push(SVC);
        w.push(sub_imm(24, 24, 1));
        w.push(cbnz(24, -((w.len() - loop_idx) as i32)));
        // Verify inherited low + 1 TiB sentinels after Tier 2 promotion.
        w.push(ldr(10, 19, 0));
        w.push(cmp_reg(10, 21));
        w.push(b_eq(4));
        w.push(movz(0, 20, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(ldr(11, 20, 0));
        w.push(cmp_reg(11, 27));
        w.push(b_eq(4));
        w.push(movz(0, 21, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // CoW write at 1 TiB + 0x1000 and verify readback.
        w.push(movz(25, 0x4242, 0));
        w.push(str_(25, 26, 0));
        w.push(ldr(12, 26, 0));
        w.push(cmp_reg(12, 25));
        w.push(b_eq(4));
        w.push(movz(0, 22, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);
        let dir = std::env::temp_dir().join(format!("appine-da-hybrid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::create(&dir).unwrap());
        crate::write_file(&dir, "/prog", &elf, 0o755, true, 0, 0).unwrap();

        let promos_before = fork_promotions_for_test();
        let machine = crate::Machine::start(&crate::MachineOptions {
            tier: crate::Tier::DirectArena,
            rootfs: Some(dir.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        let st = machine.wait(pid);
        drop(machine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st, crate::ExitStatus::Exited(0), "guest failed: {st:?}");
        assert!(
            fork_promotions_for_test() > promos_before,
            "sparse-high-VA forked child must still promote to Hybrid Tier 2"
        );
    }

    #[test]
    fn compact_layout_hint_fits_shields_canonical_so_window() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut mm = Mm::new();
        mm.enable_direct_arena_layout();
        mm.set_layout(8 * 1024 * 1024);

        // Advisory non-fixed 256 MiB hint inside `[1 GiB, 3.5 GiB)` (matching V8's `CodeRange`
        // placement near the main PIE) must be steered outside `[1 GiB, 3.5 GiB)`.
        let hint = 0xd000_0000u64;
        let len = 256u64 << 20;
        let mapped = mm
            .mmap(
                hint,
                len,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
        assert!(
            mapped + len <= CANONICAL_LIB_START_DIRECT || mapped >= CANONICAL_LIB_END_DIRECT,
            "advisory hint leaked into compact canonical window: {mapped:#x}..{:#x}",
            mapped + len
        );
        mm.munmap(mapped, len).unwrap();

        // Small (< 2 MiB) advisory hints inside `[1 GiB, 3.5 GiB)` (such as LTP's
        // `remap_file_pages02` 4 KiB hint at `0x4800_0000`) are honored directly when free, while
        // large (`>= 2 MiB`) advisory hints remain shielded.
        let small_hint = 0x4800_0000u64;
        let small_mapped = mm
            .mmap(
                small_hint,
                PAGE_SIZE,
                prot::READ | prot::WRITE,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS,
                None,
            )
            .unwrap();
        assert_eq!(small_mapped, small_hint);
        mm.munmap(small_mapped, PAGE_SIZE).unwrap();

        // After demotion to Tier 1 (`compact_layout` still true), advisory hints must remain
        // shielded from `[1 GiB, 3.5 GiB)` while `MAP_FIXED_NOREPLACE` continues to honor exact
        // dynamic-linker segment overlays inside the window.
        mm.demote_direct_arena();
        let mapped2 = mm
            .mmap(
                hint,
                len,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
        assert!(
            mapped2 + len <= CANONICAL_LIB_START_DIRECT || mapped2 >= CANONICAL_LIB_END_DIRECT,
            "post-demotion advisory hint leaked into canonical window: {mapped2:#x}..{:#x}",
            mapped2 + len
        );
        let fixed = mm
            .mmap(
                CANONICAL_LIB_START_DIRECT,
                PAGE_SIZE,
                prot::READ,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED_NOREPLACE,
                None,
            )
            .unwrap();
        assert_eq!(fixed, CANONICAL_LIB_START_DIRECT);
    }

    #[test]
    fn seg_pool_split_poison_and_chunk_reclaim_unit() {
        let mut sp = SegPool::new_for_test();
        let chunk_base = 0x100_0000_0000u64;
        let mut slots = Vec::new();
        let first = sp.insert_and_alloc(1, chunk_base);
        slots.push(first);
        for _ in 1..SLOTS_PER_SEG_CHUNK {
            slots.push(sp.alloc_existing().expect("slot from first chunk"));
        }
        assert!(sp.alloc_existing().is_none(), "chunk full after 31 slots");
        // Verify exact geometry: pairwise disjoint ±64 KiB guards inside [chunk_base, chunk_base + 4 GiB).
        for (i, &(_, slot_idx, host_base)) in slots.iter().enumerate() {
            assert_eq!(slot_idx as usize, i);
            assert_eq!(
                host_base,
                chunk_base + GUARD_BYTES + (i as u64) * SEG_STRIDE
            );
            assert!(host_base - GUARD_BYTES >= chunk_base);
            assert!(host_base + ARENA_SEG_SIZE + GUARD_BYTES <= chunk_base + MIN_ARENA_SIZE);
            if i > 0 {
                let prev_end = slots[i - 1].2 + ARENA_SEG_SIZE + GUARD_BYTES;
                assert!(
                    prev_end <= host_base - GUARD_BYTES,
                    "adjacent segment guards must not overlap"
                );
            }
        }
        // Releasing 30 of 31 slots keeps the chunk in SegPool; releasing the last returns it to POOL.
        for &(cid, sidx, _) in &slots[..SLOTS_PER_SEG_CHUNK - 1] {
            assert!(sp.release_slot(cid, sidx, false).is_none());
        }
        let &(cid, sidx, _) = slots.last().unwrap();
        assert_eq!(sp.release_slot(cid, sidx, false), Some((1, chunk_base)));
        assert!(sp.chunks.is_empty());

        // Poisoning 1 slot permanently pins the chunk even when all other 30 slots are released.
        let mut slots2 = Vec::new();
        slots2.push(sp.insert_and_alloc(2, chunk_base));
        for _ in 1..SLOTS_PER_SEG_CHUNK {
            slots2.push(sp.alloc_existing().unwrap());
        }
        assert!(sp.release_slot(slots2[0].0, slots2[0].1, true).is_none());
        for &(c2, s2, _) in &slots2[1..] {
            assert!(sp.release_slot(c2, s2, false).is_none());
        }
        assert_eq!(sp.chunks.len(), 1);
    }

    #[test]
    fn sparse_segments_eager_demand_collision_enomem_cow_and_trim() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, _space) = new_arena_mm_sized(&owners, MIN_ARENA_SIZE);
        let mut mm = mm_rc.borrow_mut();

        // 1. Reserve 1 TiB PROT_NONE sandbox: enters arena_sparse_high_va with 0 sparse segments.
        const BASE_SANDBOX: u64 = 0x50_0000_0000; // 320 GiB
        const SANDBOX_LEN: u64 = 1u64 << 40;
        let mapped = mm
            .mmap(
                BASE_SANDBOX,
                SANDBOX_LEN,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE | flags::MAP_FIXED,
                None,
            )
            .expect("1 TiB PROT_NONE sandbox");
        assert_eq!(mapped, BASE_SANDBOX);
        assert!(mm.is_arena_sparse_high_va_for_test());
        assert_eq!(mm.arena_sparse_seg_count_for_test(), 0);
        assert!(mm.direct_arena_seg_table_ptr().is_null());

        // 2. Eager activation: mprotect(RW) on <= 1 MiB (256 KiB) slice immediately activates
        //    sparse segment and mirrors it RW eagerly via `probe_writes` (eliminating first-write
        //    traps while keeping untouched anon merge parity via `finish_write_probe`).
        let eager_addr = BASE_SANDBOX;
        let eager_len = 256 << 10;
        let gen_before = mm.arena_generation_for_test();
        mm.mprotect(eager_addr, eager_len, prot::READ | prot::WRITE)
            .expect("mprotect eager high-VA slice");
        assert_eq!(mm.arena_sparse_seg_count_for_test(), 1);
        assert!(!mm.direct_arena_seg_table_ptr().is_null());
        assert!(
            mm.arena_generation_for_test() > gen_before,
            "first sparse segment must bump arena_generation"
        );
        assert!(
            mm.arena_is_mirrored_with_prot_for_test(
                eager_addr,
                eager_len,
                prot::READ | prot::WRITE
            ),
            "eager <= 1 MiB high-VA slice must be mirrored RW via probe_writes"
        );
        // Subsequent try_fault_in / ensure_arena_mirrored stay idempotent.
        assert!(mm.try_fault_in(eager_addr, prot::WRITE).unwrap());
        assert_eq!(
            mm.ensure_arena_mirrored(eager_addr, prot::WRITE),
            ArenaMirrorOutcome::Mirrored
        );
        assert!(mm.arena_is_mirrored_with_prot_for_test(eager_addr, PAGE_SIZE, prot::WRITE));
        // Write through guest memory and verify direct host segment reflects the write (memfd).
        mm.write(
            UserSlice::new(eager_addr, 8),
            &0x1122_3344_5566_7788u64.to_le_bytes(),
        )
        .unwrap();
        let seg0 = eager_addr >> ARENA_SEG_SHIFT;
        let idx0 = ArenaSegTable::hash_index(seg0);
        let seg_tbl = unsafe { &*mm.direct_arena_seg_table_ptr() };
        assert_eq!(seg_tbl.slots[idx0].tag, seg0);
        let host_val = unsafe {
            (eager_addr.wrapping_add(seg_tbl.slots[idx0].delta) as *const u64).read_volatile()
        };
        assert_eq!(host_val, 0x1122_3344_5566_7788);

        // 3. Demand activation: mprotect(RW) on > 1 MiB (2 MiB) slice in a second 128 MiB segment
        //    does NOT allocate a sparse segment until first real page fault!
        let demand_addr = BASE_SANDBOX + ARENA_SEG_SIZE;
        let demand_len = 2 << 20;
        mm.mprotect(demand_addr, demand_len, prot::READ | prot::WRITE)
            .expect("mprotect 2 MiB demand slice");
        assert_eq!(
            mm.arena_sparse_seg_count_for_test(),
            1,
            "> 1 MiB slice must stay demand-allocated until first fault"
        );
        assert!(mm.try_fault_in(demand_addr, prot::WRITE).unwrap());
        assert_eq!(
            mm.ensure_arena_mirrored(demand_addr, prot::WRITE),
            ArenaMirrorOutcome::Mirrored
        );
        assert_eq!(mm.arena_sparse_seg_count_for_test(), 2);
        assert!(mm.arena_is_mirrored_with_prot_for_test(demand_addr, PAGE_SIZE, prot::WRITE));

        // 4. mprotect(PROT_READ) and CoW fork + child promotion.
        mm.mprotect(demand_addr, PAGE_SIZE, prot::READ).unwrap();
        assert!(!mm.arena_is_mirrored_with_prot_for_test(demand_addr, PAGE_SIZE, prot::WRITE));
        assert!(mm.arena_is_mirrored_with_prot_for_test(demand_addr, PAGE_SIZE, prot::READ));

        let child_rc = mm.fork().expect("fork sparse-high-VA mm");
        drop(mm);
        let groups: crate::mm::CodeGroups = crate::cell::RefCell::new(Vec::new());
        {
            let mut c = child_rc.borrow_mut();
            let cs = c
                .code_space_with_arenas(&groups, None, Some(&owners))
                .expect("child initial Tier 1 space");
            assert!(!cs.space.uses_arena());
            let now = monotonic_ms();
            c.set_arena_activity_for_test(FORK_PROMOTE_EXITS, now, 1);
            assert!(c.try_promote_direct_arena(&owners, None, now));
            // Promoted child inherits RO borrowed memfd mirror in sparse segment at eager_addr!
            assert!(c.translate(eager_addr, prot::READ).is_some());
            assert_eq!(
                c.ensure_arena_mirrored(eager_addr, prot::READ),
                ArenaMirrorOutcome::Mirrored
            );
            assert!(c.arena_is_mirrored_with_prot_for_test(eager_addr, PAGE_SIZE, prot::READ));
            assert!(!c.arena_is_mirrored_with_prot_for_test(eager_addr, PAGE_SIZE, prot::WRITE));
            let mut buf = [0u8; 8];
            c.read(UserSlice::new(eager_addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1122_3344_5566_7788);
            // CoW write break in child isolates parent.
            assert!(c.cow_break(eager_addr));
            assert_eq!(
                c.ensure_arena_mirrored(eager_addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            c.write(
                UserSlice::new(eager_addr, 8),
                &0xdead_beef_cafe_babeu64.to_le_bytes(),
            )
            .unwrap();
        }
        drop(child_rc);
        let mut mm = mm_rc.borrow_mut();
        let mut pbuf = [0u8; 8];
        mm.read(UserSlice::new(eager_addr, 8), &mut pbuf).unwrap();
        assert_eq!(u64::from_le_bytes(pbuf), 0x1122_3344_5566_7788);

        // 5. Hash collision handling: find a segment colliding with `seg0`'s slot `idx0`.
        let mut collide_seg = seg0 + 1;
        while ArenaSegTable::hash_index(collide_seg) != idx0 {
            collide_seg += 1;
        }
        let collide_addr = collide_seg << ARENA_SEG_SHIFT;
        mm.mprotect(collide_addr, 2 << 20, prot::READ | prot::WRITE)
            .unwrap();
        assert!(mm.try_fault_in(collide_addr, prot::WRITE).unwrap());
        // While `seg0` has a live VMA, `collide_seg` stays on Layer 1 Soft-TLB (no thrash!).
        assert_eq!(
            mm.ensure_arena_mirrored(collide_addr, prot::WRITE),
            ArenaMirrorOutcome::Mirrored
        );
        assert!(mm.arena_has_sparse_seg_for_test(seg0));
        assert!(!mm.arena_has_sparse_seg_for_test(collide_seg));

        // Once `seg0` is unmapped (dead), faulting `collide_seg` reclaims the slot!
        mm.munmap(eager_addr, eager_len).unwrap();
        assert_eq!(
            mm.ensure_arena_mirrored(collide_addr, prot::WRITE),
            ArenaMirrorOutcome::Mirrored
        );
        assert!(!mm.arena_has_sparse_seg_for_test(seg0));
        assert!(mm.arena_has_sparse_seg_for_test(collide_seg));

        // 6. Persistent ENOMEM on a sparse segment mirror detaches only that sparse segment and
        //    keeps Window 0 alive on Tier 2!
        let oom_addr = BASE_SANDBOX + 2 * ARENA_SEG_SIZE;
        mm.mprotect(oom_addr, 2 << 20, prot::READ | prot::WRITE)
            .unwrap();
        assert!(mm.try_fault_in(oom_addr, prot::WRITE).unwrap());
        let out = {
            let _inj = EnomemInjectGuard::new(16);
            mm.ensure_arena_mirrored(oom_addr, prot::WRITE)
        };
        assert_eq!(out, ArenaMirrorOutcome::Mirrored);
        assert_ne!(
            mm.direct_arena_base(),
            0,
            "sparse segment mirror ENOMEM must NOT demote Window 0"
        );
        assert!(
            !mm.arena_has_sparse_seg_for_test(oom_addr >> ARENA_SEG_SHIFT),
            "sparse segment must be detached on persistent ENOMEM"
        );

        // 7. Releasing/evicting the arena returns all sparse slots and empty SegChunks to POOL.
        mm.evict_direct_arena();
        assert_eq!(mm.direct_arena_base(), 0);
        let (chunks, in_use) = seg_pool_stats_for_test();
        assert_eq!(
            (chunks, in_use),
            (0, 0),
            "empty SegChunks must return to POOL"
        );
    }

    #[test]
    fn multithreaded_layer2_sparse_segments_machine_end_to_end() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        const SVC: u32 = 0xd400_0001;
        let movz =
            |rd: u32, imm16: u32, hw: u32| -> u32 { 0xd280_0000 | (hw << 21) | (imm16 << 5) | rd };
        let movk =
            |rd: u32, imm16: u32, hw: u32| -> u32 { 0xf280_0000 | (hw << 21) | (imm16 << 5) | rd };
        let movn =
            |rd: u32, imm16: u32, hw: u32| -> u32 { 0x9280_0000 | (hw << 21) | (imm16 << 5) | rd };
        let add_imm =
            |rd: u32, rn: u32, imm12: u32| -> u32 { 0x9100_0000 | (imm12 << 10) | (rn << 5) | rd };
        let sub_imm =
            |rd: u32, rn: u32, imm12: u32| -> u32 { 0xd100_0000 | (imm12 << 10) | (rn << 5) | rd };
        let add_reg =
            |rd: u32, rn: u32, rm: u32| -> u32 { 0x8b00_0000 | (rm << 16) | (rn << 5) | rd };
        let ldr = |rt: u32, rn: u32, off_u64: u32| -> u32 {
            0xf940_0000 | (off_u64 << 10) | (rn << 5) | rt
        };
        let str_ = |rt: u32, rn: u32, off_u64: u32| -> u32 {
            0xf900_0000 | (off_u64 << 10) | (rn << 5) | rt
        };
        let ldr_post8 = |rt: u32, rn: u32| -> u32 { 0xf840_8400 | (rn << 5) | rt };
        let str_post8 = |rt: u32, rn: u32| -> u32 { 0xf800_8400 | (rn << 5) | rt };
        let cmp_reg = |rn: u32, rm: u32| -> u32 { 0xeb00_001f | (rm << 16) | (rn << 5) };
        let b_eq = |words: i32| -> u32 { 0x5400_0000 | (((words as u32) & 0x7ffff) << 5) };
        let b_ne = |words: i32| -> u32 { 0x5400_0001 | (((words as u32) & 0x7ffff) << 5) };
        let cbz =
            |rt: u32, words: i32| -> u32 { 0xb400_0000 | (((words as u32) & 0x7ffff) << 5) | rt };
        let cbnz =
            |rt: u32, words: i32| -> u32 { 0xb500_0000 | (((words as u32) & 0x7ffff) << 5) | rt };

        // Guest program:
        //   x19 = 0x2000_0000 (Window 0 shared flags + worker stack at +0x1ff0)
        //     [x19 + 0]:  go flag (main -> worker)
        //     [x19 + 8]:  done flag (worker -> main)
        //     [x19 + 16]: constant 100
        //   x20 = 0x100_0000_0000 (1 TiB, seg_a)
        //   x21 = 0x104_0000_0000 (1 TiB + 16 GiB, seg_b, XOR-disjoint from seg_a)
        //   x22 = 0x100_0800_0000 (1 TiB + 128 MiB, seg_c, adjacent to seg_a)
        //
        // 1. Main mmaps low Window 0 page and 1 TiB PROT_NONE sandbox (0 sparse segments yet).
        // 2. Main clones a CLONE_VM|CLONE_THREAD|CLONE_SIGHAND worker BEFORE sparse segments exist.
        // 3. Worker spins on sched_yield() until [x19 + 0] != 0 (so on wakeup it reloads
        //    arena_generation and binds the live ArenaSegTable!).
        // 4. Main mprotects 2 pages at seg_a, 2 pages at seg_b, and 2 pages straddling seg_a/seg_c
        //    boundary (seg_c - 4096, 8192), fills seg_a[0..640] = 1..=640, sets [x19 + 0] = 1.
        // 5. Worker runs a pointer-bounded fast loop copying seg_a[i] + [x19 + 16] -> seg_b[i]
        //    across 640 u64s, writes 0x55aa at seg_c - 8 and 0xaa55 at seg_c, sets [x19 + 8] = 1,
        //    and exits (SYS_exit = 93).
        // 6. Main waits via sched_yield() until [x19 + 8] != 0, verifies seg_b[0..640] and both
        //    boundary values, and exits 0 (SYS_exit_group = 94).
        let mut w: Vec<u32> = vec![
            movz(19, 0x2000, 1), // x19 = 0x2000_0000
            movz(20, 0x0100, 2), // x20 = 0x100_0000_0000 (1 TiB)
            movz(21, 0x0104, 2), // x21 = 0x104_0000_0000 (1 TiB + 16 GiB)
            movz(22, 0x0100, 2),
            movk(22, 0x0800, 1), // x22 = 0x100_0800_0000 (1 TiB + 128 MiB)
            // mmap(0x2000_0000, 0x2000, RW, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS, -1, 0)
            add_imm(0, 19, 0),
            movz(1, 0x2000, 0),
            movz(2, 3, 0),
            movz(3, 0x32, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // Store constant 100 at [x19 + 16].
            movz(9, 100, 0),
            str_(9, 19, 2),
            // mmap(1 TiB, 1 TiB, PROT_NONE, MAP_PRIVATE|MAP_FIXED|MAP_ANONYMOUS|MAP_NORESERVE, -1, 0)
            add_imm(0, 20, 0),
            add_imm(1, 20, 0),
            movz(2, 0, 0),
            movz(3, 0x4032, 0),
            movn(4, 0, 0),
            movz(5, 0, 0),
            movz(8, 222, 0),
            SVC,
            // clone(CLONE_VM|CLONE_SIGHAND|CLONE_THREAD = 0x10900, child_stack = x19 + 0x1ff0, 0, 0, 0)
            movz(0, 0x0900, 0),
            movk(0, 0x0001, 1),
            add_imm(1, 19, 0xfff),
            add_imm(1, 1, 0xff1), // x19 + 0x1ff0
            movz(2, 0, 0),
            movz(3, 0, 0),
            movz(4, 0, 0),
            movz(8, 220, 0),
            SVC,
        ];
        let branch_to_worker = w.len();
        w.push(0); // patched: cbz x0, worker

        // --- Main thread ---
        // mprotect(seg_a, 0x2000, RW)
        w.push(add_imm(0, 20, 0));
        w.push(movz(1, 0x2000, 0));
        w.push(movz(2, 3, 0));
        w.push(movz(8, 226, 0));
        w.push(SVC);
        // mprotect(seg_b, 0x2000, RW)
        w.push(add_imm(0, 21, 0));
        w.push(movz(1, 0x2000, 0));
        w.push(movz(2, 3, 0));
        w.push(movz(8, 226, 0));
        w.push(SVC);
        // mprotect(seg_c - 0x1000, 0x2000, RW) (straddles 128 MiB boundary!)
        w.push(movz(9, 0x1000, 0));
        w.push(0xcb09_02c0); // sub x0, x22, x9
        w.push(movz(1, 0x2000, 0));
        w.push(movz(2, 3, 0));
        w.push(movz(8, 226, 0));
        w.push(SVC);
        // Fill seg_a[0..640] = 1..=640
        w.push(add_imm(9, 20, 0));
        w.push(movz(10, 1, 0));
        w.push(movz(11, 640, 0));
        let fill_loop = w.len();
        w.push(str_post8(10, 9));
        w.push(add_imm(10, 10, 1));
        w.push(sub_imm(11, 11, 1));
        w.push(cbnz(11, -((w.len() - fill_loop) as i32)));
        // Signal worker: [x19 + 0] = 1
        w.push(movz(9, 1, 0));
        w.push(str_(9, 19, 0));
        // Spin on sched_yield (124) until [x19 + 8] != 0
        let wait_done = w.len();
        w.push(ldr(9, 19, 1));
        w.push(cbnz(9, 4));
        w.push(movz(8, 124, 0));
        w.push(SVC);
        w.push(0x1400_0000 | (((-((w.len() - wait_done) as i32)) as u32) & 0x03ff_ffff));
        // Verify seg_b[0..640] == 101..=740
        w.push(add_imm(9, 21, 0));
        w.push(movz(10, 101, 0));
        w.push(movz(11, 640, 0));
        let verify_loop = w.len();
        w.push(ldr_post8(12, 9));
        w.push(cmp_reg(12, 10));
        w.push(b_eq(4));
        w.push(movz(0, 1, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(add_imm(10, 10, 1));
        w.push(sub_imm(11, 11, 1));
        w.push(cbnz(11, -((w.len() - verify_loop) as i32)));
        // Verify boundary straddle values at seg_c - 8 and seg_c
        w.push(sub_imm(9, 22, 8));
        w.push(ldr(10, 9, 0));
        w.push(movz(11, 0x55aa, 0));
        w.push(cmp_reg(10, 11));
        w.push(b_eq(4));
        w.push(movz(0, 2, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        w.push(ldr(10, 22, 0));
        w.push(movz(11, 0xaa55, 0));
        w.push(cmp_reg(10, 11));
        w.push(b_eq(4));
        w.push(movz(0, 3, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);
        // Success!
        w.push(movz(0, 0, 0));
        w.push(movz(8, 94, 0));
        w.push(SVC);

        // --- Worker thread ---
        let worker_idx = w.len();
        w[branch_to_worker] = cbz(0, (worker_idx - branch_to_worker) as i32);
        let wait_go = w.len();
        w.push(ldr(9, 19, 0));
        w.push(cbnz(9, 4));
        w.push(movz(8, 124, 0)); // sched_yield -> reloads arena_generation!
        w.push(SVC);
        w.push(0x1400_0000 | (((-((w.len() - wait_go) as i32)) as u32) & 0x03ff_ffff));
        // Pointer-bounded fast loop: seg_b[i] = seg_a[i] + [x19 + 16] for i in 0..640
        w.push(add_imm(9, 20, 0)); // src = seg_a
        w.push(add_imm(10, 21, 0)); // dst = seg_b
        w.push(movz(11, 640 * 8, 0));
        w.push(add_reg(11, 21, 11)); // end = seg_b + 640*8
        let worker_fl = w.len();
        w.push(ldr_post8(12, 9));
        w.push(ldr(13, 19, 2)); // Window 0 constant 100
        w.push(add_reg(12, 12, 13));
        w.push(str_post8(12, 10));
        w.push(cmp_reg(10, 11));
        w.push(b_ne(-((w.len() - worker_fl) as i32)));
        // Boundary writes at seg_c - 8 and seg_c
        w.push(sub_imm(9, 22, 8));
        w.push(movz(10, 0x55aa, 0));
        w.push(str_(10, 9, 0));
        w.push(movz(10, 0xaa55, 0));
        w.push(str_(10, 22, 0));
        // Signal done: [x19 + 8] = 1, then SYS_exit(0)
        w.push(movz(9, 1, 0));
        w.push(str_(9, 19, 1));
        w.push(movz(0, 0, 0));
        w.push(movz(8, 93, 0));
        w.push(SVC);

        let bytes: Vec<u8> = w.into_iter().flat_map(u32::to_le_bytes).collect();
        let elf = crate::loader::tests::tiny_elf(2, &bytes);
        let dir = std::env::temp_dir().join(format!("appine-da-layer2-mt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::create(&dir).unwrap());
        crate::write_file(&dir, "/prog", &elf, 0o755, true, 0, 0).unwrap();

        let machine = crate::Machine::start(&crate::MachineOptions {
            tier: crate::Tier::DirectArena,
            rootfs: Some(dir.clone()),
            ..Default::default()
        })
        .unwrap();
        let pid = machine
            .spawn(b"/prog", &[b"/prog".to_vec()], &[], crate::Stdio::Host)
            .unwrap();
        let st = machine.wait(pid);
        drop(machine);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(st, crate::ExitStatus::Exited(0), "guest failed: {st:?}");
    }

    #[test]
    fn ensure_mirrored_fd_skips_covered_upgrades_via_mprotect_and_preserves_rw() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !host_page_eligible() {
            return;
        }
        let rw = prot::READ | prot::WRITE;
        let mut lease = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("4 GiB lease");

        // Exercise both Window 0 and a Layer 2 high-VA sparse segment.
        let seg_gva = 0x50_0000_0000u64;
        assert_eq!(
            lease.attach_sparse_seg(seg_gva >> ARENA_SEG_SHIFT),
            Some(true)
        );
        let seg_host = unsafe {
            let tbl = &*lease.seg_table_ptr();
            let idx = ArenaSegTable::hash_index(seg_gva >> ARENA_SEG_SHIFT);
            seg_gva.wrapping_add(tbl.slots[idx].delta)
        };

        for (base_gva, host_ptr) in [
            (0x2000_0000u64, lease.base() + 0x2000_0000),
            (seg_gva, seg_host),
        ] {
            let f = filled_memfd(c"da-ensure-mirror", 0x3c, 4);
            let raw = f.as_raw_fd();
            // 1. Mirror pages 0..2 RO via ensure_mirrored_fd.
            assert_eq!(
                lease.ensure_mirrored_fd(base_gva, 2 * PAGE_SIZE, raw, 0, prot::READ, true, None),
                ArenaOpResult::Ok
            );
            assert!(lease.is_mirrored_with_prot(base_gva, 2 * PAGE_SIZE, prot::READ));
            assert!(!lease.is_mirrored_with_prot(base_gva, PAGE_SIZE, rw));
            assert_eq!(unsafe { (host_ptr as *const u8).read_volatile() }, 0x3c);

            // 2. Extend over pages 0..4 with RW: pages 0..2 upgrade in-place via mprotect (no
            //    mmap), pages 2..4 map the unmirrored gap.
            assert_eq!(
                lease.ensure_mirrored_fd(base_gva, 4 * PAGE_SIZE, raw, 0, rw, true, None),
                ArenaOpResult::Ok
            );
            assert!(lease.is_mirrored_with_prot(base_gva, 4 * PAGE_SIZE, rw));
            unsafe {
                (host_ptr as *mut u8).write_volatile(0x77);
                ((host_ptr + 3 * PAGE_SIZE) as *mut u8).write_volatile(0x88);
            }

            // 3. A subsequent read-only ensure_mirrored_fd over the already-RW range MUST NOT
            //    downgrade existing RW mirrors to RO!
            assert_eq!(
                lease.ensure_mirrored_fd(base_gva, 4 * PAGE_SIZE, raw, 0, prot::READ, true, None),
                ArenaOpResult::Ok
            );
            assert!(
                lease.is_mirrored_with_prot(base_gva, 4 * PAGE_SIZE, rw),
                "read ensure_mirrored_fd at {base_gva:#x} must not downgrade existing RW mirrors"
            );
            unsafe {
                (host_ptr as *mut u8).write_volatile(0x99);
            }
            assert_eq!(unsafe { (host_ptr as *const u8).read_volatile() }, 0x99);

            // 4. Unmirror middle page 1 and re-ensure pages 0..4 RW: fills only the hole cleanly.
            assert_eq!(
                lease.unmirror(base_gva + PAGE_SIZE, PAGE_SIZE),
                ArenaOpResult::Ok
            );
            assert!(!lease.is_mirrored(base_gva + PAGE_SIZE, PAGE_SIZE));
            assert_eq!(
                lease.ensure_mirrored_fd(base_gva, 4 * PAGE_SIZE, raw, 0, rw, true, None),
                ArenaOpResult::Ok
            );
            assert!(lease.is_mirrored_with_prot(base_gva, 4 * PAGE_SIZE, rw));
            assert_eq!(
                unsafe { ((host_ptr + PAGE_SIZE) as *const u8).read_volatile() },
                0x3c
            );
        }

        drop(lease);
        trim_idle_superblocks();
    }

    #[test]
    fn mprotect_prot_none_to_rw_arms_probe_writes_without_write_fault() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, _space) = new_arena_mm_sized(&owners, MIN_ARENA_SIZE);
        let rw = prot::READ | prot::WRITE;
        let base = mm_rc.borrow().direct_arena_base();

        // 1. Window 0 PROT_NONE reservation -> mprotect(RW) of <= EAGER_MAX slice arms
        //    `probe_writes` and mirrors RW immediately (zero first-write trap!).
        let win0_res = 0x2400_0000u64;
        let small_len = 64 << 10;
        let large_len = 2 << 20; // > EAGER_MAX (1 MiB)
        {
            let mut mm = mm_rc.borrow_mut();
            mm.mmap(
                win0_res,
                8 << 20,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED | flags::MAP_NORESERVE,
                None,
            )
            .unwrap();
            mm.mprotect(win0_res, small_len, rw).unwrap();
            assert!(
                mm.vma_probe_writes_for_test(win0_res),
                "isolated <= EAGER_MAX PROT_NONE->RW commit must arm probe_writes"
            );
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(win0_res, small_len, rw),
                "probed PROT_NONE->RW commit must be eagerly mirrored RW"
            );
            // Direct arena write succeeds without calling try_fault_in!
            unsafe {
                ((base + win0_res) as *mut u64).write_volatile(0x1234_5678_9abc_def0);
            }

            // 2. > EAGER_MAX must NOT arm probe_writes and must NOT eagerly mirror RO!
            let big_addr = win0_res + (2 << 20);
            mm.mprotect(big_addr, large_len, rw).unwrap();
            assert!(
                !mm.vma_probe_writes_for_test(big_addr),
                "> EAGER_MAX PROT_NONE->RW commit must not arm probe_writes"
            );
            assert!(
                !mm.arena_is_mirrored_for_test(big_addr, PAGE_SIZE),
                "non-probed writable anon commit must skip eager RO mirroring"
            );

            // 3. Two adjacent isolated commits where the first is untouched: the second sees an
            //    unwritten mergeable neighbor, so it must NOT arm probe_writes (preserving Linux
            //    anon_vma merge parity) and skips eager RO mirroring.
            let adj_a = win0_res + (5 << 20);
            let adj_b = adj_a + small_len;
            mm.mprotect(adj_a, small_len, rw).unwrap();
            assert!(mm.vma_probe_writes_for_test(adj_a));
            mm.mprotect(adj_b, small_len, rw).unwrap();
            assert!(
                !mm.vma_probe_writes_for_test(adj_b),
                "commit adjacent to unwritten mergeable anon VMA must not arm probe_writes"
            );
        }

        // 4. Fork CoW isolation: the direct-written `win0_res` slice is detected via
        //    `host_write_observed()` and demoted to RO on fork; child write isolates parent.
        let child_rc = mm_rc.borrow_mut().fork().expect("fork");
        {
            let mm = mm_rc.borrow();
            assert!(
                !mm.arena_is_mirrored_with_prot_for_test(win0_res, PAGE_SIZE, rw),
                "direct-written probed commit must demote to RO in parent on fork"
            );
            let mut pbuf = [0u8; 8];
            mm.read(UserSlice::new(win0_res, 8), &mut pbuf).unwrap();
            assert_eq!(u64::from_le_bytes(pbuf), 0x1234_5678_9abc_def0);
        }
        {
            let child = child_rc.borrow_mut();
            let mut cbuf = [0u8; 8];
            child.read(UserSlice::new(win0_res, 8), &mut cbuf).unwrap();
            assert_eq!(u64::from_le_bytes(cbuf), 0x1234_5678_9abc_def0);
            assert!(child.cow_break(win0_res));
            child
                .write(
                    UserSlice::new(win0_res, 8),
                    &0xdead_beef_cafe_babeu64.to_le_bytes(),
                )
                .unwrap();
        }
        {
            let mm = mm_rc.borrow();
            let mut pbuf = [0u8; 8];
            mm.read(UserSlice::new(win0_res, 8), &mut pbuf).unwrap();
            assert_eq!(
                u64::from_le_bytes(pbuf),
                0x1234_5678_9abc_def0,
                "parent page must remain isolated after child CoW break"
            );
        }

        drop(child_rc);
        drop(mm_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn fork_promotable_skips_tier1_dbt_and_zygote_fast_tracks() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        // Build a 1-page executable memfd with a trivial `svc #0` block.
        let code_f = filled_memfd(c"da-fork-dbt-code", 0, 1);
        let svc_word = 0xd400_0001u32.to_le_bytes();
        let wrote = unsafe {
            libc::pwrite(
                code_f.as_raw_fd(),
                svc_word.as_ptr() as *const libc::c_void,
                svc_word.len(),
                0,
            )
        };
        assert_eq!(wrote, 4);

        let dir =
            std::env::temp_dir().join(format!("appine-da-fork-dbt-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Arc::new(crate::dbt_cache::DbtDiskCache::new(dir.clone()));

        let owners = new_owners();
        let groups: crate::mm::CodeGroups = crate::cell::RefCell::new(Vec::new());
        let parent_rc = Rc::new(RefCell::new(Mm::new()));
        let code_va = 0x1000_0000u64;
        {
            let mut p = parent_rc.borrow_mut();
            p.enable_direct_arena_layout();
            p.set_layout(8 << 20);
            p.mmap(
                code_va,
                PAGE_SIZE,
                prot::READ | prot::EXEC,
                flags::MAP_PRIVATE | flags::MAP_FIXED,
                Some((code_f.as_raw_fd(), 0, false)),
            )
            .unwrap();
            p.set_vma_trust_for_test(code_va, (77, 1001, 0), (0x55aa, PAGE_SIZE));
            let pcs = p
                .code_space_with_arenas(&groups, Some(&cache), Some(&owners))
                .expect("parent Tier 2 space");
            assert!(pcs.space.uses_arena());
            // Drain parent's Tier 2 disk loads (no files on disk yet).
            assert_eq!(p.take_disk_loads().map(|d| d.sources.len()), Some(1));
        }

        // 1. Unpromoted `arena_promotable` fork child #1: skips Tier 1 `.dbt` disk loads AND
        //    live/teardown Tier 1 `.dbt` persistence!
        let child0 = parent_rc.borrow_mut().fork().expect("fork child 0");
        {
            let mut c = child0.borrow_mut();
            assert!(c.is_arena_promotable());
            assert!(!c.is_direct_arena_eligible());
            assert!(c.is_fork_promotion_pending());
            let cs = c
                .code_space_with_arenas(&groups, Some(&cache), Some(&owners))
                .expect("child 0 transient Tier 1 space");
            assert!(!cs.space.uses_arena());
            assert!(
                c.take_disk_loads().is_none(),
                "fork-promotable child must skip Tier 1 .dbt disk loads"
            );
            assert!(
                c.live_disk_persist_snapshot().is_none(),
                "fork-promotable child must skip Tier 1 .dbt live persistence"
            );
            // Translate + run one block in the transient Tier 1 space so it would have persisted
            // if not suppressed.
            let mut cpu = unsafe { appine_engine::Cpu::new(c.mmu()) };
            let mut dbt = appine_engine::Dbt::attach(&cs.space, cs.tag).unwrap();
            cpu.state_mut().pc = code_va;
            assert_eq!(dbt.run(&mut cpu), appine_engine::Exit::Svc { imm: 0 });
        }
        drop(child0);
        // Zero Tier 1 `.dbt` files written on child 0 exit!
        let dbt_count = std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("dbt"))
            .count();
        assert_eq!(
            dbt_count, 0,
            "exiting unpromoted fork-promotable child must persist 0 Tier 1 .dbt files"
        );

        // 2. Promote two forked children (#1 and #2): parent's ForkArenaStats reaches
        //    `promoted == 2 && execed == 0`, enabling Zygote/ForkServer fast-track for child #3!
        let child1 = parent_rc.borrow_mut().fork().expect("fork child 1");
        {
            let mut c = child1.borrow_mut();
            assert!(c.is_arena_promotable());
            let _ = c
                .code_space_with_arenas(&groups, Some(&cache), Some(&owners))
                .unwrap();
            let now = monotonic_ms();
            c.set_arena_activity_for_test(FORK_PROMOTE_EXITS, now, 1);
            assert!(c.try_promote_direct_arena(&owners, None, now));
        }
        let child2 = parent_rc.borrow_mut().fork().expect("fork child 2");
        {
            let mut c = child2.borrow_mut();
            // After only 1 promotion, threshold (2) is not yet reached -> still lazy promotable.
            assert!(c.is_arena_promotable());
            let _ = c
                .code_space_with_arenas(&groups, Some(&cache), Some(&owners))
                .unwrap();
            let now = monotonic_ms();
            c.set_arena_activity_for_test(FORK_PROMOTE_EXITS, now, 1);
            assert!(c.try_promote_direct_arena(&owners, None, now));
        }

        // Child #3 must fast-track directly into Tier 2 (`direct_arena_eligible`, NOT lazy)!
        let child3 = parent_rc.borrow_mut().fork().expect("fork child 3");
        {
            let mut c = child3.borrow_mut();
            assert!(
                c.is_direct_arena_eligible(),
                "third Zygote/ForkServer child must fast-track directly to Tier 2"
            );
            assert!(!c.is_arena_promotable());
            assert!(!c.is_fork_promotion_pending());
            let cs = c
                .code_space_with_arenas(&groups, Some(&cache), Some(&owners))
                .expect("fast-tracked child Tier 2 space");
            assert!(cs.space.uses_arena());
        }

        // 3. Once any child calls `note_fork_exec()` (simulating `fork + exec`), fast-tracking
        //    disables immediately and child #4 reverts to normal lazy `arena_promotable`.
        child3.borrow().note_fork_exec();
        let child4 = parent_rc.borrow_mut().fork().expect("fork child 4");
        {
            let c = child4.borrow();
            assert!(
                !c.is_direct_arena_eligible(),
                "parent that saw fork+exec must disable Zygote fast-track"
            );
            assert!(c.is_arena_promotable());
        }

        drop(child4);
        drop(child3);
        drop(child2);
        drop(child1);
        drop(parent_rc);
        let _ = std::fs::remove_dir_all(&dir);
        trim_idle_superblocks();
    }

    #[test]
    fn repossess_coalesces_arena_protect_and_preserves_remaining_loans_and_holes() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = new_owners();
        let (parent_rc, base) = new_arena_mm(&owners);

        // 1. Direct MirrorMap::protect_range test: bridges small contiguous already-RW gaps
        //    (<= 64 KiB) without touching unmirrored PROT_NONE holes or large (> 64 KiB) gaps.
        let vma_base: u64 = 0x2000_0000;
        {
            let mut mm = parent_rc.borrow_mut();
            let a = mm
                .mmap(
                    vma_base,
                    4 * PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .expect("map block 1");
            assert_eq!(a, vma_base);
            // Leave an unmirrored PROT_NONE hole at vma_base + 4*PAGE_SIZE..5*PAGE_SIZE, then a
            // > 64 KiB (20-page) block so both hole separation and > PROTECT_BRIDGE_MAX flush are
            // exercised.
            let b = mm
                .mmap(
                    vma_base + 5 * PAGE_SIZE,
                    20 * PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .expect("map block 2");
            assert_eq!(b, vma_base + 5 * PAGE_SIZE);
            // Touch pages so all mapped pages are mirrored RW.
            for p in (0u64..4).chain(5..25) {
                mm.write(
                    UserSlice::new(vma_base + p * PAGE_SIZE, 8),
                    &(p + 1).to_le_bytes(),
                )
                .unwrap();
                assert_eq!(
                    mm.ensure_arena_mirrored(vma_base + p * PAGE_SIZE, prot::WRITE),
                    ArenaMirrorOutcome::Mirrored
                );
            }
            assert!(!mm.arena_is_mirrored_for_test(vma_base + 4 * PAGE_SIZE, PAGE_SIZE));

            // Downgrade pages 0, 2 (<= 64 KiB RW gap), 5 and 24 (> 64 KiB RW gap) to RO.
            let lease = mm.direct_arena_for_test().unwrap();
            for p in [0u64, 2, 5, 24] {
                assert_eq!(
                    lease.protect(vma_base + p * PAGE_SIZE, PAGE_SIZE, prot::READ),
                    ArenaOpResult::Ok
                );
            }
            assert_eq!(
                lease.protect(vma_base, 25 * PAGE_SIZE, prot::READ | prot::WRITE),
                ArenaOpResult::Ok
            );
            // Every mirrored page is RW again, and the PROT_NONE hole stayed strictly unmirrored.
            for p in (0u64..4).chain(5..25) {
                assert!(mm.arena_is_mirrored_with_prot_for_test(
                    vma_base + p * PAGE_SIZE,
                    PAGE_SIZE,
                    prot::READ | prot::WRITE
                ));
            }
            assert!(!mm.arena_is_mirrored_for_test(vma_base + 4 * PAGE_SIZE, PAGE_SIZE));
        }

        // 2. CoW repossess with alternating lent/non-lent pages, adjacent VMAs, and a surviving
        //    second borrower holding a loan on page 4: repossess must upgrade returned runs back
        //    to RW while keeping page 4 strictly RO until child B drops!
        let cow_a: u64 = 0x2200_0000;
        let cow_b: u64 = cow_a + 8 * PAGE_SIZE;
        {
            let mut mm = parent_rc.borrow_mut();
            mm.mmap(
                cow_a,
                8 * PAGE_SIZE,
                prot::READ | prot::WRITE,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .unwrap();
            mm.mmap(
                cow_b,
                2 * PAGE_SIZE,
                prot::READ | prot::WRITE,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .unwrap();
            // Dirty pages 0, 2, 4, 6 in cow_a (alternating with untouched pages 1, 3, 5, 7) and
            // pages 8, 9 in adjacent cow_b.
            for p in [0u64, 2, 4, 6, 8, 9] {
                mm.write(
                    UserSlice::new(cow_a + p * PAGE_SIZE, 8),
                    &(0xaa00 + p).to_le_bytes(),
                )
                .unwrap();
                assert_eq!(
                    mm.ensure_arena_mirrored(cow_a + p * PAGE_SIZE, prot::WRITE),
                    ArenaMirrorOutcome::Mirrored
                );
            }
        }
        let child_a = parent_rc.borrow_mut().fork().expect("fork child A");
        let child_b = parent_rc.borrow_mut().fork().expect("fork child B");
        // Child B CoW-breaks pages 0, 2, 6, 8, 9, keeping ONLY page 4 borrowed!
        {
            let cb = child_b.borrow();
            for p in [0u64, 2, 6, 8, 9] {
                cb.write(
                    UserSlice::new(cow_a + p * PAGE_SIZE, 8),
                    &(0xbb00 + p).to_le_bytes(),
                )
                .unwrap();
            }
        }
        // Drop child A: parent repossesses 0, 2, 6, 8, 9 (bridging non-CoW gaps and adjacent VMA),
        // while page 4 is still lent to child B and MUST remain RO!
        drop(child_a);
        {
            let mm = parent_rc.borrow();
            for p in [0u64, 2, 6, 8, 9] {
                let addr = cow_a + p * PAGE_SIZE;
                assert!(
                    mm.arena_is_mirrored_with_prot_for_test(
                        addr,
                        PAGE_SIZE,
                        prot::READ | prot::WRITE
                    ),
                    "repossessed page {p} must be RW in Direct Arena"
                );
                assert!(mm.mmu().translate(addr, prot::WRITE).is_some());
            }
            let lent_page = cow_a + 4 * PAGE_SIZE;
            assert!(
                mm.arena_is_mirrored_with_prot_for_test(lent_page, PAGE_SIZE, prot::READ),
                "page 4 still lent to child B must remain mirrored RO"
            );
            assert!(
                !mm.arena_is_mirrored_with_prot_for_test(lent_page, PAGE_SIZE, prot::WRITE),
                "page 4 still lent to child B must NOT be upgraded RW by repossess bridging"
            );
            assert!(mm.mmu().translate(lent_page, prot::WRITE).is_none());
            // Verify direct host write to repossessed pages does not disturb child B's page 4.
            unsafe { ((base + cow_a) as *mut u64).write_volatile(0xdead_0000) };
            let mut b4 = [0u8; 8];
            child_b
                .borrow()
                .read(UserSlice::new(lent_page, 8), &mut b4)
                .unwrap();
            assert_eq!(u64::from_le_bytes(b4), 0xaa04);
        }
        // Dropping child B returns page 4, upgrading it to RW as well.
        drop(child_b);
        {
            let mm = parent_rc.borrow();
            let lent_page = cow_a + 4 * PAGE_SIZE;
            assert!(mm.arena_is_mirrored_with_prot_for_test(
                lent_page,
                PAGE_SIZE,
                prot::READ | prot::WRITE
            ));
            assert!(mm.mmu().translate(lent_page, prot::WRITE).is_some());
        }

        owners.borrow_mut().remove(parent_rc.borrow().id);
        drop(parent_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn shared_tmpfs_clusters_sequential_faults_and_respects_tight_quota() {
        use crate::mm::FileSource;
        use crate::vfs::TmpfsMapping;
        use std::rc::Rc;

        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }

        // 1. Generous-quota tmpfs (>= 4 MiB free): first 4 faults stay strictly single-page,
        //    fault 5+ ramps 16 KiB -> 32 KiB -> 64 KiB -> ... and mirrors each cluster in one shot.
        let (vfs, mount, _dir) = crate::vfs::tests::tmpfs_at_root_dev_boundary("arena-tmpfs-cl");
        let vfs = Rc::new(vfs);
        let (dev, root) = (mount.dev, mount.root.ino().unwrap());
        vfs.tmpfs_reconfigure(dev, |params, _, _| {
            params.blocks = 4096; // 16 MiB
            Ok(())
        })
        .unwrap();
        let (ino, file) = vfs
            .store()
            .create_file(root, b"shm-cluster", 0o600, 0, 0)
            .unwrap();
        let file_len = 2 << 20; // 2 MiB
        file.set_len(file_len).unwrap();
        let mapping = TmpfsMapping::new(vfs.clone(), dev, ino, file.as_raw_fd()).unwrap();

        let owners = new_owners();
        let (mm_rc, base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            let addr = mm
                .map(
                    0,
                    file_len,
                    prot::READ | prot::WRITE,
                    flags::MAP_SHARED,
                    Some((file.as_raw_fd(), 0, true)),
                    Some(FileSource::Tmpfs(mapping)),
                )
                .unwrap();

            // First 4 sequential faults stay strictly 1 page (4 KiB) each.
            for p in 0u64..4 {
                assert!(mm.try_fault_in(addr + p * PAGE_SIZE, prot::WRITE).unwrap());
                assert_eq!(vfs.tmpfs_usage(dev, false).unwrap().1, p + 1);
                assert!(mm.arena_is_mirrored_with_prot_for_test(
                    addr + p * PAGE_SIZE,
                    PAGE_SIZE,
                    prot::READ | prot::WRITE
                ));
                assert!(!mm.arena_is_mirrored_for_test(addr + (p + 1) * PAGE_SIZE, PAGE_SIZE));
            }

            // Fault 5 (at 16 KiB) clusters 16 KiB (4 pages) -> total 8 pages (32 KiB).
            assert!(mm.try_fault_in(addr + 4 * PAGE_SIZE, prot::WRITE).unwrap());
            assert_eq!(vfs.tmpfs_usage(dev, false).unwrap().1, 8);
            assert!(mm.arena_is_mirrored_with_prot_for_test(
                addr + 4 * PAGE_SIZE,
                4 * PAGE_SIZE,
                prot::READ | prot::WRITE
            ));
            assert!(!mm.arena_is_mirrored_for_test(addr + 8 * PAGE_SIZE, PAGE_SIZE));

            // Fault 6 (at 32 KiB) clusters 32 KiB (8 pages) -> total 16 pages (64 KiB).
            assert!(mm.try_fault_in(addr + 8 * PAGE_SIZE, prot::WRITE).unwrap());
            assert_eq!(vfs.tmpfs_usage(dev, false).unwrap().1, 16);
            assert!(mm.arena_is_mirrored_with_prot_for_test(
                addr + 8 * PAGE_SIZE,
                8 * PAGE_SIZE,
                prot::READ | prot::WRITE
            ));
            assert!(!mm.arena_is_mirrored_for_test(addr + 16 * PAGE_SIZE, PAGE_SIZE));

            // Fault 7 (at 64 KiB) clusters 64 KiB (16 pages) -> total 32 pages (128 KiB).
            assert!(mm.try_fault_in(addr + 16 * PAGE_SIZE, prot::WRITE).unwrap());
            assert_eq!(vfs.tmpfs_usage(dev, false).unwrap().1, 32);
            assert!(mm.arena_is_mirrored_with_prot_for_test(
                addr + 16 * PAGE_SIZE,
                16 * PAGE_SIZE,
                prot::READ | prot::WRITE
            ));

            // Non-sequential jump resets the streak back to strictly single-page (4 KiB).
            let jump = addr + 256 * PAGE_SIZE;
            assert!(mm.try_fault_in(jump, prot::WRITE).unwrap());
            assert_eq!(vfs.tmpfs_usage(dev, false).unwrap().1, 33);
            assert!(mm.arena_is_mirrored_with_prot_for_test(
                jump,
                PAGE_SIZE,
                prot::READ | prot::WRITE
            ));
            assert!(!mm.arena_is_mirrored_for_test(jump + PAGE_SIZE, PAGE_SIZE));

            // Direct Arena write to a clustered page is coherent with kernel reads.
            let sample = addr + 20 * PAGE_SIZE;
            unsafe { ((base + sample) as *mut u64).write_volatile(0x55aa_1234_cafe_9876) };
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(sample, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x55aa_1234_cafe_9876);
        }

        // 2. Tight-quota tmpfs (< 4 MiB free): never speculatively clusters; every fault stays
        //    exact 4 KiB and hits ENOSPC cleanly at the quota limit.
        let (vfs2, mount2, _dir2) = crate::vfs::tests::tmpfs_at_root_dev_boundary("arena-tmpfs-tq");
        let vfs2 = Rc::new(vfs2);
        let (dev2, root2) = (mount2.dev, mount2.root.ino().unwrap());
        vfs2.tmpfs_reconfigure(dev2, |params, _, _| {
            params.blocks = 8; // 32 KiB tight quota
            Ok(())
        })
        .unwrap();
        let (ino2, file2) = vfs2
            .store()
            .create_file(root2, b"shm-tight", 0o600, 0, 0)
            .unwrap();
        file2.set_len(12 * PAGE_SIZE).unwrap();
        let mapping2 = TmpfsMapping::new(vfs2.clone(), dev2, ino2, file2.as_raw_fd()).unwrap();
        {
            let mut mm = mm_rc.borrow_mut();
            let addr2 = mm
                .map(
                    0,
                    12 * PAGE_SIZE,
                    prot::READ | prot::WRITE,
                    flags::MAP_SHARED,
                    Some((file2.as_raw_fd(), 0, true)),
                    Some(FileSource::Tmpfs(mapping2)),
                )
                .unwrap();
            for p in 0u64..8 {
                assert!(mm.try_fault_in(addr2 + p * PAGE_SIZE, prot::WRITE).unwrap());
                assert_eq!(
                    vfs2.tmpfs_usage(dev2, false).unwrap().1,
                    p + 1,
                    "tight-quota tmpfs must admit strictly 1 page on fault {p}"
                );
                assert!(!mm.arena_is_mirrored_for_test(addr2 + (p + 1) * PAGE_SIZE, PAGE_SIZE));
            }
            assert_eq!(
                mm.try_fault_in(addr2 + 8 * PAGE_SIZE, prot::WRITE),
                Err(crate::errno::Errno::ENOSPC)
            );
            assert!(!mm.arena_is_mirrored_for_test(addr2 + 8 * PAGE_SIZE, PAGE_SIZE));
        }

        owners.borrow_mut().remove(mm_rc.borrow().id);
        drop(mm_rc);
        trim_idle_superblocks();
    }

    #[test]
    fn arena_seg_table_256_slots_separates_mod128_collisions() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        assert_eq!(appine_engine::ARENA_SEG_SLOTS, 256);
        let seg_lo: u64 = 0x100; // 0x08_0000_0000
        let seg_hi: u64 = seg_lo ^ 0x80; // 0x0c_0000_0000 (collided with seg_lo mod 128)
        let idx_lo = ArenaSegTable::hash_index(seg_lo);
        let idx_hi = ArenaSegTable::hash_index(seg_hi);
        assert_ne!(idx_lo, idx_hi);
        assert!(idx_lo < 128 && idx_hi >= 128);
        let mut lease = ArenaLease::try_acquire(MIN_ARENA_SIZE).expect("acquire lease");
        assert_eq!(lease.attach_sparse_seg(seg_lo), Some(true));
        assert_eq!(lease.attach_sparse_seg(seg_hi), Some(false));
        assert!(lease.has_sparse_seg(seg_lo));
        assert!(lease.has_sparse_seg(seg_hi));
        lease.detach_sparse_seg(seg_hi);
        lease.detach_sparse_seg(seg_lo);
        drop(lease);
        trim_idle_superblocks();
    }

    /// Counts `/proc/self/maps` VMAs overlapping `[host_lo, host_hi)`.
    fn count_host_vmas_in(host_lo: u64, host_hi: u64) -> usize {
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        let mut count = 0usize;
        for line in maps.lines() {
            let Some((range, _)) = line.split_once(' ') else {
                continue;
            };
            let Some((s_hex, e_hex)) = range.split_once('-') else {
                continue;
            };
            let (Ok(s), Ok(e)) = (
                u64::from_str_radix(s_hex, 16),
                u64::from_str_radix(e_hex, 16),
            ) else {
                continue;
            };
            if e > host_lo && s < host_hi {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn unified_seg_memfd_coalesces_host_vmas_and_reclaims_on_unmap() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        crate::mm::release_unmapped();
        let active_before = active_seg_memfd_count_for_test();
        let rw = prot::READ | prot::WRITE;
        let owners = new_owners();
        let (mm_rc, _space) = new_arena_mm_sized(&owners, MIN_ARENA_SIZE);

        const BASE_SANDBOX: u64 = 0x60_0000_0000; // 384 GiB, 128 MiB-aligned
        const SANDBOX_LEN: u64 = 1u64 << 32; // 4 GiB
        const CHUNK: u64 = 64 * 1024;
        const N_CHUNKS: u64 = 32;
        {
            let mut mm = mm_rc.borrow_mut();
            mm.mmap(
                BASE_SANDBOX,
                SANDBOX_LEN,
                0,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_NORESERVE | flags::MAP_FIXED,
                None,
            )
            .expect("reserve high-VA sandbox");
            assert!(mm.is_arena_sparse_high_va_for_test());

            // 1. Commit and touch 32 contiguous 64 KiB chunks via mprotect(PROT_NONE -> RW): all
            //    share one 128 MiB SegMemfd and coalesce into <= 2 host VMAs inside the
            //    SparseSegLease slot.
            for i in 0..N_CHUNKS {
                let addr = BASE_SANDBOX + i * CHUNK;
                mm.mprotect(addr, CHUNK, rw)
                    .expect("mprotect high-VA chunk RW");
                assert!(
                    mm.vma_is_seg_memfd_for_test(addr),
                    "high-VA chunk {i} must use unified SegMemfd backing"
                );
                assert!(
                    mm.arena_is_mirrored_with_prot_for_test(addr, CHUNK, rw),
                    "high-VA chunk {i} must be eagerly mirrored RW"
                );
                let val = 0xfeed_0000_0000_0000u64 | i;
                mm.write(UserSlice::new(addr, 8), &val.to_le_bytes())
                    .unwrap();
            }
            assert_eq!(
                active_seg_memfd_count_for_test(),
                active_before + 1,
                "32 chunks in one 128 MiB segment must share exactly 1 SegMemfd"
            );

            let seg0 = BASE_SANDBOX >> ARENA_SEG_SHIFT;
            let seg_tbl = unsafe { &*mm.direct_arena_seg_table_ptr() };
            let idx0 = ArenaSegTable::hash_index(seg0);
            assert_eq!(seg_tbl.slots[idx0].tag, seg0);
            let host_seg_base = BASE_SANDBOX.wrapping_add(seg_tbl.slots[idx0].delta);
            let vma_count = count_host_vmas_in(host_seg_base, host_seg_base + ARENA_SEG_SIZE);
            assert!(
                vma_count <= 2,
                "32 contiguous unified chunks must coalesce into <= 2 host VMAs, got {vma_count}"
            );

            // Direct host reads/writes through the unified mirror are immediately coherent with Mm.
            for i in 0..N_CHUNKS {
                let val = 0xfeed_0000_0000_0000u64 | i;
                assert_eq!(
                    unsafe { ((host_seg_base + i * CHUNK) as *const u64).read_volatile() },
                    val
                );
                let val2 = 0xcafe_0000_0000_0000u64 | i;
                unsafe {
                    ((host_seg_base + i * CHUNK) as *mut u64).write_volatile(val2);
                }
                let mut buf = [0u8; 8];
                mm.read(UserSlice::new(BASE_SANDBOX + i * CHUNK, 8), &mut buf)
                    .unwrap();
                assert_eq!(u64::from_le_bytes(buf), val2);
            }

            // 2. mprotect(RW -> PROT_NONE -> RW) uses pure mprotect and re-coalesces cleanly.
            let c5 = BASE_SANDBOX + 5 * CHUNK;
            mm.mprotect(c5, CHUNK, 0).expect("decommit chunk 5");
            assert!(!mm.arena_is_mirrored_for_test(c5, CHUNK));
            mm.mprotect(c5, CHUNK, rw).expect("recommit chunk 5");
            assert!(mm.arena_is_mirrored_with_prot_for_test(c5, CHUNK, rw));
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(c5, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0xcafe_0000_0000_0005);
            assert!(
                count_host_vmas_in(host_seg_base, host_seg_base + ARENA_SEG_SIZE) <= 2,
                "mprotect recommit must re-coalesce host VMAs"
            );

            // 3. MADV_DONTNEED punches and zeroes only chunk 3 without touching neighbors.
            let c3 = BASE_SANDBOX + 3 * CHUNK;
            mm.discard_range(c3, CHUNK, false)
                .1
                .expect("MADV_DONTNEED chunk 3");
            mm.read(UserSlice::new(c3, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0);
            assert_eq!(
                unsafe { ((host_seg_base + 3 * CHUNK) as *const u64).read_volatile() },
                0
            );
            mm.read(UserSlice::new(BASE_SANDBOX + 2 * CHUNK, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0xcafe_0000_0000_0002);
            mm.read(UserSlice::new(BASE_SANDBOX + 4 * CHUNK, 8), &mut buf)
                .unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0xcafe_0000_0000_0004);

            // 4. munmap + sync (drain graveyard) + release_unmapped hole-punches and frees extent
            //    for zeroed reuse.
            let c7 = BASE_SANDBOX + 7 * CHUNK;
            mm.munmap(c7, CHUNK).expect("munmap chunk 7");
            mm.sync_except(None);
            crate::mm::release_unmapped();
            mm.mmap(
                c7,
                CHUNK,
                rw,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .expect("remap chunk 7");
            assert!(
                mm.vma_is_seg_memfd_for_test(c7),
                "reused chunk 7 after release_unmapped must reclaim SegMemfd extent"
            );
            mm.read(UserSlice::new(c7, 8), &mut buf).unwrap();
            assert_eq!(
                u64::from_le_bytes(buf),
                0,
                "reused SegMemfd extent must start strictly zeroed"
            );
            assert_eq!(
                unsafe { ((host_seg_base + 7 * CHUNK) as *const u64).read_volatile() },
                0
            );

            // 5. Cross-128 MiB-boundary anonymous allocation cleanly falls back (not SegMemfd).
            let cross = BASE_SANDBOX + ARENA_SEG_SIZE - CHUNK;
            mm.mmap(
                cross,
                2 * CHUNK,
                rw,
                flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                None,
            )
            .expect("cross-segment mmap");
            assert!(
                !mm.vma_is_seg_memfd_for_test(cross),
                "cross-128 MiB mapping must not claim a single SegMemfd"
            );
        }

        // 6. Full teardown drops all HostRegions and SparseSegLease unified pins -> count returns.
        owners.borrow_mut().remove(mm_rc.borrow().id);
        drop(mm_rc);
        crate::mm::release_unmapped();
        trim_idle_superblocks();
        assert_eq!(
            active_seg_memfd_count_for_test(),
            active_before,
            "all SegMemfd mappings must reclaim on teardown"
        );
    }

    #[test]
    fn unified_seg_memfd_cow_mremap_external_and_enomem_isolation() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        crate::mm::release_unmapped();
        let active_before = active_seg_memfd_count_for_test();
        let rw = prot::READ | prot::WRITE;
        let owners = new_owners();
        let (parent_rc, _space) = new_arena_mm_sized(&owners, MIN_ARENA_SIZE);

        const BASE_SANDBOX: u64 = 0x68_0000_0000; // 416 GiB, 128 MiB-aligned
        const SANDBOX_LEN: u64 = 1u64 << 32;
        const CHUNK: u64 = 64 * 1024;

        // 1. CoW non-aliasing: parent writes unified SegMemfd -> forks -> parent munmaps & remaps
        //    same high-VA while child still holds CoW Borrowed pin -> parent must fall back to
        //    slab pool and never corrupt child's borrowed page.
        let child_rc = {
            let mut parent = parent_rc.borrow_mut();
            parent
                .mmap(
                    BASE_SANDBOX,
                    SANDBOX_LEN,
                    0,
                    flags::MAP_PRIVATE
                        | flags::MAP_ANONYMOUS
                        | flags::MAP_NORESERVE
                        | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            parent.mprotect(BASE_SANDBOX, CHUNK, rw).unwrap();
            assert!(parent.vma_is_seg_memfd_for_test(BASE_SANDBOX));
            parent
                .write(
                    UserSlice::new(BASE_SANDBOX, 8),
                    &0x1111_2222_3333_4444u64.to_le_bytes(),
                )
                .unwrap();
            let child = parent.fork().expect("fork with high-VA SegMemfd");
            parent.munmap(BASE_SANDBOX, CHUNK).unwrap();
            crate::mm::release_unmapped();
            // Child still holds the lent SegMemfd extent -> parent's try_claim must reject & fall back.
            parent
                .mmap(
                    BASE_SANDBOX,
                    CHUNK,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert!(
                !parent.vma_is_seg_memfd_for_test(BASE_SANDBOX),
                "re-allocating over child-borrowed SegMemfd extent must fall back to slab pool"
            );
            parent
                .write(
                    UserSlice::new(BASE_SANDBOX, 8),
                    &0xdead_beef_cafe_babeu64.to_le_bytes(),
                )
                .unwrap();
            child
        };
        {
            let child = child_rc.borrow();
            let mut buf = [0u8; 8];
            child
                .read(UserSlice::new(BASE_SANDBOX, 8), &mut buf)
                .unwrap();
            assert_eq!(
                u64::from_le_bytes(buf),
                0x1111_2222_3333_4444,
                "child borrowed SegMemfd page must be completely isolated from parent reuse"
            );
        }
        drop(child_rc);
        crate::mm::release_unmapped();

        // 2. mremap shift within the same 128 MiB segment (fd_off != seg_rel): takes external mmap
        //    path (`non_unified`) and remains coherent, then unmap + fresh unified allocation
        //    restores unified backing cleanly.
        {
            let mut parent = parent_rc.borrow_mut();
            let src = BASE_SANDBOX + 4 * CHUNK;
            let dst = BASE_SANDBOX + 8 * CHUNK;
            parent.mprotect(src, CHUNK, rw).unwrap();
            assert!(parent.vma_is_seg_memfd_for_test(src));
            parent
                .write(
                    UserSlice::new(src, 8),
                    &0xabcd_0123_4567_89efu64.to_le_bytes(),
                )
                .unwrap();
            let moved = parent
                .mremap(src, CHUNK, CHUNK, true, Some(dst))
                .expect("mremap within segment");
            assert_eq!(moved, dst);
            assert_eq!(
                parent.ensure_arena_mirrored(dst, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            let seg0 = BASE_SANDBOX >> ARENA_SEG_SHIFT;
            let seg_tbl = unsafe { &*parent.direct_arena_seg_table_ptr() };
            let host_seg_base =
                BASE_SANDBOX.wrapping_add(seg_tbl.slots[ArenaSegTable::hash_index(seg0)].delta);
            assert_eq!(
                unsafe { ((host_seg_base + 8 * CHUNK) as *const u64).read_volatile() },
                0xabcd_0123_4567_89ef,
                "mremap-shifted SegMemfd VMA must mirror at its original fd_off via external mmap"
            );
            // Unmap the shifted VMA and allocate a fresh 1:1 unified VMA at `dst`.
            parent.munmap(dst, CHUNK).unwrap();
            crate::mm::release_unmapped();
            parent
                .mmap(
                    dst,
                    CHUNK,
                    rw,
                    flags::MAP_PRIVATE | flags::MAP_ANONYMOUS | flags::MAP_FIXED,
                    None,
                )
                .unwrap();
            assert!(parent.vma_is_seg_memfd_for_test(dst));
            assert_eq!(
                unsafe { ((host_seg_base + 8 * CHUNK) as *const u64).read_volatile() },
                0,
                "restoring unified backing over previously non_unified slot must be zeroed"
            );

            // 3. Mixed external MAP_SHARED file + unified SegMemfd in the same SparseSegLease.
            let ext_file = filled_memfd(c"da-unified-ext", 0x5a, (CHUNK / PAGE_SIZE) as usize);
            let ext_addr = BASE_SANDBOX + 16 * CHUNK;
            parent
                .mmap(
                    ext_addr,
                    CHUNK,
                    rw,
                    flags::MAP_SHARED | flags::MAP_FIXED,
                    Some((ext_file.as_raw_fd(), 0, true)),
                )
                .unwrap();
            assert_eq!(
                parent.ensure_arena_mirrored(ext_addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert_eq!(
                unsafe { ((host_seg_base + 16 * CHUNK) as *const u8).read_volatile() },
                0x5a
            );
            // Neighboring unified chunk still works via pure mprotect.
            let neigh = ext_addr + CHUNK;
            parent.mprotect(neigh, CHUNK, rw).unwrap();
            assert!(parent.vma_is_seg_memfd_for_test(neigh));
            unsafe {
                ((host_seg_base + 17 * CHUNK) as *mut u64).write_volatile(0x55aa_66bb_77cc_88dd);
            }
            let mut buf = [0u8; 8];
            parent.read(UserSlice::new(neigh, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x55aa_66bb_77cc_88dd);

            // 4. ENOMEM injection on a second segment's unified bind degrades cleanly without
            //    corrupting guest memory or leaking host state.
            let seg1_addr = BASE_SANDBOX + ARENA_SEG_SIZE;
            {
                let _enomem = EnomemInjectGuard::new(1);
                parent.mprotect(seg1_addr, CHUNK, rw).unwrap();
            }
            parent
                .write(
                    UserSlice::new(seg1_addr, 8),
                    &0x2468_ace0_1357_9bdfu64.to_le_bytes(),
                )
                .unwrap();
            parent.read(UserSlice::new(seg1_addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x2468_ace0_1357_9bdf);
        }

        // 5. trim_memory (reclaim_all_sleeping) collapses SparseSegLease slots and drops unified
        //    pins; full teardown returns ACTIVE_SEG_MEMFDS to baseline.
        let _ = reclaim_all_sleeping(&owners);
        owners.borrow_mut().remove(parent_rc.borrow().id);
        drop(parent_rc);
        crate::mm::release_unmapped();
        trim_idle_superblocks();
        assert_eq!(
            active_seg_memfd_count_for_test(),
            active_before,
            "ACTIVE_SEG_MEMFDS must return to baseline after CoW/mremap/ENOMEM/trim teardown"
        );
    }

    #[test]
    fn superblock_slot_bitmask_in_place_growth_and_blocked_fallback() {
        // 4 slots = 16 GiB synthetic superblock exercising alignment-free in-place growth.
        let base = 0x2000_0000_0000u64;
        let mut sb = Superblock::new(1, base, 2);
        // Occupy slot 0 ([0, 4 GiB)) so the second lease lands on odd slot 1 ([4 GiB, 8 GiB)).
        let b0 = sb.alloc(0).expect("slot 0");
        let b1 = sb.alloc(0).expect("slot 1");
        assert_eq!(b0, base);
        assert_eq!(b1, base + MIN_ARENA_SIZE);

        // Odd slot 1 must grow order 0 (4 GiB) -> order 1 (8 GiB) in-place ([4 GiB, 12 GiB))
        // while slot 0 stays live!
        assert!(sb.try_grow_in_place(b1, 0, 1));
        assert_eq!(sb.allocated_bytes, 12 << 30);

        // Occupy slot 3 ([12 GiB, 16 GiB)) so slot 1 cannot extend further to order 2 (16 GiB).
        let b3 = sb.alloc(0).expect("slot 3");
        assert_eq!(b3, base + 3 * MIN_ARENA_SIZE);
        assert!(!sb.try_grow_in_place(b1, 1, 2));

        // Release slot 0 + slot 3; slot 1 still cannot grow to order 2 because only 1 slot sits
        // to its right.
        sb.release(b0, 0);
        sb.release(b3, 0);
        assert!(!sb.try_grow_in_place(b1, 1, 2));
        assert_eq!(sb.allocated_bytes, 8 << 30);

        // Release slot 1 ([4 GiB, 12 GiB)): all 4 slots must coalesce cleanly back into 16 GiB.
        sb.release(b1, 1);
        assert_eq!(sb.allocated_bytes, 0);
        assert_eq!(sb.free_mask, 0b1111);
        assert_eq!(sb.alloc(2), Some(base));
    }

    #[test]
    fn retained_arena_slab_reuses_size_matched_slots_across_interleaved_sizes() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, _base) = new_arena_mm(&owners);
        let rw = prot::READ | prot::WRITE;
        let anon = flags::MAP_PRIVATE | flags::MAP_ANONYMOUS;
        let len_a = 16 * PAGE_SIZE; // 64 KiB
        let len_b = 32 * PAGE_SIZE; // 128 KiB
        {
            let mut mm = mm_rc.borrow_mut();
            let a1 = mm.mmap(0, len_a, rw, anon, None).unwrap();
            let b1 = mm.mmap(0, len_b, rw, anon, None).unwrap();
            // Touch and mirror both allocations so munmap retains them as PROT_NONE arena slabs.
            mm.write(UserSlice::new(a1, 8), &1u64.to_le_bytes())
                .unwrap();
            mm.write(UserSlice::new(b1, 8), &2u64.to_le_bytes())
                .unwrap();
            assert_eq!(
                mm.ensure_arena_mirrored(a1, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            assert_eq!(
                mm.ensure_arena_mirrored(b1, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            mm.munmap(a1, len_a).unwrap();
            mm.munmap(b1, len_b).unwrap();

            // Allocate in reverse order (a first, then b): find_retained_by_len must match each
            // size to its exact retained slot instead of missing due to interleaved munmap order.
            let a2 = mm.mmap(0, len_a, rw, anon, None).unwrap();
            let b2 = mm.mmap(0, len_b, rw, anon, None).unwrap();
            assert_eq!(
                a2, a1,
                "64 KiB unhinted anon mmap should reuse retained 64 KiB slab"
            );
            assert_eq!(
                b2, b1,
                "128 KiB unhinted anon mmap should reuse retained 128 KiB slab"
            );
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
        drop(mm_rc);
        crate::mm::release_unmapped();
        trim_idle_superblocks();
    }

    #[test]
    fn direct_arena_slab_backed_stack_and_heap_extend_past_initial_reserve() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !is_supported() {
            return;
        }
        let owners = new_owners();
        let (mm_rc, _base) = new_arena_mm(&owners);
        {
            let mut mm = mm_rc.borrow_mut();
            mm.map_stack(8 * PAGE_SIZE, 8 << 20).unwrap();
            mm.set_brk(0x2000_0000);

            // Initial small brk uses the pooled SLAB_INITIAL_RESERVE chunk (512 KiB).
            let b1 = mm.brk(0x2000_0000 + 4 * PAGE_SIZE, false);
            assert_eq!(b1, 0x2000_0000 + 4 * PAGE_SIZE);
            mm.write(
                UserSlice::new(0x2000_0000, 8),
                &0x1111_2222u64.to_le_bytes(),
            )
            .unwrap();
            assert_eq!(
                mm.ensure_arena_mirrored(0x2000_0000, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );

            // Growing past SLAB_INITIAL_RESERVE triggers extend_heap_reserve seamlessly and keeps
            // both the initial slab VMA and the extended heap VMA mirrored and readable.
            let target = 0x2000_0000 + SLAB_INITIAL_RESERVE + 16 * PAGE_SIZE;
            assert_eq!(mm.brk(target, false), target);
            let high_addr = 0x2000_0000 + SLAB_INITIAL_RESERVE + PAGE_SIZE;
            mm.write(UserSlice::new(high_addr, 8), &0x3333_4444u64.to_le_bytes())
                .unwrap();
            assert_eq!(
                mm.ensure_arena_mirrored(high_addr, prot::WRITE),
                ArenaMirrorOutcome::Mirrored
            );
            let mut lo_buf = [0u8; 8];
            let mut hi_buf = [0u8; 8];
            mm.read(UserSlice::new(0x2000_0000, 8), &mut lo_buf)
                .unwrap();
            mm.read(UserSlice::new(high_addr, 8), &mut hi_buf).unwrap();
            assert_eq!(u64::from_le_bytes(lo_buf), 0x1111_2222);
            assert_eq!(u64::from_le_bytes(hi_buf), 0x3333_4444);
        }
        owners.borrow_mut().remove(mm_rc.borrow().id);
        drop(mm_rc);
        crate::mm::release_unmapped();
        trim_idle_superblocks();
    }

    #[test]
    fn short_lived_exec_tracker_defers_promotes_and_separates_busybox_applets() {
        let mut owners = ArenaOwners::default();
        let busybox_ino = 42u64;
        let k_true = (busybox_ino, exec_argv_hash(&[b"/bin/true".to_vec()]));
        let k_sh = (busybox_ino, exec_argv_hash(&[b"/bin/sh".to_vec()]));
        let k_bb_true = (
            busybox_ino,
            exec_argv_hash(&[b"/bin/busybox".to_vec(), b"true".to_vec()]),
        );
        let k_bb_sh = (
            busybox_ino,
            exec_argv_hash(&[b"/bin/busybox".to_vec(), b"sh".to_vec()]),
        );
        assert_ne!(k_true, k_sh, "busybox symlinks must hash distinctly");
        assert_ne!(
            k_bb_true, k_bb_sh,
            "busybox applet argv[1] must hash distinctly"
        );

        let exit_stats = |key, exits, multithreaded, grew_arena| ExecExitStats {
            key,
            exits,
            multithreaded,
            grew_arena,
        };
        assert!(!owners.is_short_lived_exec(k_true));
        owners.record_exec_exit(exit_stats(k_true, 10, false, false), 500_000);
        assert!(
            !owners.is_short_lived_exec(k_true),
            "need EXEC_SHORT_MIN_EXITS=2"
        );
        owners.record_exec_exit(exit_stats(k_true, 12, false, false), 800_000);
        assert!(owners.is_short_lived_exec(k_true));
        assert!(!owners.is_short_lived_exec(k_sh));

        // Any long-running, multithreaded, or grown-arena invocation immediately clears deferral.
        owners.record_exec_exit(exit_stats(k_true, 200, false, false), 10_000_000);
        assert!(!owners.is_short_lived_exec(k_true));

        // Re-earn short-lived status, then verify clear_short_lived_exec clears it on promotion.
        owners.record_exec_exit(exit_stats(k_true, 5, false, false), 200_000);
        owners.record_exec_exit(exit_stats(k_true, 5, false, false), 200_000);
        assert!(owners.is_short_lived_exec(k_true));
        owners.clear_short_lived_exec(k_true);
        assert!(!owners.is_short_lived_exec(k_true));

        // Deferred layout keeps compact < 4 GiB VA layout while leaving direct_arena_eligible=false.
        let mut mm = Mm::new();
        mm.enable_direct_arena_layout_deferred();
        assert!(mm.is_compact_layout());
        assert!(!mm.is_direct_arena_eligible());
        assert!(mm.is_arena_promotable());
        assert_eq!(mm.stack_top(), STACK_TOP_DIRECT);
    }
}

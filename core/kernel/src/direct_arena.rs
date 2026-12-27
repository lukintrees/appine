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
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::rc::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use appine_engine::{PAGE_SIZE, prot};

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

/// Guard band kept `PROT_NONE` at both ends of every superblock and every buddy block
/// (`[0, 64 KiB)` and `[size - 64 KiB, size)`). Strictly greater than `ARENA_INLINE_IMM_MAX`
/// (`32 KiB`) so any out-of-bounds inline immediate offset or unaligned access traps cleanly inside
/// the faulting thread's own guard band without crossing into an adjacent buddy block or host VMA.
pub(crate) const GUARD_BYTES: u64 = 64 << 10;

/// Top of the guest user address space for Direct Arena eligible processes (`4 GiB - 64 KiB`),
/// fitting the initial stack cleanly inside the `4 GiB` baseline arena's usable interior.
pub(crate) const STACK_TOP_DIRECT: u64 = MIN_ARENA_SIZE - GUARD_BYTES;

/// Default load base for `ET_DYN` (PIE) executables in Direct Arena layout (`256 MiB`), leaving
/// `768 MiB` for the main executable and `brk` growth before the canonical `.so` window.
pub(crate) const ET_DYN_BASE_DIRECT: u64 = 256 << 20;

/// Minimum stack-gap clamp in Direct Arena layout (`256 MiB`).
pub(crate) const MIN_GAP_DIRECT: u64 = 256 << 20;

/// Maximum stack-gap clamp in Direct Arena layout (`384 MiB`), keeping `mmap_top >= 3.625 GiB -
/// 64 KiB > 3.5 GiB` even under `RLIMIT_STACK == unlimited` so every canonical `.so` slot fits.
pub(crate) const MAX_GAP_DIRECT: u64 = 384 << 20;

/// Canonical Build-ID `.so` placement window `[1 GiB, 3.5 GiB)` (`2.5 GiB`, 1,280 2 MiB slots).
pub(crate) const CANONICAL_LIB_START_DIRECT: u64 = 1 << 30;
pub(crate) const CANONICAL_LIB_END_DIRECT: u64 = (3 << 30) + (512 << 20);

/// Maximum size of a writable `PrivateFile` VMA eagerly materialized into a `memfd` for mirroring.
pub(crate) const WRITABLE_FILE_MEMFD_MAX: u64 = 64 << 20;

/// Default soft VA budget on 39-bit hosts (`128 GiB`, matching the proven `4 x 32 GiB` footprint
/// while serving up to 32 concurrent `4 GiB` arenas).
const POOL_SOFT_CAP_39BIT: u64 = 128 << 30;

/// Default soft VA budget on 48-bit hosts (`256 GiB`).
const POOL_SOFT_CAP_48BIT: u64 = 256 << 30;

/// Total user VA space on 39-bit ARM64 Android kernels (`512 GiB`).
const HOST_VA_LIMIT_39BIT: u64 = 1 << 39;

/// Minimum host VA headroom kept free on 39-bit hosts before reserving an additional superblock.
const HOST_VA_HEADROOM_FLOOR_39BIT: u64 = 128 << 30;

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
fn max_arena_size() -> u64 {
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
    /// Present when backed by a sub-allocated extent inside a pooled [`SlabChunk`].
    pub(crate) slab: Option<MemfdSlabLease>,
}

/// Size of each reusable pooled anonymous `memfd` slab chunk (`16 MiB`).
const SLAB_CHUNK_BYTES: usize = 16 << 20;
/// Maximum single allocation served from [`MEMFD_SLAB_POOL`] (`2 MiB`); larger VMAs use a
/// dedicated `memfd` so huge mappings never fragment slab chunks.
const SLAB_MAX_ALLOC: usize = 2 << 20;
/// Maximum number of slab chunks kept in the pool (`16 * 16 MiB = 256 MiB` VA cap).
const SLAB_MAX_CHUNKS: usize = 16;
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
    Dedicated { fd: Arc<OwnedFd>, base: NonNull<u8> },
}

impl MemfdAlloc {
    #[inline]
    pub(crate) fn base(&self) -> NonNull<u8> {
        match self {
            Self::Slab(lease) => lease.base(),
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

struct Superblock {
    id: usize,
    /// Start of the usable buddy interior (flanked by `[base - GUARD_BYTES, base)` and
    /// `[base + size, base + size + GUARD_BYTES)` outer `PROT_NONE` guards).
    base: u64,
    /// Power-of-two size (`order_size(max_order)`).
    size: u64,
    max_order: usize,
    /// Disjoint free buddy block offsets relative to `base`, per order `0..=max_order`.
    free: [BTreeSet<u64>; NUM_ORDERS],
    allocated_bytes: u64,
    poisoned_bytes: u64,
}

impl Superblock {
    fn new(id: usize, base: u64, max_order: usize) -> Self {
        let mut free: [BTreeSet<u64>; NUM_ORDERS] = Default::default();
        free[max_order].insert(0);
        Self {
            id,
            base,
            size: order_size(max_order),
            max_order,
            free,
            allocated_bytes: 0,
            poisoned_bytes: 0,
        }
    }

    /// Smallest order `>= want_order` that currently has at least one free block.
    fn smallest_free_order(&self, want_order: usize) -> Option<usize> {
        if want_order > self.max_order {
            return None;
        }
        (want_order..=self.max_order).find(|&ord| !self.free[ord].is_empty())
    }

    fn alloc(&mut self, want_order: usize) -> Option<u64> {
        let mut ord = self.smallest_free_order(want_order)?;
        let off = self.free[ord].pop_first()?;
        while ord > want_order {
            ord -= 1;
            self.free[ord].insert(off + order_size(ord));
        }
        self.allocated_bytes += order_size(want_order);
        Some(self.base + off)
    }

    fn release(&mut self, base: u64, order: usize) {
        let size = order_size(order);
        debug_assert!(base >= self.base && base + size <= self.base + self.size);
        debug_assert!(self.allocated_bytes >= size);
        self.allocated_bytes -= size;
        let mut off = base - self.base;
        let mut ord = order;
        while ord < self.max_order {
            let buddy_off = off ^ order_size(ord);
            if self.free[ord].remove(&buddy_off) {
                off = off.min(buddy_off);
                ord += 1;
            } else {
                break;
            }
        }
        let inserted = self.free[ord].insert(off);
        debug_assert!(inserted, "double release of buddy block {base:#x}");
    }

    fn mark_poisoned(&mut self, order: usize) {
        let size = order_size(order);
        debug_assert!(self.allocated_bytes >= size);
        self.allocated_bytes -= size;
        self.poisoned_bytes += size;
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

/// Overwrites `[addr, addr + len)` inside a reserved Direct Arena window with `PROT_NONE`.
fn reset_prot_none(addr: u64, len: u64) -> bool {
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
        // Best-fit across superblocks: prefer the smallest free order >= want_order so larger
        // coalesced blocks stay intact for elastic growth.
        let (sb_idx, _) = self
            .superblocks
            .iter()
            .enumerate()
            .filter_map(|(i, sb)| sb.smallest_free_order(want_order).map(|ord| (i, ord)))
            .min_by_key(|&(_, ord)| ord)?;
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
const RETAINED_MAX_ENTRIES: usize = 8;
/// Maximum total bytes of retained `PROT_NONE` slab arena mappings per `ArenaLease` (`512 KiB`).
const RETAINED_MAX_BYTES: u64 = 512 * 1024;

struct RetainedArenaSlab {
    len: u64,
    fd: i32,
    fd_offset: u64,
    seq: u64,
    owner: Arc<dyn Any + Send + Sync>,
}

/// Exclusive ownership of one power-of-two buddy-allocated Direct Arena window (`[base, base +
/// size)` with usable mirror interior `[GUARD_BYTES, size - GUARD_BYTES)`).
///
/// Tracks mirrored `[start, end)` guest VA intervals so teardown (`Drop`) and `unmirror` only
/// remap intervals that were actually mirrored back to `PROT_NONE`, never `munmap`ping the
/// reserved superblock. Also holds a small bounded cache of recently unmapped slab-backed
/// `PROT_NONE` mappings so hot `mmap`/`munmap` churn reuses the existing host VMA via `mprotect(2)`
/// instead of `mmap(MAP_FIXED)` + `fallocate(FALLOC_FL_PUNCH_HOLE)`.
pub(crate) struct ArenaLease {
    sb_id: usize,
    base: u64,
    size: u64,
    order: usize,
    /// Disjoint sorted `[start, end)` guest VA intervals currently mapped non-`PROT_NONE`,
    /// paired with their active host `PROT_*` bits.
    mirrored: RefCell<BTreeMap<u64, (u64, libc::c_int)>>,
    /// Disjoint from `mirrored`: recently unmapped slab-backed `MAP_SHARED` `PROT_NONE` mappings
    /// (already zeroed) ready for O(1) `mprotect` reuse at the same guest VA.
    retained: RefCell<BTreeMap<u64, RetainedArenaSlab>>,
    retained_bytes: RefCell<u64>,
    retained_seq: RefCell<u64>,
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
        Some(Self {
            sb_id,
            base,
            size,
            order,
            mirrored: RefCell::new(BTreeMap::new()),
            retained: RefCell::new(BTreeMap::new()),
            retained_bytes: RefCell::new(0),
            retained_seq: RefCell::new(0),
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

    /// Exclusive upper bound of the mirrorable guest VA interior (`size - GUARD_BYTES`).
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

    /// Mirrors `[gva, gva + len)` from `fd` at `fd_offset` into `[base + gva, base + gva + len)`.
    /// Enforces the shared-boundary `GUARD_BYTES` invariant (`[GUARD_BYTES, size - GUARD_BYTES)`).
    /// Returns `true` on success.
    pub(crate) fn mirror_fd(
        &self,
        gva: u64,
        len: u64,
        fd: i32,
        fd_offset: u64,
        guest_prot: u32,
        shared: bool,
    ) -> bool {
        if len == 0
            || gva < GUARD_BYTES
            || !gva.is_multiple_of(PAGE_SIZE)
            || !len.is_multiple_of(PAGE_SIZE)
        {
            return false;
        }
        let Some(end) = gva.checked_add(len) else {
            return false;
        };
        if end > self.usable_end() {
            return false;
        }
        let hp = Self::host_prot(guest_prot);
        if hp == 0 {
            return self.unmirror(gva, len);
        }
        let target = (self.base + gva) as *mut libc::c_void;
        if shared {
            let is_hit = self
                .retained
                .borrow()
                .get(&gva)
                .is_some_and(|e| e.len == len && e.fd == fd && e.fd_offset == fd_offset);
            if is_hit {
                // Keep the entry tracked in `retained` until `mprotect` succeeds; on failure we
                // fall through to `evict_retained_overlapping` so the mapping is never left
                // untracked in the arena.
                // SAFETY: `[target, target + len)` is a live retained `MAP_SHARED` mapping inside
                // this lease's usable interior and `hp` never grants EXEC.
                let rc = unsafe { libc::mprotect(target, len as usize, hp) };
                if rc == 0 {
                    let removed = self.retained.borrow_mut().remove(&gva).unwrap();
                    *self.retained_bytes.borrow_mut() -= removed.len;
                    drop(removed.owner);
                    self.note_mirrored(gva, end, hp);
                    return true;
                }
            }
        }
        if !self.evict_retained_overlapping(gva, end) {
            return false;
        }
        let flags = if shared {
            libc::MAP_SHARED | libc::MAP_FIXED
        } else {
            libc::MAP_PRIVATE | libc::MAP_FIXED
        };
        // SAFETY: `[self.base + gva, self.base + end)` lies within this lease's usable interior,
        // `fd` is a valid descriptor supplied by the caller, and `hp` never grants EXEC.
        let ptr = unsafe {
            libc::mmap(
                target,
                len as usize,
                hp,
                flags,
                fd,
                fd_offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return false;
        }
        self.note_mirrored(gva, end, hp);
        true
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
        if !self.evict_retained_overlapping(gva, end) || !self.evict_retained_for_budget(len) {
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
        self.remove_mirrored(gva, end);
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

    /// Removes `[lo, hi)` from the `mirrored` interval map without issuing host syscalls.
    fn remove_mirrored(&self, lo: u64, hi: u64) {
        let mut map = self.mirrored.borrow_mut();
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

    /// Evicts any retained `PROT_NONE` slab mappings overlapping `[gva, gva + len)`.
    /// Returns `false` if any `reset_prot_none` syscall failed (caller should demote the arena).
    pub(crate) fn evict_retained_range(&self, gva: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let lo = gva.max(GUARD_BYTES);
        let Some(end) = gva.checked_add(len).map(|e| e.min(self.usable_end())) else {
            return true;
        };
        if lo < end {
            return self.evict_retained_overlapping(lo, end);
        }
        true
    }

    fn finish_evict_retained(&self, evicted: Vec<(u64, RetainedArenaSlab)>) -> bool {
        let mut ok = true;
        for (s, entry) in evicted {
            if reset_prot_none(self.base + s, entry.len) {
                drop(entry.owner);
            } else {
                ok = false;
                *self.retained_bytes.borrow_mut() += entry.len;
                self.retained.borrow_mut().insert(s, entry);
            }
        }
        ok
    }

    fn evict_retained_overlapping(&self, lo: u64, hi: u64) -> bool {
        let evicted: Vec<(u64, RetainedArenaSlab)> = {
            let mut ret = self.retained.borrow_mut();
            if ret.is_empty() {
                return true;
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

    fn evict_retained_for_budget(&self, incoming_len: u64) -> bool {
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

    /// Changes host protection on **already-mirrored** sub-intervals of `[gva, gva + len)`.
    /// Unmirrored (`PROT_NONE`) sub-intervals are left untouched so anonymous guard pages are
    /// never accidentally exposed without backing!
    ///
    /// Returns `true` if every required host protection update succeeded, or `false` if any
    /// `mprotect`/`unmirror` syscall failed (caller must demote the arena on `false`).
    pub(crate) fn protect(&self, gva: u64, len: u64, guest_prot: u32) -> bool {
        if len == 0 {
            return true;
        }
        let lo = gva.max(GUARD_BYTES);
        let end = gva.saturating_add(len).min(self.usable_end());
        if lo >= end {
            return true;
        }
        let hp = Self::host_prot(guest_prot);
        if hp == 0 {
            return self.unmirror(lo, end - lo);
        }
        let mut updated = Vec::new();
        let mut ok = true;
        {
            let map = self.mirrored.borrow();
            let first = map.range(..=lo).next_back().map_or(lo, |(&s, _)| s);
            for (&s, &(e, old_hp)) in map.range(first..end) {
                let sub_lo = lo.max(s);
                let sub_hi = end.min(e);
                if sub_lo < sub_hi && old_hp != hp {
                    // SAFETY: `[self.base + sub_lo, self.base + sub_hi)` is a currently mirrored
                    // sub-interval inside this lease's usable interior.
                    let rc = unsafe {
                        libc::mprotect(
                            (self.base + sub_lo) as *mut libc::c_void,
                            (sub_hi - sub_lo) as usize,
                            hp,
                        )
                    };
                    if rc == 0 {
                        updated.push((sub_lo, sub_hi));
                    } else {
                        ok = false;
                    }
                }
            }
        }
        for (sub_lo, sub_hi) in updated {
            self.note_mirrored(sub_lo, sub_hi, hp);
        }
        ok
    }

    /// Unmaps mirrored sub-intervals of `[gva, gva + len)` back to `PROT_NONE`, preserving the
    /// underlying buddy reservation.
    ///
    /// Returns `true` if every overlapping interval was reset to `PROT_NONE`. Any interval whose
    /// `mmap(MAP_FIXED)` fails is kept in `self.mirrored` and `false` is returned so the caller
    /// can demote the arena.
    pub(crate) fn unmirror(&self, gva: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        let lo_bound = gva.max(GUARD_BYTES);
        let end = gva.saturating_add(len).min(self.usable_end());
        if lo_bound >= end {
            return true;
        }
        let mut ok = self.evict_retained_overlapping(lo_bound, end);
        let mut map = self.mirrored.borrow_mut();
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
            if lo < hi && !reset_prot_none(self.base + lo, hi - lo) {
                ok = false;
                continue;
            }
            map.remove(&s);
            if s < lo {
                map.insert(s, (lo, hp));
            }
            if hi < e {
                map.insert(hi, (e, hp));
            }
        }
        ok
    }

    /// Resets the usable interior `[GUARD_BYTES, size - GUARD_BYTES)` back to a single `PROT_NONE`
    /// mapping (merging with the untouched `64 KiB` guard bands to collapse host VMA count to 1)
    /// and wipes all mirrored and retained mappings.
    ///
    /// Returns `true` on success; on `MAP_FAILED`, leaves `self.mirrored` and `self.retained`
    /// intact and returns `false` so `Drop` leaks the poisoned block rather than recycling it.
    fn unmirror_all(&self) -> bool {
        if self.mirrored.borrow().is_empty() && self.retained.borrow().is_empty() {
            return true;
        }
        if !reset_prot_none(self.base + GUARD_BYTES, self.size - 2 * GUARD_BYTES) {
            return false;
        }
        let retained = {
            let mut ret = self.retained.borrow_mut();
            *self.retained_bytes.borrow_mut() = 0;
            std::mem::take(&mut *ret)
        };
        drop(retained);
        self.mirrored.borrow_mut().clear();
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
        let map = self.mirrored.borrow();
        let mut cur = gva;
        let first = map.range(..=gva).next_back().map_or(gva, |(&s, _)| s);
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

    fn note_mirrored(&self, mut lo: u64, mut hi: u64, hp: libc::c_int) {
        let mut map = self.mirrored.borrow_mut();
        let first = map.range(..lo).next_back().map_or(lo, |(&s, _)| s);
        let overlaps: Vec<(u64, u64, libc::c_int)> = map
            .range(first..=hi)
            .filter(|&(&s, &(e, _))| e >= lo && s <= hi)
            .map(|(&s, &(e, old_hp))| (s, e, old_hp))
            .collect();
        for (s, e, old_hp) in overlaps {
            if e == lo && old_hp != hp {
                continue;
            }
            if s == hi && old_hp != hp {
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
}

impl Drop for ArenaLease {
    fn drop(&mut self) {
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

/// Per-`Kernel` (BKL-only) tracker of live `Mm`s currently holding Direct Arena leases, enabling
/// eviction of sleeping (`!in_guest`) owners when a newly launched or growing workload needs a
/// buddy block.
#[derive(Default)]
pub(crate) struct ArenaOwners {
    owners: Vec<OwnerEntry>,
}

struct OwnerEntry {
    mm_id: u64,
    mm: Weak<crate::cell::RefCell<Mm>>,
    seq: u64,
}

static OWNER_SEQ: AtomicU64 = AtomicU64::new(1);

impl ArenaOwners {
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

    /// Acquires a `size`-byte buddy arena lease, or evicts sleeping (`!any_user_in_guest`) owners
    /// with `mm_id != requester_id` in oldest-seq order until a `size`-byte block becomes
    /// available (including via buddy coalescing) or no sleeping victim remains.
    pub(crate) fn acquire_or_evict(&mut self, requester_id: u64, size: u64) -> Option<ArenaLease> {
        // Prune dropped Mms and entries that already self-demoted (no longer hold an arena).
        self.owners.retain(|e| {
            let Some(rc) = e.mm.upgrade() else {
                return false;
            };
            rc.try_borrow()
                .map_or(true, |mm| mm.direct_arena_base() != 0)
        });
        loop {
            if let Some(lease) = ArenaLease::try_acquire(size) {
                return Some(lease);
            }
            // Pick oldest sleeping owner (0 threads currently in guest mode) still holding a lease.
            let victim_pos = self
                .owners
                .iter()
                .enumerate()
                .filter(|(_, e)| e.mm_id != requester_id)
                .filter_map(|(i, e)| {
                    let rc = e.mm.upgrade()?;
                    let mm = rc.try_borrow().ok()?;
                    (mm.direct_arena_base() != 0 && !mm.any_user_in_guest()).then_some((i, e.seq))
                })
                .min_by_key(|&(_, seq)| seq)
                .map(|(i, _)| i)?;
            let victim = self.owners.remove(victim_pos);
            if let Some(rc) = victim.mm.upgrade()
                && let Ok(mut mm) = rc.try_borrow_mut()
            {
                mm.demote_direct_arena();
            }
        }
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
    {
        let mut pool = MEMFD_SLAB_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lease) = pool.alloc_existing(len) {
            return Ok(MemfdAlloc::Slab(lease));
        }
        if pool.chunks.len() >= SLAB_MAX_CHUNKS {
            drop(pool);
            return alloc_dedicated_memfd(len);
        }
    }
    let (fd, base) = alloc_memfd_region(SLAB_CHUNK_BYTES)?;
    let mut pool = MEMFD_SLAB_POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.chunks.len() >= SLAB_MAX_CHUNKS {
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

/// Reclaims pages in `[used_start, used_end)` of a released slab extent via `FALLOC_FL_PUNCH_HOLE`
/// (with `MADV_REMOVE` and zero-fill fallbacks) and returns the extent to [`MEMFD_SLAB_POOL`].
pub(crate) fn release_memfd_slab(lease: MemfdSlabLease, used_start: usize, used_end: usize) {
    let page = appine_hal::page_size();
    if used_start < used_end {
        let end = used_end.min(lease.len);
        let start = used_start.min(end) & !(page - 1);
        let aligned_end = end.next_multiple_of(page).min(lease.len);
        if start < aligned_end {
            let discard_len = aligned_end - start;
            let file_off = (lease.offset + start) as u64;
            let punched = appine_hal::punch_hole(lease.chunk.fd.as_raw_fd(), file_off, discard_len as u64)
                    .is_ok()
                    // SAFETY: `lease` owns `[lease.offset, lease.offset + lease.len)` exclusively
                    // and `[start, start + discard_len)` is page-aligned within it.
                    || unsafe {
                        let ptr = NonNull::new_unchecked(lease.base().as_ptr().add(start));
                        appine_hal::remove(ptr, discard_len).is_ok()
                    };
            if !punched {
                // SAFETY: `lease` owns `[lease.offset, lease.offset + lease.len)` exclusively.
                unsafe {
                    std::ptr::write_bytes(lease.base().as_ptr().add(start), 0, discard_len);
                }
            }
        }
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
        assert_eq!(pool.superblocks[0].free[3].len(), 1);

        // Best-fit check: allocating 4 GiB should take from sb #2 (already split to 4G/8G/16G)
        // rather than splitting sb #1's pristine 32 GiB block!
        let tenth = pool
            .try_acquire_with(MIN_ARENA_SIZE, reserve_ok, || Some(362 << 30))
            .expect("best-fit 4G");
        assert_eq!(
            tenth.0, ninth.0,
            "best-fit must reuse already-split superblock #2"
        );
        assert_eq!(
            pool.superblocks[0].free[3].len(),
            1,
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
        assert!(!lease.mirror_fd(0, PAGE_SIZE, raw, 0, prot::READ, false));
        assert!(!lease.mirror_fd(
            GUARD_BYTES - PAGE_SIZE,
            PAGE_SIZE,
            raw,
            0,
            prot::READ,
            false
        ));
        // High guard [size - GUARD_BYTES, size) must be rejected by mirror_fd.
        assert!(!lease.mirror_fd(
            MIN_ARENA_SIZE - GUARD_BYTES,
            PAGE_SIZE,
            raw,
            0,
            prot::READ,
            false
        ));
        assert!(!lease.mirror_fd(
            MIN_ARENA_SIZE - GUARD_BYTES - PAGE_SIZE,
            2 * PAGE_SIZE,
            raw,
            0,
            prot::READ,
            false
        ));
        // Exact interior edges must succeed.
        assert!(lease.mirror_fd(GUARD_BYTES, PAGE_SIZE, raw, 0, prot::READ, false));
        assert!(lease.mirror_fd(
            MIN_ARENA_SIZE - GUARD_BYTES - PAGE_SIZE,
            PAGE_SIZE,
            raw,
            0,
            prot::READ,
            false
        ));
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

        // 1b. mremap in-place growth (`grow_tail`) crossing 8 GiB - 64 KiB grows 8 GiB -> 16 GiB
        //     without dropping code_space.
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
            // Grow the reserved anonymous VMA in place (`may_move = false`) across 8 GiB - 64 KiB
            // via `Mm::grow_tail`.
            let grown = mm
                .mremap(a, 2 * PAGE_SIZE, 4 * PAGE_SIZE, false, None)
                .unwrap();
            assert_eq!(grown, grow_base);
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

        // 3b. Unhinted bottom-up spillover > 4 GiB from a 4 GiB arena grows elastically (4G -> 16G).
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
            // [4 GiB, 8 GiB) needs 8 GiB + 64 KiB guard -> 16 GiB buddy block!
            assert_eq!(mm.direct_arena_size(), 16 << 30);
            drop(mm);
            owners.borrow_mut().remove(spill_rc.borrow().id);
        }

        // 4. Mapping past max_arena_size() - GUARD_BYTES cleanly demotes to Tier 1.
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
            assert_eq!(mm.direct_arena_base(), 0);
            assert!(gens.space.load(Ordering::SeqCst) > space_gen0);
            // Existing data remains intact through soft-MMU after demotion.
            let mut buf = [0u8; 8];
            mm.read(UserSlice::new(low_addr, 8), &mut buf).unwrap();
            assert_eq!(u64::from_le_bytes(buf), 0x1111_2222_3333_4444);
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
    fn mapping_above_max_arena_demotes_and_idle_eviction_reclaims_block() {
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

            // Mapping past max_arena_size() must cleanly demote off Direct Arena.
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
            assert_eq!(mm.direct_arena_base(), 0);
            assert!(mm.generations().space.load(Ordering::SeqCst) > gen_before);
        }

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
        lease.note_mirrored(a, b, libc::PROT_READ);
        lease.note_mirrored(b, c, libc::PROT_READ | libc::PROT_WRITE);
        assert_eq!(lease.mirrored.borrow().len(), 2);

        // Downgrading [b, c) to PROT_READ must coalesce with left-adjacent [a, b).
        lease.note_mirrored(b, c, libc::PROT_READ);
        let map = lease.mirrored.borrow();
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
            MemfdAlloc::Dedicated { .. } => panic!("64 KiB should allocate from slab pool"),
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
            MemfdAlloc::Dedicated { .. } => panic!("64 KiB should reuse slab pool"),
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
            MemfdAlloc::Slab(_) => panic!("allocation > SLAB_MAX_ALLOC must use dedicated memfd"),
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

            // 1. Entry-count cap (RETAINED_MAX_ENTRIES = 8) using 10 distinct 16 KiB VMAs
            //    separated by guard pages so each maps at a distinct address.
            let mut addrs = Vec::new();
            for _ in 0..10 {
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

            // 2. Byte budget cap (RETAINED_MAX_BYTES = 512 KiB): parking three isolated 256 KiB
            //    slabs at disjoint addresses evicts all smaller entries + the oldest 256 KiB slab,
            //    leaving exactly 2 entries (512 KiB).
            let mut big = Vec::new();
            for i in 0..3u64 {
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
                2,
                "three 256 KiB slabs must evict oldest to stay within 512 KiB byte cap"
            );

            // 3. PROT_EXEC-only mmap over a retained VA must evict it rather than leaving it pinned.
            let target = big[2];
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
                1,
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
                0,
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
            assert_eq!(mm.arena_retained_count_for_test(), 1);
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
                0,
                "short file mapping must evict retained entry across full VMA length"
            );
        }

        owners.borrow_mut().remove(mm_rc.borrow().id);
    }
}

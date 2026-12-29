# Venus GPU bridge and :venus service (android/gpu) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/gpu"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on android/gpu made before it was split from android/native keep their `android/native` tags and live in `.agents/decisions/android/native.md`: D33, the GpuService portion of D34, the GPU/mapper portion of D45, the decoder/worker/renderer parts of D57, and D56, D58–D60, D65–D67.

## Active

### D1: Venus GPU bridging, `:venus` worker IPC, and AHB dma-buf emulation have their own maintenance boundary

- **What**: `android/gpu` owns `hosts/android/src/gpu.rs`, `hosts/android/gpu/` (excluding `CMakeLists.txt`, which stays in `android/build`), and `GpuService.kt`, while pre-split decisions remain in `.agents/decisions/android/native.md`.
- **Why**: Venus GPU bridging, virglrenderer patches, AHB dma-buf emulation, and C decoder/worker tests grew into a self-contained subsystem representing ~64.5% of the oversized `android/native` map with zero non-sweeping co-change.
- **Tradeoffs**: Cross-boundary work touching `Native.start` wiring or EGL AHB import (`android/native`), virglrenderer build rules (`android/build`), or guest PRIME/render-node ioctls (`kernel/files`) spans two maps.
- **Watch out**: Physical Adreno/Mali gralloc, coherency, and reverse-route behaviors remain under `To verify` in `.agents/maps/android/gpu.md`, whose stale `not yet created; ` `See`-line marker was removed in `a1dc6e27` while preserving its `2026-12-24`/`2026-12-26` verification markers.
- **Source**: 00d2f8df; a1dc6e27

### D2: Zero-copy GPU backing-FD extraction hardens `SCM_RIGHTS` parsing and validates host page alignment

- **What**: `mapper.c` extracts `host_page_size()`, retries `recvmsg` on `EINTR`, drains and closes all received FDs on `MSG_CTRUNC` or EOF, bounds-checks `cmsg_len` and control-buffer limits with `memcpy`, fixes signed `off_t` comparisons, picks the closest-matching `mmap`-able FD without leaking unchosen FDs, restricts `VIRGL_RESOURCE_FD_SHM` `out_fd` to host-page-aligned sizes, and unifies `map_blob` failure cleanup, while `gpu.rs` routes `OwnedFd` wrapping through `owned_fd_opt` and validates `Backing`/`AndroidMapping::backing_fd` with `Backing::backing_fd_for` and `gpu::valid_backing_fd`.
- **Why**: Unhardened `appine_ahb_extract_dmabuf_fd` could leak FDs or mishandle truncated control messages, hardcoded 4 KiB probing, and exported unaligned `VIRGL_RESOURCE_FD_SHM` FDs, while duplicated page-size/FD helpers obscured ownership ordering.
- **Tradeoffs**: Rejects truncated control messages and non-host-page-aligned shared-memory resources more strictly instead of attempting best-effort zero-copy export.
- **Watch out**: Vendor AHB implementations sending more FDs than fit in the control buffer fail closed via `MSG_CTRUNC` drain and fall back to non-zero-copy paths.
- **Source**: 5fbcb237, 9702ecdc

### D3: `:venus` worker IPC aligns inline/stack command buffers, `android-blob.patch` uses 64-bit alignment, and dma-buf fallback logging rate-limits per memory type

- **What**: `worker.c` uses a named `struct gpu_packet` with `offsetof` alignment assertions (`== sizeof(struct gpu_request)` and `% 8 == 0`) and `_Alignas(max_align_t)` on `submit_commands`'s `stack_buf[4096]`, `android-blob.patch` switches to `align64`, `dmabuf.patch` rate-limits AHB memory-type fallback logging per guest memory type via an atomic `uint32_t` bitmask, and `decoder_test.c`/`worker_test.c` verify image-only, mixed, and `VkMemoryAllocateFlagsInfo`-chained dedicated `pNext` structures plus full-payload, boundary (`4096`/`4097` B), multi-chunk heap, and malformed/fd-carrying `GPU_SUBMIT` cases.
- **Why**: Explicit alignment guarantees prevent pointer-alignment bugs in Venus blob storage and 32-bit `align()` overflow on large android-blob sizes, per-type bitmask rate-limiting preserves diagnostics across distinct memory types, and boundary C tests lock down `pNext` unlinking and worker packet framing.
- **Tradeoffs**: Adds test helpers (`fake_host_last_alloc_had_flags`) and a 24 KiB buffer in `worker_test.c`, slightly extending C test runtime.
- **Watch out**: `dmabuf.patch`'s `1u << index` bitmask assumes `index < 32` (enforced by `appine_dmabuf_import_memory_type` capping `count` at 32) and `_Alignas(max_align_t)` requires C11 `<stddef.h>`.
- **Source**: 1bec8bac, 93ffda40

### D4: `GpuService` exposes `GET_PID`, elevates `appine-venus` priority, and refcounts active `:venus` PIDs for ADPF

- **What**: `GpuService` handles `GET_PID` (`FIRST_CALL_TRANSACTION + 1`), sets `appine-venus` to `THREAD_PRIORITY_URGENT_DISPLAY`, and maintains a synchronized refcounted `VenusPidRegistry` (`GpuService.venusPid`) updated by `GpuConnection.onServiceConnected` only after oneway `CONNECT` succeeds and `ready.countDown()` runs.
- **Why**: Same-UID cross-process ADPF sessions need the active `:venus` PID without delaying renderer startup or clearing the PID when short-lived probe connections close.
- **Tradeoffs**: `GpuService.venusPid` becomes visible slightly after `CONNECT` completes rather than before the first socket write, relying on ADPF thread-sync retries to pick up `:venus` threads.
- **Watch out**: If `:venus` stalls inside Vulkan driver calls when `GET_PID` runs, the direct Binder callback thread blocks briefly even though `awaitConnected` is already unblocked.
- **Source**: 6c6a266a

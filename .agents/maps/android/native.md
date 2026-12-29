# android/native Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/native.md` for the paired decision history.
>
> Verified: 2026-12-27 (full refresh: direct source inspection across hosts/android, MainApplication.kt, Native.kt, MicrophonePermission.kt, and wayland/kernel interfaces; 16 adversarial claims independently verified — 13 confirmed, 3 partial patched)
>
> Maintained: 2026-12-29 (targeted verification only since the full mapping; latest change: added optional dbtCacheDir parameter to Native.start forwarding to MachineOptions::dbt_cache_dir)

## Responsibilities

Provides the Android native host crate (`hosts/android`), its Kotlin/JNI bridge (`MainApplication`, `Native`, `MicrophonePermission`), and the static guest `xdg-open` browser helper (`hosts/android/open-url.c`). The crate implements the Android `Machine` lifecycle, SAF `Store` / document-browser bridge, rootfs tarball/backup import-export, network route configuration, consolidated `pollBatch` polling, NDK `libaaudio` playback/capture with automatic reconnect, EGL 1.4 / OpenGL ES 3.0 Wayland presentation with zero-copy `AHardwareBuffer` (`dmabuf`) import and CPU fallback, Choreographer VSync phase/ADPF pacing, and thread-priority / ADPF TID selection (`android/gpu` owns `:venus` / Vulkan / Venus rendering in `hosts/android/src/gpu.rs` and `hosts/android/gpu/`).

## Key types

### JNI bridge, machine registry, and sessions

- `io.github.mthli.appine.MainApplication` — Android `Application` subclass that returns early when `getProcessName() == "$packageName:venus"` and otherwise initializes `GpuService.app`, `MicrophonePermission`, `Privacy`, and `Diagnostics`.
- `io.github.mthli.appine.Native` — Kotlin `internal object` loading `libappine.so`, invoking `init(BuildConfig.DEBUG)`, and declaring all 79 `@JvmStatic external` JNI methods plus `readDisplayWindows`, `readPortMappings`, `poll`, `PollBatch`, and `POWER_*` constants (`POWER_NONE = 0`, `POWER_REBOOT = 1`, `POWER_HALT = 2`, `POWER_OFF = 3`).
- `RegisteredMachine` — `MACHINES` map entry pairing `Arc<Machine>`, `has_gpu: bool`, and `display: Option<Arc<AndroidDisplay>>`.
- `ActiveStoreSession` / `StoreSessionGuard` — Thread-local raw `*const Store` session with an `in_use` re-entrancy guard dropped on return from `withStore`.
- `AdpfWorkloadFns` — `OnceLock`-cached `dlsym(RTLD_DEFAULT, ...)` pointers for Android 16+ (API 36+) `APerformanceHint_borrowSessionFromJava`, `APerformanceHint_notifyWorkloadIncrease`, and `APerformanceHint_notifyWorkloadReset`.

### Audio (`hosts/android/src/audio.rs`)

- `AndroidAudioBackend` — `AudioBackend` holding `Option<PermissionBridge>`, `shutdown: Arc<AtomicBool>`, `ReconnectQueue`, lazily spawned `"audio-reconnect"` worker thread, and `Weak<AndroidAudioStream>` registry.
- `AndroidAudioStream` / `StreamSlot` / `NativeStream` — `AudioStream` wrapping `Mutex<StreamSlot>` (`native: Option<NativeStream>`, `closed: bool`), `Arc<SharedRing>`, and `reconnect_pending: AtomicBool`; `NativeStream` (`Send`) stops, closes, and frees `CallbackCtx` on `Drop`.
- `CallbackCtx` — Heap-allocated `userData` passed to AAudio callbacks (`ring`, `direction`, `use_i16`, `channels`, `owner: Weak<AndroidAudioStream>`).
- `PermissionBridge` / `MicrophonePermission` — Cached `JavaVM` + `GlobalRef` to `io/github/mthli/appine/MicrophonePermission`, calling `@JvmStatic granted(): Boolean` (`android.Manifest.permission.RECORD_AUDIO`).

### Display, EGL, dma-buf import, and ADPF (`hosts/android/src/display*.rs`)

- `AndroidDisplay` / `DisplayShared` / `RenderOptions` / `RenderState` — `DisplayBackend` coordinating `Arc<Compositor>`, startup flags (`dmabuf`, `stats: dmabuf || property_is_one("debug.appine.display.stats")`), listener `GlobalRef`, lock-free VSync/input/TID atomics, `PerfTracker`, `SurfaceMetrics`, and `Condvar`-guarded `RenderState` for `"appine-gles"`.
- `AndroidDisplaySink` — `DisplaySink` routing `request_frame`, `request_vsync`, `on_windows_changed`, `on_ime_state`, and `on_guest_clipboard` to `DisplayShared` / JNI.
- `GlRenderer` / `SurfaceTex` / `PresentedScene` — `"appine-gles"` EGL 1.4 / ES 3.0 renderer holding EGL handles, `Option<NativeWindowHandle>` (`ANativeWindow` RAII wrapper), shader program, VAO/VBO, dual-slot `SurfaceTex` ping-pong map, 16x16 fallback cursor texture, CPU `scratch`, `last_presented` deduplication snapshot, `Option<DmabufImport>`, and `Option<FrameStats>`.
- `EglWindowOps` / `EglWindow` (`display::surface_reattach`) — Testable EGL surface lifecycle trait for `reattach_window_surface`.
- `vsync_phase::{VsyncPhaseTracker, VsyncPerfTracker, VsyncPerfInput, VsyncTickOutcome}` — Monotonic VSync/presentation sequencer (`IDLE_VSYNC_KEEPALIVE = 3`) and ADPF pacing filter (`INPUT_ACTIVE_WINDOW_NS = 300 ms`, `MAX_VALID_WORK_NS = 500 ms`, `MAX_REPORTED_WORK_NS = 100 ms`, `MAX_MISSED_STREAK = 5`), packing `VsyncTickOutcome` (`keep_armed`, `idle_cooldown`, `reported_work_ns`) into a `jlong`.
- `PreVsyncWork` — Accumulates pre-VSync upload/import durations on `"appine-gles"` so VSync frame work excludes double-counting past `PendingVsync::dispatched_at`.
- `perf_tids::{TidSample, CpuSampleTracker}` — Samples `/proc/<venus_pid>/task/<tid>/{comm,stat}` to rank `:venus` worker threads by CPU tick delta.
- `import::{AhbPlatform, DmabufImport, EglFns, Imported, Inflight, FrameStats}` — `DmabufPlatform` validator, EGLImage + FBO copy pipeline (`copy_2d` / `copy_external`), inode-keyed `Imported` memoization (`tex == 0` caches CPU fallback until pruned), `Inflight` `EGL_SYNC_FENCE_KHR` batches retaining `Arc<DmaBuf>`, and 5-second (`STATS_WINDOW`) path-stat logger.

## Public entry points

- **Android shell & guest binary**: `MainApplication.onCreate()`, `Native` static initializer (`init(BuildConfig.DEBUG)`), and guest `open-url.c` `main(argc, argv)` (`/usr/bin/xdg-open`).
- **JNI bridge (`Native.kt` ↔ `hosts/android/src/lib.rs`)**: 79 `@JvmStatic external` methods (`3` private: `init`, `portMappings`, `pollBatch`; `76` internal; `25` annotated `@Throws(IOException::class)`), matched 1:1 to `Java_io_github_mthli_appine_Native_*`:
  - Lifecycle & capabilities (7): `start(store, tier, gpu, gui = false, dmabuf = false, dbtCacheDir = null)`, `shutdown`, `stop`, `isNativeSupported`, `hasGpu`, `hasGui`, `trimMemory`.
  - Rootfs & backup (8): `importRootfs`, `syncRootfs`, `newCancelFlag`, `cancelFlag`, `freeCancelFlag`, `exportRootfs`, `importRootfsFd`, `validateBackupStore`.
  - Store & SAF browse (18): `withStore`, `storeWriteFile`, `storeReadFile`, `writeFile`, `readFile`, `browseStat`, `browseGenerations`, `browseList`, `browseOpen`, `browseSniff`, `browseSearch`, `browseImport`, `browseCreate`, `browseRemove`, `browseRename`, `browseMove`, `browseOpenWrite`, `browseWritten`.
  - Display, VSync, ADPF & input (24): `displaySetListener`, `displayAttachSurface`, `displayDetachSurface`, `displayVsync`, `displayVsyncNanos`, `displayPerfThreadIds`, `displayPerfNotifyWorkload`, `displaySetScale`, `displaySetRefreshRate`, `displayWindows`, `displayActivateWindow`, `displayCloseWindow`, `displayPointerMotion`, `displayPointerDelta`, `displayPointerButton`, `displayPointerAxis`, `displayPointerAxisStop`, `displaySetCursorVisible`, `displayTouch`, `displayKey`, `displayImePreedit`, `displayImeCommit`, `displayImeDeleteSurrounding`, `displaySetClipboard`.
  - Console, process, routes & polling (21): `boot`, `setRoutes`, `openConsole`, `spawn`, `read`, `write`, `resize`, `closeConsole`, `waitFor`, `consoleCwd`, `portMappings`, `takeListens`, `takeKills`, `bklStall`, `takePower`, `processes`, `guestCpuTime`, `loginRuleInputs`, `setTrackChangedDirs`, `takeChangedDirs`, `pollBatch`.
  - Kotlin helpers: `readDisplayWindows`, `readPortMappings`, `poll`.
- **Internal Rust entry points**: `AndroidAudioBackend::new` / `AudioBackend` / `AudioStream`; `AndroidDisplay::{new, set_listener, attach_surface, detach_surface, on_vsync, on_vsync_ns, perf_thread_ids, set_scale, set_refresh_rate, ...}`, `DisplayBackend::{accept, shutdown}`, `compute_output_config`, `surface_reattach::reattach_window_surface`, `vsync_phase::{target_period_ns, VsyncPhaseTracker, VsyncPerfTracker}`, `perf_tids::collect_live_perf_tids`, and `import::{AhbPlatform, DmabufImport, FrameStats}`.

## Data flow / lifecycle

### Process initialization, `guarded!`, and `Machine` lifecycle

- `MainApplication.onCreate()` skips initialization in `:venus`; otherwise it initializes `GpuService.app`, `MicrophonePermission`, `Privacy`, and `Diagnostics`. Loading `Native` calls `Native.init(BuildConfig.DEBUG)`: `redirect_stderr` uses `Once` to pipe fd 2 to a `"stderr-log"` thread writing `__android_log_write(ANDROID_LOG_INFO, "appine", ...)`, and `verbose != 0` sets `APPINE_LOG=1`.
- Every Rust JNI entrypoint in `hosts/android/src/lib.rs` wraps its body in `guarded!` (`catch_unwind`). Panics log to stderr and, for `throws` variants without a pending Java exception, throw `java/io/IOException` before returning a fallback value.
- `Native.start` maps `tier` (`3` -> `Tier::Native` if `native_supported()`, `2` -> `Tier::DirectArena` if `direct_arena_supported()`, `1..=3` fallback -> `Tier::Dbt`, `_` -> `Tier::Interpreter`), forwards non-null/non-empty `dbtCacheDir` to `MachineOptions::dbt_cache_dir`, probes `gpu::renderer` when `gpu != 0` (`dmabuf_active = renderer.dmabuf()`), creates `AndroidAudioBackend` and (when `gui != 0`) `AndroidDisplay::new`, starts `Machine::start_with_devices`, and registers `RegisteredMachine` in `MACHINES`.
- `shutdown` keeps the handle in `MACHINES` across `m.shutdown(Power::PowerOff, SHUTDOWN_TIMEOUT)`, then removes and drops it outside the lock; `stop` removes the entry first before calling `m.machine.kill_all()`. Calls on missing handles return safe defaults or throw `"the machine is stopped"` (`openConsole`, `spawn`).

### Store, backup, SAF browse, routes, polling, and `open-url.c`

- `withStore` registers `*const Store` in thread-local `STORE_SESSIONS` for the `LongConsumer` callback via `StoreSessionGuard`; `storeReadFile`/`storeWriteFile` reject missing, cross-thread, or re-entrant handles with `EBADF`, and `readFile`/`storeReadFile` map `ENOENT` to `null`.
- `exportRootfs` / `importRootfsFd` `F_DUPFD_CLOEXEC`-dup the fd, treat `cancel == 0` as uncancelled and unknown non-zero cancel handles as pre-canceled (`true`), report `BackupProgress` (clearing listener exceptions), and throw typed `"backup:*"` `IOException` messages (`backup:canceled`, `backup:nospace`, `backup:invalid_archive`; `validateBackupStore` adds `backup:unsupported_distro`, `backup:wrong_architecture`).
- `browse*` functions open read-only/mutating store views (confined to `top`/`home`), `%XX`-encode/decode paths, format `stat_fields` with decimal `st.mode & 0o7777`, cap `browseSniff` at `1000` and `browseSearch` traversal at `50_000` (clamping `limit.max(0)`), pass a raw staging fd to `browseImport`'s `IntConsumer`, and map `Errno` to `FileNotFoundException` / `FileAlreadyExistsException` / `AccessDeniedException` / `IOException`.
- `setRoutes` parses `<dst_hex>/<prefix> <gw_hex|-> <iface>` after checking ASCII/even hex length (metrics `0` for IPv4, `1024` for default IPv6, `256` for specific IPv6; silently dropping malformed lines). `pollBatch` samples `m.poll(trackChangedDirs, LOGIN_RULE_PATHS)` once and restores drained kills via `m.restore_kills` (as `takeKills` does) if building the return `Object[4]` fails.
- Guest `open-url.c` validates `http://`/`https://`, `<= 8192` B, and absence of control/whitespace/DEL bytes (`<= 0x20 || == 0x7f`), re-reads `/etc/appine/browser` per call (`port` + 36-char hex-dash token), talks non-blocking TCP to `127.0.0.1:port` under a 5 s `CLOCK_MONOTONIC` deadline, and accepts `"OK\n"` or prints sanitized `"ERROR <printable ASCII>\n"`.

### Audio (`libaaudio` & reconnect)

- `capture_access()` rejects `shutdown` (`ENODEV`) and invokes `PermissionBridge` -> `MicrophonePermission.granted()`; `Some(false)` fails with `EACCES`, whereas `None` (missing bridge/JNI failure) lets AAudio enforce permissions.
- `open_stream` lazily spawns `"audio-reconnect"` and calls `NativeStream::open`, which attempts `AAUDIO_FORMAT_PCM_FLOAT` and falls back to `AAUDIO_FORMAT_PCM_I16` on any `Err`, sets `AAUDIO_SHARING_MODE_SHARED`, playback (`MEDIA`/`MUSIC`) or capture (`VOICE_RECOGNITION`) attributes, and verifies `AAudioStream_getFormat` equals the requested format.
- `pause(true)` calls `AAudioStream_requestPause` on playback streams and `AAudioStream_requestStop` on capture streams (since AAudio inputs lack `requestPause`). Real-time `data_callback` reads/writes `SharedRing` using written/read backlog (`0..=65_536`) or `CLOCK_MONOTONIC` timestamp delay (falling back to `getFramesPerBurst`).
- `error_callback` and `AAUDIO_ERROR_DISCONNECTED` coalesce pushes via `reconnect_pending` onto `ReconnectQueue`. `reconnect_loop` drops the old `NativeStream` outside `slot`, retries up to 5 times over `BACKOFF_MS = [20, 40, 80, 120, 200]` (`if attempt > 0` makes attempt 0 immediate, then sleeps 40/80/120/200 ms), restarts active `RUNNING` or playback `DRAINING` streams, and calls `mark_disconnected()` if all attempts fail. `close()` / `shutdown()` drop `NativeStream`s outside `slot`.

### Display, EGL reattach, dma-buf import, and VSync / ADPF

- `attach_surface` wraps `Surface` in `NativeWindowHandle`, updates `SurfaceMetrics` (`normalize_refresh_mhz` clamps `> 0` to `1_000..=1_000_000`), applies `compute_output_config`, marks `compositor.set_presenting(true)`, boosts `appine-wayland` to nice `-8`, sets `pending_attach` + `dirty` + `pending_activity`, and lazily spawns `"appine-gles"` (which boosts itself to nice `-8` and records `gles_tid`).
- On `pending_attach`: `GlRenderer::create` initializes EGL 1.4 / ES 3.0, `eglSwapInterval(0)`, `GL_UNPACK_ALIGNMENT = 4`, ES 3.00 BGRA-swizzle shader, 16x16 fallback cursor, and optional `DmabufImport` / `FrameStats`; on existing renderers, `GlRenderer::update_window` resets `last_presented` and `last_drawn_slot` and calls `reattach_window_surface` (releasing context and destroying the old `EGLSurface` before `eglCreateWindowSurface`, `eglMakeCurrent`, and `eglSwapInterval(0)`), keeping the old `ANativeWindow` alive until after `EGLSurface` destruction.
- `AndroidDisplaySink::request_frame` sets `dirty + pending_activity`, wakes `"appine-gles"` immediately for pre-VSync `prepare_snapshot` uploads, and arms Choreographer; `request_vsync` sets only `pending_activity` and arms Choreographer.
- `upload_snapshot` uploads `SurfaceBuffer::Shm` layers (ping-ponging `SurfaceTex` slots on >= 75% damage when `last_drawn_slot == Some(active)`; keeping `GL_UNPACK_ROW_LENGTH = 0` and expanding tightly strided >= 75%-width rects to zero-copy full rows vs `scratch`) and `SurfaceBuffer::DmaBuf` layers (`AhbPlatform::accepts` admits `B8G8R8A8` BGRA, `R8G8B8A8`/`R8G8B8X8` non-BGRA, or `BLOB`).
- `upload_dmabuf_layer` enforces `FENCE_TIMEOUT` (100 ms, polling every 2 ms via `IMPORT_POLL` while signaling `imports_retrying`), acquires `begin_gpu_read()`, imports non-`BLOB` AHBs via `EGLImageKHR` + `GL_TEXTURE_2D` / `GL_TEXTURE_EXTERNAL_OES` memoized by inode in `Imported` (`tex == 0` stays on CPU fallback until `prune` observes `Arc::strong_count == 1`), copies `.bgra`-swizzled into `GL_RGBA8` via `fbo` fenced by `EGL_SYNC_FENCE_KHR` (`Inflight` retaining `Arc<DmaBuf>`), or falls back to `cpu_upload_dmabuf` (`AHardwareBuffer_lock` -> `mapping()` -> B/R swap when `!is_bgra_format`). `compositor.finish_frame_upload` releases uploaded shm/non-inflight buffers before GL draws (`glInvalidateFramebuffer` on opaque fullscreen else `glClear`, `GL_NEAREST`/`GL_LINEAR`, fallback cursor, `eglSwapBuffers`, monotonic `frame_presented`).
- `on_vsync_ns` drives `VsyncPhaseTracker` (`IDLE_VSYNC_KEEPALIVE = 3`) and `VsyncPerfTracker` (`±300 ms` input window, `<= 500 ms` valid work clamped to `100 ms`, `imports_retrying` / stalled Wayland `missed_streak <= 5` overrun, one-shot `idle_cooldown`); legacy `on_vsync` disables keepalive and resets `vsync_perf`. `perf_thread_ids` deduplicates `gles_tid` + `wayland_tid`, scores `vkr-ring-*` / `appine-venus` workers via `CpuSampleTracker`, caps at `core_len + MAX_VENUS_TIDS` (`<= 6` of `MAX_ADPF_TIDS = 8`), and sorts the `:venus` tail ascending. `displayPerfNotifyWorkload` forwards `(native_sess, true, gpu != 0, tag)` via `AdpfWorkloadFns`. `stop_renderer` clears flags, joins `"appine-gles"` off locks, and tears down `DmabufImport` (`glFinish()` or 1 s/sync wait when `EGL_NO_SURFACE`).

## Dependencies (inbound / outbound)

### Inbound

- Android app Kotlin layer (`MainApplication`, `Native`, `MicrophonePermission`, UI/services/DocumentsProvider callers) and guest `xdg-open` callers (`open-url.c`).

### Outbound

- `appine_kernel` (`Machine`, `MachineOptions`, `Tier`, `Power`, `AudioBackend`, `AudioStream`, `DisplayBackend`, `DmaBuf`, `Errno`, `vfs::{browse,store}`, rootfs/backup helpers), `appine_wayland` (`Compositor`, `DisplaySink`, `DmabufPlatform`, `OutputConfig`, `SceneSnapshot`, `FramePathStats`, AHB helpers), sibling `hosts/android/src/gpu.rs` (`gpu::renderer`, `ahb_of`), `jni`, `libc`, Android NDK (`libandroid`, `liblog`, `libaaudio`, `libEGL`, `libGLESv3`, `dlsym` `APerformanceHint_*`), and guest `/etc/appine/browser` + `127.0.0.1:<port>`.

## Invariants and gotchas

- **1:1 JNI parity & Kotlin defaults**: All 79 `@JvmStatic external` methods in `Native.kt` map 1:1 to `hosts/android/src/lib.rs`; Kotlin default parameters on `start`, `writeFile`, and `storeWriteFile` have no `@JvmOverloads`, so JNI exports only the full-arity signatures.
- **Poison & lock safety**: `MACHINES`, `CANCEL_FLAGS`, `Audio`, and `Display` mutexes recover via `PoisonError::into_inner`; `stop_renderer`, `shutdown`, `stop`, and `AudioStream::close`/`reconnect` drop locks before joining threads or dropping `Machine`/`NativeStream`.
- **`ANativeWindow` & single-producer EGL invariants**: `reattach_window_surface` releases the context and destroys the old `EGLSurface` before recreating it even when the `ANativeWindow*` pointer is unchanged (rotation), `ANativeWindow` always outlives `EGLSurface`, and `eglSwapInterval(0)` is re-applied after every reattach (`hosts/android/tests/surface_reattach.rs` covers this with 3 tests; `tests/vsync_phase.rs` has 4 and `tests/perf_tids.rs` has 3).
- **Color swizzle & unpack invariants**: `COPY_2D_SRC`/`COPY_EXTERNAL_SRC` always swizzle `.bgra` into `GL_RGBA8`, and `cpu_upload_dmabuf` swaps B/R conditionally when `!is_bgra_format`, because `FRAGMENT_SHADER_SRC` expects `wl_shm` `[B, G, R, A]`; `upload_rgba_rects_mapped` keeps `GL_UNPACK_ROW_LENGTH = 0`.
- **DmaBuf lifetime & refusal memoization**: `Inflight._dmabufs` preserves `Arc::strong_count > 1` so `prune` never frees an in-flight `EGLImage`; `Imported` caches `tex == 0` until `prune` observes `Arc::strong_count == 1`; `DmabufImport::new` probes/logs `EGL_ANDROID_native_fence_sync` as a diagnostic capability check only (native-fence import/export is not implemented).
- **Missing-handle vs panic returns, cancel semantics & decimal modes**: Stopped handles return empty arrays/`null`/`-1`/`-9` (whereas panics return `null` on `take*`/`displayPerfThreadIds`); `takeKills` and `pollBatch` restore kills on JNI failure; `cancel == 0` is uncancellable while missing non-zero handles default to pre-canceled; `stat_fields` formats modes in decimal; `parse_route` validates ASCII/even hex and drops invalid lines individually.
- **AAudio & ADPF quirks**: `BACKOFF_MS[0]` (20 ms) is skipped (`attempt == 0` is immediate); `NativeStream::open` falls back to `PCM_I16` on any `Err`; `MicrophonePermission.granted()` returns `false` before `install()`, while `PermissionBridge == None` delegates permission checks to AAudio; `VsyncPerfTracker` starts with `in_idle = true` and `on_vsync` disables keepalive; `select_perf_tids` caps output at `core_len + 4 <= 6`.

## Confirmed bugs / technical debt

- `Native.browseSearch` passes `limit.max(0)` while `vfs::browse::search` checks `out.len() >= limit` only after pushing a match, yielding 1 row when `limit <= 0` was requested.
- Void JNI functions and reference-argument JNI setters (`writeFile`, `storeWriteFile`, `displaySetListener`, `displayAttachSurface`, `displayImePreedit`, `displayImeCommit`, `displaySetClipboard`, `setRoutes`) return silently if JNI argument conversion/allocation fails without a pending Java exception.
- GPU dma-buf import copies each new frame into a `GL_RGBA8` slot texture through an offscreen FBO (using `EGL_KHR_fence_sync` or `glFinish`) instead of sampling imported `EGLImage`s directly with compositor release-fence synchronization.

## Open questions

- Microphone runtime permission prompt UX and Android 14+ foreground-service `microphone` type compatibility remain open.

# JNI bridge and build (android/native) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/native"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333). D1–D4 were seeded by hand from the retired design
> doc §11 and the round records in `docs/rounds/`, so their sources cite rounds; later entries cite
> commits.

## Constraint index (compressed active decisions)

> Full text of D11, D17, D18: `git show 5bd37526030bd7d7f70d048c38917b27d83f8c4b:.agents/decisions/android/native.md`

- **D11** — parse_route skips non-ASCII hex fields rather than byte-slicing into a panic, and D15 now turns a JNI panic into a failure result rather than aborting the app (09188ec, 39e55b4b)
- **D17** — takeKills appends cleaned Bug::stubs paths joined by U+001E for service reports, representing only paths observed at death, and MachineTest does not check the field (99b4216 (with android/service D6), 39e55b4b)
- **D18** — Native.bklStall reads the latest watchdog stall without taking the BKL, returns the tab-delimited id/seconds/report/end record or null under guarded!, and its format must stay aligned with TerminalService.reportStall (64a6107 (with android/service D18), 39e55b4b)

> Full text of D7, D13, D14, D21, D22: `git show c4db5db249c93e2e122d88ef60153f67c94a1f62:.agents/decisions/android/native.md`

- **D7** — `com.google.android.material:material:1.14.0` stays a direct version-catalog dependency with AppCompat, `androidx.activity` and CoordinatorLayout transitive, and upgrades must manually review static notices without an allow-list check (55be399; ef7a803; bd580227; d053be24; 39e55b4b)
- **D13** — Fuchsia Starnix's BSD license ships in the static catalog backed by `android/licenses` and checked by `LicenseTest`, so changes to Starnix-derived `tty.rs` code must update the static notice manually (f2d3264; bd580227; d053be24; 39e55b4b)
- **D14** — Static Appine notices and catalog entries use capitalized `Appine` (while asset IDs/paths stay lowercase), and instrumentation asserts `Welcome to Appine` and the `Appine` component lookup (3f04bf5; bd580227; d053be24; 39e55b4b)
- **D21** — Static catalog subtitles keep license names and qualifiers without descriptive suffixes across locales, leaving descriptions and Appine's source URL in details (d35669e1; 20137e4c; bd580227; d053be24; 39e55b4b)
- **D22** — `androidx.preference:preference:1.2.1` is a direct non-KTX catalog dependency whose upgrades must stay compatible with Material/AppCompat and pass notice and lint checks (f8822b8b; 20137e4c; bd580227; d053be24; 39e55b4b)

> Full text of D35: `git show 3ad68857ee83ca9bb227d4d55db8611416ae226b:.agents/decisions/android/native.md`

- **D35** — Native.writeFile uses one JNI symbol and Kotlin zero defaults for optional uid/gid (no Java five-argument overload), and callers must reject negatives before Rust converts to u32 (125f3d00)

> Full text of D2, D3, D8, D9, D10, D16, D19, D20, D23, D27, D29, D30, D31, D32: `git show 1ea0c1ef9d686d7126bec2029fc928d4f6fdfc6b:.agents/decisions/android/native.md`

- **D2** — Debug APKs build `arm64-v8a` with the release profile plus `test-hooks` and `borrow-check` while release APKs use `android-release` without `test-hooks` (checked in `.so`, `android/build` D5), so Rust debug assertions never run on Android (rounds 07 (`07-m5`), 21 (`21-robustness-finish`), 89 (`89-release-borrow-check`); 7b3e57c5)
- **D3** — The APK targets `arm64-v8a` only (minSdk 30, target 37) with `useLegacyPackaging = false` for 16 KB-aligned uncompressed `.so` mapping and `rootfs.tgz` to prevent AAPT unpacking, linking API 30 bionic so newer libc functions fail `dlopen` on older devices (round 07 (`07-m5`); 0709982)
- **D8** — Instrumentation verifies pinned-length download caps (`file:` URLs only), homeless/`/` DocumentsProvider accounts (needing distinct login settings to avoid cached homes), and repeated saved-tab reads before kernel start assuming transcripts are the only `.txt` files in `files/tabs` (544418f, 711b034, d5dbe29; 7c35183)
- **D9** — `Native.kt` and `hosts/android/src/lib.rs` follow a kernel's lifecycle (`MACHINES` opening the kernel section, helpers last) and `MachineTest` groups by app flow, so new JNI functions must be placed in matching order in both files (a546fea, 55d75ac)
- **D10** — `kotlin.compilerOptions.allWarningsAsErrors` and `lint.warningsAsErrors` fail local and CI builds (keeping five external-data lint checks informational), so SDK/AGP/library upgrades or dropped informational issue IDs can surface new build failures (4c1a3ce)
- **D16** — `Native.start` passes `exception_trace: true` for every kernel start so unhandled guest faults reach dmesg bug reports without a UI toggle, and `MachineTest.guestCrashesReachTheKernelLog` expects the `undefined[400000+1000]` mapping layout from `elf()` (7b7f73b)
- **D19** — Prompt-mark instrumentation checks explicit ash B/continuation marks, customized/nested ash, and fresh Alpine bash imports while stripping controls for text checks, so raw-byte assertions must track profile updates and isolated runs need the app stopped to free the store lock (6c5f921, 2b04a43; a809c5a8; 7aa817af; 20137e4c; d053be24; 39e55b4b)
- **D20** — `build.gradle.kts` stays one file (configuration before task classes, which must not capture script-level members) with a libraries-only version catalog (`AGP` separate), `newestFetched` inputs, and static notices replacing `NoticesTask` (D24) (ef7a803; bd580227; d053be24; 39e55b4b)
- **D23** — `Native.guestCpuTime` exposes a guarded guest-only CPU aggregate (-1 when unavailable, conservatively preserving wakefulness) with both-tier/idle/stopped test coverage on an API 34 emulator only, leaving physical hardware and 16 KB pages unverified (1e5de64e; 20137e4c; d053be24; 39e55b4b)
- **D27** — `TerminalInputTest` uses an isolated rootfs, shell-free session (supplied via reflection), and capturing host to verify real IME encoding, confirmation dialogs, and paste handling, leaving real keyboard UI, physical devices, and 16 KB pages unverified (6f5be4da; d053be24; 39e55b4b)
- **D29** — `TerminalFilesTest` runs seven arm64 bundled-rootfs cases covering copies, collisions, sanitization, home confinement, failures, literal shell arguments, and locked-picker retention, leaving cloud/vendor pickers, physical devices, and process interruption unverified (165b5f99; d053be24; 39e55b4b)
- **D30** — Seven isolated view-pixel tests (pre-split, now `android/tests`) verify resize-preview release and detach cleanup via direct layout/draw calls, leaving hardware composition and vendor IME timing unverified (2e73a06a; 39e55b4b)
- **D31** — Isolated bash/ash instrumentation (`ShellTitleTest`, now `android/tests`) and host zsh PTY checks verify PWD restoration, command titles, history fallback, and reload safety, leaving custom prompt frameworks, live upgrades, and other device configurations uncovered (b04ebd4e, 9f9ba8d7; 39e55b4b)
- **D32** — RecyclerView 1.2.1 stays a direct catalog dependency (upgrades must update static notices) with three shell-free title-list tests for identity, 50-tab viewport, and focus (real IME/vendor behavior unproven; owned by `android/build` and `android/tests`) (34348eda; 39e55b4b)

> Full text of D24–D26, D28, D33, D34, D36–D45, D47: `git show 839fb8065ef8b0c81dc127c77a9bee392669f4e5:.agents/decisions/android/native.md`

- **D24** — Static JSON/HTML notices and shared CSS replace `NoticesTask` and the allow-list (with Browser 1.10.0, WebKit 1.18.0, and `LicenseTest`), so dependency and bundled-package updates must sync static notices manually (d0a74e94, bd580227, 0815b3e4; d053be24; 39e55b4b)
- **D25** — Zig builds a static `aarch64-linux-musl` `open-url.c` guest browser client that rereads config per call, bounds network waits to 5 s, and requires acknowledgment (timeout does not prove no launch; Debian and 16 KB-page checks remain open) (8e211142; d053be24; 39e55b4b)
- **D26** — `MainApplication` initializes the separate privacy controller (Biometric 1.1.0) and registers non-exported report targets, with emulator-only coverage leaving real biometrics, vendor windows, persisted grants, and 16 KB-page devices unverified (d0ddf170, f61072f3; d053be24; 39e55b4b)
- **D28** — `MainApplication` installs `Diagnostics` at startup and a non-exported `FileProvider` shares only the scoped archive directory read-only, with API 30 trace attachments, real native-crash/ANR capture, and 16 KB-page devices unverified (c7309c0c; d053be24; 39e55b4b)
- **D33** — `GpuService` runs in a private app-UID `:venus` process probing forward GPU-export and Mali reverse CPU-export coherent BLOB sharing via per-context IPC (physical 16 KiB hardware and vendor coherency still need validation) (87c7d9db, e94c49df)
- **D34** — `Native.start` gates `:venus` probing on its `gpu` flag, records `has_gpu` for `Native.hasGpu`, and `GpuService.connect` binds with `BIND_AUTO_CREATE | BIND_IMPORTANT`, transfers the fd once via `AtomicReference`, awaits `false` binds up to 3 s, and closes/unbinds on failure (b605a0a3)
- **D36** — `redirect_stderr` starts the logging thread while the pipe writer is open and redirects fd 2 only after thread spawn succeeds, avoiding an unread pipe or premature EOF (6f2776f3)
- **D37** — `browseImport` passes Java a borrowed writable fd that wrappers must keep valid and preserves pending Java exceptions if the writer fails (f6a9510b)
- **D38** — JNI snapshots document generations in one read, returns ordered account metadata as longs (consumers must stay aligned with tuple order), and deletes temporary local string refs per array element (68b70897, d5b808e8, ae1e05e0)
- **D39** — `browse_error` maps `ENOENT`/`ENOTDIR`, `EEXIST`, and `EACCES` to distinct Java exceptions (`FileNotFoundException`, `FileAlreadyExistsException`, `AccessDeniedException`) and leaves other failures as `IOException` (9b179de1)
- **D40** — `Native.withStore`/`storeWriteFile`/`storeReadFile` share one short-lived `!Sync` `Store` via thread-local `STORE_SESSIONS` with `StoreSessionGuard`, an `in_use` guard returning `EBADF` on re-entry/cross-thread/post-scope use, and pending-exception preservation (641769ab)
- **D41** — `takeListens` emits tab-delimited guest port, host port, bind IP/dual-stack marker, interface index, and process name in that order, and consumers must split only at the first four tabs (118e3d96)
- **D42** — `readPortMappings` decodes private JNI triples ordered by protocol, phone port, and guest port into Kotlin `PortMapping` records, keeping field order and protocol values synchronized across Rust and Kotlin (46f3f5e5)
- **D43** — `STORE_SESSIONS` carries a local `#[allow(clippy::missing_const_for_thread_local)]` for Rust 1.90 Android Clippy while keeping its `const` initializer (0483e1a0)
- **D44** — Backup JNI uses the `CANCEL_FLAGS` handle table, streams over `F_DUPFD_CLOEXEC`-duplicated SAF fds (`exportRootfs`/`importRootfsFd`), validates stores (`validateBackupStore`), maps errors to `backup:*` `IOException` sentinels, and keeps `BackupProgress.onProgress` in `proguard-rules.pro` (7c8c57c9)
- **D45** — `Native.pollBatch`/`setTrackChangedDirs` batch service polling with `restore_kills` rollback, JNI guards reject negative `uid`/`gid` and return 0 on 0-length `read`, `GpuConnection` checks `transact` and `!closed`, and forward GPU probing routes non-zero UUIDs (`cpu_type < 32`) into `appine_mapper_create` (0dbe5b03)
- **D47** — Rootfs import exposes only file-path `importRootfs` and whole-fd `importRootfsFd` JNI entry points without a byte-range `importRootfsAsset` symbol (fcdbaa3d, a1fcba86)

> Full text of D46, D48–D53, D56–D60, D65–D67: `git show 3aa7faaa4f73c60b387ed94d875cd8b3057a4a7f:.agents/decisions/android/native.md`

- **D46** — `AndroidAudioBackend`/`AndroidAudioStream` (`hosts/android/src/audio.rs`) use shared NDK `libaaudio` FFI (float-first with `i16` fallback, adaptive latency, `Condvar` reconnect) wired unconditionally in `Native.start` and stop with `requestStop` alone without `requestFlush`, with OEM SRC/Bluetooth/16 KiB-page behavior still needing physical-device checks (becaa503, 314b2709)
- **D48** — `AndroidDisplay` (`hosts/android/src/display.rs`) spawns `appine-gles` lazily on `displayAttachSurface`, joins it synchronously on detach/shutdown, uses `SIGBUS`-proof `pread` for unsealed `wl_shm` pools, and swizzles BGRA in GLES 3.0 shaders (de5bb148)
- **D49** — Display input and IME JNI translate coordinates natively via `px_to_logical`, send atomic dual-axis `displayPointerAxis` and `displayPointerAxisStop` frames in matching lifecycle order, and forward IME state via `DisplayListener.onImeState` (9de424ff, 6c2037fc)
- **D50** — `Native.displaySetClipboard` (nullable to clear) and `DisplayListener.onGuestClipboard` bridge UTF-8 clipboards up to 1 MiB, requiring matching JNI signatures across `display.rs`, `Native.kt`, and `proguard-rules.pro` (23a6ba8d)
- **D51** — Auto HiDPI scaling targets a 540 px minimum logical edge snapped down to `0.25` increments (`>= 1.0`, yielding `2.0x` on 1080p phones), with compact screens relying on manual scale overrides (d61dc77c)
- **D52** — `GlRenderer` uses `eglSwapInterval(0)` under `Choreographer` pacing, eager pre-VSync `GL_UNPACK_ROW_LENGTH = 0` uploads, lazy 2-slot ping-pong textures on `>= 75%` updates, overdraw culling with `glInvalidateFramebuffer`, and no-op swap skipping (physical Adreno/Mali/16 KiB checks pending) (5c5ec746, d6fe729e)
- **D53** — Non-SHM `SurfaceBuffer` layers (including 1×1 single-pixel buffers) upload through `GlRenderer`'s `scratch` texture path scaled by the layer quad (6e03a293)
- **D56** — On qualifying forward-route hosts without native dma-buf/DRM modifier extensions, Venus emulates linear dma-buf images and exportable BLOB buffers over decoder-owned AHBs via `dmabuf.c`/`dmabuf_ahb.c` (pre-split `android/gpu`; vendor gralloc linearity still needs hardware checks) (38b529d4, a4408022, 9c63d02b)
- **D57** — GPU dma-buf emulation is gated on `Native.start(..., dmabuf)` (`gpu != 0 && dmabuf != 0`, removing `gpu::dmabuf_switch`) and disabled end-to-end on reverse-route GPUs where `ctx->appine_allocator != NULL` (partial pre-split `android/gpu`; Mali hardware verification pending) (38b529d4, 9a7d20f6, a4408022, 9c63d02b)
- **D58** — Emulated `R8G8B8A8_SRGB`/`B8G8R8A8_SRGB` dma-buf images allocate mutable UNORM host AHB images with explicit view format lists (capped at 64 entries), so image-level ops (`vkCmdBlitImage`/`vkCmdClearColorImage`) skip sRGB conversion (pre-split `android/gpu`) (38b529d4)
- **D59** — `:venus` `worker.c` enforces strict per-request fd counts (only `GPU_IMPORT` carries 1 fd; mismatches close fds and drop the connection) and forwards `GPU_CREATE` flags or permits `GPU_IMPORT` only on forward-route dma-buf (pre-split `android/gpu`; keep `worker_test.c`/`client.c` cmsg buffers aligned) (f25b5362, a4408022, 9c63d02b)
- **D60** — Shareable PRIME blobs receive their AHB once into `AhbBuffer`, map it via `appine_gpu_map_ahb` only when `MAPPABLE` and coherent, and retire decoder resources separately via `ContextResource` (pre-split `android/gpu`; `mapper.c` maps BLOB AHBs only, so image-AHB `MAPPABLE | SHAREABLE` fails with `EIO`) (f25b5362)
- **D65** — Failed dma-buf export allocations (`VkExportMemoryAllocateInfo` with `handleTypes != 0`) retain a `VK_NULL_HANDLE` zombie (`mem->appine_error`) refused by export/bind/destroy paths so async Venus `vkFreeMemory` does not kill the context, while non-export failures stay fatal (pre-split `android/gpu`) (68f79735, a4408022)
- **D66** — When an AHB's `memoryTypeBits` excludes the guest's memory type in `vkr_appine_dmabuf_allocate`, the decoder remaps to the lowest allowed type matching both guest-view and host flags on the same heap without checking later buffer `memoryTypeBits` (pre-split `android/gpu`) (47cd9ae2)
- **D67** — `android-blob.patch` initializes queue families before memory properties, filters host-visible types by `appine_probe_ahb_blob_memory_types()` only when coherent types survive (else `~0u`), zero-initializes reverse masks, and adds `decoder_test.c` scenarios with `-Werror` (pre-split `android/gpu`) (a828400f)

## Active (full detail)

### D1: Kernels cross JNI as handles into a table
- **What**: Kotlin holds a numeric handle; each call looks up the `Arc<Machine>` in a global table and clones it; `stop` and `shutdown` remove the entry, after which calls find nothing and return sentinels or throw.
- **Why**: The first design passed an `Arc` raw pointer and required Kotlin not to use it after `stop`; on a reset, the main thread closed a console after the worker had already freed the kernel and hung on a freed lock.
- **Tradeoffs**: Every call takes the table lock briefly.
- **Watch out**: Drop the table guard before dropping the last `Arc`, since `Machine`'s drop kills processes and joins threads: bind a removed or replaced entry and drop it after the statement, because a temporary is dropped while the statement's guard is still held.
- **Source**: rounds 07 (`07-m5`), 99 (`99-choose-rootfs`); 7f79758

### D4: Released sources are generated by a script, without running downloaded build code
- **What**: `scripts/release-sources` bundles Appine at clean HEAD, vendored crates, aports/checksum-verified upstream sources for GPL origins found in the rootfs and bundled APK metadata, and libghostty-vt’s published source/dependency tarballs without evaluating downloaded build code.
- **Why**: Under GPLv3/AGPLv3 the APK must come with the complete corresponding source, including statically linked crates, and the bundled busybox, apk-tools and other GPL packages need their sources too; evaluating an APKBUILD's `source=` would mean running downloaded shell code, so the files are found through its `sha512sums` instead.
- **Tradeoffs**: Whether the repository is published or a written offer accompanies the APK is still the user's decision.
- **Watch out**: Gradle chooses the newest fetched artifacts while release-sources follows fetch-rootfs pins, so stale local packages can mismatch the archive; fixed aports assumptions and whole-workspace vendoring remain recorded gaps, and the full archive was not generated for the procps or bubblewrap additions.
- **Source**: rounds 192 (`192-license`), 200 (`200-release-sources`); b38d29c; d9e1f0c (gaps recorded); 172be7c; 7aa817af; 410ef192; 20137e4c; 0815b3e4; d053be24; 39e55b4b

### D5: Runtime JNI is separate from Android packaging, instrumentation, and Venus GPU
- **What**: `android/native` owns runtime JNI (`lib.rs`, `Native.kt`, `MainApplication.kt`), `open-url.c`, in-process AAudio (`audio.rs`, `MicrophonePermission.kt`), and lazy EGL/GLES 3.0 Wayland display (`display.rs`, `display/*.rs`), while packaging belongs to `android/build`, instrumentation to `android/tests`, and Venus GPU/virglrenderer/AHB dma-buf emulation to `android/gpu`.
- **Why**: Separating independently maintained subsystems kept `android/native.md` within the single-read budget after Venus GPU/dma-buf grew to ~64.5% of the map with zero non-sweeping co-change.
- **Tradeoffs**: Cross-boundary work touching `Native.start` GPU/dma-buf wiring or `AndroidRenderer` ↔ `AndroidDisplay` AHB import reads both `android/native` and `android/gpu`, while historical pre-split decisions stay in `.agents/decisions/android/native.md`.
- **Watch out**: Keep `display/import.rs` AHB format/layout expectations aligned with `android/gpu`'s AHB allocation rules; the `2026-12-27` full refresh (`a1dc6e27`) updated JNI/audio/display parity and classified the unconsumed `EGL_ANDROID_native_fence_sync` probe as diagnostic logging, while further `Native.kt` or `display/import.rs` changes need targeted refreshes alongside child-map and `To verify` residuals.
- **Source**: 12c4afa, 16ac7a2; d9e1f0c (bug list); ef7a803 (versionName 1.0.0, unrecorded); 67d40c70 (version correction); f61072f3; bd580227; 9c6c51a7; 9015b244, 8a17e4a9, 81f60bef; d053be24; 60790c14; 39e55b4b; f4140be4; 00d2f8df; a1dc6e27

### D6: libghostty-vt 1.0.0 is built offline with Zig into every Android library and shipped with its notices and sources
- **What**: `scripts/fetch-ghostty` downloads libghostty-vt-1.0.0.tar.gz and its `-deps` tarball with pinned sha256s and runs no Zig; for Android targets build.rs runs `zig build -Demit-lib-vt -Dcpu=baseline -Doptimize=ReleaseFast --system <src>-deps` (Zig 0.17.0) with a global cache of its own in the source (`.zig-global-cache`), adds the Wuffs C directory found by pkg/wuffs's `build.zig.zon` hash to vt.c's include path, and links libghostty-vt.a, vt.c and the system's libjnigraphics into libappine.so; the notices list libghostty-vt 1.0.0, uucode (with the Unicode and Hoehrmann licences), simdutf, Highway, Wuffs, translate-c 2.0.0, Zig's compiler_rt and JetBrains Mono from copies in `android/licenses`.
- **Why**: libghostty-vt (android/terminal D5) now ships as its own release with a stable C ABI, a signed source tarball and a dependency tarball for offline builds, while the app had built it from the whole Ghostty 1.4.0 release with packages gathered by the build's configure phase; it has to end up in libappine.so with the notices and released sources (D4) covering it, and vt.c decodes Kitty PNGs with the linked Wuffs and copies pixels into Android bitmaps.
- **Tradeoffs**: Every Android build needs Zig 0.17.0, and the first build after an upgrade compiles Zig's own artifacts into the new cache (about 2 min); only sha256s are checked, the signatures by hand; an `APPINE_GHOSTTY_SRC` must be writable; the build relies on Ghostty's internal Wuffs package name, the deps tarball's layout and `wuffs-v0.4.c`; licence copies and versions are kept by hand.
- **Watch out**: A global cache that ever held a package archive (such as `~/.cache/zig`) makes Zig 0.17 panic with "reached unreachable code", so the build must keep its own; an upgrade can change the C API silently, need a newer Zig or add linked components the notices miss (list libghostty-vt.a's objects again); build.rs reruns only on vt.c, the source's `LIB_VERSION` and `build.zig.zon` and its environment variables, not when pkg/wuffs's `.zon` changes; the notices test now expects libghostty-vt and translate-c titles, while shared app state or stale emulator stores can still break login tests.
- **Source**: 394aecf, b38d29c, 8811c32, 172be7c; a1367531; 20137e4c; d053be24; 39e55b4b

### D12: Builds package independent offline Alpine bundles
- **What**: The pinned input inventory selects fetched artifacts (android/build), requiring four bash, seven procps and two bubblewrap/libcap2 assets in independent bundles, with shared ncurses payloads duplicated but attribution counted once and package metadata still driving release-source discovery.
- **Why**: Each offline login bundle needs complete dependencies independent of the selected shell or other installers.
- **Tradeoffs**: Bash adds about 0.86 MB, procps about 0.62 MB and bubblewrap/libcap2 53,886 compressed bytes, while notices are now updated manually.
- **Watch out**: Preserve failure/retry, concurrent offline login, independent-install, user-removal and sandbox tests, with full source-archive and 16 KB-page validation still outstanding.
- **Source**: b014e84; 7aa817af; 410ef192; 20137e4c; bd580227, 0815b3e4; d053be24; 39e55b4b

### D15: Every JNI function catches panics
- **What**: `guarded!(name, [throws env,] fallback, { body })` runs each JNI body in `catch_unwind` with its parameters moved in; a panic logs "internal error in <function>" after the hook's message and returns a failure value (-1 for console I/O and int results, -9 from waitFor, 0 from processes and takePower, null for objects, nothing for unit), and the 17 functions Kotlin declares `@Throws` also throw `IOException` unless an exception is pending; the `VtNative` functions use it without throwing (android/terminal D35).
- **Why**: The JNI layer had no `catch_unwind`, so a panic in an unwrapped kernel-layer method or in the bridge itself aborted the whole app (D5's Watch out, an open question in the map).
- **Tradeoffs**: Kernel state a panic left half done (a poisoned lock, a held BKL) is not repaired, so later calls on that machine may fail or wait; Kotlin callers of non-throwing functions see an ordinary failure (an ended console or process) rather than a kernel-bug report.
- **Watch out**: A new JNI function written without `guarded!` aborts again on a panic, and `return` inside a guarded body returns only from the body.
- **Source**: be72f31

### D54: `appine-gles` drives `wp_presentation` feedback after swaps and rolls back `set_presenting` on spawn failure

- **What**: `AndroidDisplay::attach_surface` enables `set_presenting(true)` (rolling back to `false` after dropping `shared.render` if `appine-gles` thread spawn fails), `stop_renderer` disables it, and the render thread composes on VSync while `presentation_pending()`, calling `frame_presented(snapshot.commit_seq, shown.then(PresentTime::now))` or discarding feedback when no EGL renderer exists.
- **Why**: Only the `appine-gles` render thread knows whether a composed frame reached the screen, and leaving `presenting` enabled after a failed thread spawn would strand queued feedback indefinitely.
- **Tradeoffs**: Unchanged scenes count as presented without a swap using a post-`eglSwapBuffers` timestamp rather than scan-out time, and `presenting` briefly remains true until a spawn failure unwinds.
- **Watch out**: Drivers whose `eglSwapBuffers` returns well before scan-out report timestamps early by up to a frame, and `shared.render` must stay dropped before `set_presenting(false)` to preserve lock ordering.
- **Source**: 380577fb, 2e32f806

### D55: AAudio microphone capture uses shared `VOICE_RECOGNITION` input streams, stops on pause, and checks `RECORD_AUDIO` via JNI

- **What**: `AndroidAudioBackend` opens shared `VOICE_RECOGNITION` AAudio input streams per capture substream (consolidated with playback via `handle_state_rc` and `data_callback`), calls `AAudioStream_requestStop` for capture `pause(true)`, and gates opens on `RECORD_AUDIO` (`EACCES`) through `PermissionBridge` calling `MicrophonePermission.granted()` (installed in `MainApplication.onCreate`, logging JNI lookup/call failures once and falling back to AAudio enforcement).
- **Why**: Guest ALSA capture requires an Android input source across API 30+ that enforces user-granted `RECORD_AUDIO` without a startup prompt, avoids `AAUDIO_ERROR_UNIMPLEMENTED` on input pause, and surfaces broken JNI permission checks.
- **Tradeoffs**: Users must grant `RECORD_AUDIO` in Android settings, capture opens incur a brief JNI attach call, stopping an input stream does not freeze AAudio's internal FIFO like output pause, and distinct JNI failure stages log only once per process.
- **Watch out**: Capture stops in the background without a microphone foreground-service type, `PermissionBridge`/`MicrophonePermission.granted()` signatures and R8 keep rules must stay aligned, and rapid capture `PAUSE(1)`/`PAUSE(0)` plus grant/revoke behavior still need physical-device and release-APK verification.
- **Source**: 8855e4d1, aeab115c, 4a106a98, 8626c734

### D61: GLES dma-buf presentation copies each imported `EGLImage` frame into the surface's ping-pong slot texture

- **What**: `display/import.rs` imports each image AHB as an `EGLImage`, tries `GL_TEXTURE_2D` before `GL_TEXTURE_EXTERNAL_OES`, respecifies the image before each frame, and draws it via one FBO pass with an ESSL 1.00 `.bgra` shader into the surface's ping-pong slot texture.
- **Why**: Direct composition of `EGLImage`s would require a second compositing shader path and tie dma-buf lifetimes to presentation rather than reusing the existing BGRA-in-RGBA ping-pong slot convention.
- **Tradeoffs**: Each updated frame still pays one full-size GPU FBO copy pass (avoiding CPU copies), and buffer release waits for the copy fence rather than display presentation.
- **Watch out**: The per-frame GPU copy and image-respecification overhead on Adreno has not yet been measured on hardware.
- **Source**: 1d0f939e

### D62: Display frame-path counters are gated independently on `debug.appine.display.stats`

- **What**: `AndroidDisplay::new` reads `debug.appine.display.stats == "1"` once via `display.rs`'s `property_is_one` to enable periodic `appine-display:` frame-path counter logging independently of the GPU dma-buf setting.
- **Why**: Benchmarking dma-buf presentation against the switch-off `wl_shm` baseline requires identical counters when dma-buf is off without affecting normal runs.
- **Tradeoffs**: Test runs must set and restore a separate debug system property to collect stats.
- **Watch out**: Untrusted apps may be blocked from reading `debug.*` properties on some Android builds, which silently leaves stats disabled.
- **Source**: 1d0f939e, 9a7d20f6, 9c63d02b

### D63: Display dma-buf import reads BLOB AHBs on the CPU while validating single-layer image AHB layouts

- **What**: `AhbPlatform::accepts` and `display/import.rs` require `layers == 1` plus matching format, stride, and size for image AHBs, while accepting BLOB AHBs whose size fits the requested stride and height by skipping `eglCreateImageKHR` and uploading them via `AHardwareBuffer_lock` (or CPU mapping) as `cpu_layers`.
- **Why**: Mesa's PRIME path can blit into linear buffers backed by BLOB AHBs that EGL cannot import as images, so rejecting them would break presentation instead of falling back cleanly.
- **Tradeoffs**: BLOB AHB dma-bufs still incur a CPU copy into textures, tracked under `cpu_layers`.
- **Watch out**: Monitor `cpu_layers` when Mesa takes the linear BLOB fallback path because CPU readback cost scales with frame size and rate.
- **Source**: 1d0f939e, 9c63d02b

### D64: Display dma-buf import polls guest fences non-blockingly with 2 ms retries capped at 100 ms

- **What**: `display/import.rs` polls guest dma-buf fences with timeout 0, retains the previous texture while retrying on 2 ms render-thread wakes for up to 100 ms per layer generation before displaying anyway and logging once, and returns no compositor release fence to the guest.
- **Why**: Venus usually waits for GPU completion before committing, yet a stuck or unsignaled fence must never freeze the `appine-gles` render thread or window.
- **Tradeoffs**: A stuck fence can hold a stale frame for up to 100 ms and triggers 2 ms wake-ups while fences or copies remain in flight.
- **Watch out**: If Venus does not wait before commit on some drivers, frames will arrive late and surface in `fence_waits` counters.
- **Source**: 1d0f939e

### D68: `Native.start` maps Tier 2 to Direct Arena only when supported and falls back to Tier 1 on 16 KiB-page devices

- **What**: `Java_io_github_mthli_appine_Native_start` maps `tier == 2` to `Tier::DirectArena` only when `appine_kernel::direct_arena_supported()` returns true, falling back to `Tier::Dbt` otherwise.
- **Why**: Android needs Tier 2 launch support while staying crash-free on 16 KiB-page Google Play devices even if `tier == 2` is passed directly over JNI.
- **Tradeoffs**: Direct JNI callers passing `tier = 2` on 16 KiB devices silently run Tier 1 rather than receiving an exception.
- **Watch out**: Keep Settings UI gating aligned with `direct_arena_supported()` because JNI fallback is silent.
- **Source**: 2ef5f4ed

### D69: `Native.displayAttachSurface` accepts `refreshMhz` atomically and routes output configuration through `SurfaceMetrics::output_config`

- **What**: `Native.displayAttachSurface` and `AndroidDisplay::attach_surface` take `refresh_mhz: jint` as a seventh argument, share `normalize_refresh_mhz` (`> 0` clamped to `1_000..=1_000_000` mHz) across `attach_surface` and `set_refresh_rate`, and construct `OutputConfig` uniformly through `SurfaceMetrics::output_config()` in `attach_surface`, `set_scale`, and `px_to_logical`.
- **Why**: Passing refresh rate on initial attach avoids duplicate `wl_output.done` events, while shared clamping and `SurfaceMetrics::output_config()` prevent per-site drift.
- **Tradeoffs**: Adds a seventh argument to `displayAttachSurface` (`#[allow(clippy::too_many_arguments)]`) and populates `refresh_mhz` on temporary `px_to_logical` configs at zero runtime cost.
- **Watch out**: Every caller of `Native.displayAttachSurface` must supply `refreshMhz` (`0` preserves the existing `SurfaceMetrics.refresh_mhz`).
- **Source**: 51a62378, 051fd4ef

### D70: `Native.start` maps Tier 3 to `Tier::Native` with APK `dladdr` discovery and exposes `Native.isNativeSupported()`

- **What**: `Java_io_github_mthli_appine_Native_start` maps `tier == 3` to `Tier::Native` with `native_guest: None` when `appine_kernel::native_supported()` holds (falling back to `Tier::Dbt`), and `Native.isNativeSupported(): Boolean` exposes a `guarded!` JNI probe delegating to `appine_kernel::native_supported()`.
- **Why**: Android needs both runtime Tier 3 capability detection for Settings and JNI launch support using APK `dladdr` discovery without changing `Native.start`'s signature.
- **Tradeoffs**: Adds one JNI entry point to `Native.kt` and silently falls back to Tier 1 if `tier == 3` is requested when `native_supported()` is false.
- **Watch out**: Keep `Native.isNativeSupported()` lightweight and side-effect-free because `Settings.isTier3Supported()` caches it lazily, and rely on `NativeExecTest` to confirm Tier 3 runs natively.
- **Source**: d6b72c7a, 5fbcb237

### D71: EGL surface reattach and teardown guard GL calls on `has_current_context()` and wait on `EGLSyncKHR` fences without a current context

- **What**: `GlRenderer` hoists its EGL adapter to module-level `struct EglWindow` (narrowing `EglWindowOps` bounds), checks `has_current_context()` (`self.surface != EGL_NO_SURFACE`) across `update_window`, `Drop`, `finish_imports`, `DmabufImport::destroy`, and `Imported::destroy`, waits up to 1 s per fence via `eglClientWaitSyncKHR` when no context is current, and locks down cross-window and failure ordering in `hosts/android/tests/surface_reattach.rs`.
- **Why**: A failed `reattach_window_surface` unbinds the EGL context, which previously caused no-op GL cleanup calls and premature guest dma-buf release.
- **Tradeoffs**: Context-less teardown can wait up to 1 s per unsignaled fence after a failed surface reattach, while normal reattaches avoid GPU stalls.
- **Watch out**: Context-less `eglClientWaitSyncKHR` teardown and physical-device dma-buf reattach failure paths are verified by host state-machine tests and NDK clippy, not yet reproduced on physical hardware.
- **Source**: e2494a45, 95e33df9

### D72: Native display VSync tracks `PreVsyncWork` and missed VSyncs, ranks `:venus` ADPF TIDs, boosts compositor nice priority, and exposes API 36 workload hints

- **What**: `display/vsync_phase.rs` tracks VSync phase (`record_vsync`, monotonic clamping, `presentation_pending()` gating for `wp_presentation`) and `VsyncPerfTracker` returning packed `VsyncTickOutcome` (`keep_armed`, `idle_cooldown`, `reported_work_ns`) from `Native.displayVsyncNanos`, `display.rs` separates `needs_present` from `imports_retrying` while accumulating `PreVsyncWork` and boosts `appine-gles`/`appine-wayland` to nice `-8`, `display/perf_tids.rs` scans `/proc/<venus_pid>/task` (ranking up to 4 `vkr-ring-*`/`appine-venus` threads by CPU tick delta and sorting the tail by TID), and `Native.displayPerfNotifyWorkload` dispatches API 36+ `increase`/`reset` hints via `OnceLock` `dlsym`.
- **Why**: Combining real `PreVsyncWork` render timing with missed-VSync escalation on `imports_retrying` or stalled `has_vsync_work()`, stable `:venus` TID selection, and packed VSync outcomes avoids misclassifying low-FPS/typing cadences as deadline misses while capturing GPU-bound stalls.
- **Tradeoffs**: Active `:venus` resyncs read `/proc/<venus_pid>/task` on the caller thread, accumulated pre-VSync work is capped at 1 s between swaps, and Tier 3 native-guest helpers stay outside the display ADPF session until dedicated `kernel/native` integration exists.
- **Watch out**: Real-hardware PowerHAL response to `imports_retrying` escalation, API 36 `dlsym` workload hints, and `nice = -8` under OEM `RLIMIT_NICE` limits still require physical-device verification.
- **Source**: 11984331, 6130b0d9, 6c6a266a

### D73: `Native.start` accepts an optional trailing `dbtCacheDir` override for `MachineOptions`

- **What**: `Native.start` and `Java_io_github_mthli_appine_Native_start` add a trailing nullable `dbtCacheDir: String? = null` parameter that forwards non-null, non-empty paths into `MachineOptions::dbt_cache_dir` while preserving the default `<store>/dbt-cache` fallback for omitted callers.
- **Why**: Production Android launches need to place `.dbt` files under `context.cacheDir/dbt-cache` without breaking existing test callers of `Native.start`.
- **Tradeoffs**: Expands `Native.start` to 8 JNI arguments, requiring `#[allow(clippy::too_many_arguments)]` in `hosts/android/src/lib.rs`.
- **Watch out**: Null or empty strings silently fall back to `<store>/dbt-cache`, so production Android callers must explicitly pass `Rootfs.dbtCacheDir(this).path`.
- **Source**: 768ab333

## Superseded

- ~~A `vt` cargo feature behind the `appine.vt` Gradle property, debug only and off by default, probed by `VtNative.available` (394aecf)~~ → replaced by **D6** in b38d29c (2026-11-04)
- ~~AGP pinned to 9.3.3 so Android Studio 2026.1 can import the project (96d2997)~~ → reverted in f6c6cf5 (2026-11-05) once Android Studio 2026.2.2 supported AGP 9.4.1
- ~~minSdk 29 (D3 in part, round 07)~~ → replaced by **D3** in 0709982 (2026-11-07)
- ~~The Ghostty 1.4.0 source with the Zig packages fetched by a configure run and proxy variables removed (D6, 394aecf, b38d29c), and released sources bundling the Ghostty release with its zig-pkg bundle (D4, b38d29c)~~ → replaced by **D6** and **D4** in 172be7c (2026-11-11)
- ~~build.rs passes the Ghostty source directory's name as `APPINE_GHOSTTY` for the snapshot version (600700b)~~ → replaced by android/terminal **D44** in 172be7c (2026-11-11, recorded under android/terminal)
- ~~Material Components and androidx.core declared inline in build.gradle.kts (D7 in part, 55be399)~~ → replaced by **D7** and **D20** in ef7a803 (2026-11-11)
- ~~NoticesTask generation and license allow-list validation, including D7, D12–D14, D20–D22 qualifications~~ → replaced by **D24** in bd580227 (2026-11-14)
- ~~D5 combined ownership of the newly extracted child modules~~ → replaced by **D5** in 60790c14 (2026-11-15; scope only, inherited implementation decisions remain here)
- ~~The shared --release build for every APK in D2~~ → replaced by **android/build D5** in 7b3e57c5 (2026-11-17), retaining the debug hooks.
- ~~Calling `AAudioStream_requestFlush` immediately after `AAudioStream_requestStop` in `AndroidAudioStream::stop` (becaa503)~~ → replaced by **D46** in 314b2709 (2026-12-12, implicit refinement)
- ~~Strided `GL_UNPACK_ROW_LENGTH` single-texture post-VSync uploads in 5c5ec746 (and initial `GL_UNPACK_ROW_LENGTH` upload path in de5bb148)~~ → replaced by **D52** in d6fe729e (2026-12-14)
- ~~Single-axis `Native.displayPointerAxis` without `wl_pointer.axis_stop` in 9de424ff~~ → replaced by **D49** in 6c2037fc (2026-12-14, implicit refinement)
- ~~Duplicate the APK descriptor and limit reads to the supplied range in `Native.importRootfsAsset` (fcdbaa3d)~~ → replaced by **D47** in a1fcba86 (2026-12-16)
- ~~Checking `RECORD_AUDIO` via `dlopen`/`APermissionManager_checkPermission` (API 31+ only) in 8855e4d1~~ → replaced by **D55** in aeab115c (2026-12-24)
- ~~Reading `debug.appine.venus.dmabuf` once in `Native.start` (38b529d4)~~ → replaced by **D57** in 9a7d20f6 (2026-12-24)
- ~~Keeping the Venus GPU/virglrenderer backend inside `android/native` (D5 in f4140be4)~~ → replaced by **D5** in 00d2f8df (2026-12-24; scope only, pre-split GPU decisions remain here)
- ~~Calling `PresentTime::now()` unconditionally for `wp_presentation` feedback after `render_snapshot` (D54 in part, 380577fb, 2e32f806)~~ → replaced by **D72** in 11984331 (2026-12-26)
- ~~Per-VSync `Native.displayTakeWorkDurationNanos` drain and combined `DisplayShared::render_pending` flag (11984331)~~ → replaced by **D72** in 6c6a266a (2026-12-26)

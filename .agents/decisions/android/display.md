# Wayland graphical display UI and input (android/display) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/display"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)

## Active

### D1: Dedicated `DisplayActivity` hosts the Wayland `SurfaceView` with `setSecure`, insets, and on-demand VSync

- **What**: `DisplayActivity` (`FragmentActivity`) hosts the fullscreen Wayland `SurfaceView` separately from `MainActivity` so `Privacy` enforces `FLAG_SECURE` and lock shielding automatically, applies `SurfaceView.setSecure` (recreating the `SurfaceView` on privacy toggle), pads via `WindowInsetsCompat` (system bars, cutout, IME), paces VSync on demand with `Choreographer` only while resumed and unlocked, auto-finishes at zero windows, and shows a collapsible auto-fading floating toolbar.
- **Why**: Graphical Wayland output needs fullscreen hosting isolated from the terminal view while strictly honoring Privacy Mode, Android system/IME insets, and background power constraints.
- **Tradeoffs**: Switching between Terminal and GUI uses activity transitions (`FLAG_ACTIVITY_REORDER_TO_FRONT`) and detaches the native `Surface` while hidden.
- **Watch out**: Split-screen multi-window focus transitions and hardware display rotation on physical devices still require real-device verification.
- **Source**: de5bb148

### D2: Input splits into JVM-testable `DisplayKeys`/`DisplayTouchpad`, single-row `DisplayExtraKeysView`, and `DisplayInputView`

- **What**: Display input separates pure-logic `DisplayKeys` (Android-to-evdev and XKB bitmasks) and `DisplayTouchpad` (1-finger accelerated move/tap, double-tap-drag, 2-finger tap/scroll, 3-finger tap with reusable move buffers) from the compact single-row `DisplayExtraKeysView` (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, arrows with one-shot/long-press lock) and the `DisplayInputView` overlay hosting `InputConnection`, hardware pointer/keyboard routing, a `resetting` guard for Privacy-lock button releases, toolbar mode/keyboard toggles, and recent-tap auto-IME summoning.
- **Why**: Touchscreen desktop control, hardware peripherals, IME composition, and modifier keys need Privacy-safe input routing while keeping gesture and scancode logic testable on the JVM.
- **Tradeoffs**: `DisplayExtraKeysView` duplicates a small amount of touch-repeat boilerplate from `ExtraKeysView` to stay decoupled from terminal-specific pages and VT key encoding.
- **Watch out**: Physical Bluetooth keyboards/mice and vendor soft keyboards (such as Gboard CJK composing) may expose edge cases not covered by emulator tests.
- **Source**: 9de424ff

### D3: Toolbar dialogs, foreground-only bidirectional clipboard sync, and full lock teardown extend `DisplayActivity`

- **What**: `DisplayActivity` adds a toolbar window-count badge with switcher/closer dialog and manual HiDPI scale picker (`Auto`, `100%`, `125%`, `150%`, `200%`, both using `showPrivate()`), foreground-only unlocked bidirectional `ClipboardManager` sync bounded by `truncateUtf8` (1 MiB) with host/guest echo deduplication, and Privacy Mode lock teardown (`onPrivacyLocked()`, `SurfaceView.setSecure` recheck/recreation, dialog dismissal, host-offer revocation, surface detach) backed by `DisplayInputUnitTest`.
- **Why**: Users need dynamic multi-window switching, HiDPI scale overrides, and copy/paste with Android without leaking clipboard data or dialogs while backgrounded or locked under Privacy Mode.
- **Tradeoffs**: Clipboard sync pauses whenever `DisplayActivity` is backgrounded or locked, and non-text Android clipboard items are coerced to plain text or ignored when empty.
- **Watch out**: OEM clipboard toast behavior or focus transitions may trigger extra `OnPrimaryClipChangedListener` callbacks, relying on identical-text deduplication to prevent echo loops.
- **Source**: 23a6ba8d

### D4: Input hardening tracks stylus buttons, resets preedit on reconnect, fixes extra-key width, and centralizes `activeMachine()`

- **What**: `DisplayInputView` tracks `BUTTON_STYLUS_PRIMARY`/`BUTTON_STYLUS_SECONDARY` in `TRACKED_MOUSE_BUTTONS`, passes `0` to `syncMouseButtons` on mouse `ACTION_CANCEL`, and calls `clearComposing` in `onCreateInputConnection`; `DisplayExtraKeysView.onMeasure` unconditionally updates the final key's remainder width; and `DisplayActivity` routes `machineHandle()`, `toggleTouchMode()`, and `closeActiveWindow()` through `activeMachine()`.
- **Why**: Independent verification surfaced stuck stylus/mouse buttons, stale native preedit across `InputConnection` recreation, stale right-edge extra-key widths on resize, and inconsistent `guiAvailable` handle reads.
- **Tradeoffs**: Stylus primary/secondary buttons share `BTN_LEFT`/`BTN_RIGHT` state with mouse buttons without separate refcounting for simultaneous holds.
- **Watch out**: `DisplayInputConnection.sendKeyEvent` still drops all keys when Privacy Mode is locked rather than delegating system keys to `super` like `onKeyDown`/`onKeyUp` (tracked as technical debt in `.agents/maps/android/display.md`).
- **Source**: d61dc77c

### D5: `DisplayTouchpad` emits `scrollStop` on active axes and `DisplayInputView` batches X/Y scroll frames atomically

- **What**: `DisplayTouchpad` tracks `scrollAxisXActive`/`scrollAxisYActive` and emits `Sink.scrollStop` once via `stopScrollIfActive` when leaving two-finger mode, on a third finger, or on `cancel()`, while `DisplayInputView` batches touchpad and hardware wheel `ACTION_SCROLL` deltas into single `Native.displayPointerAxis` calls and routes `scrollStop` through `machineForRelease()` so `resetInput()` terminates active scrolls under Privacy lock.
- **Why**: Missing finger-scroll termination broke GTK3/Firefox APZ kinetic fling, and splitting vertical and horizontal axes across separate JNI calls prevented atomic diagonal scroll frames.
- **Tradeoffs**: Adds two active-axis flags to `DisplayTouchpad` and a `scrollStop` callback to `DisplayTouchpad.Sink`.
- **Watch out**: Real touchscreen two-finger lift jitter may still emit a brief one-finger `moveDelta` after `axis_stop` before the second finger lifts, so physical-device fling feel still needs hardware verification.
- **Source**: 6c2037fc

### D6: `DisplayActivity` scopes native refresh-rate tracking to unlocked foreground sessions and hands `refreshMhz` atomically on attach

- **What**: `DisplayActivity` registers its `DisplayListener` in `onResume` and unregisters it in `onPause`/`onStop`/`onDestroy` under a `!resumed || Privacy.locked(...)` guard, requests the preferred display mode (preserving `current.modeId` on highest-rate ties and keeping `FRAME_RATE_COMPATIBILITY_FIXED_SOURCE` scoped to `DisplayActivity`) in `onCreate`, unlocked `resumeUnlockedSession`, and foreground unlocked `onDisplayChanged` returning `Display.Mode?` into `syncDisplayRefreshRate` and atomic `Native.displayAttachSurface(..., refreshMhz)`, tracks `lastFrameRateSurface`/`lastSurfaceFrameRateHz` alongside `lastRefreshMhz`, and clears caches in `clearActiveSurface()`.
- **Why**: Preventing background or Privacy-locked `DisplayListener` callbacks, duplicate `preferredDisplayMode()` queries, missed refresh updates across machine switches, stale surface frame-rate caches, and unnecessary mode switches on highest-rate ties keeps high-refresh delivery consistent.
- **Tradeoffs**: Keeping `FRAME_RATE_COMPATIBILITY_FIXED_SOURCE` plus `preferredDisplayModeId` favors steady high refresh rates over LTPO idle power reduction, and `requestPreferredDisplayMode()` skips locked `onResume()` runs.
- **Watch out**: Physical-device LTPO idle power draw and multi-window/split-screen pause-resume refresh transitions remain to be observed on hardware.
- **Source**: 51a62378, 051fd4ef

### D7: `DisplayActivity.needsRotationReattach` triggers surface reattach on 180-degree flips and square-surface rotations

- **What**: `DisplayActivity.Companion.needsRotationReattach` returns false for non-positive surface dimensions or `UNKNOWN_ROTATION` (`-1`), triggers reattach from `displayListener.onDisplayChanged` on 180-degree flips (`Surface.ROTATION_0..ROTATION_270`) or any rotation change when `surfaceWidth == surfaceHeight`, caches `display` locally in `onDisplayChanged` and `attachSurfaceIfReady`, and is covered by three focused cases in `DisplayRotationTest`.
- **Why**: 180-degree flips and square-surface rotations (foldables or split-screen panes) keep identical `SurfaceView` dimensions so Android never invokes `surfaceChanged`.
- **Tradeoffs**: Rectangular quarter turns still rely solely on `surfaceChanged` to avoid double reattaches with stale dimensions, and half-turn checks require positive surface dimensions just like square quarter turns.
- **Watch out**: Physical-device square multi-window rotation and ROM-specific timing races between `onDisplayChanged` and `ViewRootImpl` traversal remain to be verified on hardware.
- **Source**: e2494a45, 95e33df9

### D8: `DisplayPerfHintSession` drives self-rearming packed VSync pacing, cross-process `:venus` ADPF threads, and API 35/36 power/workload hints

- **What**: `DisplayActivity` and `DisplayPerfHintSession` consume packed `Native.displayVsyncNanos` outcomes via `applyVsyncOutcome`, sanitize thread IDs via `DisplayPerfHintMath`, sync core plus `:venus` threads through unified `fetchTids`/`applyWithFallback` (fresh retry then `venusPid = 0` core-only fallback, order-insensitive `sameThreadSet`, `DEFAULT_TARGET_NS` = 60 Hz, `MAX_CREATE_FAILURES = 3`, 2 s API 34+ active-`:venus` resync, up to 3 API 31–33 `:venus` discovery retries, replace-before-close skipping redundant `updateTargetWorkDuration` IPC), close sessions on machine switch, and drive API 35 `setPreferPowerEfficiency` plus API 36 `onUserInteraction()` (250 ms cooldown) and `WORKLOAD_RESET` hints on touch, idle cooldown, and VSync cancel.
- **Why**: Reporting UI Choreographer intervals misled ADPF during idle keepalive, unsupported devices retried `createHintSession` forever, and compositor-only sessions missed `:venus` Vulkan rings and API 35/36 power/workload transitions.
- **Tradeoffs**: After 3 consecutive `createHintSession` failures ADPF stays off until the next surface reattach, and on API 31–33 devices `:venus` ring discovery stops after 3 attempts (~1.5 s) until `:venus` restarts or the surface reattaches.
- **Watch out**: Periodic 2 s `:venus` resyncs run from `Choreographer.FrameCallback` on the UI thread while `:venus` is active and should move off the UI thread if `/proc` scan latency becomes measurable on high-thread-count drivers.
- **Source**: 11984331, 6130b0d9, 6c6a266a

### D9: `.agents/maps/android/display.md` is refreshed against current source and records the `applyLockedState()` XKB bug

- **What**: Full source-verified refresh of `.agents/maps/android/display.md` covers refresh-rate selection, rotation reattach, demand-started Choreographer VSync phase tracking, ADPF `DisplayPerfHintSession`/`DisplayPerfHintMath`, and `Display*` JVM tests (26/26 passed), documenting the confirmed `applyLockedState()` bug dropping XKB modifier clear when `activeMachine()` is null.
- **Why**: Rapid display-lifecycle, VSync-pacing, and ADPF additions had drifted from the earlier map snapshot.
- **Tradeoffs**: Records the confirmed `applyLockedState()` bug in the map without altering product code inside a map-refresh commit.
- **Watch out**: Android display lifecycle and ADPF API 31–36 behavior remain sensitive to OS vendor differences.
- **Source**: a1dc6e27

### D10: `DisplayExtraKeysView` delegates single-character arrow drawing to `ExtraKeysView.drawCenteredGlyph`

- **What**: `DisplayExtraKeysView`'s `AppCompatTextView` `onDraw` delegates single-character arrow keys (`←`, `↓`, `↑`, `→`) to `ExtraKeysView.drawCenteredGlyph(canvas, this)` while keeping multi-character uppercase keys (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`) on `super.onDraw(canvas)`.
- **Why**: Arrows fell back from `Roboto-Regular.ttf` to `NotoSansSymbols` and sagged below neighboring uppercase labels when drawn with default line-box gravity.
- **Tradeoffs**: Extends `DisplayExtraKeysView`'s existing `android/keys` dependency from indicator helpers to `drawCenteredGlyph`.
- **Watch out**: Arrow alignment and press-highlight behavior in `DisplayActivity` still need visual verification on physical devices with the IME open and fallback symbol fonts active.
- **Source**: 95072457

## Superseded

- ~~Strictly one-shot non-reposting `Choreographer` VSync delivery (D1 in part, de5bb148)~~ → replaced by **D8** in 11984331 (2026-12-26)
- ~~Separate `shouldSyncThreads`/`reportWorkDuration` VSync polling and omission of API 35 `setPreferPowerEfficiency` (11984331)~~ → replaced by **D8** in 6c6a266a (2026-12-26)

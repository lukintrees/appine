# android/display Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/display.md` for the paired decision history.
>
> Verified: 2026-12-27 (full refresh: 12 claims independently verified across Kotlin/manifest/native VSync & ADPF parity and 26 Display* JVM unit tests — 7 confirmed, 5 partial patched, 0 refuted)

## Responsibilities

`android/display` owns the Android UI, refresh-rate/VSync/ADPF coordination, input translation, IME bridge, and clipboard/Privacy integration for Appine's experimental Wayland graphical display (`DisplayActivity.kt`, `DisplayPerfHint.kt`, `DisplayInputView.kt`, `DisplayTouchpad.kt`, `DisplayExtraKeysView.kt`, `DisplayKeys.kt`, plus JVM unit tests in `DisplayInputUnitTest.kt`, `DisplayRefreshRateTest.kt`, `DisplayRotationTest.kt`, and `DisplayPerfHintTest.kt`).

- Hosts the fullscreen `SurfaceView` backing `hosts/android/src/display.rs`'s lazy EGL/GLES 3.0 renderer, recreating the `SurfaceView` whenever Privacy Mode's `setSecure` flag changes, selecting the highest seamless matching-resolution display mode + `Surface.setFrameRate`, forwarding active refresh rates (`display?.refreshRate`), reattaching on same-size rotations (180° flips or square surfaces) via `DisplayManager.DisplayListener`, and synchronously detaching on `surfaceDestroyed`.
- Drives phase-aligned nanosecond `Choreographer` VSync pacing (self-rearming while native reports `isKeepArmed`) and Android 12+ (API 31+) ADPF `PerformanceHintManager` sessions (registering `appine-gles`, `appine-wayland`, and `:venus` worker TIDs, reporting work durations, API 35 power-efficiency toggles, and API 36 workload hints), and handles `WindowInsetsCompat` padding (`systemBars | displayCutout | ime`) plus IME-gated visibility of the single-row extra-keys bar.
- Captures touchscreen fingers (virtual touchpad by default or toggleable direct `wl_touch`), hardware mice/trackpads, hardware keyboards, and Android soft-keyboard/IME `InputConnection` events, merging latched extra-key modifiers and gating live input under Privacy Mode lock while still releasing active pointer/scroll/touch/preedit state via `resetInput()`.
- Mediates foreground-only, unlocked, 1 MiB UTF-8-bounded bidirectional `ClipboardManager` sync with echo/multi-MIME deduplication.
- Presents the collapsible auto-fading floating toolbar (Terminal switch, multi-window switcher/closer dialog, touch mode toggle, keyboard toggle, manual HiDPI scale picker dialog, and active-window close) and auto-closes when the last Wayland window exits or the service stops.

Outside the module: native EGL/GLES rendering, scaling math, VSync/ADPF native tracking, and JNI live in `android/native`; `:venus` PID tracking (`GpuService.venusPid` / `VenusPidRegistry`) lives in `android/gpu`; `TerminalService` lifecycle and listener dispatch live in `android/service`; the terminal tab-bar display button and auto-open trigger live in `android/terminal`/`android/tabbar`; Privacy Mode's activity gate and biometric lock live in `android/privacy`; manifest/Gradle packaging lives in `android/build`; instrumentation tests (`DisplayTest`) live in `android/tests`.

## Key types

- `DisplayActivity` (`FragmentActivity`, `TerminalService.Listener`, `Privacy.Listener`): Non-exported `singleTop` activity owning `SurfaceView`, `DisplayPerfHintSession`, `DisplayInputView`, `DisplayExtraKeysView`, floating toolbar, `showPrivate()`-protected `activeDialog`, native refresh-rate mode selection and `DisplayManager.DisplayListener`, `Choreographer` VSync, and foreground clipboard sync. `DisplayActivity.Companion` exposes constants (`AUTO_SCALE_OVERRIDE = 0f`, `AUTO_IME_WINDOW_MS = 1_500L`, `MAX_CLIPBOARD_BYTES = 1 MiB`, `MIN/MAX_REFRESH_MHZ`), `DisplayModeCandidate`, `selectPreferredDisplayModeId`, `refreshRateToMhz`, `needsRotationReattach`, and `truncateUtf8`.
- `DisplayPerfHintMath` / `DisplayPerfHintSession` (`DisplayPerfHint.kt`): API 31+ ADPF `PerformanceHintManager.Session` wrapper registering `appine-gles`, `appine-wayland`, and active `:venus` worker TIDs (`GpuService.venusPid`: 500 ms retry when `session == null`, `venusPid` changed, `< 2` TIDs, or API 31–33 active `venusPid > 0` with `<= 2` registered TIDs and `< 3` discovery attempts; 2 s active-`:venus` resync on API 34+; 3 consecutive create-failure cap; order-insensitive set diff; fresh-sample retry + `venusPid = 0` core-only fallback; API 34+ `setThreads` else replace-before-close), updating target work duration from refresh rate (`1–50 ms`, default 60 Hz / `16_666_666 ns`), reporting packed VSync work duration (`1 ns..=100 ms`, ignoring `<= 0` or `> 500 ms` outliers), toggling API 35 `setPreferPowerEfficiency` on active/idle/cancel transitions, and dispatching API 36 workload increase (250 ms touch cooldown) and idle-reset hints via `Native.displayPerfNotifyWorkload`.
- `DisplayInputView` (and inner `DisplayInputConnection : BaseInputConnection`, `DisplayInputView.Host`): Transparent focusable `View` layered over `SurfaceView`, routing hardware pointers, direct `wl_touch`, virtual touchpad gestures, hardware keys, and Android IME sessions to `Native.display*`.
- `DisplayTouchpad` (and `DisplayTouchpad.Sink`): View-decoupled gesture state machine translating touchscreen streams into relative pointer deltas with velocity acceleration, 1/2/3-finger tap clicks, double-tap-drag left hold, and two-finger natural scrolling.
- `DisplayExtraKeysView` (and `DisplayExtraKeysView.Target`): 36 dp single-row IME-attached modifier/navigation bar (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, `←`, `↓`, `↑`, `→`) with one-shot latch, long-press lock + indicator bar, and 80 ms arrow key repeat.
- `DisplayKeys`: Stateless `internal object` defining Linux evdev mouse/key scancode constants, Wayland `wl_pointer::axis_source` constants, `Native.displayTouch` action constants, XKB modifier bitmasks aligned with `core/wayland/src/keymap.rs`, Android `KeyEvent` → evdev/XKB translation helpers, and UTF-16 → UTF-8 byte-offset conversion.
- JVM unit test suites: `DisplayInputUnitTest` (10 cases: `DisplayTouchpad`, `DisplayKeys`, `Settings.normalizeDisplayScale`, `truncateUtf8`), `DisplayRefreshRateTest` (7 cases: `selectPreferredDisplayModeId`, `refreshRateToMhz`), `DisplayRotationTest` (3 cases: `needsRotationReattach`), and `DisplayPerfHintTest` (6 cases: `DisplayPerfHintMath` and `VenusPidRegistry` refcounting).

## Public entry points

- **Manifest & Activity launch**: Registered as `.DisplayActivity` (`exported="false"`, `launchMode="singleTop"`, `theme="@style/Theme.Appine.Terminal"`, `windowSoftInputMode="stateAlwaysHidden|adjustResize"`, in-place `configChanges` matching `MainActivity` and omitting `density`). Launched by `MainActivity.openDisplay()` with `Intent.FLAG_ACTIVITY_REORDER_TO_FRONT` when unlocked, `guiAvailable`, and `displayWindowCount > 0`.
- **`TerminalService.Listener` callbacks on `DisplayActivity`**: `onDisplayWindowsChanged`, `onDisplayFrameRequested`, `onDisplayImeState`, `onDisplayGuestClipboard`, `onRestarting`, `onExitAll`.
- **`Privacy` callbacks on `DisplayActivity`**: `Privacy.Listener.onPrivacyUnlocked`, `Privacy.Listener.onPrivacyLocked`, and `Privacy.addListener` mode-change callback.
- **`DisplayInputView` input hooks**: `onTouchEvent`, `onGenericMotionEvent`, `onKeyDown`, `onKeyUp`, `onCheckIsTextEditor`, `onCreateInputConnection`, `sendExtraKey`, `syncExtraModifiers`, `resetInput`.
- **`DisplayTouchpad` hooks**: `onMotionEvent` and internal `onPointerDown`, `onPointersMove`, `onPointerUp`, `cancel`.
- **`DisplayExtraKeysView` hooks**: `ctrl`/`alt`/`superKey`, `modsMask()`, `modifiersUsed()`, `clearAll()`, `cancelPresses()`.
- **`DisplayKeys` helpers**: `evdevOf(androidKeyCode)`, `isModifier(androidKeyCode)`, `depressedMods(metaState)`, `lockedMods(metaState)`, `utf16OffsetToUtf8Bytes(text, utf16Offset)`.
- **Test-visible hooks on `DisplayActivity`**: `displaySurfaceView`, `displayInputView`, `displayExtraKeysView`, `displayWindowsButton`, `displayScaleButton`, `isSurfaceSecure`, `syncHostClipboardToGuest()`, `clearHostClipboardOffer()`, `showSoftKeyboard()`, `hideSoftKeyboard()`, `applyDisplayScale(scale)`, `showScalePicker()`, `showWindowSwitcher()`, `DisplayModeCandidate`, `selectPreferredDisplayModeId`, `refreshRateToMhz`, `needsRotationReattach`, `truncateUtf8`.

## Data flow / lifecycle

### Activity, service binding, and auto-close

- `onCreate` enables edge-to-edge layout (`decorFitsSystemWindows = false`) with dark-background system bar icon flags, instantiates `DisplayPerfHintSession`, requests the preferred display mode, loads persisted `Settings.displayDirectTouch` and `Settings.displayScale`, builds `contentColumn` (`surfaceContainer` stacking `SurfaceView` beneath `DisplayInputView`, above `DisplayExtraKeysView`) plus the top-right floating `toolbar`, registers `Privacy.addListener`, and starts the 3 s toolbar idle fade timer (`alpha = 0.4f` over 250 ms).
- `OnApplyWindowInsetsListener` pads `contentColumn` with `systemBars | displayCutout | ime` (shrinking the Wayland surface and lifting `DisplayExtraKeysView` above the IME), positions `toolbar` using `systemBars | displayCutout` + `8 dp` margins, sets `extraKeysView` visible only when `imeVisible && !Privacy.locked(this)`, cancels active extra-key presses when `!imeVisible`, and returns `WindowInsetsCompat.CONSUMED`.
- `onStart` starts and binds `TerminalService`. `onServiceConnected` registers `DisplayActivity` as a listener and immediately calls `finish()` if `machine == 0L || !guiAvailable || displayWindowCount <= 0`; otherwise it updates toolbar state, calls `attachSurfaceIfReady()`, and calls `syncHostClipboardToGuest()`.
- `onDisplayWindowsChanged` calls `finish()` (after dismissing `activeDialog` and detaching the surface) when `count <= 0`; `onRestarting` and `onExitAll` run `closeForServiceStop()` (dismiss `activeDialog`, clear host clipboard offer, reset input, detach surface, `finish()`).
- `onPause` sets `resumed = false`, unregisters display and clipboard listeners, dismisses `activeDialog`, clears the host clipboard offer, cancels VSync, resets `DisplayInputView`, and calls `extraKeysView.cancelPresses()` (preserving locked modifiers). `onStop` additionally calls `extraKeysView.clearAll()`, detaches the surface, removes the listener, and unbinds `TerminalService` while guest Wayland clients keep running inside the service.

### Surface attachment, `setSecure`, refresh rate, rotation reattach, VSync, and ADPF

- `installSurfaceView(secure)` sets `SurfaceView.setSecure(secure)` before inserting at `surfaceContainer` index `0` and installing `SurfaceHolder.Callback`.
- `syncSurfaceSecurity()` runs on `onResume`, `onPrivacyUnlocked`, and `Privacy.addListener` broadcasts; when `Settings.privacyMode(this)` differs from `appliedSecure`, `recreateSurfaceView` detaches the native surface, removes the old view, calls `clearActiveSurface()`, and inserts a new `SurfaceView`.
- `requestPreferredDisplayMode()` runs on `onCreate`, unlocked resume (`resumeUnlockedSession`), and foreground `DisplayManager.DisplayListener.onDisplayChanged`, setting `window.attributes.preferredDisplayModeId` via `selectPreferredDisplayModeId` (highest finite `refreshRate > 0f` matching current physical dimensions, preferring API 31+ modes with non-empty `alternativeRefreshRates`, preserving `current.modeId` on ties) and returning the chosen `Display.Mode`. `displayListener` is registered between `onResume` and `onPause` (with `onStop`/`onDestroy` cleanup) and ignores callbacks while finishing, destroyed, paused, or Privacy-locked.
- `surfaceChanged` calls `attachSurfaceIfReady()`, which checks unlocked state, valid non-zero `Surface`, and active GUI machine handle, closes `perfHintSession` and detaches a differing prior `attachedMachine` (`attachedMachine != 0L && attachedMachine != m`), applies `Surface.setFrameRate` (`preferredMode?.refreshRate ?: display?.refreshRate`, `FRAME_RATE_COMPATIBILITY_FIXED_SOURCE` plus `CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS` on API 31+, deduplicated per `(Surface, targetHz)`), records `lastDisplayRotation`, pushes `Native.displaySetCursorVisible(m, !directTouch)`, passes the active `display.refreshRate` in mHz (`refreshRateToMhz`, clamped `1_000..=1_000_000`, `0` if invalid) into `Native.displayAttachSurface`, syncs `perfHintSession` (`Native.displayPerfThreadIds(m, GpuService.venusPid)`), and calls `scheduleVsync()`.
- Foreground `displayListener.onDisplayChanged` checks `needsRotationReattach(lastDisplayRotation, d.rotation, surfaceWidth, surfaceHeight)` (`true` when `surfaceWidth > 0 && surfaceHeight > 0` on distinct `0..3` rotations with `(prev xor cur) == 2` or `surfaceWidth == surfaceHeight`, where `surfaceChanged` does not fire); when `true` it calls `attachSurfaceIfReady(preferredMode)`, else `syncDisplayRefreshRate(preferredMode)` (always updating `applySurfaceFrameRate` on `activeSurface`, plus `Native.displaySetRefreshRate` and `perfHintSession?.updateRefreshRate` when attached and `mhz > 0 && mhz != lastRefreshMhz`).
- `surfaceDestroyed` calls `detachSurface()` synchronously (cancelling VSync, closing `perfHintSession`, clearing `lastRefreshMhz`/`lastDisplayRotation`, calling `Native.displayDetachSurface`) and `clearActiveSurface()` before returning so native releases `EGLSurface` and `ANativeWindow` before SurfaceFlinger reclaims the buffer queue.
- `Choreographer` VSync is demand-started and self-rearming: `onDisplayFrameRequested`, `attachSurfaceIfReady`, `resumeUnlockedSession`, and `onUserTouchInteraction()` call `scheduleVsync()` (guarded by `!vsyncPosted && resumed && attachedMachine != 0L && !Privacy.locked(this)`); `onUserTouchInteraction()` also calls `perfHintSession?.onUserInteraction()` (clearing power-efficiency mode and sending a 250 ms-throttled API 36 `WORKLOAD_INCREASE` hint). `onChoreographerVsync(frameTimeNanos)` invokes `Native.displayVsyncNanos(m, frameTimeNanos)` (matching `vsync_phase.rs` bitfields and `lib.rs` workload constants), forwards the packed outcome to `perfHintSession?.applyVsyncOutcome(...)` (lazy thread sync, API 35/36 idle cooldown `WORKLOAD_RESET`, or clamped work-duration reporting), and calls `scheduleVsync()` while `DisplayPerfHintMath.isKeepArmed(packed)` holds. `cancelVsync()` calls `perfHintSession?.resetFrameTiming()` only when `vsyncPosted` was true.

### Touch, pointer, hardware keyboard, and IME input

- `DisplayInputView` gates live input via `activeMachine()` (returns `null` when `host.isLocked()` or handle is `0L`), consuming blocked events. `resetInput()` intentionally bypasses `isLocked()` (setting `resetting = true` for `DisplayTouchpad.Sink.button` releases and `DisplayTouchpad.Sink.scrollStop`, and reading `host.machineHandle()` directly) so locking mid-gesture still releases held buttons, terminates active scrolls (`axis_stop`), cancels direct touches (`TOUCH_CANCEL`), and clears native preedit.
- `onTouchEvent` requests focus and stamps `lastUserTouchMs` on `ACTION_DOWN`, then routes pointer devices (`SOURCE_MOUSE`, `SOURCE_MOUSE_RELATIVE`, `SOURCE_TOUCHPAD`, `TOOL_TYPE_MOUSE`) to `handleMouseTouch`, direct-touch mode to `handleDirectTouch` (`wl_touch` `DOWN`/`MOTION`/`UP`/`FRAME`/`CANCEL`), and default touchscreen mode to `DisplayTouchpad`.
- `onGenericMotionEvent` routes hardware pointer hover (`displayPointerMotion`), scroll wheel (batching `-AXIS_VSCROLL` and `AXIS_HSCROLL` scaled by `15f` with discrete steps and `AXIS_SOURCE_WHEEL` into one atomic `displayPointerAxis` frame), and `ACTION_BUTTON_PRESS`/`ACTION_BUTTON_RELEASE` (also stamping `lastUserTouchMs` on press).
- `DisplayTouchpad` tracks active pointers with reusable scratch arrays:
  - 1-finger drag beyond `slopPx` (`max(touchSlopPx, 4dp)`) emits relative deltas with velocity gain `clamp(1.0 + (distDp / dtMs) * 1.2, 1.0, 2.8)`.
  - 1-finger tap (`<= 240 ms`) emits `BTN_LEFT` click and records `lastLeftTapUpMs`; a second press within `280 ms` and `doubleTapSlopPx` enters `draggingLeft` (`BTN_LEFT` held until release, bypassing `movedPastSlop`, or cancelled if a second finger lands).
  - 2-finger drag beyond `slopPx` enters `scrolling`, tracks active X/Y scroll axes, and emits atomic natural finger-scroll frames (`-cdx / max(density, 1f) * 0.75f`, `-cdy / max(density, 1f) * 0.75f`, `discrete = 0`, `AXIS_SOURCE_FINGER`); leaving 2-finger state or calling `cancel()` emits `scrollStop` once for active axes.
  - 2-finger and 3-finger taps (`<= 300 ms`, within `multiTapSlopPx`) emit `BTN_RIGHT` and `BTN_MIDDLE` clicks.
- Hardware `KeyEvent`s in `onKeyDown`/`onKeyUp` pass system keys (`BACK`, `HOME`, `APP_SWITCH`, `VOLUME_*`, `POWER`) to `super`; mapped keys translate via `DisplayKeys.evdevOf`, OR `DisplayKeys.depressedMods` with `host.extraModsMask()`, attach `lockedMods`, and call `Native.displayKey`. Non-modifier key releases consume one-shot extra-key modifiers and send a keycode-`0` modifier sync.
- `DisplayInputView.onCreateInputConnection` configures `TYPE_CLASS_TEXT | TYPE_TEXT_FLAG_NO_SUGGESTIONS`, `IME_FLAG_NO_EXTRACT_UI | IME_FLAG_NO_FULLSCREEN | IME_ACTION_NONE`, optional English `hintLocales` when `Settings.englishKeyboard` is enabled, and clears any active native preedit (`clearComposing`). `DisplayInputConnection` routes `setComposingText` (converting UTF-16 cursor offset to UTF-8 bytes), `finishComposingText`/`commitText` + `ACTION_MULTIPLE` (clearing `composingText`, merging & consuming extra-key modifiers via `commitImeText`), `deleteSurroundingText` (`clearComposing`, forwarding UTF-16 lengths), `performEditorAction` (`KEY_ENTER`), and `sendKeyEvent` (`KEYCODE_DEL` `clearComposing`, `ACTION_DOWN`/`UP`, `ACTION_MULTIPLE`).
- `onDisplayImeState(active)` auto-shows the soft keyboard only when `resumed && !Privacy.locked(this) && active && !imeVisible` and `uptimeMillis - lastUserTouchMs <= AUTO_IME_WINDOW_MS` (`1_500 ms` on `DisplayActivity`); it never auto-hides on `active == false`.

### GUI extra-keys bar

- `DisplayExtraKeysView` lays out 9 keys (`ESC`, `TAB`, `CTRL`, `ALT`, `SUPER`, `←`, `↓`, `↑`, `→`) in a 36 dp `HorizontalScrollView` (minimum 40 dp per cell, scrolling horizontally only when `row.width` exceeds available width).
- Modifiers (`CTRL`, `ALT`, `SUPER`) support three states: Off, One-shot (tap toggles, cleared by `modifiersUsed()`), and Locked (long-press toggles, survives `modifiersUsed()`, shows `R.string.modifier_locked` notice and draws a rounded pill bar via `ExtraKeysView.drawIndicator`).
- Arrow keys repeat every 80 ms after the system long-press timeout; leaving the key's touch slop cancels the press.

### Foreground clipboard sync and Privacy lockdown

- `primaryClipListener` is registered only between `onResume` and `onPause`.
- **Android → Guest** (`syncHostClipboardToGuest`, triggered on service bind, `onWindowFocusChanged(true)`, unlock resume, and `primaryClipListener`): runs only when `resumed && hasWindowFocus() && !Privacy.locked(this)` and `activeMachine() != 0L`. Reads item 0 coerced text (`truncateUtf8` 1 MiB), skips when unchanged or matching `lastGuestClipboard` while `!hostClipboardActive`, otherwise calls `Native.displaySetClipboard(m, text)`.
- **Guest → Android** (`onDisplayGuestClipboard`): runs only when `resumed && !Privacy.locked(this)`, truncates to 1 MiB UTF-8, records `lastGuestClipboard`, clears host-offer tracking, and writes `ClipData.newPlainText`.
- **Revocation**: `clearHostClipboardOffer()` calls `Native.displaySetClipboard(m, null)` on `onPause`, `onStop`, `onDestroy`, `applyLockedState`, and `closeForServiceStop`.
- **Privacy lock/unlock**: `onPrivacyLocked` (`applyLockedState`) dismisses `activeDialog`, revokes the host clipboard offer, resets input, hides the soft keyboard, calls `extraKeysView.clearAll()` and hides `extraKeysView`, and detaches the surface (cancelling VSync). `onPrivacyUnlocked` rechecks `syncSurfaceSecurity()` and resumes focus, surface attach, VSync, and host clipboard sync.

### Floating toolbar and dialogs

- Collapsible pill (`▸`/`◂`) offers 6 Privacy-gated actions: switch to `MainActivity` (`FLAG_ACTIVITY_REORDER_TO_FRONT`, keeping GUI windows alive), multi-window switcher/closer dialog (lists `Native.readDisplayWindows` in reverse order with row activate and per-row `×` close), touch mode toggle (`↖` touchpad ↔ `◎` direct touch, persisted via `Settings.setDisplayDirectTouch` and updating cursor visibility), soft keyboard toggle (`Aa`), manual HiDPI scale picker (`Settings.DISPLAY_SCALE_OPTIONS`, persisted via `Settings.setDisplayScale` and applied via `Native.displaySetScale`), and close active window (`×`).
- Both dialogs open via `MaterialAlertDialogBuilder.showPrivate()` (`FLAG_SECURE`) and track `activeDialog` with identity-checked `OnDismissListener` for dismissal on pause, stop, lock, zero windows, or service stop.

## Dependencies (inbound / outbound)

### Inbound

- `android/terminal` (`MainActivity.openDisplay`), `android/service` (`TerminalService` posting `TerminalService.Listener` callbacks), `android/privacy` (`Privacy` lifecycle gate invoking `Privacy.Listener` and `Privacy.addListener`), `android/tests` (`DisplayTest`).

### Outbound

- `android/native` (`Native.display*`, `DisplayWindow`), `android/gpu` (`GpuService.venusPid` / `VenusPidRegistry`), `android/service` (`TerminalService`, `Settings`), `android/terminal` (`MainActivity`, `Ui.kt` helpers `dp`/`line`/`themeColor`/`touchFeedback`/`showPrivate`), `android/keys` (`ExtraKeysView.indicatorPaint` and `ExtraKeysView.drawIndicator`), `android/privacy` (`Privacy.locked`, `Privacy.addListener`/`removeListener`, `Privacy.protect`), `wayland` protocol contract (`DisplayKeys` evdev scancodes and XKB modifier bits aligned with `core/wayland/src/keymap.rs`, `MOD_SUPER = 1 shl 6`).

## Invariants and gotchas

- `SurfaceView.setSecure` takes effect only before Surface creation; toggling Privacy Mode requires `recreateSurfaceView` at `surfaceContainer` index `0` beneath `DisplayInputView`.
- `surfaceDestroyed` must call `detachSurface()` synchronously before returning so native releases `EGLSurface` and `ANativeWindow` prior to SurfaceFlinger teardown.
- `Privacy.Gate.resume()` runs after `DisplayActivity.onResume()`, so resuming with Privacy Mode enabled sees `Privacy.locked(this) == true` during `onResume()` and attaches only when `onPrivacyUnlocked()` fires; `applyLockedState()` guards `::inputView.isInitialized` / `::extraKeysView.isInitialized`.
- `resetInput()` must bypass `Privacy.locked()` for button releases, `scrollStop`, `TOUCH_CANCEL`, and preedit clearing so locking mid-gesture never strands held state.
- `DisplayActivity` dialogs use `showPrivate()` + identity-checked `trackDialog()`. `syncHostClipboardToGuest()` requires `hasWindowFocus()` and deduplicates against `lastGuestClipboard`.
- `DisplayKeys.MOD_SUPER` is `1 shl 6` (bit 5 skipped); `KEYCODE_SCROLL_LOCK` has `isModifier == true` without a `lockedMods` bit; `utf16OffsetToUtf8Bytes` counts the full 4-byte supplementary code point if an offset splits a surrogate pair. `DisplayTouchpad` double-tap-drag skips `slopPx` and cancels if a second finger lands. `DisplayPerfHintSession` wraps all ADPF/JNI calls in `runCatching` and does not reset `targetNs` in `close()`.

## Confirmed bugs / technical debt

- **Locked `sendKeyEvent` asymmetry**: `DisplayInputConnection.sendKeyEvent` returns `true` immediately when `host.isLocked()` is true before delegating system/unmapped keys to `super.sendKeyEvent(event)`, unlike `DisplayInputView.onKeyDown`/`onKeyUp` which delegate system keys (`BACK`, `HOME`, `APP_SWITCH`, `VOLUME_*`, `POWER`) to `super`.
- **Stranded XKB modifiers on Privacy lock**: `applyLockedState()` calls `extraKeysView.clearAll()` -> `syncExtraModifiers(0)` after `Privacy.locked(this)` is already `true`, so `activeMachine()` returns `null` and drops the `Native.displayKey` clear call while `detachSurface()` does not reset XKB modifiers.

## Open questions

None.

# website Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/website.md` for the paired decision history.
>
> Verified: 2026-12-29 (Phase 1 research across pages/assets, privacy policy, and Android manifest/code dependencies; Phase 2 verification 9 confirmed, 1 confirmed documentation gap)

## Responsibilities

Static site content, English privacy policy, standalone vector favicon, and local preview / Cloudflare Pages deployment guidance for Appine (`https://appine.sh`):

- `website/dist/index.html` — Minimal static landing page (`Appine`, `"Run Linux on Android."`, link to `privacy.html`).
- `website/dist/privacy.html` — 10-section English privacy policy (`Effective December 24, 2026`) documenting on-device Linux/terminal/audio/clipboard data handling, diagnostics export, built-in mirror probes and Debian rootfs download, Android permissions (including merged biometric permissions), Privacy mode, and retention/deletion rules.
- `website/dist/favicon.svg` — Standalone SVG favicon manually derived from Android's adaptive launcher icon vector and stroke color.
- `website/README.md` — Local HTTP preview command, Cloudflare Pages Direct Upload and Git integration setup, favicon adaptation notes, policy-to-source audit checklist, and Google Play checklist.

Runtime behavior, permission enforcement, networking, diagnostics, and UI live strictly in Android/kernel modules (`website/` has no build step or runtime code).

## Key types

No runtime classes, scripts, or build-generated artifacts live in `website/`. Tracked source files in `website/`:

- `website/dist/index.html` — Static HTML5 + inline CSS homepage.
- `website/dist/privacy.html` — Static HTML5 + inline CSS privacy policy with `@media print` and Cloudflare `<!--email_off-->` markers.
- `website/dist/favicon.svg` — Cropped (`viewBox="26 25 56 56"`) SVG combining Android's `#3DDC84` outline/even-odd white body (`#outline` `clipPath`) with solid `#000000` facial cutouts on a transparent background.
- `website/README.md` — Maintainer operational handbook and audit checklist.

## Public entry points

- `website/dist/index.html` — Site root (`/`) linking `<link rel="icon" href="favicon.svg" ...>` and `<a href="privacy.html">`.
- `website/dist/privacy.html` — Privacy policy (`/privacy.html` locally; Cloudflare Pages serves `/privacy` and redirects `/privacy.html` -> `/privacy`).
- `SettingsActivity` (`android/settings`) — Opens `PRIVACY_POLICY_URL = "https://appine.sh/privacy"` from Settings → About → Privacy policy (`R.string.settings_privacy_policy`) via `CustomTabsIntent` (`link_no_app` fallback).
- Contact link — `mailto:matthewlee0725@gmail.com` inside `<!--email_off-->...<!--/email_off-->` on `privacy.html`.

## Data flow / lifecycle

- **Zero-build Direct Upload delivery**: `website/dist/` holds canonical source files committed directly to Git (`website/README.md` sits outside `dist/` and is unpublished). Local preview runs `python3 -m http.server 8000 --bind 127.0.0.1 --directory website/dist`; production deploys manually via `npx wrangler pages deploy website/dist --project-name appine --branch main` (project `appine`, `https://appine.sh` / `https://appine.pages.dev`). Git integration backup settings specify root `website`, preset `None`, output `dist`, build `exit 0`.
- **Manual favicon derivation**: `website/dist/favicon.svg` copies the exact exterior `<clip-path>` (named `id="outline"` in the SVG), green stroke (`#3DDC84`, `stroke-width="7.17696"`, `stroke-linejoin="round"`), and even-odd white body path from Android's release launcher foreground (`ic_launcher_foreground.xml` + `colors.xml`), crops the `108x108` canvas to `viewBox="26 25 56 56"`, drops `ic_launcher_background.xml`, and fills the facial cutouts (`>` and `_`) solid `#000000` so they stay legible on light tabs.
- **Policy-to-code synchronization**: Each update to Android permissions, rootfs mirrors/downloads, diagnostics, tab persistence, Privacy mode, Documents provider, clipboard handling, or audio capture requires manually auditing `privacy.html` and redeploying via Wrangler.

## Dependencies (inbound / outbound)

### Inbound

- `android/build` — `AndroidManifest.xml` (`INTERNET`, `ACCESS_LOCAL_NETWORK`, `ACCESS_NETWORK_STATE`, `RECORD_AUDIO` + `hardware.microphone required="false"`, `FOREGROUND_SERVICE*`, `POST_NOTIFICATIONS`, `WAKE_LOCK`, `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`, `allowBackup="false"`, `data_extraction_rules.xml`, `diagnostic_paths.xml`), `build.gradle.kts` (`minSdk=30`, `targetSdk=37`, AndroidX deps, no ad/analytics SDKs), and merged manifest permissions (`USE_BIOMETRIC`, `USE_FINGERPRINT` from `androidx.biometric`).
- `android/settings` — Settings → About `Privacy policy` Custom Tabs link (`SettingsActivity.kt`), permission toggles, log export chooser, backup/restore UI.
- `android/setup` — `Rootfs.kt` mirror hosts (`OFFICIAL`, `TUNA`, `USTC`, `ALIYUN`), HTTPS probes, GitHub Debian tarball download with exact byte-size + SHA-256 check, HTTPS Alpine sources vs HTTP Debian `apt` sources (lacks `ca-certificates`).
- `android/service` — `TerminalService.kt`, `Settings.kt`, `Tabs.kt` (wake lock `RunPolicy`, `specialUse` FGS, tab snapshot persistence with `restore != null` exception on `onDestroy`, Privacy-mode `fileAccess` and OSC 52 gates).
- `android/reports` — `Diagnostics.kt` (`noBackupFilesDir/diagnostics` rotating `256 KiB` logs, `process-exits.txt`, `1 MiB` trace/tombstone cap, `diagnostic-exports` `drop(2)` pruning, `DiagnosticProvider`), `Notifications.kt`.
- `android/privacy` — `Privacy.kt` (`BIOMETRIC_STRONG or DEVICE_CREDENTIAL`, `FLAG_SECURE`, notification redaction, export authorization, `Documents.revokeAccess`).
- `android/documents` & `android/file-import` — `Documents.kt` (off by default, home writable / system read-only, revoked on disable/Privacy mode) & `TerminalFiles.kt` (SAF import into home).
- `android/terminal`, `android/vt`, `android/native`, `android/display` — User-triggered permission helpers (`NotificationPermission`, `LocalNetworkPermission` on API 37+, `BatteryOptimization`), `MicrophonePermission` + `hosts/android/src/audio.rs` (`EACCES` until Settings grant; foreground capture under `specialUse`), `MainActivity` + `ClipboardReads` (OSC 52 prompt), `DisplayActivity` (Wayland clipboard sync), and launcher vector/color design sources.

### Outbound

- Cloudflare Pages hosting (`appine`, `https://appine.sh` / `https://appine.pages.dev`, clean `/privacy` redirect, `email_off` handling, server access logs).
- Standard web browsers (`system-ui` fonts, SVG favicon, `@media print`) and visitor mail client (`mailto:`).
- Google Play Store User Data and Data safety policies.

## Invariants and gotchas

- **Direct `dist/` canonical source and manual deploy lag**: Never introduce a build script or assume Git commits publish automatically; under Cloudflare Pages Direct Upload, `privacy.html` updates (including `2026-12-24` `RECORD_AUDIO` / `ACCESS_LOCAL_NETWORK` additions) do not reach `https://appine.sh/privacy` until `npx wrangler pages deploy website/dist --project-name appine --branch main` is executed.
- **Preserve `<!--email_off-->` and zero JS/remote assets**: Keep `<!--email_off-->...<!--/email_off-->` around the `mailto:` link in `privacy.html` so Cloudflare does not inject email-obfuscation JavaScript; keep both HTML files free of `<script>`, `<form>`, and external URLs.
- **Mirror HTTPS vs default Debian HTTP distinction**: `Rootfs.kt` uses HTTPS + SHA-256 for mirror probes and the Debian rootfs tarball, but writes `http://` `apt` URIs for Debian (`Rootfs.Distro.DEBIAN.sources`); `privacy.html` and `website/README.md` require preserving this distinction.
- **Merged-manifest permission checks**: `USE_BIOMETRIC` and `USE_FINGERPRINT` come from `androidx.biometric` via manifest merging, not `android/app/src/main/AndroidManifest.xml`; always verify the **merged release manifest** rather than only source manifests.
- **Terminal `restore != null` retention exception**: `privacy.html` matches `TerminalService.onDestroy` (`if (restore == null) Tabs.clear(this)`), where interrupted-restore tab data stays on disk across exits until restored or replaced.
- **Wayland clipboard sync vs terminal OSC 52 disclosure nuance**: `privacy.html` describes paste and prompted terminal OSC 52 clipboard reads without separately mentioning automatic foreground clipboard sync when experimental Wayland graphical display (`DisplayActivity`) is active and focused.
- **Manual favicon parity**: Updating `ic_launcher_foreground.xml` or `colors.xml` does not auto-update `favicon.svg` (`debug` `colors.xml` overrides stroke color to `#F5DF4D`, whereas `favicon.svg` tracks release `#3DDC84`).

## Confirmed bugs / technical debt

- `website/dist/privacy.html` §2 covers paste and prompted terminal OSC 52 clipboard reads (`MainActivity` + `ClipboardReads`) without disclosing automatic foreground Wayland clipboard sync in `DisplayActivity` (`syncHostClipboardToGuest()` -> `Native.displaySetClipboard` without a per-read confirmation when GUI mode is active and focused).

## Open questions

- Should `website/dist/privacy.html` §2 explicitly distinguish experimental Wayland `DisplayActivity` foreground clipboard sync from terminal OSC 52 prompted reads?
- What request logging and log-retention policies apply to the Cloudflare Pages hosting for `appine.sh` / `appine.pages.dev`?
- What are the exact server-log retention and IP-address practices of the built-in mirror operators (`dl-cdn.alpinelinux.org`, `deb.debian.org`, TUNA, USTC, Aliyun, `raw.githubusercontent.com`) for Google Play Data safety declarations?

## To verify

- Live production currency of `https://appine.sh/privacy` and `https://appine.pages.dev` after the `2026-12-24` `privacy.html` update (requires Wrangler deploy and external HTTP check for `/privacy` redirect and `email_off` behavior).
- Merged **release** manifest (only `debug`/`debugAndroidTest` merged manifests were checked on disk) and Play Console Data safety / privacy policy URL declarations.
- Non-Chrome cross-browser favicon rendering, mobile/print/keyboard-focus layout rendering, and on-device Settings → About → Privacy policy Custom Tabs / `link_no_app` fallback navigation.

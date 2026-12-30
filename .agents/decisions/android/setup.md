# Rootfs, settings and login (android/setup) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/setup"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333). D1–D8 were seeded by hand from the retired design doc
> §11.1 and §11.4 and the round records in `docs/rounds/`, so their sources cite rounds; later
> entries cite commits.

## Constraint index (compressed active decisions)

> Full text of D10, D11, D15, D23: `git show 221a89b12e1dffa7b1432b9076078c1bffde46cb:.agents/decisions/android/setup.md`

- **D10** — Every build exposes execution mode in Debugging with a distinct current-mode summary and restart confirmation, disables it without a running kernel and persists Tier 0 when chosen; switching ends sessions and device layout/switching remain unverified (62a8c07; cf4f5e20; 20137e4c; d053be24, 39e55b4b)
- **D11** — CJK enlargement is an always-available on/off toggle with state summaries and no intermediate scale, affecting every narrow-rendered wide glyph rather than only CJK characters (0478dd5; 75123eef (shared labels and default); d053be24, 39e55b4b)
- **D15** — Rootfs uses KTX edit with commit=true for synchronous import records, while standard Preferences replace handwritten toggle accessibility; TalkBack behavior remains unverified (4c1a3ce; f8822b8b; 20137e4c; d053be24, 39e55b4b)
- **D23** — The always-available default-on volume-key tab-switch setting forwards to the service with English/Chinese summaries, has no modifier mode and falls back to system volume without another tab; device/localization coverage remains limited (61df6915; 20137e4c; d053be24, 39e55b4b)

> Full text of D14, D16, D22: `git show 5bd37526030bd7d7f70d048c38917b27d83f8c4b:.agents/decisions/android/setup.md`

- **D14** — Rootfs follows startup order and Settings separates its frame from fragment actions, while historical profile texts stay beside their callers and OLD_PROFILE must remain after UNMARKED_PROFILE because initialization is ordered (a546fea; 6c5f921 (the profile moved to an asset); f8822b8b; 20137e4c; d053be24, 39e55b4b)
- **D16** — Guest prose says Appine while appine: prefixes and paths stay lowercase, login rewrites the rules comment but the import-only motd leaves existing systems with their previous spelling (3f04bf5 (with android/terminal D28), 39e55b4b)
- **D22** — Settings omits density from configChanges and recreates on display-size changes, rebinds and renders afterward, retaining AndroidX login/cursor list dialogs while other dialogs close (e12f560; f8822b8b; 20137e4c; d053be24, 39e55b4b)

> Full text of D7, D21: `git show ec9ad94b862479935821fbfad2affa7bbdba355e:.agents/decisions/android/setup.md`

- **D7** — Before startup, write loopback-only /etc/network/interfaces only if missing and add osclock to the OpenRC boot runlevel only when no clock service exists, preserving user files and avoiding global rc_provide cycles and hwclock on a guest without an RTC. (round 187 (`187-app-init`))
- **D21** — Settings exposes Block, Bar or Underline and default-on blinking at any time via the service, with a current-shape summary and English/Chinese labels, while the unfocused view still draws a hollow cursor and the grouping and Chinese layout lack device confirmation. (77d7f36)

> Full text of D1, D3, D6, D25, D26, D35: `git show c4db5db249c93e2e122d88ef60153f67c94a1f62:.agents/decisions/android/setup.md`

- **D1** — First launch imports the bundled Alpine minirootfs from the APK without asking, Settings can switch to Debian 13 (`debian:trixie`) downloaded on demand from GitHub (slow from China without a proxy), and Ubuntu is not offered (rounds 99, 190)
- **D3** — Switching or resetting downloads and verifies the new tarball in the background while the old system keeps running, replacing the store only when ready (falling back to bundled Alpine on import failure, with a 30 s cancel join and restart-from-zero if killed) (round 190)
- **D6** — `login.sh` switches with `su <account> -c 'cd …; exec "$SHELL" -l'` (using `--session-command` when util-linux `su` offers it) so restored tabs keep their directory and job control, Ctrl-C skips Debian sudo install until next login, and package commands read from `/dev/null` (rounds 194, 206)
- **D25** — Settings summaries stay concise by omitting download sizes and reset distribution names while showing the resolved username (or root) for automatic login, keeping operational detail in switch confirmations (b2f96a63; 20137e4c; d053be24; 39e55b4b)
- **D26** — Screen-off policy uses a nonpersistent `ListPreference` and shared Material choice dialog for SLEEP, BUSY and ALWAYS synced with notification toggles, with vendor presentation and accessibility unverified (a3f7507e, 1e5de64e; 20137e4c; d053be24; 39e55b4b)
- **D35** — Settings exposes tab-list visibility as a service-backed nonpersistent `SwitchPreferenceCompat` before volume-key switching, with device layout and accessibility unverified (5c49c5a7; 39e55b4b)

> Full text of D8, D12, D28, D31, D32, D33, D36, D38, D39, D41: `git show 1ea0c1ef9d686d7126bec2029fc928d4f6fdfc6b:.agents/decisions/android/setup.md`

- **D8** — Only one rootfs is installed at a time with packages upgraded by the user (`apk`/`apt`), while Appine refreshes per-start integration files (D20, D30), switching discards old files, and rootfs export/import is planned for v1.x (round 99 (`99-choose-rootfs`); design doc §11.4; 8e211142; d053be24; 39e55b4b)
- **D12** — Settings uses nonpersistent service-driven AndroidX Preferences in a Material page (`liftOnScrollTargetViewId` on the preference RecyclerView, stale account loads discarded, scroll restored after insets and state), with deprecated target-fragment choice dialogs and device/TalkBack behavior unverified (55be399; f8822b8b; dd200589; 20137e4c; d053be24; 39e55b4b)
- **D28** — About works without service binding, listing Telegram, Project website and Privacy policy with URL summaries and unpinned Custom Tabs plus Version (`name (code)`) opening `PLAY_STORE_URL` (`io.github.mthli.appine`) via `com.android.vending` then HTTPS fallback with the missing-handler toast, while device/store routing remains unverified (d0a74e94, 0b3c5d8a; d053be24; 39e55b4b; 5f950434, 13675d1d, 5b213f09; 1afcffbc)
- **D31** — External file access renders service state, requires a Material confirmation on every enable (discarded on recreation), disables immediately, and is disabled by privacy mode (D32), with physical-device and accessibility behavior unverified (d0ddf170; d053be24; 39e55b4b)
- **D32** — The nonpersistent privacy switch confirms enabling before authentication, authenticates disabling without restoring file access, leaves the preference unchanged on cancel or unavailable auth, replays deferred notices, and protects Settings dialogs with secure-window helpers (f61072f3, 9c6c51a7; d053be24; 39e55b4b)
- **D33** — Save to file and Share prepare one authorized ZIP before the save picker, held single-use in a fragment ViewModel and deleted on cancellation, abandonment or completion, while process death discards authorization, provider failures may leave partial files, and cloud/slow transfers remain untested (c7309c0c, 9c6c51a7; d053be24; 39e55b4b)
- **D36** — Enable notifications appears first in Android only while app notifications are disabled, using the shared helper without service binding and refreshing on creation, permission results and resume, while Android 11–12, vendor navigation and TalkBack remain unverified (ce38e763; 39e55b4b)
- **D38** — App battery usage sits below notifications with separate summaries, refreshes visibility on resume and opens package details on tap, though vendors may move or rename those controls (7a931d97)
- **D39** — `appine-gpu` sets `VK_DRIVER_FILES` to the packaged Venus manifest and execs the opt-in command, requiring launcher updates if a distribution renames its Venus manifest (9cafc90b)
- **D41** — Debugging exposes a nonpersistent Vulkan GPU switch between Execution mode and Export diagnostic logs, enabled only while a kernel runs without a distro switch, confirming enable and disable with `showPrivate` restart dialogs and showing "Unavailable on this device" without a probed renderer, with non-English/Chinese layout and TalkBack unverified (b605a0a3)

> Full text of D2, D5, D13, D17–D19, D24, D27, D29, D30, D34, D37, D40, D43–D45: `git show 839fb8065ef8b0c81dc127c77a9bee392669f4e5:.agents/decisions/android/setup.md`

- **D2** — Tarballs are trusted solely by pinned version, length, and sha256 across ordered sources; resume continues on 206, restarts on 200, fails the source on other statuses (only the final hash validates 206 payloads), and verifies already-complete downloads without keeping partial files across calls (round 99 (`99-choose-rootfs`); design doc §11.4; 30d0fab3; 20137e4c; d053be24; 39e55b4b)
- **D5** — Default login is `"auto"` (lowest-UID regular account, else root); first regular-user login adds the user to `wheel`/offline `doas` (Alpine) or `sudo` (Debian) and writes NOPASSWD rules only while the shadow field shows no password (skipped by `su -`/ssh) (rounds 193 (`193-login-account`), 206 (`206-debian-sudo-progress`); design doc §11.1)
- **D13** — NOPASSWD rules refresh on every login (root included) and require an empty or `*` shadow field after any leading `!`, admin matching uses `grep -F` recorded only once `id -nG` confirms group membership, import-only mirror writes preserve edited sources (D4), and downloads fail immediately past pinned length (non-Alpine/Debian shadow formats and Debian sudo remain untested in containers) (711b034; d03c9b6 (the refresh, D19); a1367531; 20137e4c; d053be24; 39e55b4b)
- **D17** — `prepare` commits `KEY_DISTRO` before importing and deletes the tarball only after rename and dir sync so `Rootfs.importing` (defaulting to Alpine) resumes interrupted imports (fallback prepare records Alpine first, while a kill before `prepare` still resumes the prior distro) (237d663; 5d506bfb (recorded correction); a1367531; 20137e4c; d053be24; 39e55b4b)
- **D18** — `Rootfs.ensureContainersConfig` writes `containers.rootless.conf.d/appine.conf` (`netns = "host"`) only when missing, leaving podman/docker on their default overlayfs storage (legacy vfs/native stores are not migrated; future overlay features Appine lacks would fail) (0eb9e19, 869de68)
- **D19** — Login-rule refresh samples input metadata on first poll and subsequent changes, reads accounts and publishes rules under one lock, and acknowledges only successful refreshes so failed samples never become the baseline (d03c9b6, d5b808e8)
- **D24** — New Alpine imports cache four pinned bash packages, select bash for root, and install offline under `/run/appine-install.lock` while waiting for apk/apt locks and keeping network Debian sudo outside the bundled lock (preserving fallback/retry cache on failure and existing systems) (7aa817af; 20137e4c; d053be24; 39e55b4b)
- **D27** — New Alpine imports stage an independent offline `procps-ng` bundle installed before account selection under `/run/appine-install.lock`, re-add `procps-ng` by name, keep failed caches for retry, and respect later user removal (existing stores are not migrated) (410ef192; 20137e4c; d053be24; 39e55b4b)
- **D29** — New Alpine imports stage an independent SHA-256-pinned `bubblewrap` 0.12.0-r0 / `libcap2` 2.78-r0 bundle installed before account selection under the shared lock, re-add `bubblewrap` by name, preserve failed caches without blocking login, and respect later removal (0815b3e4; d053be24; 39e55b4b)
- **D30** — Every kernel start refreshes the static guest browser client and endpoint config, replacing only Appine's OSC prototype while preserving custom launchers/symlinks, and stock profiles export `/usr/local/bin/xdg-open` when `BROWSER` is unset (edited profiles and non-profile shells skip it; Android auth unverified) (8e211142; d053be24; 39e55b4b; b560bc31)
- **D34** — Prompt hooks restore sanitized `PWD` via OSC 2 (`ash` after its visible prompt) while bash `PS0` (only when history advances) and deduplicated zsh `preexec` report submitted commands (ash has no command-title hook; custom profiles/prompt frameworks can interfere) (b04ebd4e, 9f9ba8d7; 39e55b4b)
- **D37** — The import-time welcome template lists `apk`/`apt` package commands, three Codex install commands, and the issues URL (existing stores keep their old message; example was not run on either distro; `git` was added in `0f0cceab` and removed in `d565c954`, both without a `MODULE` Decision) (39ba9e3a, 0f0cceab; 39e55b4b; d565c954)
- **D40** — Alpine stores run one-time offline OpenRC setup on both new imports and upgrades (sourcing missing packages from the APK, adding `openrc` to world, removing caches, and recording completion after verifying default runlevel and lock dir, preserving staged installers on failure; custom `inittab` or apk conflicts can block completion) (d0ff9a31, 7e85e8dc)
- **D43** — Login bootstrap runs privileged setup only after `flock` succeeds, allows SIGINT interruption during cancellable installs while ignoring SIGINT in short setup steps, and must restore default SIGINT on every shell exec path (6f2776f3, 9b179de1)
- **D44** — `scripts/fetch-rootfs` assets mode emits filenames, digests, and APK destinations while ordinary output keeps packages ahead of tarballs, requiring bundle destinations and shared dependencies to stay synchronized with pins (d10f2973)
- **D45** — `Rootfs` advances its generation under the reset write lock and rechecks it under the same lock when publishing deferred file imports so a reset invalidates stale work (f495f2cc)

## Active (full detail)

### D4: Imports choose a mirror automatically and users can switch presets on a running guest

- **What**: Import picks the fastest completed probe (distro order breaks ties, with the official mirror as fallback), and an explicit switch stages the same preset template beside the live file, rechecks the live file’s fingerprint and renames it into place.
- **Why**: Choosing the initial mirror before publication avoids a background write racing store replacement, while an explicit switch lets users change sources without restarting.
- **Tradeoffs**: Import ignores late probes, and even an added comment makes a live file count as custom when matching presets.
- **Watch out**: A guest editor can still change the file between the final fingerprint check and the rename.
- **Source**: rounds 99 (`99-choose-rootfs`), 190 (`190-settings-default-alpine`), 203 (`203-mirror-keeps-lines`); a1367531; 20137e4c; d053be24; 39e55b4b, 568b6a48, b7f8f58f

### D9: Distributions, first boot, logins and guest shell integration form android/setup
- **What**: android/setup covers `Rootfs.kt`, guest login/OpenRC/shell-integration/browser-launcher/GPU-launcher assets and `scripts/fetch-rootfs` in one source-verified map tightened under 75% (2026-12-12 refresh), with `To verify` kept to unverified residuals, while `SettingsActivity.kt` belongs to `android/settings` and service lifecycle stays in `android/service`.
- **Why**: `android/setup.md` reached 49,174 B (106.7% of one read) while mixing guest rootfs/shell setup with the Settings UI.
- **Tradeoffs**: Changes spanning both rootfs/account logic and the Settings UI touch both `android/setup` and `android/settings`, pre-split Settings decisions remain here, and sibling concerns stay in `android/privacy`, `android/licenses`, `android/terminal`, `android/vtcore`, `android/vt` and `android/build`.
- **Watch out**: Changes to `Distro` metadata or `regularAccounts` must check `android/settings` consumers, while in-place shadow edits can still delay NOPASSWD refresh and shell-hook/device checks remain open.
- **Source**: 12c4afa (bug list since updated by 237d663, d03c9b6); 5d506bfb; a1367531; 7aa817af; f8822b8b; 20137e4c; 8e211142; 9c6c51a7; 81f60bef; d053be24; 60790c14; 39e55b4b; e4d7bbe5; 5980ca1d

### D20: Profile migration installs companion prompt hooks without overwriting user edits
- **What**: Recognized unmodified profiles migrate by text/hash, install bashrc/ashrc and zshrc companions before the profile, integrate bash through the profile and Alpine’s system bashrc, expose ash hooks through an unset ENV, and source /etc/profile.d/appine.zshrc to register precmd/preexec inside an anonymous function using emulate -L zsh, with sanitized title reporting in D34. Current hooks escape control characters and backslashes, integrate login and nested zsh and Debian bash, mark continuation prompts, and preserve ash's ENV through stock doas rules while respecting customized profiles.
- **Why**: Prompt features need marks after user startup files and in supported nested shells, while new Alpine logins use bash.
- **Tradeoffs**: Customized profiles and doas rules take precedence, and an asynchronous theme or overwritten PS1 can still remove marks.
- **Watch out**: Record replaced profile hashes for upgrades and install nested zsh integration on a subsequent kernel start if the shell was added to a running store.
- **Source**: 6c5f921, 2b04a43; a7d8c9f5; a809c5a8; 7aa817af; 20137e4c; d053be24; b04ebd4e; 9f9ba8d7; 39e55b4b; 4a10bc49, 4309ef58, acc5a7a0, 6e0c0f16

### D42: Alpine stores seed bash startup files once for `/etc/skel`, root and existing regular users

- **What**: `Rootfs.ensureBashStartup` runs on new Alpine imports and once per existing Alpine store via `/var/lib/appine/bash-startup-done`, writing `/etc/skel/.bash_profile` and `.bashrc` (`overwrite = false`) and seeding missing `.bash_profile` (unless `.bash_profile`, `.bash_login` or `.profile` exists) and `.bashrc` owned by `uid:gid` for `root` and existing regular `/bin/bash` accounts (UID 1000–65533, non-negative GID) whose home already exists as a non-regular entry.
- **Why**: Alpine login tabs run `bash -l`, which skips `~/.bashrc` without a login file, and neither Alpine's minirootfs nor its `bash` package ships `/etc/skel` or user bash startup files.
- **Tradeoffs**: Missing or symlinked regular-user homes are skipped rather than created or dereferenced, intentional dotfile deletions are respected after the marker is written, and stores that wrote the marker before `125f3d00` are not re-run.
- **Watch out**: A non-directory replacing `/etc/skel` fails fresh-import or direct-caller startup before boot (existing stores degrade under D47), non-directory home entries rely on `exists` failing with `ENOTDIR`, and live `TerminalService` upgrade cold starts and 16 KB-page devices remain unverified.
- **Source**: 9f3e93ed, 125f3d00; 12ac97cf

### D46: Login admin setup serializes under `/run/appine-rules.lock` and gates `bash`/`doas` completion on world registration

- **What**: First-login admin setup and atomic `20-wheel.conf` updates share root-only `/run/appine-rules.lock` with defensive `admins` deduplication in `refresh_rules`, while `install_bash` and `install_doas` create root-only `/run/appine-install.lock` under `umask 077` and remove the `bash` bundle or create `doas-installed` only after `apk_add <name>` succeeds (preserving `/bin/bash` launch on partial failure, custom non-apk `doas`, user removals, and Debian `sudo`).
- **Why**: Concurrent first logins could race to duplicate `/var/lib/appine/admins` rows or corrupt `20-wheel.conf`, and partial local-APK installs could drop the `bash` bundle or mark `doas` installed before apk world registration succeeded.
- **Tradeoffs**: A partial `apk_add <name>` failure triggers one extra fast offline registration check on the next login, and first-login admin setup briefly contends with `--refresh-rules` on `/run/appine-rules.lock`.
- **Watch out**: On-device `MachineTest` verification remains pending, and `install_doas` assumes any apk-managed `doas` can be re-added offline by name with `/dev/null` repositories.
- **Source**: 5cff644e

### D47: Per-start rootfs configuration isolates sub-steps and degrades on existing stores while failing fast on fresh imports

- **What**: `Rootfs.prepareStart` runs all seven per-start helpers and their independent sub-steps through `runSetupStep`, `writeStep`, `readMarker`, shared path constants, and `cachePackage` reuse, returning whether `/etc/appine/browser` was written, leaving `bash-startup-done` unwritten until all seeding writes succeed, throwing via `FAIL_FAST` on fresh imports, and reporting `IOException`s to `onFailure` on existing stores.
- **Why**: Obstructed paths, symlinked directories, unreadable markers, or full-disk errors in optional per-start writes previously aborted startup on existing stores and locked users out of a repair shell.
- **Tradeoffs**: Permanently obstructed paths on an existing store (such as a symlinked `/etc/skel` before `bash-startup-done` exists) are retried and reported on every start until repaired.
- **Watch out**: Direct callers of individual `ensure*` helpers still fail fast unless they pass `onFailure`, and unreadable one-time markers skip their migration instead of re-seeding user-deleted files.
- **Source**: 12ac97cf, f7d164db

### D48: Rootfs setup batches operations in one `StoreAccess` session and skips unchanged rewrites

- **What**: `Rootfs` setup helpers run through an internal `StoreAccess` backed by `Native.withStore`, skipping byte-identical overwrites for `/var/cache/appine/doas.apk` and `/usr/local/libexec/appine-open-url` (`writeIfChanged`), skipping `xdg-open.sh` and `appine-gpu.sh` reads/writes when a non-legacy regular file exists, returning `StartPreparation(browserReady, openRcDone)` from `prepareStart`, and reading `/etc/passwd` once in `loginAccount`.
- **Why**: `Rootfs.prepareStart` previously incurred roughly thirteen exclusive `Store::open` and `fdatasync` cycles per Alpine cold start while unconditionally rewriting unchanged binaries and re-reading launcher assets.
- **Tradeoffs**: Checking equality reads `doas.apk` and `appine-open-url` on each cold start instead of blindly overwriting them, and `prepareStart` changes its return type from `Boolean` to `StartPreparation`.
- **Watch out**: Byte-identical files keep their existing mode and owner, and an obstructed `openrc-setup-done` marker returns `openRcDone = false` without reporting a `prepareStart` error so `ensureOpenRc` handles it.
- **Source**: 641769ab

### D49: Interactive Bash saves new history at each primary prompt

- **What**: Interactive Bash enables `histappend` for normal exits and runs `history -a` at each primary prompt when history is enabled, `HISTFILE` is nonempty and `HISTFILESIZE` is not zero.
- **Why**: An Android force-stop skips Bash’s exit-time save, so a new login could lose commands that had already finished.
- **Tradeoffs**: A command can still be lost if Bash dies before reaching the next prompt.
- **Watch out**: An edited profile can skip migration, and replacing `PROMPT_COMMAND` can disable the save hook.
- **Source**: 35c0736b

### D50: Rootfs backup import swaps atomically with crash recovery and asynchronous cleanup

- **What**: `Rootfs` streams exports and staged `rootfs.tmp` imports with cancellation checks before validation/sync/swap, `onFinalizing` callbacks, atomic `rootfs -> rootfs.old` and `rootfs.tmp -> rootfs` swap with `recoverSwap` (run from `startOrImport` and `prepare`, avoiding `access.write` in `isReady`), `commitDistro`, `BackupFailure`/`BackupError` mapping, and `stageForCleanup()` retiring replaced or aborted trees to sibling `rootfs.trash-*` directories deleted on a serial daemon `appine-rootfs-cleanup` executor drained before a new import or reset.
- **Why**: Restoring a backup must preserve the existing rootfs across cancellation, validation errors, `ENOSPC`, or mid-swap crashes without racing `DocumentsProvider` opens or stalling completion on synchronous directory deletion under `access.write`.
- **Tradeoffs**: Import requires headroom for both `rootfs` and `rootfs.tmp`, disk space from retired trees is reclaimed asynchronously in the background, and an immediate crash leaves `rootfs.trash-*` until the next `recoverSwap`, `importBackup`, or `reset`.
- **Watch out**: A crash between `swapStore`'s directory sync and `commitDistro` can briefly desync the stored distro preference, rapidly filling the new guest before background deletion finishes sees reduced free space, and large-store device testing remains pending.
- **Source**: 7c8c57c9, 0e8b2b24

### D51: `Rootfs.reset` stages retired trees asynchronously while `parsePasswd` and `LoginRules.poll` harden inputs and batching

- **What**: `Rootfs.reset` stages old rootfs trees via `stageForCleanup`, calls `syncDir` and `deleteInBackground` (throwing `IOException` if `dir.exists()`), `Rootfs.prepare` awaits prior cleanup via `awaitCleanup()`, `parsePasswd` rejects negative `uid` or `gid`, and `LoginRules.poll` accepts optional pre-sampled `loginRuleInputs`.
- **Why**: Synchronous deletion in `Rootfs.reset` ignored failures (letting a surviving `meta.db` reopen the old distro), `parsePasswd` accepted negative GIDs, and `LoginRules.poll` redundantly re-read `loginRuleInputs`.
- **Tradeoffs**: Disk space from a reset distribution is reclaimed asynchronously unless `Rootfs.prepare` awaits cleanup first.
- **Watch out**: Keep `Rootfs.prepare` and `importBackup` synchronizing on the single-threaded cleanup executor before importing so retired trees never race fresh imports.
- **Source**: 0dbe5b03

### D52: Bundled Alpine imports copy `rootfs.tgz` to `cacheDir` and reuse `Native.importRootfs`

- **What**: `Rootfs.prepare` copies `rootfs.tgz` from `assets.open` into `cacheDir` and imports through `Native.importRootfs` rather than opening a seekable `AssetManager.openFd` descriptor.
- **Why**: Reusing `assets.open` and `Native.importRootfs` keeps bundled Alpine setup resilient to APK repackaging and avoids splitting rootfs import paths for a minor one-time 4 MB cache copy.
- **Tradeoffs**: Retains a one-time 4,029,999-byte write and page-cache reread in `cacheDir` on fresh Alpine setup or reset.
- **Watch out**: Fresh Alpine imports require roughly 4 MB of free cache space, and distro-record/Debian-tarball retention guarantees remain unchanged.
- **Source**: fcdbaa3d, a1fcba86

### D53: Login and profile setup configure `XDG_RUNTIME_DIR` and Wayland environment automatically

- **What**: When `/run/appine/wayland-0` exists, `login.sh` pre-creates `0700` `/run/user/$uid` owned by `$uid:$gid` before `su`, `profile.sh` sets `XDG_RUNTIME_DIR` (falling back to `0700` `/tmp/appine-runtime-$uid`), symlinks `$XDG_RUNTIME_DIR/wayland-0 -> /run/appine/wayland-0`, and exports `WAYLAND_DISPLAY`, `XDG_SESSION_TYPE`, and toolkit Wayland hints, with the replaced `profile.sh` SHA-256 recorded in `Rootfs.REPLACED_PROFILES`.
- **Why**: Unmodified Wayland clients should run out of the box as root or non-root UID 1000 without manual environment setup or a world-writable `/run`.
- **Tradeoffs**: Non-login shells that bypass `/etc/profile.d/appine.sh` do not receive the Wayland variables unless inherited from a login shell.
- **Watch out**: Existing stores with a customized `/etc/profile.d/appine.sh` preserve their custom file and require manual sourcing or addition of the Wayland block.
- **Source**: de5bb148

### D54: `appine-x11` launches rootful `Xwayland` with isolated X11 toolkit environment and `/tmp/.X11-unix` setup

- **What**: `Rootfs.ensureX11Command` (sharing `ensureExecAsset` with `ensureGpuCommand`) installs `appine-x11.sh` to `/usr/local/bin/appine-x11` when `prepareStart(..., gui = true)` runs, launching rootful `Xwayland -noreset -displayfd 3` over a temp FIFO with isolated X11 toolkit env (`unset WAYLAND_DISPLAY`), exit/signal cleanup, and a missing-socket hint quoting `"Graphical display"`, while `login.sh` pre-creates `1777` `/tmp/.X11-unix` as root when `/run/appine/wayland-0` is a socket.
- **Why**: Legacy X11 toolkits and desktop apps need a turnkey rootful X11 launcher for both root and UID 1000 logins with error guidance matching the renamed `"Graphical display"` Settings toggle.
- **Tradeoffs**: Each `appine-x11` invocation runs inside one rootful Xwayland window, users install `xwayland` (plus `mesa-egl`, `xkbcomp`, `xkeyboard-config` on Alpine) themselves, and existing stores keep an already-installed `/usr/local/bin/appine-x11` until replaced or reset.
- **Watch out**: Distributions shipping `Xwayland < 24` without native rootful `xdg-shell` resizing may open at a fixed size until upgraded.
- **Source**: 23a6ba8d, 15cc0def

### D55: Alpine profiles export `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` when unset

- **What**: `profile.sh` exports `CHROMIUM_USER_FLAGS='--disable-gpu-sandbox'` whenever `/etc/alpine-release` exists and `CHROMIUM_USER_FLAGS` is unset (outside the Wayland-only block so headless and X11 launches are covered too), with the replaced `profile.sh` SHA-256 appended to `Rootfs.REPLACED_PROFILES` and covered by `StartConfigTest`.
- **Why**: Alpine 3.24's musl routes `pwrite()` through `pwritev2` (aarch64 syscall 287), crashing Chromium 158's GPU-process seccomp-BPF filter on startup while Debian glibc builds remain unaffected.
- **Tradeoffs**: Relaxes Chromium's GPU-process seccomp sandbox on Alpine (keeping Zygote, Renderer, and Network sandboxes active), accepts the `+68.6 ms` / `+87.7 MiB` `llvmpipe` probe cost on default launches, and skips migration on manually edited `/etc/profile.d/appine.sh` files.
- **Watch out**: Remove this workaround (recording its SHA-256 in `REPLACED_PROFILES`) once Alpine patches Chromium's GPU seccomp policy for `pwritev2`, and note that user startup scripts assigning rather than appending `CHROMIUM_USER_FLAGS` will override it.
- **Source**: 0dec6ca9
### D56: Arch Linux ARM is a third distro, with a rootfs built from packages and pinned as a release asset

- **What**: `Rootfs.Distro.ARCH` ("Arch Linux ARM") downloads `archlinuxarm-aarch64-minimal.tar.gz` from the fork's GitHub release, pinned by sha256 and length, and writes `/etc/pacman.d/mirrorlist` with `Server = <base>/$arch/$repo` lines, the probed mirror first and the rest after it. The tarball is built by `scripts/build-arch-rootfs`: `pacman --root` into a directory with `systemd` and `libmakepkg-dropins` assumed installed, the Arch Linux ARM keyring initialized under `qemu-aarch64-static`, no bind mounts, then systemd's units/sysusers/tmpfiles files, its NSS modules and its PAM modules removed, and the wheel and users groups and `/etc/os-release` written. `login.sh` selects the wheel group with sudo on `/etc/arch-release` and tests `$tool` rather than `$group = wheel`, so Arch does not take Alpine's addgroup/doas path; the bash and zsh rc hooks now cover every non-Alpine store.
- **Why**: The official `ArchLinuxARM-aarch64-latest.tar.gz` cannot be pinned (no version, digest or length), weighs about 0.9 GB, ships systemd as init and has no `/etc/inittab`, which the kernel's boot parser reads. A rootfs built from packages is 86 MiB, verifiable by digest like Debian's, and boots the way Appine expects.
- **Alternatives**: Ship the official tarball and strip it after import (no digest to verify before the import, and a 0.9 GB download); bundle the tarball in the APK like Alpine's (86 MiB more in every APK, for a distro most users never pick); install Arch with `pacstrap`/`arch-chroot` (needs a working init and mounts Appine cannot provide).
- **Chosen**: Build the rootfs once with host `pacman --root`, publish it as a release asset of the fork, and pin its sha256 and length in `Distro.ARCH`, so the import path is identical to Debian's and the build is reproducible by `sudo scripts/build-arch-rootfs`.
- **Tradeoffs**: The tarball is hosted by the fork rather than by the project, so a fork that disappears breaks the download (the pinned digest only guarantees that whatever arrives is the right file); and the build needs a host with `pacman` and `qemu-aarch64-static`, so it is not part of the normal build.
- **Risks**: Guest programs cannot be exercised on x86_64 (Tier 0's SIMD stubs need an aarch64 host, so even Alpine's busybox dies with `SIGILL`), leaving on-device behaviour — pacman's sandboxing, sudo's setuid path, the PAM configuration after the systemd modules are removed — unverified; the rootfs is a rolling-release snapshot, so its pinned digest ages and a refresh means a new release asset and a new pin.
- **Source**: e4e2da55

### D57: Several rootfses are installed side by side and one is active through a prefs registry

- **What**: `Rootfs` keeps a registry of installed stores in the `rootfs` prefs: `stores` holds `DISTRO:DIR` pairs separated by commas and `active` names the distro of the store the app runs; `store()`, `isReady()` and `installed()` resolve through it, so Documents, Diagnostics and the terminal keep working unchanged. A ready pre-registry `filesDir/rootfs` migrates lazily into an entry for its recorded distro, kept in place; new stores are named `rootfs-<distro>`. `prepare` registers and activates the app's own store (and re-activates a ready one so a cleared registry heals), `importBackup` re-points the registry at the distro a backup swapped in under its real directory, and `remove` retires a non-active store and drops its entry. `TerminalService.switchTo` switches an installed distro at once and downloads only a new one; `replace` keeps the previous rootfs (only `reset` retires the active store); the failed-start fallback re-activates Alpine. Settings marks installed distros, confirms an installed switch with a files-kept message and offers a Remove rootfs row. Kernel backup validation learns Arch (`/etc/arch-release`, `BackupDistro::Arch`).
- **Why**: Users want Alpine, Debian and Arch installed side by side and to switch between them without re-downloading or losing files; the kernel already runs several machines per process, so the whole feature fits in the Android layer.
- **Alternatives**: One store per distro chosen at first use with the others re-imported on every switch (re-downloads and loses files); a database or JSON registry (a comma-separated prefs string is enough for three distros and matches the existing `distro` key's style); moving the legacy store into `rootfs-alpine` on migration (an unnecessary rename of a multi-hundred-megabyte tree that a kill could interrupt).
- **Chosen**: A lazy, in-place migration and a registry keyed by distro with the active distro's directory as the app's store, keeping every existing caller of `store()`/`isReady()` working untouched.
- **Tradeoffs**: Disk holds every installed rootfs (removal is explicit); `store()` now reads prefs on each call (cached by SharedPreferences); the registry is a plain string, so a corrupt entry is skipped rather than repaired.
- **Risks**: Migration and switching are unverified on device until an ARM64 run (the host has no JVM/SDK and guest binaries SIGILL on x86_64); a store deleted outside the app leaves a registry entry whose `isInstalled` is false until the next `prepare` re-registers or `remove` retires it.
- **Source**: d3149d26

### D56: `Rootfs.dbtCacheDir` stores `.dbt` caches in `cacheDir` and retires legacy and stale cache trees on store transitions

- **What**: `Rootfs` adds `dbtCacheDir(context)` (`cacheDir/dbt-cache`), stages legacy `File(store, "dbt-cache")` into `store.parentFile` (`rootfs.trash-*`) and collects leftover `cacheDir/dbt-cache.trash-*` in `recoverSwap` for background deletion, retires `dbtCache` atomically on committed `swapStore` (preserving it on rollback) and `reset`, clears stale `dbtCache` on fresh default-store `prepare`, and shares private trash helpers (`dbtCacheFor`, `trashDirsFor`, `deleteTrashDirs`, `addUnique`).
- **Why**: Moving Android's `.dbt` cache into `cacheDir` requires reclaiming legacy `filesDir/rootfs/dbt-cache` directories on upgrade and retiring `cacheDir/dbt-cache` whenever the default rootfs store is replaced or reset.
- **Tradeoffs**: Upgrades discard pre-migration `.dbt` files in `filesDir/rootfs/dbt-cache` (triggering one cold rebuild if the engine fingerprint did not change) rather than risking moving fingerprint-mismatched files into `cacheDir`.
- **Watch out**: Isolated test stores (`store != store(context)`) intentionally skip `dbtCacheDir(context)` cleanup, so any future non-default production store path would need explicit cache-dir plumbing.
- **Source**: 768ab333

## Superseded

- ~~The execution tier is chosen in Settings in every build (5c34951, round 190)~~ → replaced by **D10** in 62a8c07 (2026-11-04)
- ~~`ensureContainersConfig` also chooses vfs in `/etc/containers/storage.conf` (rewriting an active `driver = "overlay"` line) and the native snapshotter in `/etc/docker/daemon.json` (0eb9e19)~~ → replaced by **D18** in 869de68 (2026-11-08)
- ~~A password set inside a running session keeps NOPASSWD until the next tab logs in (D13's tradeoff, 711b034, and D9's watch-out, 12c4afa)~~ → replaced by **D19** in d03c9b6 (2026-11-09)
- ~~`OLD_PROFILE` is built from `PROFILE`, the profile kept as a Kotlin string (D14's watch-out, a546fea)~~ → replaced by **D20** in 6c5f921 (2026-11-10)
- ~~D4’s manual mirror selection and rewriting of built-in hosts in existing sources~~ → replaced by **D4** in a1367531 (2026-11-12)
- ~~D10’s debug-only execution-tier row~~ → replaced by **D10** in cf4f5e20 (2026-11-13)
- ~~D12’s inflated custom Settings rows and hand-written switch accessibility~~ → replaced by **D12** in f8822b8b (2026-11-13)
- ~~D15’s custom toggle accessibility compat wrapper~~ → replaced by **D12** in f8822b8b (2026-11-13, implicit refinement)
- ~~D20’s ash marks written only by the login profile~~ → replaced by **D20** in a809c5a8 (2026-11-13, existing-entry match; the cited a7d8c9f5 Decision describes zsh)
- ~~D20’s bash hooks kept inline in the login profile~~ → replaced by **D20** in 7aa817af (2026-11-13, implicit refinement)
- ~~The keep-awake switch introduced by a3f7507e~~ → replaced by **D26** in 1e5de64e (2026-11-13, predecessor predates structured Decision records)
- ~~The immediate system-directory toggle summarized under D12~~ → replaced by **D31** in d0ddf170 (2026-11-14)
- ~~Inline zsh integration with eval-based registration under D20 in a7d8c9f5~~ → replaced by **D20** in 4a10bc49 (2026-11-16), retaining the existing loading scope and prompt marks.
- ~~Stage OpenRC exclusively during import of a new Alpine store in d0ff9a31~~ → replaced by **D40** in 7e85e8dc (2026-11-19).
- ~~Open the HTTPS Google Play details URL for `BuildConfig.APPLICATION_ID` in About's Version action in 0b3c5d8a~~ → replaced by **D28** in 1afcffbc (2026-11-21).
- ~~Leave pre-existing regular Alpine accounts untouched during one-time bash startup seeding in 9f3e93ed~~ → replaced by **D42** in 125f3d00 (2026-11-21).
- ~~D9 combined ownership of Rootfs and SettingsActivity (12c4afa)~~ → replaced by **D9** and android/settings **D1** in e4d7bbe5 (2026-11-22).
- ~~Refreshing login rules only when /etc directory entries change~~ → replaced by **D19** in d5b808e8 (2026-11-24)
- ~~Replacing a stock mirror configuration after rootfs publication~~ → replaced by **D4** in 568b6a48 (2026-11-24)
- ~~Leaving login or nested zsh and nested Debian bash without Appine hooks~~ → replaced by **D20** in acc5a7a0 (2026-11-25)
- ~~Losing the ash ENV hook under stock doas -s~~ → replaced by **D20** in 6e0c0f16 (2026-11-26)
- ~~Failing startup before boot on existing-store per-start configuration write errors (including a non-directory `/etc/skel` in D42)~~ → replaced by **D47** in 12ac97cf (2026-11-26, implicit refinement)
- ~~D4 limited package-source writes to import, even for an explicit user selection (568b6a48)~~ → replaced by **D4** in b7f8f58f (2026-11-28)
- ~~Deleting `rootfs.old` and aborted `rootfs.tmp` trees synchronously inside `swapStore`, `importBackup` and `recoverSwap` (7c8c57c9)~~ → replaced by **D50** in 0e8b2b24 (2026-12-09, implicit refinement)
- ~~D8's one rootfs at a time with switching discarding old files~~ → replaced by **D57** in d3149d26 (2026-12-12): several rootfses stay installed and switching keeps them.
- ~~Open a fresh APK asset descriptor per Alpine import attempt and cache only downloads (fcdbaa3d)~~ → replaced by **D52** in a1fcba86 (2026-12-16)

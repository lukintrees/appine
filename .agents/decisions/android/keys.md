# Extra keys (android/keys) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/keys"`
>
> Last distilled: 2026-12-29 (HEAD = 768ab333)
>
> Decisions on android/keys made before it was split from android/terminal keep their `android/terminal` tags and live in `.agents/decisions/android/terminal.md`: D4, D12, D14, D15 and D19–D23.

## Active

### D1: Extra-key views own their layouts, gestures and modifiers

- **What**: android/keys owns extra-key rendering, gestures, layouts and shared indicator helpers, while activity integration remains in android/terminal. Cancelling active presses clears highlights and repeat callbacks while retaining the current page and modifier state.
- **Why**: The extracted subsystem needs a focused architecture reference with explicit integration boundaries.
- **Tradeoffs**: Pre-split decisions remain in the parent snapshot and related changes may require several maps.
- **Watch out**: The split preserves inherited verification and open issues; it is not a fresh full audit.
- **Source**: 60790c14; 39e55b4b, 5fed6c24

### D2: The SYM page keeps percent and caret in their original positions

- **What**: Both layouts restore ^ and %, with % above SYM in two rows and after & in one row.
- **Why**: The IME already makes ! and @ easy to enter.
- **Tradeoffs**: Those two characters again require the IME or another input source.
- **Watch out**: The combined revert received no new build or device check, and future symbol selection is open.
- **Source**: 34df148a, 5576cc1d, 7c3725c1, 718d7f26, d3723ec7

### D3: Modifier labels and indicators use the shared terminal palette

- **What**: Apply terminalControlColor to ordinary and active labels and indicators, retaining the locked-modifier and SYM drawing rules.
- **Why**: One-shot modifier state was hard to distinguish from ordinary labels.
- **Tradeoffs**: One-shot state still relies on color alone.
- **Watch out**: Check one-shot and locked modifiers and the alternate page under device palettes.
- **Source**: 71e94b55

### D4: `ExtraKeysView.drawCenteredGlyph` optically centres single-character symbols and arrows except `` ` ``, `*`, and `^`

- **What**: `ExtraKeysView.Companion` exposes a zero-allocation `drawCenteredGlyph(canvas, label)` helper with reused main-thread `Rect`s and `scrollX`/`scrollY` compensation, and `ExtraKeysView.label(...)` applies it to single-character labels except `` ` ``, `*`, and `^` (keeping those high-set punctuation glyphs and multi-character uppercase/digit labels on natural baseline `TextView` drawing).
- **Why**: Single-character symbols and fallback-font arrows drifted vertically under default `TextView` gravity, while high-set punctuation (`` ` ``, `*`, `^`) keeps its recognizable top-aligned silhouette in borderless rows when left unshifted.
- **Tradeoffs**: Leaving `` ` ``, `*`, and `^` on baseline makes those three `SYMBOLS` top-row keys sit higher than `$`, `=`, `\`, `&`, and `%`, and placing the helper in `ExtraKeysView.Companion` keeps it beside indicator helpers rather than moving generic `TextView` drawing into `Ui.kt`.
- **Watch out**: Visually check single-line `scrollX` centring and top-row `SYMBOLS` rhythm across Roboto, RobotoFlex, and OEM fallback fonts on physical devices.
- **Source**: 95072457, 2fada757

## Superseded

- ~~The ! replacement for % in 7c3725c1 and the @ replacement for ^ in 718d7f26 (inherited android/terminal D15)~~ → both reverted by **D2** in d3723ec7 (2026-11-16).
- ~~Unmodified primary color for active labels and indicators in android/terminal D20~~ → replaced by **D3** in 71e94b55 (2026-11-17), retaining indicator geometry.
- ~~Centring `*` and `^` while excluding only `` ` `` in `ExtraKeysView.label(...)` (95072457)~~ → replaced by **D4** in 2fada757 (2026-12-27)

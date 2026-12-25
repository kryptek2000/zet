# P3-B3-A4-S1 — Live Terminal Engine Authority (repair contract)

**Status:** experimental, opt-in, behind the `ghostty-vt` feature.
**Authority:** [Product Charter](../ZET-PRODUCT-CHARTER.md) · [Roadmap](../ROADMAP.md)
**Supersedes:** the unproved hybrid behaviour of candidate `e9f88aa`.

## Why this note exists

The A4-S1 independent audit (`ZET-P3B3-A4-S1-Hermes-Independent-Audit.md`)
rejected the first live Ghostty candidate for four reasons:

1. `ZET_TERMINAL_ENGINE=ghostty` could silently become a `zet-term` run.
2. FFI result codes, handles, iterators, cells and resize results were ignored.
3. Two terminal state machines consumed the same PTY stream with no stated,
   tested authority boundary.
4. The build script embedded a developer-specific library path.

This note states the contract that the F1 repair implements, so the boundary
can be reviewed instead of inferred.

## Engine selection

| `ZET_TERMINAL_ENGINE` | Result |
|---|---|
| unset, empty, whitespace | `zet-term` (default) |
| `zet-term` | `zet-term` |
| `ghostty` | `ghostty`, if the binary was built with `--features ghostty-vt` |
| anything else | **error**: unknown selection (no silent default) |
| `ghostty` without the feature | **error**: the feature is not compiled in |

Selection is resolved **once**, before a shell is spawned. A failure is
returned from `zet::window::run`, printed as `zet: <reason>` and exits non-zero.
No window, tab, or engine is created under a name that does not match what is
running. New tabs use the same engine as the session; a tab never downgrades.

## Single-authority boundary

Exactly one engine per tab is authoritative for terminal state and protocol
answers. In `ghostty` mode `zet-term` still receives every chunk as a **passive
observer**, because the command recorder and shell-state machine read OSC 133
markers and row text from it. That observer may not talk back.

| Concern | `zet-term` mode | `ghostty` mode |
|---|---|---|
| PTY chunk consumption | `zet-term` | `libghostty-vt` |
| Query responses → PTY | `zet-term` `drain_responses()` | Ghostty `GHOSTTY_TERMINAL_OPT_WRITE_PTY` callback |
| Observer responses | n/a | fed, then discarded by the engine |
| Rendered frame | `zet-term` grid | Ghostty render state |
| Recorder, shell state | `zet-term` | `zet-term` observer (same bytes) |
| Text selection and clipboard copy | `zet-term` grid selection | Ghostty terminal-owned selection via pinned gesture APIs and bounded plain/unwrapped/trimmed formatter copy; observer selection or text is never used or presented |
| Search, search highlights, find navigation | `zet-term` grid search and absolute-row highlights | Ghostty-native per-tab find via the feature-gated S2C5 UI: needle/progress/selection are Ghostty-authoritative, overlays are owned viewport-relative spans on the authoritative frame, and the status strip is viewport-clipped; observer search, matches, cursor and ghost notices are never used or presented. Legacy `zet-term` search is unchanged |
| Viewport wheel scrolling (non-tracking) | `zet-term` scrollback | authoritative `ghostty_terminal_scroll_viewport` on the confirmed primary screen; `zet-term` observer viewport is never scrolled |
| Mode-sensitive paste/mouse input | `zet-term` | paste via `ghostty_paste_encode`; multiline requires authoritative mode 2004; mouse events via pinned Ghostty mouse event/encoder from authoritative tracking/format and renderer viewport geometry; app-captured drag motion and release outside the viewport follow pinned semantics (outside motion only in motion-capable modes while a button is held; when the authoritative tracking query succeeds and tracking remains active, a captured release is forwarded to the encoder while emitted bytes depend on the negotiated mode/format; on query error or disabled tracking the captured button is cleared without protocol output); query/API errors fail closed; wheel reporting uses the pinned encoder while tracking is active; non-tracking wheel scrolling requires a confirmed primary screen, and alternate-screen, query or scroll-FFI errors never scroll either Ghostty history or the observer |
| Welcome identity | planned from the grid | disabled (it would decorate the wrong surface) |

If the authoritative engine fails at runtime (resize refused, render-state
update/get failure, iterator or cell failure, cursor outside the frame), the
tab shows an explicit failure surface in the terminal viewport and stops
presenting either engine's pixels. It never paints `zet-term` output as if
Ghostty were live.

## FFI discipline

Every call that reports a result is checked, and every handle is validated
before use and before free:

`ghostty_terminal_new`, `ghostty_terminal_set` (userdata + write-PTY +
selection), `ghostty_terminal_get` (active selection, scrollback options),
`ghostty_terminal_grid_ref`, `ghostty_terminal_select_all`,
`ghostty_selection_gesture_new`/`free`/`reset`,
`ghostty_selection_gesture_event_new`/`free`/`set`/`event`,
`ghostty_formatter_terminal_new`/`free`/`set`/`format_buf`,
`ghostty_render_state_new`, `ghostty_terminal_scroll_viewport`,
`ghostty_terminal_resize`,
`ghostty_render_state_update`, `ghostty_render_state_get` (cols, rows, row
iterator, cursor), `ghostty_render_state_row_iterator_new`,
`ghostty_render_state_get(ROW_ITERATOR)`, `ghostty_render_state_row_get(CELLS,
SELECTION)`, `ghostty_render_state_row_cells_new`,
`ghostty_render_state_row_cells_get` (raw, style), `ghostty_cell_get`
(codepoint). `GHOSTTY_NO_VALUE` is accepted only for optional style/selection
slots and verified selection queries; every other non-zero code is an error.

`ghostty_terminal_vt_write` has no result by contract (untrusted-input
absorption); that is documented at the call site rather than ignored.

The `#[repr(C)]` mirrors carry compile-time size/alignment assertions
(`GhosttyStyleColor` 4/1, `GhosttyStyle` 16/2, `GhosttyRenderStateCursor`
24/8, `GhosttyTerminalScrollViewportValue` 16/8,
`GhosttyTerminalScrollViewport` 24/8, `GhosttyGridRef` 16/8,
`GhosttyPoint` 24/8, `GhosttySelection` 40/8,
`GhosttySurfacePosition` 16/8, `GhosttySelectionGestureGeometry` 16/4,
`GhosttyRenderStateRowSelection` 16/8) and tests repeat them. Any key constant
is defined next to the header enum name and value it mirrors. The scroll
viewport tagged union is passed by value with the pinned `DELTA` tag and a
signed row delta (negative moves up, positive moves down); a non-success
result is an error and the viewport does not move. The point mirror is passed
by value with the pinned `VIEWPORT` tag; selection/formatter FFI results are
checked and selection snapshots are only used before the next terminal
mutating call.

Frame validity: `cols * rows` is computed with `checked_mul`; a zero dimension is an error; the cell buffer is exactly `cols * rows`; every expected row and column must be yielded by the iterators; a cursor outside the frame is an error; a cursor without valid viewport coordinates is hidden; `zet-gpu`'s `GhosttyFrame::cell`/`cursor_in_bounds` make the renderer bounds-checked even if a caller hands it a short frame.

## Keyboard and paste authority (S2A)

In `ghostty` mode the pinned key encoder is the sole keyboard-encoding
authority for every PTY input path, including the agent-busy emergency Ctrl+C
path:

- The window forwards winit's physical key, logical key (for local shortcuts),
  text, pressed/repeat action, and the genuinely available
  `ModifiersState` bits (SHIFT, CTRL, ALT, SUPER). It never infers a physical
  key from the logical key. Only valid winit text is passed to
  `ghostty_key_event_set_utf8`; C0 controls, DEL, and platform function-key
  PUA text (U+F700–U+F8FF) are omitted (the physical key supplies
  Enter/Tab/Escape/Backspace semantics), and valid Unicode bytes stay borrowed
  for the encode call. Lock, consumed-modifier, side and unshifted-codepoint
  values are not exposed by `ModifiersState` and are never fabricated.
- Every winit `KeyCode` with a direct counterpart in the pinned `GhosttyKey`
  enum is mapped (writing-system/international keys, keypad keys, F1–F25,
  left/right modifiers, media keys, copy/cut/paste). Unknown or unmapped
  physical keys map to `GHOSTTY_KEY_UNIDENTIFIED`; with valid text they encode
  text only, and with no valid text they produce no output. There is no legacy
  translator fallback after a Ghostty authority decision or FFI error.
- Winit 0.30.13 exposes no distinct physical code for Ghostty's keypad
  navigation keys (`NUMPAD_UP`/`DOWN`/`LEFT`/`RIGHT`/`BEGIN`/`HOME`/`END`/
  `INSERT`/`DELETE`/`PAGE_UP`/`PAGE_DOWN`/`SEPARATOR`), nor for Ghostty's
  `NUMPAD_HASH`/`NUMPAD_STAR`; those cannot be mapped. Winit's F26–F35,
  `Lang1`–`Lang5`, `Hiragana`/`Katakana`, `Meta`/`Hyper`/`Turbo`/`Abort`/
  `Resume`/`Suspend`/`Again`/`Find`/`Open`/`Props`/`Select`/`Undo` have no
  direct Ghostty enum values and remain `UNIDENTIFIED`.
- During agent-busy input lock only a pressed Ctrl+C without Shift/Alt/Super
  (and with no conflicting physical/logical identity in Ghostty mode) is sent
  through the active encoder exactly once, with the returned bytes written
  unchanged; NoOutput, encoder errors, a missing session or a write error fail
  closed with no synthesized ETX. Ctrl+Shift+C copy and Ctrl+Shift+A select-all
  remain local, panel/mission focus keeps its ownership, and legacy `zet-term`
  Ctrl+C keeps its ETX behavior. **Layout limitation:** Ghostty emergency
  Ctrl+C requires physical `KeyC` and logical `c`, so layouts that move C or
  remap `KeyC` do not authorize it (the physical identity is never inferred
  from the logical key).
- **Recorded assumption (not an owner statement):** Ghostty-encoded key bytes
  are written to the PTY unchanged. The legacy line-discipline DEL→erase
  substitution in `zet-term` remains only on the `zet-term` path, matching the
  explicit "sole Ghostty keyboard encoding authority" rule.
- The key-event handle is owned by an RAII guard and freed exactly once on
  success, error and unwind; every setter, encoder sync and encode result is
  checked, output length is bounded, and the mode-config mirror has compile-time
  and runtime size/alignment checks.
- Paste in Ghostty mode uses `ghostty_paste_encode` (framing and control-byte
  sanitization). Multiline paste is accepted only when the authoritative mode
  2004 query says bracketed paste is enabled; mode-query and paste-encoder
  errors fail closed with no PTY write.

## Mouse and alternate-screen authority (S2B)

In `ghostty` mode the pinned mouse event and encoder APIs are the sole
authority for mouse protocol output. Legacy `mouse_report` encoding and
observer mode/format inference are never used as a fallback. Tracking state and
output format come from the authoritative Ghostty terminal; coordinates come
from the renderer's actual cell size and the layout's terminal viewport origin,
translated exactly once into viewport-local pixels. Non-finite or overflowing
coordinates fail closed with no bytes.

Input ownership is explicit:

- ZET chrome (tab bar, rail, inspector, mission overlay) owns presses that
  begin outside the terminal viewport, even while the terminal application has
  enabled mouse tracking. The mission overlay suppresses all pointer paths.
- A left press inside the terminal focuses the terminal. Local clicks outside
  or while tracking is disabled keep focus/chrome ownership. When the app did
  not own the pointer event, a terminal press starts a Ghostty-owned selection
  gesture, drag updates that selection, and release ends it and copies a
  non-empty selection to the clipboard; `zet-term` keeps the historical
  observer-backed selection and copy behavior. Ghostty mode never starts,
  extends, renders or copies an observer-backed selection. When the app owns
  the press/drag/release, those events go only through the pinned mouse
  encoder and never start a local selection.
- Once a button press has been delivered to the application, out-of-viewport
  drag motion and release are preserved through the pinned encoder using
  signed viewport-local coordinates. Forwarding applies only when the
  authoritative tracking query succeeds and tracking remains active. When it
  does, the pinned rules apply: capture forwards the release to the encoder,
  while protocol bytes are emitted only when the active mode/format permits
  them; outside position alone does not suppress a mode-eligible release.
  Out-of-viewport motion is reported only in motion-capable modes while a
  button is held, with the encoder clamping the reported cell.
  Releases clear the captured button so no button stays stuck, including on a
  tracking-query error or disabled tracking, where the captured button is
  cleared without protocol output. Local mouse shortcuts and `zet-term`
  behavior are unchanged.
- Mouse-mode query and encoder FFI errors fail closed: no invented tracking
  state, no legacy report bytes, and no panic.

Wheel input in Ghostty mode is app-routed only when tracking is active and
uses the pinned encoder for F4/F5 press reports (bounded per input). Tracked
wheel reporting keeps the exact S2B protocol bytes and does not scroll either
terminal state. Without tracking, non-tracking wheel events scroll only the
authoritative Ghostty primary-screen viewport through
`ghostty_terminal_scroll_viewport` (negative delta up into history, positive
delta down toward live), then refresh the Ghostty frame; the passive
`zet-term` observer viewport and text are never scrolled or queried as
authoritative state. Alternate-screen and authoritative query/FFI failures
fail closed: no Ghostty history or observer viewport moves, and a failed
scroll never claims a successful frame. Ghostty alternate-screen query failure
is an explicit error/unknown result, never mapped to primary: `pump`,
select-all and wheel handling fail closed, and wheel handling does not scroll
the passive observer when the screen is unconfirmed. On a confirmed alternate
screen the Ghostty path does not synthesize observer scrollback or legacy
arrow fallback.

## Scrollback and search isolation (S2C1)

The first S2C vertical slice made Ghostty authoritative for primary-screen
wheel scrolling and established observer isolation in Ghostty mode:

- Non-tracking primary-screen wheel events scroll the Ghostty viewport with
  checked FFI, safe delta conversion/clamping and explicit frame refresh.
- At S2C1, Ghostty-mode find was temporarily suppressed along with observer
  search/highlights. S2C5 below replaces that suppression with the native find
  UI; observer-backed search matches are still never read, mutated, rendered or
  used, and legacy `zet-term` search remains untouched.
- Stale observer selection state may remain internally only until dropped, but
  it is never presented or used while Ghostty is active. S2C2 below restores
  Ghostty-native selection and copy without reintroducing observer authority.
- Tracked wheel reporting, app/chrome/mission-overlay ownership, legacy
  `zet-term` wheel/selection/search behavior, and all S2A/S2B regressions are
  preserved.

## Selection and clipboard copy (S2C2)

In Ghostty mode selection and clipboard copy are terminal-owned:

- A local left press inside the terminal (the app does not own the pointer
  event) starts a Ghostty selection gesture through the pinned grid-ref,
  point, geometry and gesture-event APIs. Drag extends it and release ends it.
  App-owned presses/drags/releases go only through the pinned mouse encoder
  and never start a local selection.
- Selection ranges are installed with `GHOSTTY_TERMINAL_OPT_SELECTION` (from
  gesture/select-all results) and read back as fresh snapshots from
  `GHOSTTY_TERMINAL_DATA_SELECTION`; untracked snapshot references are used
  only before the next terminal mutation. Gesture operations are serialized
  with terminal mutations by the adapter's `&mut self` API. Native selection
  ranges are drawn by reading each row's
  `GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION`.
- Forward and reverse local drags select the same expected text. A click
  without drag does not copy. Ctrl+Shift+A uses
  `ghostty_terminal_select_all` so scrollback plus the active screen follow the
  pinned terminal API. Ctrl+Shift+C and right-click copy only the active
  Ghostty selection. Completed local drags and typed/wheel/alternate-screen
  changes preserve the existing clear/select-to-copy behavior.
- Clipboard text comes only from `ghostty_formatter_format_buf` using the
  pinned formatter with plain output, unwrap, trim and selection-only options.
  Observer text is never read or copied; stale observer selection cannot
  render into the Ghostty frame or reach the clipboard.
- Copy output is bounded before allocation: `format_buf(NULL, 0, &needed)`
  preflights the required size, an explicit 16 MiB fixed cap refuses larger
  output with `OutputLimitExceeded` without a second fill or silent
  truncation, and an exact-cap copy is allowed. (No project-wide
  selection/copy cap exists; the fixed cap is explicit and tested.)
- Formatter/selection FFI errors and clipboard failures fail closed with the
  existing content-free notice convention and leave the clipboard untouched.
  Search and drag auto-scroll remain for later bounded slices; S2C3 below
  covers Unicode/wide-character and wrapped-line copy semantics.

### Unicode, wide-character and wrapped-line semantics (S2C3)

Pinned-Ghostty tests cover the copy semantics of non-ASCII cell selections and
wrapped rows without changing the S2C2 copy path:

- Selection endpoints are terminal cell coordinates, never Rust `char` or UTF-8
  byte indices. Selecting across wide CJK cells plus emoji and combining
  grapheme clusters copies the exact original UTF-8 codepoints once, with
  formatter output validated as UTF-8 and no dropped or duplicated clusters.
- A drag across a Ghostty soft-wrapped row copies one unwrapped line without an
  inserted newline, while an explicit line break remains `\n` in copy output.
  Partial and reverse selections across either boundary follow the same
  documented plain/unwrap/trim formatter rules.
- Selection end cells are inclusive around wide glyphs: ending on a wide
  glyph's head or spacer-tail cell, starting on its tail, dragging within
  either cell, reverse drags, and selections touching a wide glyph wrapped at
  the row boundary all copy the complete glyph. Selections in a scrolled
  viewport preserve wrapped wide content too.
- The S2C2 16 MiB preflight cap, fail-closed FFI/clipboard behavior, observer
  isolation, app-owned tracking routing, boundary and alternate-screen
  clearing, selection snapshot lifetime, and default `zet-term` path remain
  unchanged. Drag auto-scroll remains unavailable in Ghostty mode; S2C5 below
  enables native find.

## Ghostty-native search adapter (S2C4, private slice)

The first S2C4 slice adds a private, feature-gated Ghostty search adapter.
Ghostty-mode search entry, highlights and renderer overlays were intentionally
left suppressed there; S2C5 below wires the native find UI to this adapter.
The adapter remains the only search authority in Ghostty mode.

- One search handle is created lazily per `GhosttyTerminal`, owned through an
  RAII guard, and freed before the terminal it borrows (including partial
  construction and every error/unwind path). Search handles, raw selections
  and raw grid references never escape the module.
- Set/clear needle copies bytes into the pinned API; queries are capped at
  16 KiB in UTF-8 bytes before handle creation or FFI calls. Oversized input
  returns `InputLimitExceeded` and is never forwarded. A successful changed
  query invalidates prior progress/spans before status readback, so an error
  reading status cannot make old snapshots appear fresh. Matching is byte-exact
  except ASCII case-insensitivity (no Unicode folding promise). Re-setting the
  identical needle preserves results as the header specifies.
- Progress steps use only bounded `ghostty_search_feed` and
  `ghostty_search_tick` calls with a fixed per-turn budget; the blocking
  `ghostty_search_run` is never used. `GHOSTTY_SEARCH_STATUS_COMPLETE` means
  caught up **as of the last feed**, not permanently; incomplete status/counts
  are reported as progress, never as proof of no matches.
- Terminal mutations (output feed, resize, viewport scroll/navigation) advance
  an adapter epoch; old search progress is marked stale and cached search
  snapshots are refused as `Stale` until a fresh feed/selection. Counts are
  scoped to the active screen and primary results are retained/restored on
  screen return without combining screens.
- Navigation uses `ghostty_search_select_next` (newer→older, wraps) and
  `ghostty_search_select_prev` (older→newer, wraps); it never sets or clears
  the terminal-owned user selection or clipboard used by copy. Because the
  pinned API may scroll after selecting, each successful navigation performs
  one bounded post-navigation feed to refresh page-scoped viewport matches
  against the new viewport; a failed refresh leaves snapshots stale.
- Viewport matches are preflighted with a bounded entry cap and checked
  entry-to-byte multiplication, allocated fallibly, retried only within a
  fixed `OUT_OF_SPACE` attempt bound, and converted immediately to owned
  clipped viewport row spans using `SCREEN` coordinates against the actual
  viewport origin. Page-scoped matches outside the viewport are skipped;
  multi-row matches crossing the viewport retain their visible cells. Selected
  matches use the same owned snapshot conversion and stale checks.

## Ghostty-native find UI (S2C5)

With the `ghostty-vt` feature enabled, Ghostty-mode tabs use the native find
UI while `zet-term` tabs keep the historical grid search behavior unchanged.
There is still no default Ghostty dependency and no default engine switch.

- **Interaction.** Ctrl+Shift+F enters empty find in the active tab. Printable
  text edits the query, Backspace edits by Unicode scalar, Enter selects the
  next/older match, Shift+Enter selects the previous/newer match, and Escape
  exits find without moving the viewport. Find keys are swallowed locally and
  never reach the PTY, the observer search state, or the ghost suggestion
  notice. Native user selection and clipboard copy are not changed by find,
  navigation, or exit.
- **Query ownership.** Accepted find state is per tab and contains only UI
  scalars/query text plus owned viewport-relative highlights. A proposed query
  over 16 KiB of UTF-8 bytes is rejected before mutating the accepted query or
  calling FFI. Changing the query invalidates old progress/spans before the
  fallible setter call.
- **Bounded active-tab progress.** Only the active open, nonempty, error-free
  find session can be scheduled. Each continuation is paced (the current
  scheduling interval is 16 ms, explicitly not a performance claim) and
  performs at most the adapter budget of two feed/tick operations; when the
  first automatic selection is pending the turn budget is one so that the
  resulting automatic selection stays within the same bounded turn. Complete
  searches, empty queries, failures, exit, background tabs and closed tabs
  perform no scheduled work. Output, resize, scroll, alternate-screen changes,
  tab switches/reactivation and close cancel or invalidate cached results and
  require a fresh refresh; the next active turn is never spin-scheduled.
- **Status and failure semantics.** The status strip is anchored to the visible
  bottom row of the terminal viewport and clipped to viewport/window, drawing
  only a bounded query preview (48 chars plus suffix) and never using observer
  cursor geometry or the ghost notice. `no match` is shown only for a fresh
  complete zero count; incomplete or stale zero counts say `searching`. Find
  errors fail closed with content-free notices (`search: failed` or
  `search: query too long`), discard highlights/progress and cancel further
  scheduled work.
- **Owned viewport highlights.** After a fresh complete search the active
  viewport spans are fetched from the adapter as owned screen-relative spans
  (inclusive endpoints). The selected match is kept separately from the other
  matches. Highlights are used only when the overlay dimensions match both the
  current terminal viewport and the authoritative Ghostty frame; stale,
  error, dimension-mismatch or background state discards them. Navigation
  refreshes the authoritative frame before extracting new viewport spans.
- **Renderer composition.** `zet-gpu` consumes `ViewportSearchOverlay` spans
  with nonzero viewport origins, clips rows/columns safely to the viewport and
  window, merges/subtracts ranges deterministically, gives the current selected
  match precedence over other matches, and draws search layers beneath glyphs,
  cursor and native user-selection styling. The status strip is likewise
  clipped and never depends on observer cells. The frame/overlay caps reject
  oversized or overflowing inputs before iteration.

## Renderer/theme background baseline (S2C6)

`zet_gpu::theme::TERMINAL_BACKGROUND_SRGB` is the single ZET terminal
background authority (`#080C14` in sRGB bytes). Ghostty initialization sets
only that default background and deliberately leaves the default foreground
unset, preserving the pinned OSC 10 no-value and OSC 110 reset behavior.

For the experimental renderer path, `frame_with_background` updates Ghostty's
render state, reads `GhosttyTerminalData::COLOR_BACKGROUND` from the terminal,
and converts the returned sRGB bytes to linear light with the shared theme LUT.
OSC 11 overrides and OSC 111 resets are reflected by the next frame snapshot.
The legacy `frame()` API remains independent of this new background getter; the
window's background-aware path fails closed and clears frame/background if its
getter fails, with no observer fallback.

At S2C6 this established the default/OSC 11 background baseline only; S2C7
below adds resolved per-cell/palette colors and global reverse. S2C8 below adds
bounded full-grapheme and wide-cell decoding plus cluster shaping and clipping,
with deterministic unit coverage. These tests do not establish live GPU pixel
parity; font/style and cursor fidelity and measured render performance remain
separate evidence gates.

## Renderer/theme resolved colors and global reverse (S2C7)

The background-aware `frame_with_background` path now resolves terminal colors
through the pinned library instead of the adapter's local palette table, while
the legacy `frame()` and `TerminalEngine::frame()` paths remain unchanged and
skip every new getter.

- Once per resolved frame, immediately after `ghostty_render_state_update` and
  before row decoding, the adapter snapshots
  `GHOSTTY_TERMINAL_DATA_COLOR_FOREGROUND` (18),
  `GHOSTTY_TERMINAL_DATA_COLOR_BACKGROUND` (19) and DEC private mode 5
  (`GHOSTTY_MODE_REVERSE_COLORS`) with no intervening terminal mutation.
  `GHOSTTY_NO_VALUE` is accepted only for the foreground getter, where the
  local visual fallback (`Rgba::rgb(0.85, 0.85, 0.85)`) is used; the terminal
  default foreground stays unset so OSC 10/110 protocol behavior is preserved.
  Every other non-success result is an error.
- Under global reverse the drawing defaults swap: the effective terminal
  foreground becomes the drawing background and the effective terminal
  background becomes the drawing foreground. Explicit cell colors are not
  swapped by global reverse.
- Background-aware row decoding uses
  `GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR` (6) and `BG_COLOR` (5), which
  return resolved explicit colors (including content-tag palette/RGB
  backgrounds) and `GHOSTTY_NO_VALUE` when absent. Only `NO_VALUE` means
  absence; any other non-success result propagates as an error. Colors use the
  shared `Rgba::from_srgb8` sRGB-to-linear conversion, so OSC 4 palette changes
  and resets are reflected. Missing foreground uses the drawing default; an
  absent background remains `None` and draws the frame's drawing background.
- SGR inverse is recorded once from the style flag and applied once by the
  renderer; explicit-color inverse ink uses the cell's explicit background when
  present, otherwise the drawing background. Native selection overrides cell
  styling without becoming SGR inverse, and cursor > native selection > search
  > cell layers keep their precedence.
- Any resolved-color FFI failure clears the window's Ghostty frame and
  background and raises the explicit engine failure surface; no stale frame is
  left visible.
- **Cost risk recorded, not optimized:** each resolved cell makes two
  additional row-cell `ghostty_render_state_row_cells_get` calls, and each
  resolved frame adds terminal foreground/background and reverse-mode queries.
  No performance or visual parity claim is made for this slice; measure the
  per-cell FFI cost before any optimization or release decision.

## Renderer/theme Unicode and grapheme shaping (S2C8)

The background-aware rich-frame path carries each physical cell's bounded full
grapheme cluster and Ghostty wide-cell classification alongside resolved
colors. The GPU renderer shapes each grapheme as a cluster, clips the raster to
the visible display-cell span, draws a wide lead across its visible span, and
skips spacer cells. Cell fills and cursor/selection/search overlays remain
composed per physical cell. Slotless glyphs are not retained in persistent
caches, and atlas rollover is deferred until after the submitted frame has
presented before slots and staged quads are reset.

Deterministic tests cover multi-codepoint clusters (including a space plus
combining mark), wide-cell clipping, source UV bounds, physical-cell fills and
overlay order, slot-backed cache behavior, and frame-boundary atlas rollover.
These tests verify CPU-side composition invariants, not live GPU pixels or
runtime performance.

## Building the experimental engine

There is **no default Ghostty dependency and no default library path**.

```bash
GHOSTTY_VT_LIB_DIR=/path/to/ghostty-<rev>/zig-out/lib \
    cargo build -p zet --features ghostty-vt
```

`GHOSTTY_VT_LIB_DIR` must contain `libghostty-vt.so` built from the pinned
header revision. With the feature enabled and the variable unset or not a
directory, the build script panics with a message naming the variable; it
never falls back to a machine-specific path. The default build does not run
any Ghostty build logic.

Pinned reference used for this slice:

```text
/home/bandit/zet/zet-ghostty-a2/ghostty-0fa3d577a5614150ff8e2c152de5fb9d5c6d2dec/
    include/          (headers the ABI mirrors are validated against)
    zig-out/lib/      (GHOSTTY_VT_LIB_DIR for local validation)
```

## Known limitations after S2C8

- Selection and clipboard copy are Ghostty-native (terminal-owned selection +
  bounded plain/unwrapped/trimmed formatter). Native find UI, viewport
  highlights and match navigation are enabled behind the `ghostty-vt` feature
  through the S2C4 adapter; observer search state is never presented or used.
  Drag auto-scroll remains unavailable in Ghostty mode. Non-tracking
  primary-screen scrollback navigation uses the authoritative Ghostty viewport;
  `zet-term` keeps its grid selection, copy, search and scrollback behavior.
- Palette is the adapter's approximation in the legacy `frame()` decode; the
  background-aware path resolves Ghostty's current palette (including OSC 4
  changes and resets) through the pinned row-cell getters.
- Color resolution specifically performs two row-cell FFI getter calls per
  physical cell (`fg_color`, `bg_color`), plus terminal foreground/background
  and reverse-mode getters per frame. The rich path also reads raw/style,
  grapheme-buffer and wide-cell metadata. These costs are recorded but have not
  been benchmarked.
- The rich S2C8 path draws each wide-lead cluster over its visible one- or
  two-cell display span and skips spacer cells; legacy `frame()` remains the
  independent scalar-cell path.
- Cell geometry passed to the library for pixel math is the fixed 8×16
  constant; the GPU draws with its own cell size.
- No headless pixel-parity corpus or live GPU presentation run yet; deterministic
  CPU-side renderer/adapter tests cover selection, init failure, single
  authority, response routing, FFI error handling, resize, frame validity,
  cleanup, default behaviour, S2A physical-key mapping and exact key/paste
  bytes, RAII cleanup on a failure seam, negotiated modes, PUA boundary
  filtering, busy-path emergency Ctrl+C/no-output/error/ownership behavior,
  exact mouse protocol bytes including out-of-viewport captured drag and
  release, alternate-screen query failure, Ghostty-primary wheel
  scrolling/clamping/observer isolation/error seams, S2C2 forward/reverse
  native drag selection, click-without-drag no-copy, select-all over scrollback
  plus active screen, exact native formatter bytes without observer text,
  stale observer selection rendering/copy isolation, formatter/selection FFI
  and clipboard failure fail-closed notices, exact-cap/over-cap bounded copy,
  exact UTF-8 wide-CJK/emoji/combining copy, inclusive wide-glyph end cells and
  reverse drags, soft-wrap unwrap versus explicit newlines, wide wrap-boundary
  and scrolled-viewport selections, private S2C4 search adapter lifecycle,
  bounded feed/tick progress, navigation/wrap, screen restore, owned-span
  clipping, bounded allocation/error seams and snapshot invalidation against
  the pinned library, S2C5 native find entry/edit/isolation, bounded
  active-tab schedule/cancel, UTF-8 query limit, failure seams and content-free
  status, mutation/scroll/resize/alternate-screen invalidation and refresh,
  tab switch/close/reactivation, navigation frame/overlay refresh and exact
  S2C2 copy-selection preservation, renderer viewport/window clipping,
  selected-match and native-selection precedence, cursor/glyph preservation,
  dense/overflow overlay safety, self-contained headless PTY TUI and real-PTY
  exact-stream-to-EOF checks, S2C7 resolved indexed/truecolor colors,
  OSC 4 changes/resets including content-tag backgrounds, unset-foreground
  OSC 10/110 compatibility with frame reads leaving replies unchanged, DECSET/
  DECRST 5 default swaps with overrides and explicit SGR colors, explicit-color
  SGR inverse decode and renderer ink/precedence, non-NO_VALUE failure seams,
  fail-closed window state and legacy `frame()` independence, and S2C8 full
  grapheme extraction/shaping (including space-plus-combining clusters),
  wide-cell clipping/source UVs, physical-cell fills/overlays, slot-backed cache
  persistence and deferred frame-safe atlas rollover.

None of these is production-migration evidence. The engine stays opt-in and
experimental until a separate, audited slice says otherwise.

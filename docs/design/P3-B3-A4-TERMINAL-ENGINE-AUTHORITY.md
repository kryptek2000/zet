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
| Text selection, search, scrollback view | `zet-term` | legacy state; **not rendered** (documented limitation) |
| Mode-sensitive paste/mouse input | `zet-term` | paste via `ghostty_paste_encode`; multiline requires authoritative mode 2004; query/API errors fail closed; wheel reports remain disabled |
| Welcome identity | planned from the grid | disabled (it would decorate the wrong surface) |

If the authoritative engine fails at runtime (resize refused, render-state
update/get failure, iterator or cell failure, cursor outside the frame), the
tab shows an explicit failure surface in the terminal viewport and stops
presenting either engine's pixels. It never paints `zet-term` output as if
Ghostty were live.

## FFI discipline

Every call that reports a result is checked, and every handle is validated
before use and before free:

`ghostty_terminal_new`, `ghostty_terminal_set` (userdata + write-PTY),
`ghostty_render_state_new`, `ghostty_terminal_resize`,
`ghostty_render_state_update`, `ghostty_render_state_get` (cols, rows, row
iterator, cursor), `ghostty_render_state_row_iterator_new`,
`ghostty_render_state_get(ROW_ITERATOR)`, `ghostty_render_state_row_get(CELLS)`,
`ghostty_render_state_row_cells_new`, `ghostty_render_state_row_cells_get`
(raw, style), `ghostty_cell_get` (codepoint). `GHOSTTY_NO_VALUE` is accepted
only for the optional style slot; every other non-zero code is an error.

`ghostty_terminal_vt_write` has no result by contract (untrusted-input
absorption); that is documented at the call site rather than ignored.

The `#[repr(C)]` mirrors carry compile-time size/alignment assertions
(`GhosttyStyleColor` 4/1, `GhosttyStyle` 16/2, `GhosttyRenderStateCursor`
24/8) and a test repeats them. Any key constant is defined next to the header
enum name and value it mirrors.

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

## Known limitations (unchanged by F1)

- Selection, search and scrollback remain `zet-term` features and are not
  rendered in Ghostty mode.
- Palette is the adapter's approximation, not Ghostty's configured theme.
- Wide-character tails/graphemes are drawn one cell at a time.
- Cell geometry passed to the library for pixel math is the fixed 8×16
  constant; the GPU draws with its own cell size.
- No headless parity corpus yet; the tests cover selection, init failure,
  single authority, response routing, FFI error handling, resize, frame
  validity, cleanup, default behaviour, S2A physical-key mapping and exact
  key/paste bytes, RAII cleanup on a failure seam, negotiated modes, PUA
  boundary filtering, busy-path emergency Ctrl+C/no-output/error/ownership
  behavior, and real-PTY exact-stream-to-EOF checks.

None of these is production-migration evidence. The engine stays opt-in and
experimental until a separate, audited slice says otherwise.

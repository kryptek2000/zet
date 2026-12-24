//! Experimental `libghostty-vt` terminal engine.
//!
//! This module is compiled only with `--features ghostty-vt`. It is not the
//! production terminal engine and is selected only by
//! `ZET_TERMINAL_ENGINE=ghostty` (see [`crate::terminal_engine`], which owns
//! the one-authority boundary).
//!
//! ## Contract with the pinned headers
//!
//! Every ABI declaration below is mirrored from the pinned libghostty-vt
//! headers, and every call that can fail is checked: constructors,
//! allocations, render-state update/get, row iterator, row/cell accessors,
//! cell decoding, resize, callback installation, and free. A frame is either
//! a fully populated `cols * rows` grid with a cursor inside it, or an error —
//! never a partially filled surface.
//!
//! Query responses (device status reports, mode reports, and the rest) are
//! delivered through the header's `GHOSTTY_TERMINAL_OPT_WRITE_PTY` callback
//! during the `ghostty_terminal_vt_write` call. They are collected and handed
//! back to the caller so they can be written to the PTY: this module never
//! invents an answer and never drives a PTY itself.

use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt;

use zet_gpu::quad::Rgba;
pub type GhosttyCell = zet_gpu::renderer::GhosttyCell;
pub type GhosttyFrame = zet_gpu::renderer::GhosttyFrame;

/// `GHOSTTY_SUCCESS`: every other `GhosttyResult` is an error (all negative).
const RESULT_SUCCESS: i32 = 0;
/// `GHOSTTY_NO_VALUE`: the key has no value for this cell (not a failure).
const RESULT_NO_VALUE: i32 = -4;

// Key values from the pinned headers. Names are kept next to the Rust
// constant so the mapping stays auditable:
// `GhosttyRenderStateData`: COLS=1, ROWS=2, ROW_ITERATOR=4, CURSOR=18.
const RENDER_STATE_COLS: i32 = 1;
const RENDER_STATE_ROWS: i32 = 2;
const RENDER_STATE_ROW_ITERATOR: i32 = 4;
const RENDER_STATE_CURSOR: i32 = 18;
// `GhosttyRenderStateRowData::CELLS = 3`.
const ROW_CELLS: i32 = 3;
// `GhosttyRenderStateRowCellsData`: RAW=1, STYLE=2.
const ROW_CELL_RAW: i32 = 1;
const ROW_CELL_STYLE: i32 = 2;
// `GhosttyCellData::CODEPOINT = 1`.
const CELL_CODEPOINT: i32 = 1;
// `GhosttyTerminalOption`: USERDATA=1, WRITE_PTY=2.
const TERMINAL_OPT_USERDATA: i32 = 1;
const TERMINAL_OPT_WRITE_PTY: i32 = 2;

// `GhosttyStyleFlags` bits (`style.h`): BOLD=1<<0, INVERSE=1<<4.
const STYLE_FLAG_BOLD: u16 = 1 << 0;
const STYLE_FLAG_INVERSE: u16 = 1 << 4;

// `GhosttyTerminalOption`: DATA_MODE = 37 (terminal.h).
const TERMINAL_DATA_MODE: i32 = 37;
// `GHOSTTY_MODE_BRACKETED_PASTE = ghostty_mode_new(2004, false)` (modes.h).
const GHOSTTY_MODE_BRACKETED_PASTE: u16 = 2004;

// `GhosttyKeyAction` (`key/event.h`).
const GHOSTTY_KEY_ACTION_RELEASE: i32 = 0;
const GHOSTTY_KEY_ACTION_PRESS: i32 = 1;
const GHOSTTY_KEY_ACTION_REPEAT: i32 = 2;

// `GhosttyMods` (`key/event.h`). Only the four modifier bits winit's
// `ModifiersState` exposes are ever set; lock, consumed and side bits are not
// available from that type and are never fabricated.
const GHOSTTY_MODS_SHIFT: u16 = 1 << 0;
const GHOSTTY_MODS_CTRL: u16 = 1 << 1;
const GHOSTTY_MODS_ALT: u16 = 1 << 2;
const GHOSTTY_MODS_SUPER: u16 = 1 << 3;

// `GhosttyKey` physical key codes (`key/event.h`). Names and values are the
// header enum's own so the mapping can be audited against the pinned header.
const GHOSTTY_KEY_UNIDENTIFIED: i32 = 0;
const GHOSTTY_KEY_BACKQUOTE: i32 = 1;
const GHOSTTY_KEY_BACKSLASH: i32 = 2;
const GHOSTTY_KEY_BRACKET_LEFT: i32 = 3;
const GHOSTTY_KEY_BRACKET_RIGHT: i32 = 4;
const GHOSTTY_KEY_COMMA: i32 = 5;
const GHOSTTY_KEY_DIGIT_0: i32 = 6;
const GHOSTTY_KEY_DIGIT_1: i32 = 7;
const GHOSTTY_KEY_DIGIT_2: i32 = 8;
const GHOSTTY_KEY_DIGIT_3: i32 = 9;
const GHOSTTY_KEY_DIGIT_4: i32 = 10;
const GHOSTTY_KEY_DIGIT_5: i32 = 11;
const GHOSTTY_KEY_DIGIT_6: i32 = 12;
const GHOSTTY_KEY_DIGIT_7: i32 = 13;
const GHOSTTY_KEY_DIGIT_8: i32 = 14;
const GHOSTTY_KEY_DIGIT_9: i32 = 15;
const GHOSTTY_KEY_EQUAL: i32 = 16;
const GHOSTTY_KEY_INTL_BACKSLASH: i32 = 17;
const GHOSTTY_KEY_INTL_RO: i32 = 18;
const GHOSTTY_KEY_INTL_YEN: i32 = 19;
const GHOSTTY_KEY_A: i32 = 20;
const GHOSTTY_KEY_B: i32 = 21;
const GHOSTTY_KEY_C: i32 = 22;
const GHOSTTY_KEY_D: i32 = 23;
const GHOSTTY_KEY_E: i32 = 24;
const GHOSTTY_KEY_F: i32 = 25;
const GHOSTTY_KEY_G: i32 = 26;
const GHOSTTY_KEY_H: i32 = 27;
const GHOSTTY_KEY_I: i32 = 28;
const GHOSTTY_KEY_J: i32 = 29;
const GHOSTTY_KEY_K: i32 = 30;
const GHOSTTY_KEY_L: i32 = 31;
const GHOSTTY_KEY_M: i32 = 32;
const GHOSTTY_KEY_N: i32 = 33;
const GHOSTTY_KEY_O: i32 = 34;
const GHOSTTY_KEY_P: i32 = 35;
const GHOSTTY_KEY_Q: i32 = 36;
const GHOSTTY_KEY_R: i32 = 37;
const GHOSTTY_KEY_S: i32 = 38;
const GHOSTTY_KEY_T: i32 = 39;
const GHOSTTY_KEY_U: i32 = 40;
const GHOSTTY_KEY_V: i32 = 41;
const GHOSTTY_KEY_W: i32 = 42;
const GHOSTTY_KEY_X: i32 = 43;
const GHOSTTY_KEY_Y: i32 = 44;
const GHOSTTY_KEY_Z: i32 = 45;
const GHOSTTY_KEY_MINUS: i32 = 46;
const GHOSTTY_KEY_PERIOD: i32 = 47;
const GHOSTTY_KEY_QUOTE: i32 = 48;
const GHOSTTY_KEY_SEMICOLON: i32 = 49;
const GHOSTTY_KEY_SLASH: i32 = 50;
const GHOSTTY_KEY_ALT_LEFT: i32 = 51;
const GHOSTTY_KEY_ALT_RIGHT: i32 = 52;
const GHOSTTY_KEY_BACKSPACE: i32 = 53;
const GHOSTTY_KEY_CAPS_LOCK: i32 = 54;
const GHOSTTY_KEY_CONTEXT_MENU: i32 = 55;
const GHOSTTY_KEY_CONTROL_LEFT: i32 = 56;
const GHOSTTY_KEY_CONTROL_RIGHT: i32 = 57;
const GHOSTTY_KEY_ENTER: i32 = 58;
const GHOSTTY_KEY_META_LEFT: i32 = 59;
const GHOSTTY_KEY_META_RIGHT: i32 = 60;
const GHOSTTY_KEY_SHIFT_LEFT: i32 = 61;
const GHOSTTY_KEY_SHIFT_RIGHT: i32 = 62;
const GHOSTTY_KEY_SPACE: i32 = 63;
const GHOSTTY_KEY_TAB: i32 = 64;
const GHOSTTY_KEY_CONVERT: i32 = 65;
const GHOSTTY_KEY_KANA_MODE: i32 = 66;
const GHOSTTY_KEY_NON_CONVERT: i32 = 67;
const GHOSTTY_KEY_DELETE: i32 = 68;
const GHOSTTY_KEY_END: i32 = 69;
const GHOSTTY_KEY_HELP: i32 = 70;
const GHOSTTY_KEY_HOME: i32 = 71;
const GHOSTTY_KEY_INSERT: i32 = 72;
const GHOSTTY_KEY_PAGE_DOWN: i32 = 73;
const GHOSTTY_KEY_PAGE_UP: i32 = 74;
const GHOSTTY_KEY_ARROW_DOWN: i32 = 75;
const GHOSTTY_KEY_ARROW_LEFT: i32 = 76;
const GHOSTTY_KEY_ARROW_RIGHT: i32 = 77;
const GHOSTTY_KEY_ARROW_UP: i32 = 78;
const GHOSTTY_KEY_NUM_LOCK: i32 = 79;
const GHOSTTY_KEY_NUMPAD_0: i32 = 80;
const GHOSTTY_KEY_NUMPAD_1: i32 = 81;
const GHOSTTY_KEY_NUMPAD_2: i32 = 82;
const GHOSTTY_KEY_NUMPAD_3: i32 = 83;
const GHOSTTY_KEY_NUMPAD_4: i32 = 84;
const GHOSTTY_KEY_NUMPAD_5: i32 = 85;
const GHOSTTY_KEY_NUMPAD_6: i32 = 86;
const GHOSTTY_KEY_NUMPAD_7: i32 = 87;
const GHOSTTY_KEY_NUMPAD_8: i32 = 88;
const GHOSTTY_KEY_NUMPAD_9: i32 = 89;
const GHOSTTY_KEY_NUMPAD_ADD: i32 = 90;
const GHOSTTY_KEY_NUMPAD_BACKSPACE: i32 = 91;
const GHOSTTY_KEY_NUMPAD_CLEAR: i32 = 92;
const GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY: i32 = 93;
const GHOSTTY_KEY_NUMPAD_COMMA: i32 = 94;
const GHOSTTY_KEY_NUMPAD_DECIMAL: i32 = 95;
const GHOSTTY_KEY_NUMPAD_DIVIDE: i32 = 96;
const GHOSTTY_KEY_NUMPAD_ENTER: i32 = 97;
const GHOSTTY_KEY_NUMPAD_EQUAL: i32 = 98;
const GHOSTTY_KEY_NUMPAD_MEMORY_ADD: i32 = 99;
const GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR: i32 = 100;
const GHOSTTY_KEY_NUMPAD_MEMORY_RECALL: i32 = 101;
const GHOSTTY_KEY_NUMPAD_MEMORY_STORE: i32 = 102;
const GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT: i32 = 103;
const GHOSTTY_KEY_NUMPAD_MULTIPLY: i32 = 104;
const GHOSTTY_KEY_NUMPAD_PAREN_LEFT: i32 = 105;
const GHOSTTY_KEY_NUMPAD_PAREN_RIGHT: i32 = 106;
const GHOSTTY_KEY_NUMPAD_SUBTRACT: i32 = 107;
const GHOSTTY_KEY_ESCAPE: i32 = 120;
const GHOSTTY_KEY_F1: i32 = 121;
const GHOSTTY_KEY_F2: i32 = 122;
const GHOSTTY_KEY_F3: i32 = 123;
const GHOSTTY_KEY_F4: i32 = 124;
const GHOSTTY_KEY_F5: i32 = 125;
const GHOSTTY_KEY_F6: i32 = 126;
const GHOSTTY_KEY_F7: i32 = 127;
const GHOSTTY_KEY_F8: i32 = 128;
const GHOSTTY_KEY_F9: i32 = 129;
const GHOSTTY_KEY_F10: i32 = 130;
const GHOSTTY_KEY_F11: i32 = 131;
const GHOSTTY_KEY_F12: i32 = 132;
const GHOSTTY_KEY_F13: i32 = 133;
const GHOSTTY_KEY_F14: i32 = 134;
const GHOSTTY_KEY_F15: i32 = 135;
const GHOSTTY_KEY_F16: i32 = 136;
const GHOSTTY_KEY_F17: i32 = 137;
const GHOSTTY_KEY_F18: i32 = 138;
const GHOSTTY_KEY_F19: i32 = 139;
const GHOSTTY_KEY_F20: i32 = 140;
const GHOSTTY_KEY_F21: i32 = 141;
const GHOSTTY_KEY_F22: i32 = 142;
const GHOSTTY_KEY_F23: i32 = 143;
const GHOSTTY_KEY_F24: i32 = 144;
const GHOSTTY_KEY_F25: i32 = 145;
const GHOSTTY_KEY_FN: i32 = 146;
const GHOSTTY_KEY_FN_LOCK: i32 = 147;
const GHOSTTY_KEY_PRINT_SCREEN: i32 = 148;
const GHOSTTY_KEY_SCROLL_LOCK: i32 = 149;
const GHOSTTY_KEY_PAUSE: i32 = 150;
const GHOSTTY_KEY_BROWSER_BACK: i32 = 151;
const GHOSTTY_KEY_BROWSER_FAVORITES: i32 = 152;
const GHOSTTY_KEY_BROWSER_FORWARD: i32 = 153;
const GHOSTTY_KEY_BROWSER_HOME: i32 = 154;
const GHOSTTY_KEY_BROWSER_REFRESH: i32 = 155;
const GHOSTTY_KEY_BROWSER_SEARCH: i32 = 156;
const GHOSTTY_KEY_BROWSER_STOP: i32 = 157;
const GHOSTTY_KEY_EJECT: i32 = 158;
const GHOSTTY_KEY_LAUNCH_APP_1: i32 = 159;
const GHOSTTY_KEY_LAUNCH_APP_2: i32 = 160;
const GHOSTTY_KEY_LAUNCH_MAIL: i32 = 161;
const GHOSTTY_KEY_MEDIA_PLAY_PAUSE: i32 = 162;
const GHOSTTY_KEY_MEDIA_SELECT: i32 = 163;
const GHOSTTY_KEY_MEDIA_STOP: i32 = 164;
const GHOSTTY_KEY_MEDIA_TRACK_NEXT: i32 = 165;
const GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS: i32 = 166;
const GHOSTTY_KEY_POWER: i32 = 167;
const GHOSTTY_KEY_SLEEP: i32 = 168;
const GHOSTTY_KEY_AUDIO_VOLUME_DOWN: i32 = 169;
const GHOSTTY_KEY_AUDIO_VOLUME_MUTE: i32 = 170;
const GHOSTTY_KEY_AUDIO_VOLUME_UP: i32 = 171;
const GHOSTTY_KEY_WAKE_UP: i32 = 172;
const GHOSTTY_KEY_COPY: i32 = 173;
const GHOSTTY_KEY_CUT: i32 = 174;
const GHOSTTY_KEY_PASTE: i32 = 175;

/// Result of an authoritative Ghostty key encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEncodeOutcome {
    /// Bytes to write to the PTY.
    Encoded(Vec<u8>),
    /// The encoder intentionally produced no bytes.
    NoOutput,
}

/// Cell geometry handed to the library's pixel math. ZET draws with the GPU
/// cell size; the library only needs this for size reports and image layout.
const CELL_WIDTH_PX: u32 = 8;
const CELL_HEIGHT_PX: u32 = 16;

#[repr(C)]
struct GhosttyStyleColor {
    tag: u8,
    value: GhosttyStyleColorValue,
}

#[repr(C)]
union GhosttyStyleColorValue {
    palette: u8,
    rgb: GhosttyColorRgb,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GhosttyColorRgb {
    r: u8,
    g: u8,
    b: u8,
}

#[repr(C)]
struct GhosttyTerminalModeConfig {
    mode: u16,
    value: bool,
}

#[repr(C)]
struct GhosttyStyle {
    fg_color: GhosttyStyleColor,
    bg_color: GhosttyStyleColor,
    underline_color: GhosttyStyleColor,
    flags: u16,
    reserved: u16,
}

/// `GhosttyRenderStateCursor` from `render.h`: a sized struct
/// (`size_t size`, then the fields below).
#[repr(C)]
struct GhosttyRenderStateCursor {
    size: usize,
    viewport_has_value: bool,
    viewport_x: u16,
    viewport_y: u16,
    wide_tail: bool,
    visible: bool,
    blinking: bool,
    password_input: bool,
    /// Decoded by the library; ZET draws a block cursor regardless.
    #[allow(dead_code)]
    visual_style: i32,
}

// The C ABI promises these layouts. If a header mirror drifts, fail the build
// instead of reading garbage through a mismatched struct.
const _: () = {
    assert!(std::mem::size_of::<GhosttyTerminalModeConfig>() == 4);
    assert!(std::mem::align_of::<GhosttyTerminalModeConfig>() == 2);
    assert!(std::mem::size_of::<GhosttyStyleColor>() == 4);
    assert!(std::mem::align_of::<GhosttyStyleColor>() == 1);
    assert!(std::mem::size_of::<GhosttyStyle>() == 16);
    assert!(std::mem::align_of::<GhosttyStyle>() == 2);
    assert!(std::mem::size_of::<GhosttyRenderStateCursor>() == 24);
    assert!(std::mem::align_of::<GhosttyRenderStateCursor>() == 8);
};

type GhosttyTerminalHandle = *mut c_void;
type GhosttyRenderState = *mut c_void;
type GhosttyRenderStateRowIterator = *mut c_void;
type GhosttyRenderStateRowCells = *mut c_void;
type GhosttyResult = i32;

/// `GHOSTTY_TERMINAL_OPT_WRITE_PTY` callback (`GhosttyTerminalWritePtyFn`).
///
/// Called synchronously from inside `ghostty_terminal_vt_write`; the data is
/// borrowed for the call only, so it is copied before returning.
type GhosttyTerminalWritePtyFn = extern "C" fn(
    terminal: GhosttyTerminalHandle,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
);

#[link(name = "ghostty-vt")]
extern "C" {
    fn ghostty_terminal_new(
        allocator: *const c_void,
        terminal: *mut GhosttyTerminalHandle,
        cols: u16,
        rows: u16,
    ) -> GhosttyResult;
    fn ghostty_terminal_free(terminal: GhosttyTerminalHandle);
    fn ghostty_terminal_set(
        terminal: GhosttyTerminalHandle,
        option: i32,
        value: *const c_void,
    ) -> GhosttyResult;
    fn ghostty_terminal_vt_write(terminal: GhosttyTerminalHandle, data: *const u8, len: usize);
    fn ghostty_terminal_resize(
        terminal: GhosttyTerminalHandle,
        cols: u16,
        rows: u16,
        cw: u32,
        ch: u32,
    ) -> GhosttyResult;
    fn ghostty_render_state_new(
        allocator: *const c_void,
        state: *mut GhosttyRenderState,
    ) -> GhosttyResult;
    fn ghostty_render_state_free(state: GhosttyRenderState);
    fn ghostty_render_state_update(
        state: GhosttyRenderState,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_render_state_get(
        state: GhosttyRenderState,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_iterator_new(
        allocator: *const c_void,
        out: *mut GhosttyRenderStateRowIterator,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_iterator_free(it: GhosttyRenderStateRowIterator);
    fn ghostty_render_state_row_iterator_next(it: GhosttyRenderStateRowIterator) -> bool;
    fn ghostty_render_state_row_get(
        it: GhosttyRenderStateRowIterator,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_cells_new(
        allocator: *const c_void,
        out: *mut GhosttyRenderStateRowCells,
    ) -> GhosttyResult;
    fn ghostty_render_state_row_cells_free(cells: GhosttyRenderStateRowCells);
    fn ghostty_render_state_row_cells_next(cells: GhosttyRenderStateRowCells) -> bool;
    fn ghostty_render_state_row_cells_get(
        cells: GhosttyRenderStateRowCells,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_cell_get(cell: u64, key: i32, out: *mut c_void) -> GhosttyResult;
    fn ghostty_paste_encode(
        data: *mut u8,
        data_len: usize,
        bracketed: bool,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
    fn ghostty_terminal_get(
        terminal: GhosttyTerminalHandle,
        key: i32,
        out: *mut c_void,
    ) -> GhosttyResult;
    fn ghostty_key_event_new(
        allocator: *const c_void,
        event: *mut GhosttyKeyEventHandle,
    ) -> GhosttyResult;
    fn ghostty_key_event_free(event: GhosttyKeyEventHandle);
    fn ghostty_key_event_set_action(event: GhosttyKeyEventHandle, action: i32) -> GhosttyResult;
    fn ghostty_key_event_set_key(event: GhosttyKeyEventHandle, key: i32) -> GhosttyResult;
    fn ghostty_key_event_set_mods(event: GhosttyKeyEventHandle, mods: u16) -> GhosttyResult;
    fn ghostty_key_event_set_utf8(
        event: GhosttyKeyEventHandle,
        utf8: GhosttyString,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_new(
        allocator: *const c_void,
        encoder: *mut GhosttyKeyEncoderHandle,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_free(encoder: GhosttyKeyEncoderHandle);
    fn ghostty_key_encoder_set_from_terminal(
        encoder: GhosttyKeyEncoderHandle,
        terminal: GhosttyTerminalHandle,
    ) -> GhosttyResult;
    fn ghostty_key_encoder_encode(
        encoder: GhosttyKeyEncoderHandle,
        event: GhosttyKeyEventHandle,
        buf: *mut u8,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GhosttyResult;
}

type GhosttyKeyEventHandle = *mut c_void;
type GhosttyKeyEncoderHandle = *mut c_void;

/// RAII owner for one `GhosttyKeyEvent` handle.
///
/// Constructed only after a nonzero handle is returned; `Drop` is the single
/// free path, so every error return and unwind frees exactly once.
struct KeyEvent {
    handle: GhosttyKeyEventHandle,
}

impl KeyEvent {
    fn new() -> Result<Self, GhosttyError> {
        let mut handle: GhosttyKeyEventHandle = std::ptr::null_mut();
        unsafe {
            check_result(
                "ghostty_key_event_new",
                ghostty_key_event_new(std::ptr::null(), &mut handle),
            )?;
        }
        let handle = check_handle("ghostty_key_event_new", handle)?;
        Ok(Self { handle })
    }

    fn handle(&self) -> GhosttyKeyEventHandle {
        self.handle
    }
}

#[cfg(test)]
std::thread_local! {
    static KEY_EVENT_FREES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn free_key_event(handle: GhosttyKeyEventHandle) {
    #[cfg(test)]
    KEY_EVENT_FREES.with(|count| count.set(count.get() + 1));
    unsafe { ghostty_key_event_free(handle) }
}

impl Drop for KeyEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            free_key_event(self.handle);
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Valid winit key text for `ghostty_key_event_set_utf8`.
///
/// The pinned header forbids C0 controls (U+0000–U+001F), DEL (U+007F), and
/// platform function-key PUA text (U+F700–U+F8FF); those events pass an empty
/// string and the encoder uses the physical key. Everything else is returned
/// as a borrow with its original Unicode bytes.
fn valid_key_text(text: Option<&str>) -> Option<&str> {
    text.filter(|t| {
        !t.is_empty()
            && !t
                .chars()
                .any(|c| c <= '\u{1f}' || c == '\u{7f}' || ('\u{f700}'..='\u{f8ff}').contains(&c))
    })
}

#[repr(C)]
struct GhosttyString {
    ptr: *const u8,
    len: usize,
}

/// Everything this adapter can refuse to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhosttyError {
    /// A libghostty-vt call returned a non-success result code.
    Result { op: &'static str, code: i32 },
    /// A call reported success but produced no handle.
    NullHandle { op: &'static str },
    /// A grid size the ABI rejects (`cols`/`rows` must be nonzero).
    InvalidDimensions { cols: u16, rows: u16 },
    /// The library reported geometry that cannot be laid out.
    InvalidFrame { cols: u16, rows: u16 },
    /// The library reported a cursor outside the frame it described.
    CursorOutOfBounds {
        x: u16,
        y: u16,
        cols: u16,
        rows: u16,
    },
    /// The render-state iterator ended before the complete frame was read.
    IncompleteFrame {
        expected_rows: u16,
        actual_rows: u16,
        expected_cols: u16,
        actual_cols: u16,
    },
}
impl fmt::Display for GhosttyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GhosttyError::Result { op, code } => write!(f, "{op} failed: {code}"),
            GhosttyError::NullHandle { op } => write!(f, "{op} returned no handle"),
            GhosttyError::InvalidDimensions { cols, rows } => {
                write!(f, "invalid terminal size {cols}x{rows}")
            }
            GhosttyError::InvalidFrame { cols, rows } => {
                write!(f, "render state reported {cols}x{rows} cells")
            }
            GhosttyError::CursorOutOfBounds { x, y, cols, rows } => {
                write!(f, "cursor {x},{y} outside the {cols}x{rows} frame")
            }
            GhosttyError::IncompleteFrame {
                expected_rows,
                actual_rows,
                expected_cols,
                actual_cols,
            } => write!(
                f,
                "incomplete frame: expected {expected_cols}x{expected_rows}, got {actual_cols}x{actual_rows}"
            ),
        }
    }
}

impl std::error::Error for GhosttyError {}

fn check_result(op: &'static str, code: i32) -> Result<(), GhosttyError> {
    if code == RESULT_SUCCESS {
        Ok(())
    } else {
        Err(GhosttyError::Result { op, code })
    }
}

fn check_handle<T>(op: &'static str, handle: *mut T) -> Result<*mut T, GhosttyError> {
    if handle.is_null() {
        Err(GhosttyError::NullHandle { op })
    } else {
        Ok(handle)
    }
}

/// Responses the library wants written back to the PTY, in order.
///
/// Boxed inside [`GhosttyTerminal`] so the `userdata` pointer handed to the
/// library stays valid even if the terminal itself moves.
#[derive(Default)]
struct PtyReplySink {
    replies: RefCell<Vec<Vec<u8>>>,
}

extern "C" fn on_write_pty(
    _terminal: GhosttyTerminalHandle,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: `userdata` is the address of the sink owned by the terminal that
    // registered it, and the library invokes this callback synchronously from
    // `ghostty_terminal_vt_write`, while no Rust borrow of the sink is held.
    let sink = unsafe { &*(userdata as *const PtyReplySink) };
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    sink.replies.borrow_mut().push(bytes.to_vec());
}

pub struct GhosttyTerminal {
    term: GhosttyTerminalHandle,
    render_state: GhosttyRenderState,
    replies: Box<PtyReplySink>,
    key_encoder: GhosttyKeyEncoderHandle,
    #[cfg(test)]
    fail_key_after_new: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_mode_query: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_paste_encode: std::cell::Cell<bool>,
}

impl GhosttyTerminal {
    pub fn new(cols: u16, rows: u16) -> Result<Self, GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        unsafe {
            let mut term: GhosttyTerminalHandle = std::ptr::null_mut();
            check_result(
                "ghostty_terminal_new",
                ghostty_terminal_new(std::ptr::null(), &mut term, cols, rows),
            )?;
            let term = check_handle("ghostty_terminal_new", term)?;
            let mut render_state: GhosttyRenderState = std::ptr::null_mut();
            let render_state = match check_result(
                "ghostty_render_state_new",
                ghostty_render_state_new(std::ptr::null(), &mut render_state),
            )
            .and_then(|()| check_handle("ghostty_render_state_new", render_state))
            {
                Ok(state) => state,
                Err(e) => {
                    ghostty_terminal_free(term);
                    return Err(e);
                }
            };
            let mut this = Self {
                term,
                render_state,
                replies: Box::new(PtyReplySink::default()),
                key_encoder: std::ptr::null_mut(),
                #[cfg(test)]
                fail_key_after_new: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_mode_query: std::cell::Cell::new(false),
                #[cfg(test)]
                fail_paste_encode: std::cell::Cell::new(false),
            };
            // Responses are only truthful if the callback is installed before
            // the first byte arrives; a failure here fails construction.
            this.install_reply_callback()?;
            // Key encoder is configured from terminal state before each encode.
            let mut encoder: GhosttyKeyEncoderHandle = std::ptr::null_mut();
            check_result(
                "ghostty_key_encoder_new",
                ghostty_key_encoder_new(std::ptr::null(), &mut encoder),
            )?;
            let encoder = check_handle("ghostty_key_encoder_new", encoder)?;
            this.key_encoder = encoder;
            Ok(this)
        }
    }

    /// Register the write-PTY callback and its userdata.
    unsafe fn install_reply_callback(&mut self) -> Result<(), GhosttyError> {
        let sink = self.replies.as_mut() as *mut PtyReplySink as *const c_void;
        check_result(
            "ghostty_terminal_set(userdata)",
            ghostty_terminal_set(self.term, TERMINAL_OPT_USERDATA, sink),
        )?;
        let callback: GhosttyTerminalWritePtyFn = on_write_pty;
        check_result(
            "ghostty_terminal_set(write_pty)",
            ghostty_terminal_set(self.term, TERMINAL_OPT_WRITE_PTY, callback as *const c_void),
        )
    }

    /// Write VT bytes into the terminal.
    ///
    /// `ghostty_terminal_vt_write` returns nothing by contract: input is
    /// untrusted program output and the library logs malformed input instead
    /// of failing. Everything that can fail is checked at the call sites that
    /// actually report a result (construction, resize, render state).
    pub fn feed(&mut self, bytes: &[u8]) {
        unsafe { ghostty_terminal_vt_write(self.term, bytes.as_ptr(), bytes.len()) }
    }

    /// Take the responses produced since the last call, in program order.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.replies.replies.borrow_mut())
    }

    /// Query an authoritative terminal mode.
    pub fn mode_enabled(&self, mode_value: u16, ansi: bool) -> Result<bool, GhosttyError> {
        #[cfg(test)]
        if self.fail_mode_query.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_terminal_get(mode)",
                code: -2,
            });
        }
        let mode = if ansi {
            mode_value | (1 << 15)
        } else {
            mode_value
        };
        let mut cfg = GhosttyTerminalModeConfig { mode, value: false };
        unsafe {
            check_result(
                "ghostty_terminal_get(mode)",
                ghostty_terminal_get(
                    self.term,
                    TERMINAL_DATA_MODE,
                    &mut cfg as *mut _ as *mut c_void,
                ),
            )?;
        }
        Ok(cfg.value)
    }

    /// Query mode 2004, propagating any FFI/query error.
    pub fn try_bracketed_paste_mode(&self) -> Result<bool, GhosttyError> {
        self.mode_enabled(GHOSTTY_MODE_BRACKETED_PASTE, false)
    }

    /// Non-fallible convenience query: an error is treated as "mode off"
    /// (fail closed for multiline paste).
    pub fn bracketed_paste_mode(&self) -> bool {
        self.try_bracketed_paste_mode().unwrap_or(false)
    }

    /// Encode a winit key event using Ghostty's authoritative keyboard
    /// encoding. Physical key identity and winit's UTF-8 text are the only
    /// inputs to the encoder; the event handles and every setter/sync result
    /// are checked and the event is freed exactly once by RAII.
    pub fn encode_key(
        &mut self,
        physical: &winit::keyboard::PhysicalKey,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: &winit::keyboard::ModifiersState,
    ) -> Result<KeyEncodeOutcome, GhosttyError> {
        unsafe {
            const RESULT_OUT_OF_SPACE: i32 = -3;
            let ev = KeyEvent::new()?;
            #[cfg(test)]
            if self.fail_key_after_new.replace(false) {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_event_set_key",
                    code: -2,
                });
            }
            let handle = ev.handle();
            let action = if !pressed {
                GHOSTTY_KEY_ACTION_RELEASE
            } else if repeat {
                GHOSTTY_KEY_ACTION_REPEAT
            } else {
                GHOSTTY_KEY_ACTION_PRESS
            };
            check_result(
                "ghostty_key_event_set_action",
                ghostty_key_event_set_action(handle, action),
            )?;
            let key_code = map_physical_key(physical);
            check_result(
                "ghostty_key_event_set_key",
                ghostty_key_event_set_key(handle, key_code),
            )?;
            let mut gmods: u16 = 0;
            if mods.contains(winit::keyboard::ModifiersState::SHIFT) {
                gmods |= GHOSTTY_MODS_SHIFT;
            }
            if mods.contains(winit::keyboard::ModifiersState::CONTROL) {
                gmods |= GHOSTTY_MODS_CTRL;
            }
            if mods.contains(winit::keyboard::ModifiersState::ALT) {
                gmods |= GHOSTTY_MODS_ALT;
            }
            if mods.contains(winit::keyboard::ModifiersState::SUPER) {
                gmods |= GHOSTTY_MODS_SUPER;
            }
            check_result(
                "ghostty_key_event_set_mods",
                ghostty_key_event_set_mods(handle, gmods),
            )?;
            // The pinned header requires omitting C0/DEL text; valid Unicode
            // stays borrowed from the winit event for the whole encode call.
            if let Some(t) = valid_key_text(text) {
                let s = GhosttyString {
                    ptr: t.as_ptr(),
                    len: t.len(),
                };
                check_result(
                    "ghostty_key_event_set_utf8",
                    ghostty_key_event_set_utf8(handle, s),
                )?;
            }
            check_result(
                "ghostty_key_encoder_set_from_terminal",
                ghostty_key_encoder_set_from_terminal(self.key_encoder, self.term),
            )?;
            let mut needed = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                handle,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r == RESULT_SUCCESS {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            if r != RESULT_OUT_OF_SPACE {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: r,
                });
            }
            if needed == 0 {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                handle,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            if r != RESULT_SUCCESS {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: r,
                });
            }
            if written > buf.len() {
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: -1,
                });
            }
            if written == 0 {
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            Ok(KeyEncodeOutcome::Encoded(buf[..written].to_vec()))
        }
    }

    /// Test seam: fail the next mode query.
    #[cfg(test)]
    pub(crate) fn fail_next_mode_query(&self) {
        self.fail_mode_query.set(true);
    }

    /// Test seam: fail the next key encode after the event handle exists.
    #[cfg(test)]
    pub(crate) fn fail_next_key_after_new(&self) {
        self.fail_key_after_new.set(true);
    }

    /// Test seam: fail the next paste encode call.
    #[cfg(test)]
    pub(crate) fn fail_next_paste_encode(&self) {
        self.fail_paste_encode.set(true);
    }

    /// Authoritative paste encoding/sanitization via libghostty-vt.
    pub fn paste_encode(&self, text: &str, bracketed: bool) -> Result<Vec<u8>, GhosttyError> {
        #[cfg(test)]
        if self.fail_paste_encode.replace(false) {
            return Err(GhosttyError::Result {
                op: "ghostty_paste_encode",
                code: -2,
            });
        }
        unsafe {
            const RESULT_OUT_OF_SPACE: i32 = -3;
            let mut data = text.as_bytes().to_vec();
            // First size query.
            let mut needed = 0usize;
            let r = ghostty_paste_encode(
                data.as_mut_ptr(),
                data.len(),
                bracketed,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r != RESULT_SUCCESS && r != RESULT_OUT_OF_SPACE {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: r,
                });
            }
            if needed == 0 {
                return Ok(Vec::new());
            }
            // Re-encode with buffer; data may have been modified, but function
            // is idempotent per docs.
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_paste_encode(
                data.as_mut_ptr(),
                data.len(),
                bracketed,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            if r != RESULT_SUCCESS {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: r,
                });
            }
            if written > buf.len() {
                return Err(GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    code: -1,
                });
            }
            Ok(buf[..written].to_vec())
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), GhosttyError> {
        if cols == 0 || rows == 0 {
            return Err(GhosttyError::InvalidDimensions { cols, rows });
        }
        unsafe {
            check_result(
                "ghostty_terminal_resize",
                ghostty_terminal_resize(self.term, cols, rows, CELL_WIDTH_PX, CELL_HEIGHT_PX),
            )
        }
    }

    pub fn frame(&mut self) -> Result<GhosttyFrame, GhosttyError> {
        unsafe {
            check_result(
                "ghostty_render_state_update",
                ghostty_render_state_update(self.render_state, self.term),
            )?;

            let mut cols: u16 = 0;
            check_result(
                "ghostty_render_state_get(cols)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_COLS,
                    &mut cols as *mut u16 as *mut c_void,
                ),
            )?;
            let mut rows: u16 = 0;
            check_result(
                "ghostty_render_state_get(rows)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_ROWS,
                    &mut rows as *mut u16 as *mut c_void,
                ),
            )?;
            let cell_count = match (cols as usize).checked_mul(rows as usize) {
                Some(n) if cols > 0 && rows > 0 => n,
                _ => return Err(GhosttyError::InvalidFrame { cols, rows }),
            };

            let mut cursor = GhosttyRenderStateCursor {
                size: std::mem::size_of::<GhosttyRenderStateCursor>(),
                viewport_has_value: false,
                viewport_x: 0,
                viewport_y: 0,
                wide_tail: false,
                visible: false,
                blinking: false,
                password_input: false,
                visual_style: 0,
            };
            check_result(
                "ghostty_render_state_get(cursor)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_CURSOR,
                    &mut cursor as *mut GhosttyRenderStateCursor as *mut c_void,
                ),
            )?;

            let mut frame_cells = vec![blank_cell(); cell_count];

            let mut cells: GhosttyRenderStateRowCells = std::ptr::null_mut();
            check_result(
                "ghostty_render_state_row_cells_new",
                ghostty_render_state_row_cells_new(std::ptr::null(), &mut cells),
            )?;
            let cells = check_handle("ghostty_render_state_row_cells_new", cells)?;
            let filled = self.fill_rows(&mut frame_cells, cols, rows, cells);
            ghostty_render_state_row_cells_free(cells);
            filled?;

            let (cursor_x, cursor_y, cursor_visible) = if cursor.viewport_has_value {
                let (x, y) = (cursor.viewport_x, cursor.viewport_y);
                if x >= cols || y >= rows {
                    return Err(GhosttyError::CursorOutOfBounds { x, y, cols, rows });
                }
                (x as usize, y as usize, cursor.visible)
            } else {
                // The ABI declares viewport coordinates undefined in this
                // state; never invent a visible cursor at (0, 0).
                (0, 0, false)
            };

            Ok(GhosttyFrame {
                cols: cols as usize,
                rows: rows as usize,
                cells: frame_cells,
                cursor_x,
                cursor_y,
                cursor_visible,
            })
        }
    }

    /// Populate `frame_cells` from the render state's row cursor.
    ///
    /// The caller owns `cells` and frees it; this owns the row iterator and
    /// frees it on every path, including errors.
    unsafe fn fill_rows(
        &self,
        frame_cells: &mut [GhosttyCell],
        cols: u16,
        rows: u16,
        mut cells: GhosttyRenderStateRowCells,
    ) -> Result<(), GhosttyError> {
        let mut it: GhosttyRenderStateRowIterator = std::ptr::null_mut();
        check_result(
            "ghostty_render_state_row_iterator_new",
            ghostty_render_state_row_iterator_new(std::ptr::null(), &mut it),
        )?;
        let mut it = check_handle("ghostty_render_state_row_iterator_new", it)?;
        let result = (|| {
            check_result(
                "ghostty_render_state_get(row_iterator)",
                ghostty_render_state_get(
                    self.render_state,
                    RENDER_STATE_ROW_ITERATOR,
                    &mut it as *mut GhosttyRenderStateRowIterator as *mut c_void,
                ),
            )?;
            let mut row_idx = 0usize;
            let mut actual_cols = 0usize;
            while row_idx < rows as usize && ghostty_render_state_row_iterator_next(it) {
                check_result(
                    "ghostty_render_state_row_get(cells)",
                    ghostty_render_state_row_get(
                        it,
                        ROW_CELLS,
                        &mut cells as *mut GhosttyRenderStateRowCells as *mut c_void,
                    ),
                )?;
                cells = check_handle("ghostty_render_state_row_get(cells)", cells)?;
                let mut col_idx = 0usize;
                while col_idx < cols as usize && ghostty_render_state_row_cells_next(cells) {
                    frame_cells[row_idx * cols as usize + col_idx] = read_cell(cells)?;
                    col_idx += 1;
                }
                actual_cols = col_idx;
                if col_idx != cols as usize {
                    return Err(GhosttyError::IncompleteFrame {
                        expected_rows: rows,
                        actual_rows: row_idx as u16 + 1,
                        expected_cols: cols,
                        actual_cols: col_idx as u16,
                    });
                }
                row_idx += 1;
            }
            if row_idx != rows as usize {
                return Err(GhosttyError::IncompleteFrame {
                    expected_rows: rows,
                    actual_rows: row_idx as u16,
                    expected_cols: cols,
                    actual_cols: actual_cols as u16,
                });
            }
            Ok(())
        })();
        ghostty_render_state_row_iterator_free(it);
        result
    }
}

impl fmt::Debug for GhosttyTerminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhosttyTerminal")
            .field("term", &self.term)
            .field("render_state", &self.render_state)
            .finish()
    }
}

/// Decode one render-state cell into the renderer's cell shape.
unsafe fn read_cell(cells: GhosttyRenderStateRowCells) -> Result<GhosttyCell, GhosttyError> {
    let mut raw: u64 = 0;
    check_result(
        "ghostty_render_state_row_cells_get(raw)",
        ghostty_render_state_row_cells_get(
            cells,
            ROW_CELL_RAW,
            &mut raw as *mut u64 as *mut c_void,
        ),
    )?;

    let mut style = GhosttyStyle {
        fg_color: GhosttyStyleColor {
            tag: 0,
            value: GhosttyStyleColorValue { palette: 0 },
        },
        bg_color: GhosttyStyleColor {
            tag: 0,
            value: GhosttyStyleColorValue { palette: 0 },
        },
        underline_color: GhosttyStyleColor {
            tag: 0,
            value: GhosttyStyleColorValue { palette: 0 },
        },
        flags: 0,
        reserved: 0,
    };
    match ghostty_render_state_row_cells_get(
        cells,
        ROW_CELL_STYLE,
        &mut style as *mut GhosttyStyle as *mut c_void,
    ) {
        RESULT_SUCCESS | RESULT_NO_VALUE => {}
        code => {
            return Err(GhosttyError::Result {
                op: "ghostty_render_state_row_cells_get(style)",
                code,
            })
        }
    }

    // A zero raw value is an empty cell: the library has no text to decode.
    let mut cp: u32 = 0;
    if raw != 0 {
        check_result(
            "ghostty_cell_get(codepoint)",
            ghostty_cell_get(raw, CELL_CODEPOINT, &mut cp as *mut u32 as *mut c_void),
        )?;
    }

    Ok(GhosttyCell {
        // Codepoint 0 is an empty cell, not U+0000: draw a blank.
        ch: match char::from_u32(cp) {
            Some('\0') | None => ' ',
            Some(ch) => ch,
        },
        fg: resolve_color(style.fg_color, Rgba::rgb(0.85, 0.85, 0.85)),
        bg: if style.bg_color.tag != 0 {
            Some(resolve_color(style.bg_color, Rgba::rgb(0.0, 0.0, 0.0)))
        } else {
            None
        },
        bold: style.flags & STYLE_FLAG_BOLD != 0,
        inverse: style.flags & STYLE_FLAG_INVERSE != 0,
    })
}

impl Drop for GhosttyTerminal {
    fn drop(&mut self) {
        unsafe {
            if !self.key_encoder.is_null() {
                ghostty_key_encoder_free(self.key_encoder);
                self.key_encoder = std::ptr::null_mut();
            }
            if !self.render_state.is_null() {
                ghostty_render_state_free(self.render_state);
                self.render_state = std::ptr::null_mut();
            }
            if !self.term.is_null() {
                ghostty_terminal_free(self.term);
                self.term = std::ptr::null_mut();
            }
        }
    }
}

/// Map a winit physical key to the pinned Ghostty physical key enum.
///
/// Only direct W3C-key-code correspondences are mapped. Winit 0.30 exposes
/// no distinct physical codes for Ghostty's keypad navigation keys
/// (`NUMPAD_UP`/`DOWN`/`LEFT`/`RIGHT`/`BEGIN`/`HOME`/`END`/`INSERT`/`DELETE`/
/// `PAGE_UP`/`PAGE_DOWN`/`SEPARATOR`), so those stay `UNIDENTIFIED`; any
/// unknown physical key also maps to `UNIDENTIFIED`, never inferred from the
/// logical key.
fn map_physical_key(physical: &winit::keyboard::PhysicalKey) -> i32 {
    use winit::keyboard::{KeyCode, PhysicalKey};
    match physical {
        PhysicalKey::Code(code) => match code {
            KeyCode::Backquote => GHOSTTY_KEY_BACKQUOTE,
            KeyCode::Backslash => GHOSTTY_KEY_BACKSLASH,
            KeyCode::BracketLeft => GHOSTTY_KEY_BRACKET_LEFT,
            KeyCode::BracketRight => GHOSTTY_KEY_BRACKET_RIGHT,
            KeyCode::Comma => GHOSTTY_KEY_COMMA,
            KeyCode::Digit0 => GHOSTTY_KEY_DIGIT_0,
            KeyCode::Digit1 => GHOSTTY_KEY_DIGIT_1,
            KeyCode::Digit2 => GHOSTTY_KEY_DIGIT_2,
            KeyCode::Digit3 => GHOSTTY_KEY_DIGIT_3,
            KeyCode::Digit4 => GHOSTTY_KEY_DIGIT_4,
            KeyCode::Digit5 => GHOSTTY_KEY_DIGIT_5,
            KeyCode::Digit6 => GHOSTTY_KEY_DIGIT_6,
            KeyCode::Digit7 => GHOSTTY_KEY_DIGIT_7,
            KeyCode::Digit8 => GHOSTTY_KEY_DIGIT_8,
            KeyCode::Digit9 => GHOSTTY_KEY_DIGIT_9,
            KeyCode::Equal => GHOSTTY_KEY_EQUAL,
            KeyCode::IntlBackslash => GHOSTTY_KEY_INTL_BACKSLASH,
            KeyCode::IntlRo => GHOSTTY_KEY_INTL_RO,
            KeyCode::IntlYen => GHOSTTY_KEY_INTL_YEN,
            KeyCode::KeyA => GHOSTTY_KEY_A,
            KeyCode::KeyB => GHOSTTY_KEY_B,
            KeyCode::KeyC => GHOSTTY_KEY_C,
            KeyCode::KeyD => GHOSTTY_KEY_D,
            KeyCode::KeyE => GHOSTTY_KEY_E,
            KeyCode::KeyF => GHOSTTY_KEY_F,
            KeyCode::KeyG => GHOSTTY_KEY_G,
            KeyCode::KeyH => GHOSTTY_KEY_H,
            KeyCode::KeyI => GHOSTTY_KEY_I,
            KeyCode::KeyJ => GHOSTTY_KEY_J,
            KeyCode::KeyK => GHOSTTY_KEY_K,
            KeyCode::KeyL => GHOSTTY_KEY_L,
            KeyCode::KeyM => GHOSTTY_KEY_M,
            KeyCode::KeyN => GHOSTTY_KEY_N,
            KeyCode::KeyO => GHOSTTY_KEY_O,
            KeyCode::KeyP => GHOSTTY_KEY_P,
            KeyCode::KeyQ => GHOSTTY_KEY_Q,
            KeyCode::KeyR => GHOSTTY_KEY_R,
            KeyCode::KeyS => GHOSTTY_KEY_S,
            KeyCode::KeyT => GHOSTTY_KEY_T,
            KeyCode::KeyU => GHOSTTY_KEY_U,
            KeyCode::KeyV => GHOSTTY_KEY_V,
            KeyCode::KeyW => GHOSTTY_KEY_W,
            KeyCode::KeyX => GHOSTTY_KEY_X,
            KeyCode::KeyY => GHOSTTY_KEY_Y,
            KeyCode::KeyZ => GHOSTTY_KEY_Z,
            KeyCode::Minus => GHOSTTY_KEY_MINUS,
            KeyCode::Period => GHOSTTY_KEY_PERIOD,
            KeyCode::Quote => GHOSTTY_KEY_QUOTE,
            KeyCode::Semicolon => GHOSTTY_KEY_SEMICOLON,
            KeyCode::Slash => GHOSTTY_KEY_SLASH,
            KeyCode::AltLeft => GHOSTTY_KEY_ALT_LEFT,
            KeyCode::AltRight => GHOSTTY_KEY_ALT_RIGHT,
            KeyCode::Backspace => GHOSTTY_KEY_BACKSPACE,
            KeyCode::CapsLock => GHOSTTY_KEY_CAPS_LOCK,
            KeyCode::ContextMenu => GHOSTTY_KEY_CONTEXT_MENU,
            KeyCode::ControlLeft => GHOSTTY_KEY_CONTROL_LEFT,
            KeyCode::ControlRight => GHOSTTY_KEY_CONTROL_RIGHT,
            KeyCode::Enter => GHOSTTY_KEY_ENTER,
            KeyCode::SuperLeft => GHOSTTY_KEY_META_LEFT,
            KeyCode::SuperRight => GHOSTTY_KEY_META_RIGHT,
            KeyCode::ShiftLeft => GHOSTTY_KEY_SHIFT_LEFT,
            KeyCode::ShiftRight => GHOSTTY_KEY_SHIFT_RIGHT,
            KeyCode::Space => GHOSTTY_KEY_SPACE,
            KeyCode::Tab => GHOSTTY_KEY_TAB,
            KeyCode::Convert => GHOSTTY_KEY_CONVERT,
            KeyCode::KanaMode => GHOSTTY_KEY_KANA_MODE,
            KeyCode::NonConvert => GHOSTTY_KEY_NON_CONVERT,
            KeyCode::Delete => GHOSTTY_KEY_DELETE,
            KeyCode::End => GHOSTTY_KEY_END,
            KeyCode::Help => GHOSTTY_KEY_HELP,
            KeyCode::Home => GHOSTTY_KEY_HOME,
            KeyCode::Insert => GHOSTTY_KEY_INSERT,
            KeyCode::PageDown => GHOSTTY_KEY_PAGE_DOWN,
            KeyCode::PageUp => GHOSTTY_KEY_PAGE_UP,
            KeyCode::ArrowDown => GHOSTTY_KEY_ARROW_DOWN,
            KeyCode::ArrowLeft => GHOSTTY_KEY_ARROW_LEFT,
            KeyCode::ArrowRight => GHOSTTY_KEY_ARROW_RIGHT,
            KeyCode::ArrowUp => GHOSTTY_KEY_ARROW_UP,
            KeyCode::NumLock => GHOSTTY_KEY_NUM_LOCK,
            KeyCode::Numpad0 => GHOSTTY_KEY_NUMPAD_0,
            KeyCode::Numpad1 => GHOSTTY_KEY_NUMPAD_1,
            KeyCode::Numpad2 => GHOSTTY_KEY_NUMPAD_2,
            KeyCode::Numpad3 => GHOSTTY_KEY_NUMPAD_3,
            KeyCode::Numpad4 => GHOSTTY_KEY_NUMPAD_4,
            KeyCode::Numpad5 => GHOSTTY_KEY_NUMPAD_5,
            KeyCode::Numpad6 => GHOSTTY_KEY_NUMPAD_6,
            KeyCode::Numpad7 => GHOSTTY_KEY_NUMPAD_7,
            KeyCode::Numpad8 => GHOSTTY_KEY_NUMPAD_8,
            KeyCode::Numpad9 => GHOSTTY_KEY_NUMPAD_9,
            KeyCode::NumpadAdd => GHOSTTY_KEY_NUMPAD_ADD,
            KeyCode::NumpadBackspace => GHOSTTY_KEY_NUMPAD_BACKSPACE,
            KeyCode::NumpadClear => GHOSTTY_KEY_NUMPAD_CLEAR,
            KeyCode::NumpadClearEntry => GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY,
            KeyCode::NumpadComma => GHOSTTY_KEY_NUMPAD_COMMA,
            KeyCode::NumpadDecimal => GHOSTTY_KEY_NUMPAD_DECIMAL,
            KeyCode::NumpadDivide => GHOSTTY_KEY_NUMPAD_DIVIDE,
            KeyCode::NumpadEnter => GHOSTTY_KEY_NUMPAD_ENTER,
            KeyCode::NumpadEqual => GHOSTTY_KEY_NUMPAD_EQUAL,
            KeyCode::NumpadMemoryAdd => GHOSTTY_KEY_NUMPAD_MEMORY_ADD,
            KeyCode::NumpadMemoryClear => GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR,
            KeyCode::NumpadMemoryRecall => GHOSTTY_KEY_NUMPAD_MEMORY_RECALL,
            KeyCode::NumpadMemoryStore => GHOSTTY_KEY_NUMPAD_MEMORY_STORE,
            KeyCode::NumpadMemorySubtract => GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT,
            KeyCode::NumpadMultiply => GHOSTTY_KEY_NUMPAD_MULTIPLY,
            KeyCode::NumpadParenLeft => GHOSTTY_KEY_NUMPAD_PAREN_LEFT,
            KeyCode::NumpadParenRight => GHOSTTY_KEY_NUMPAD_PAREN_RIGHT,
            KeyCode::NumpadSubtract => GHOSTTY_KEY_NUMPAD_SUBTRACT,
            KeyCode::Escape => GHOSTTY_KEY_ESCAPE,
            KeyCode::F1 => GHOSTTY_KEY_F1,
            KeyCode::F2 => GHOSTTY_KEY_F2,
            KeyCode::F3 => GHOSTTY_KEY_F3,
            KeyCode::F4 => GHOSTTY_KEY_F4,
            KeyCode::F5 => GHOSTTY_KEY_F5,
            KeyCode::F6 => GHOSTTY_KEY_F6,
            KeyCode::F7 => GHOSTTY_KEY_F7,
            KeyCode::F8 => GHOSTTY_KEY_F8,
            KeyCode::F9 => GHOSTTY_KEY_F9,
            KeyCode::F10 => GHOSTTY_KEY_F10,
            KeyCode::F11 => GHOSTTY_KEY_F11,
            KeyCode::F12 => GHOSTTY_KEY_F12,
            KeyCode::F13 => GHOSTTY_KEY_F13,
            KeyCode::F14 => GHOSTTY_KEY_F14,
            KeyCode::F15 => GHOSTTY_KEY_F15,
            KeyCode::F16 => GHOSTTY_KEY_F16,
            KeyCode::F17 => GHOSTTY_KEY_F17,
            KeyCode::F18 => GHOSTTY_KEY_F18,
            KeyCode::F19 => GHOSTTY_KEY_F19,
            KeyCode::F20 => GHOSTTY_KEY_F20,
            KeyCode::F21 => GHOSTTY_KEY_F21,
            KeyCode::F22 => GHOSTTY_KEY_F22,
            KeyCode::F23 => GHOSTTY_KEY_F23,
            KeyCode::F24 => GHOSTTY_KEY_F24,
            KeyCode::F25 => GHOSTTY_KEY_F25,
            KeyCode::Fn => GHOSTTY_KEY_FN,
            KeyCode::FnLock => GHOSTTY_KEY_FN_LOCK,
            KeyCode::PrintScreen => GHOSTTY_KEY_PRINT_SCREEN,
            KeyCode::ScrollLock => GHOSTTY_KEY_SCROLL_LOCK,
            KeyCode::Pause => GHOSTTY_KEY_PAUSE,
            KeyCode::BrowserBack => GHOSTTY_KEY_BROWSER_BACK,
            KeyCode::BrowserFavorites => GHOSTTY_KEY_BROWSER_FAVORITES,
            KeyCode::BrowserForward => GHOSTTY_KEY_BROWSER_FORWARD,
            KeyCode::BrowserHome => GHOSTTY_KEY_BROWSER_HOME,
            KeyCode::BrowserRefresh => GHOSTTY_KEY_BROWSER_REFRESH,
            KeyCode::BrowserSearch => GHOSTTY_KEY_BROWSER_SEARCH,
            KeyCode::BrowserStop => GHOSTTY_KEY_BROWSER_STOP,
            KeyCode::Eject => GHOSTTY_KEY_EJECT,
            KeyCode::LaunchApp1 => GHOSTTY_KEY_LAUNCH_APP_1,
            KeyCode::LaunchApp2 => GHOSTTY_KEY_LAUNCH_APP_2,
            KeyCode::LaunchMail => GHOSTTY_KEY_LAUNCH_MAIL,
            KeyCode::MediaPlayPause => GHOSTTY_KEY_MEDIA_PLAY_PAUSE,
            KeyCode::MediaSelect => GHOSTTY_KEY_MEDIA_SELECT,
            KeyCode::MediaStop => GHOSTTY_KEY_MEDIA_STOP,
            KeyCode::MediaTrackNext => GHOSTTY_KEY_MEDIA_TRACK_NEXT,
            KeyCode::MediaTrackPrevious => GHOSTTY_KEY_MEDIA_TRACK_PREVIOUS,
            KeyCode::Power => GHOSTTY_KEY_POWER,
            KeyCode::Sleep => GHOSTTY_KEY_SLEEP,
            KeyCode::AudioVolumeDown => GHOSTTY_KEY_AUDIO_VOLUME_DOWN,
            KeyCode::AudioVolumeMute => GHOSTTY_KEY_AUDIO_VOLUME_MUTE,
            KeyCode::AudioVolumeUp => GHOSTTY_KEY_AUDIO_VOLUME_UP,
            KeyCode::WakeUp => GHOSTTY_KEY_WAKE_UP,
            KeyCode::Copy => GHOSTTY_KEY_COPY,
            KeyCode::Cut => GHOSTTY_KEY_CUT,
            KeyCode::Paste => GHOSTTY_KEY_PASTE,
            // Ghostty has no direct enum values for these winit codes
            // (F26-F35, NumpadHash/NumpadStar, Lang1-5, Meta/Hyper/etc.).
            _ => GHOSTTY_KEY_UNIDENTIFIED,
        },
        PhysicalKey::Unidentified(_) => GHOSTTY_KEY_UNIDENTIFIED,
    }
}

fn blank_cell() -> GhosttyCell {
    GhosttyCell {
        ch: ' ',
        fg: Rgba::rgb(0.85, 0.85, 0.85),
        bg: None,
        bold: false,
        inverse: false,
    }
}

fn palette_color(idx: u8) -> Rgba {
    let table: [Rgba; 16] = [
        Rgba::rgb(0.0, 0.0, 0.0),
        Rgba::rgb(0.8, 0.0, 0.0),
        Rgba::rgb(0.0, 0.8, 0.0),
        Rgba::rgb(0.8, 0.8, 0.0),
        Rgba::rgb(0.0, 0.0, 0.8),
        Rgba::rgb(0.8, 0.0, 0.8),
        Rgba::rgb(0.0, 0.8, 0.8),
        Rgba::rgb(0.8, 0.8, 0.8),
        Rgba::rgb(0.3, 0.3, 0.3),
        Rgba::rgb(1.0, 0.3, 0.3),
        Rgba::rgb(0.3, 1.0, 0.3),
        Rgba::rgb(1.0, 1.0, 0.3),
        Rgba::rgb(0.3, 0.3, 1.0),
        Rgba::rgb(1.0, 0.3, 1.0),
        Rgba::rgb(0.3, 1.0, 1.0),
        Rgba::rgb(1.0, 1.0, 1.0),
    ];
    if (idx as usize) < table.len() {
        table[idx as usize]
    } else if idx >= 232 {
        let v = (idx as f32 - 232.0) / 23.0;
        Rgba::rgb(v, v, v)
    } else {
        let i = idx as usize - 16;
        let r = (i / 36) as f32 / 5.0;
        let g = ((i / 6) % 6) as f32 / 5.0;
        let b = (i % 6) as f32 / 5.0;
        Rgba::rgb(r, g, b)
    }
}

fn resolve_color(c: GhosttyStyleColor, fallback: Rgba) -> Rgba {
    match c.tag {
        0 => fallback,
        1 => palette_color(unsafe { c.value.palette }),
        2 => {
            let v = unsafe { c.value.rgb };
            Rgba::rgb(v.r as f32 / 255.0, v.g as f32 / 255.0, v.b as f32 / 255.0)
        }
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal() -> GhosttyTerminal {
        GhosttyTerminal::new(80, 24).unwrap()
    }

    /// The pinned header requires nonzero dimensions.
    #[test]
    fn construction_rejects_zero_dimensions() {
        assert_eq!(
            GhosttyTerminal::new(0, 24).err(),
            Some(GhosttyError::InvalidDimensions { cols: 0, rows: 24 })
        );
        assert_eq!(
            GhosttyTerminal::new(80, 0).err(),
            Some(GhosttyError::InvalidDimensions { cols: 80, rows: 0 })
        );
    }

    /// The `#[repr(C)]` mirrors must match the sizes the ABI promises.
    #[test]
    fn abi_layouts_match_the_pinned_header() {
        assert_eq!(std::mem::size_of::<GhosttyTerminalModeConfig>(), 4);
        assert_eq!(std::mem::align_of::<GhosttyTerminalModeConfig>(), 2);
        assert_eq!(std::mem::size_of::<GhosttyStyleColor>(), 4);
        assert_eq!(std::mem::align_of::<GhosttyStyleColor>(), 1);
        assert_eq!(std::mem::size_of::<GhosttyStyle>(), 16);
        assert_eq!(std::mem::align_of::<GhosttyStyle>(), 2);
        assert_eq!(std::mem::size_of::<GhosttyRenderStateCursor>(), 24);
        assert_eq!(std::mem::align_of::<GhosttyRenderStateCursor>(), 8);
    }

    /// Every documented result code is classified, not ignored.
    #[test]
    fn result_codes_are_classified() {
        assert!(check_result("op", 0).is_ok());
        for code in [-1i32, -2, -3, -4, -5, -6, -7, -8] {
            assert_eq!(
                check_result("op", code).unwrap_err(),
                GhosttyError::Result { op: "op", code }
            );
        }
    }

    /// A success code with a null handle is still a failure.
    #[test]
    fn null_handles_are_rejected() {
        assert_eq!(
            check_handle("ghostty_render_state_new", std::ptr::null_mut::<c_void>()).unwrap_err(),
            GhosttyError::NullHandle {
                op: "ghostty_render_state_new"
            }
        );
    }

    /// A zero-size resize is refused, and it does not disturb the geometry
    /// the terminal already had.
    #[test]
    fn resize_rejects_zero_dimensions() {
        let mut term = terminal();
        assert_eq!(
            term.resize(0, 24).unwrap_err(),
            GhosttyError::InvalidDimensions { cols: 0, rows: 24 }
        );
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (80, 24));
    }

    /// A real resize reaches the library and is reflected in the next frame.
    #[test]
    fn resize_applies_and_bounds_the_frame() {
        let mut term = terminal();
        term.resize(100, 40).unwrap();
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (100, 40));
        assert_eq!(frame.cells.len(), 100 * 40);
        assert!(frame.cursor_x < frame.cols && frame.cursor_y < frame.rows);
    }

    /// Written text is readable back through the render state and every cell
    /// stays inside the declared grid.
    #[test]
    fn written_text_lands_inside_the_frame() {
        let mut term = terminal();
        term.feed(b"Hi");
        let frame = term.frame().unwrap();
        assert_eq!(frame.cells.len(), frame.cols * frame.rows);
        assert_eq!(frame.cells[0].ch, 'H');
        assert_eq!(frame.cells[1].ch, 'i');
        assert_eq!(frame.cells[2].ch, ' ');
        assert!(frame.cursor_x < frame.cols && frame.cursor_y < frame.rows);
    }

    /// Bold and palette colors survive the style decode.
    #[test]
    fn styles_decode_without_guessing() {
        let mut term = terminal();
        term.feed(b"\x1b[1;31mB");
        let frame = term.frame().unwrap();
        assert!(frame.cells[0].bold, "SGR bold was not decoded");
        // Palette 1 in the adapter's table is the bright red entry.
        assert_eq!(frame.cells[0].fg, palette_color(1));
    }

    /// A 1x1 terminal cannot report a cursor outside its own frame.
    #[test]
    fn cursor_cannot_escape_a_tiny_frame() {
        let mut term = GhosttyTerminal::new(1, 1).unwrap();
        term.feed(b"abcdef");
        let frame = term.frame().unwrap();
        assert_eq!((frame.cols, frame.rows), (1, 1));
        assert!(frame.cursor_x < 1 && frame.cursor_y < 1, "{frame:?}");
    }

    /// Query answers are handed to the caller (to reach the PTY) exactly
    /// once, in the order the program asked.
    #[test]
    fn query_replies_are_routed_once_in_order() {
        let mut term = terminal();
        term.feed(b"\x1b[c");
        let first = term.take_replies();
        assert!(!first.is_empty(), "no DA1 reply");
        assert!(first[0].starts_with(b"\x1b[?"), "{:?}", first[0]);
        assert!(term.take_replies().is_empty(), "replies must drain once");

        term.feed(b"\x1b[6n");
        let second = term.take_replies();
        assert!(!second.is_empty(), "no cursor position reply");
        assert!(second.last().unwrap().ends_with(b"R"), "{second:?}");
    }

    /// No reply is invented for ordinary output.
    #[test]
    fn plain_output_produces_no_replies() {
        let mut term = terminal();
        term.feed(b"hello");
        assert!(term.take_replies().is_empty());
    }

    /// Cleanup runs for engines that were used and for ones that were not.
    #[test]
    fn drop_is_safe_and_repeatable() {
        for _ in 0..32 {
            let mut term = GhosttyTerminal::new(4, 2).unwrap();
            term.feed(b"\x1b[c");
            let _ = term.take_replies();
            drop(term);
        }
    }

    use winit::keyboard::{KeyCode, ModifiersState, NativeKeyCode, PhysicalKey};

    fn encode_outcome(
        term: &mut GhosttyTerminal,
        physical: PhysicalKey,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: ModifiersState,
    ) -> Result<KeyEncodeOutcome, GhosttyError> {
        term.encode_key(&physical, text, pressed, repeat, &mods)
    }

    fn encode_bytes(
        term: &mut GhosttyTerminal,
        physical: PhysicalKey,
        text: Option<&str>,
        mods: ModifiersState,
    ) -> Vec<u8> {
        match encode_outcome(term, physical, text, true, false, mods).unwrap() {
            KeyEncodeOutcome::Encoded(bytes) => bytes,
            KeyEncodeOutcome::NoOutput => Vec::new(),
        }
    }

    fn assert_map(code: KeyCode, expected: i32) {
        assert_eq!(
            map_physical_key(&PhysicalKey::Code(code)),
            expected,
            "map {code:?}"
        );
    }

    #[test]
    fn physical_key_mapping_covers_direct_pinned_codes() {
        assert_map(KeyCode::Backquote, 1);
        assert_map(KeyCode::Backslash, 2);
        assert_map(KeyCode::BracketLeft, 3);
        assert_map(KeyCode::BracketRight, 4);
        assert_map(KeyCode::Comma, 5);
        assert_map(KeyCode::Digit0, 6);
        assert_map(KeyCode::Digit1, 7);
        assert_map(KeyCode::Digit2, 8);
        assert_map(KeyCode::Digit3, 9);
        assert_map(KeyCode::Digit4, 10);
        assert_map(KeyCode::Digit5, 11);
        assert_map(KeyCode::Digit6, 12);
        assert_map(KeyCode::Digit7, 13);
        assert_map(KeyCode::Digit8, 14);
        assert_map(KeyCode::Digit9, 15);
        assert_map(KeyCode::Equal, 16);
        assert_map(KeyCode::IntlBackslash, 17);
        assert_map(KeyCode::IntlRo, 18);
        assert_map(KeyCode::IntlYen, 19);
        assert_map(KeyCode::KeyA, 20);
        assert_map(KeyCode::KeyB, 21);
        assert_map(KeyCode::KeyC, 22);
        assert_map(KeyCode::KeyD, 23);
        assert_map(KeyCode::KeyE, 24);
        assert_map(KeyCode::KeyF, 25);
        assert_map(KeyCode::KeyG, 26);
        assert_map(KeyCode::KeyH, 27);
        assert_map(KeyCode::KeyI, 28);
        assert_map(KeyCode::KeyJ, 29);
        assert_map(KeyCode::KeyK, 30);
        assert_map(KeyCode::KeyL, 31);
        assert_map(KeyCode::KeyM, 32);
        assert_map(KeyCode::KeyN, 33);
        assert_map(KeyCode::KeyO, 34);
        assert_map(KeyCode::KeyP, 35);
        assert_map(KeyCode::KeyQ, 36);
        assert_map(KeyCode::KeyR, 37);
        assert_map(KeyCode::KeyS, 38);
        assert_map(KeyCode::KeyT, 39);
        assert_map(KeyCode::KeyU, 40);
        assert_map(KeyCode::KeyV, 41);
        assert_map(KeyCode::KeyW, 42);
        assert_map(KeyCode::KeyX, 43);
        assert_map(KeyCode::KeyY, 44);
        assert_map(KeyCode::KeyZ, 45);
        assert_map(KeyCode::Minus, 46);
        assert_map(KeyCode::Period, 47);
        assert_map(KeyCode::Quote, 48);
        assert_map(KeyCode::Semicolon, 49);
        assert_map(KeyCode::Slash, 50);
        assert_map(KeyCode::AltLeft, 51);
        assert_map(KeyCode::AltRight, 52);
        assert_map(KeyCode::Backspace, 53);
        assert_map(KeyCode::CapsLock, 54);
        assert_map(KeyCode::ContextMenu, 55);
        assert_map(KeyCode::ControlLeft, 56);
        assert_map(KeyCode::ControlRight, 57);
        assert_map(KeyCode::Enter, 58);
        assert_map(KeyCode::SuperLeft, 59);
        assert_map(KeyCode::SuperRight, 60);
        assert_map(KeyCode::ShiftLeft, 61);
        assert_map(KeyCode::ShiftRight, 62);
        assert_map(KeyCode::Space, 63);
        assert_map(KeyCode::Tab, 64);
        assert_map(KeyCode::Convert, 65);
        assert_map(KeyCode::KanaMode, 66);
        assert_map(KeyCode::NonConvert, 67);
        assert_map(KeyCode::Delete, 68);
        assert_map(KeyCode::End, 69);
        assert_map(KeyCode::Help, 70);
        assert_map(KeyCode::Home, 71);
        assert_map(KeyCode::Insert, 72);
        assert_map(KeyCode::PageDown, 73);
        assert_map(KeyCode::PageUp, 74);
        assert_map(KeyCode::ArrowDown, 75);
        assert_map(KeyCode::ArrowLeft, 76);
        assert_map(KeyCode::ArrowRight, 77);
        assert_map(KeyCode::ArrowUp, 78);
        assert_map(KeyCode::NumLock, 79);
        assert_map(KeyCode::Numpad0, 80);
        assert_map(KeyCode::Numpad1, 81);
        assert_map(KeyCode::Numpad2, 82);
        assert_map(KeyCode::Numpad3, 83);
        assert_map(KeyCode::Numpad4, 84);
        assert_map(KeyCode::Numpad5, 85);
        assert_map(KeyCode::Numpad6, 86);
        assert_map(KeyCode::Numpad7, 87);
        assert_map(KeyCode::Numpad8, 88);
        assert_map(KeyCode::Numpad9, 89);
        assert_map(KeyCode::NumpadAdd, 90);
        assert_map(KeyCode::NumpadBackspace, 91);
        assert_map(KeyCode::NumpadClear, 92);
        assert_map(KeyCode::NumpadClearEntry, 93);
        assert_map(KeyCode::NumpadComma, 94);
        assert_map(KeyCode::NumpadDecimal, 95);
        assert_map(KeyCode::NumpadDivide, 96);
        assert_map(KeyCode::NumpadEnter, 97);
        assert_map(KeyCode::NumpadEqual, 98);
        assert_map(KeyCode::NumpadMemoryAdd, 99);
        assert_map(KeyCode::NumpadMemoryClear, 100);
        assert_map(KeyCode::NumpadMemoryRecall, 101);
        assert_map(KeyCode::NumpadMemoryStore, 102);
        assert_map(KeyCode::NumpadMemorySubtract, 103);
        assert_map(KeyCode::NumpadMultiply, 104);
        assert_map(KeyCode::NumpadParenLeft, 105);
        assert_map(KeyCode::NumpadParenRight, 106);
        assert_map(KeyCode::NumpadSubtract, 107);
        assert_map(KeyCode::Escape, 120);
        assert_map(KeyCode::F1, 121);
        assert_map(KeyCode::F2, 122);
        assert_map(KeyCode::F3, 123);
        assert_map(KeyCode::F4, 124);
        assert_map(KeyCode::F5, 125);
        assert_map(KeyCode::F6, 126);
        assert_map(KeyCode::F7, 127);
        assert_map(KeyCode::F8, 128);
        assert_map(KeyCode::F9, 129);
        assert_map(KeyCode::F10, 130);
        assert_map(KeyCode::F11, 131);
        assert_map(KeyCode::F12, 132);
        assert_map(KeyCode::F13, 133);
        assert_map(KeyCode::F14, 134);
        assert_map(KeyCode::F15, 135);
        assert_map(KeyCode::F16, 136);
        assert_map(KeyCode::F17, 137);
        assert_map(KeyCode::F18, 138);
        assert_map(KeyCode::F19, 139);
        assert_map(KeyCode::F20, 140);
        assert_map(KeyCode::F21, 141);
        assert_map(KeyCode::F22, 142);
        assert_map(KeyCode::F23, 143);
        assert_map(KeyCode::F24, 144);
        assert_map(KeyCode::F25, 145);
        assert_map(KeyCode::Fn, 146);
        assert_map(KeyCode::FnLock, 147);
        assert_map(KeyCode::PrintScreen, 148);
        assert_map(KeyCode::ScrollLock, 149);
        assert_map(KeyCode::Pause, 150);
        assert_map(KeyCode::BrowserBack, 151);
        assert_map(KeyCode::BrowserFavorites, 152);
        assert_map(KeyCode::BrowserForward, 153);
        assert_map(KeyCode::BrowserHome, 154);
        assert_map(KeyCode::BrowserRefresh, 155);
        assert_map(KeyCode::BrowserSearch, 156);
        assert_map(KeyCode::BrowserStop, 157);
        assert_map(KeyCode::Eject, 158);
        assert_map(KeyCode::LaunchApp1, 159);
        assert_map(KeyCode::LaunchApp2, 160);
        assert_map(KeyCode::LaunchMail, 161);
        assert_map(KeyCode::MediaPlayPause, 162);
        assert_map(KeyCode::MediaSelect, 163);
        assert_map(KeyCode::MediaStop, 164);
        assert_map(KeyCode::MediaTrackNext, 165);
        assert_map(KeyCode::MediaTrackPrevious, 166);
        assert_map(KeyCode::Power, 167);
        assert_map(KeyCode::Sleep, 168);
        assert_map(KeyCode::AudioVolumeDown, 169);
        assert_map(KeyCode::AudioVolumeMute, 170);
        assert_map(KeyCode::AudioVolumeUp, 171);
        assert_map(KeyCode::WakeUp, 172);
        assert_map(KeyCode::Copy, 173);
        assert_map(KeyCode::Cut, 174);
        assert_map(KeyCode::Paste, 175);
    }

    #[test]
    fn unmapped_or_unknown_physical_keys_are_unidentified() {
        for code in [
            KeyCode::NumpadHash,
            KeyCode::NumpadStar,
            KeyCode::Lang1,
            KeyCode::Lang2,
            KeyCode::Lang3,
            KeyCode::Lang4,
            KeyCode::Lang5,
            KeyCode::Hiragana,
            KeyCode::Katakana,
            KeyCode::Meta,
            KeyCode::Hyper,
            KeyCode::Turbo,
            KeyCode::Abort,
            KeyCode::Resume,
            KeyCode::Suspend,
            KeyCode::Again,
            KeyCode::Find,
            KeyCode::Open,
            KeyCode::Props,
            KeyCode::Select,
            KeyCode::Undo,
            KeyCode::F26,
            KeyCode::F35,
        ] {
            assert_map(code, GHOSTTY_KEY_UNIDENTIFIED);
        }
        assert_eq!(
            map_physical_key(&PhysicalKey::Unidentified(NativeKeyCode::Xkb(7))),
            GHOSTTY_KEY_UNIDENTIFIED
        );
    }

    #[test]
    fn exact_keyboard_protocol_bytes() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let code = |c| PhysicalKey::Code(c);

        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::ArrowUp), None, empty),
            vec![0x1b, b'[', b'A']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F1), None, empty),
            vec![0x1b, b'O', b'P']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::PageUp), None, empty),
            vec![0x1b, b'[', b'5', b'~']
        );
        // F13/F25 and keypad keys are mapped by physical identity.
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F13), None, empty),
            vec![0x1b, b'[', b'2', b'5', b'~']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::F25), None, empty),
            vec![0x1b, b'[', b'4', b'6', b'~']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Numpad5), Some("5"), empty),
            b"5".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadEnter), None, empty),
            b"\r".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadAdd), None, empty),
            b"+".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::NumpadMultiply), None, empty),
            b"*".to_vec()
        );
    }

    #[test]
    fn modifiers_repeat_release_unicode_enter_and_control_bytes() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let code = |c| PhysicalKey::Code(c);

        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::KeyA), Some("a"), empty),
            b"a".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::KeyA), Some("é"), empty),
            "é".as_bytes().to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Enter), Some("\r"), empty),
            b"\r".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Tab), Some("\t"), empty),
            b"\t".to_vec()
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Backspace), Some("\x7f"), empty),
            vec![0x7f]
        );
        // C0/DEL text is dropped per the pinned header; Ctrl+C still encodes
        // from physical key + modifiers instead of taking a C0 text path.
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                Some("c"),
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                Some("\x03"),
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyC),
                None,
                ModifiersState::CONTROL
            ),
            vec![0x03]
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::KeyA),
                Some("a"),
                ModifiersState::ALT
            ),
            vec![0x1b, b'a']
        );
        assert_eq!(
            encode_bytes(
                &mut term,
                code(KeyCode::ArrowUp),
                None,
                ModifiersState::SHIFT
            ),
            vec![0x1b, b'[', b'1', b';', b'2', b'A']
        );
        assert_eq!(
            encode_bytes(&mut term, code(KeyCode::Tab), None, ModifiersState::SHIFT),
            vec![0x1b, b'[', b'Z']
        );
        // Unknown physical key: valid Unicode only, never logical fallback.
        let unknown = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
        assert_eq!(
            encode_bytes(&mut term, unknown, Some("é"), empty),
            "é".as_bytes().to_vec()
        );
        assert!(encode_bytes(&mut term, unknown, None, empty).is_empty());
        assert!(encode_bytes(&mut term, unknown, Some("\r"), empty).is_empty());
        assert!(encode_bytes(&mut term, unknown, Some("\x7f"), empty).is_empty());

        // Action/repeat are forwarded; release produces no bytes in legacy mode.
        let press = encode_outcome(
            &mut term,
            code(KeyCode::KeyA),
            Some("a"),
            true,
            false,
            empty,
        )
        .unwrap();
        assert_eq!(press, KeyEncodeOutcome::Encoded(b"a".to_vec()));
        let repeat =
            encode_outcome(&mut term, code(KeyCode::KeyA), Some("a"), true, true, empty).unwrap();
        assert_eq!(repeat, KeyEncodeOutcome::Encoded(b"a".to_vec()));
        let release = encode_outcome(
            &mut term,
            code(KeyCode::KeyA),
            Some("a"),
            false,
            false,
            empty,
        )
        .unwrap();
        assert_eq!(release, KeyEncodeOutcome::NoOutput);
    }

    #[test]
    fn valid_key_text_filters_c0_and_del_without_copying() {
        assert_eq!(valid_key_text(Some("a")), Some("a"));
        assert_eq!(valid_key_text(Some("é")), Some("é"));
        assert_eq!(valid_key_text(Some("")), None);
        assert_eq!(valid_key_text(None), None);
        assert_eq!(valid_key_text(Some("\r")), None);
        assert_eq!(valid_key_text(Some("\t")), None);
        assert_eq!(valid_key_text(Some("\x1b[201~")), None);
        assert_eq!(valid_key_text(Some("\x7f")), None);
    }

    #[test]
    fn valid_key_text_filters_pua_function_key_range_at_inclusive_boundaries() {
        // Pinned key/event.h: U+F700-U+F8FF is macOS PUA function-key text.
        assert_eq!(valid_key_text(Some("\u{f6ff}")), Some("\u{f6ff}"));
        assert_eq!(valid_key_text(Some("\u{f700}")), None);
        assert_eq!(valid_key_text(Some("\u{f8ff}")), None);
        assert_eq!(valid_key_text(Some("\u{f900}")), Some("\u{f900}"));
        // Any string containing a PUA code unit is rejected as a whole.
        assert_eq!(valid_key_text(Some("a\u{f700}b")), None);
        assert_eq!(valid_key_text(Some("é\u{f8ff}✓")), None);
        // Ordinary Unicode outside the range stays valid.
        for text in ["é", "✓", "漢字", "🙂", "\u{f6ff}", "\u{f900}"] {
            assert_eq!(valid_key_text(Some(text)), Some(text), "{text:?}");
        }
    }

    #[test]
    fn negotiated_terminal_modes_change_encoding() {
        let mut term = terminal();
        let empty = ModifiersState::empty();
        let up = PhysicalKey::Code(KeyCode::ArrowUp);

        assert!(!term.mode_enabled(1, false).unwrap());
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'[', b'A']
        );
        term.feed(b"\x1b[?1h");
        assert!(term.mode_enabled(1, false).unwrap());
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'O', b'A']
        );
        term.feed(b"\x1b[?1l");
        assert_eq!(
            encode_bytes(&mut term, up, None, empty),
            vec![0x1b, b'[', b'A']
        );

        let backspace = PhysicalKey::Code(KeyCode::Backspace);
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x7f]);
        term.feed(b"\x1b[?67h");
        assert!(term.mode_enabled(67, false).unwrap());
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x08]);
        term.feed(b"\x1b[?67l");
        assert_eq!(encode_bytes(&mut term, backspace, None, empty), vec![0x7f]);

        assert!(!term.mode_enabled(2004, false).unwrap());
        term.feed(b"\x1b[?2004h");
        assert!(term.mode_enabled(2004, false).unwrap());
        assert!(term.try_bracketed_paste_mode().unwrap());

        // Kitty keyboard protocol flags from the terminal state.
        term.feed(b"\x1b[>3u");
        let arrow = PhysicalKey::Code(KeyCode::ArrowUp);
        assert_eq!(
            encode_outcome(&mut term, arrow, None, true, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'1', b'A'])
        );
        assert_eq!(
            encode_outcome(&mut term, arrow, None, true, true, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'2', b'A'])
        );
        assert_eq!(
            encode_outcome(&mut term, arrow, None, false, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'1', b';', b'1', b':', b'3', b'A'])
        );
        assert_eq!(
            encode_bytes(&mut term, PhysicalKey::Code(KeyCode::F13), None, empty),
            vec![0x1b, b'[', b'5', b'7', b'3', b'7', b'6', b'u']
        );
    }

    #[test]
    fn paste_encoding_frames_sanitizes_and_preserves_multiline_rules() {
        let term = terminal();

        assert_eq!(
            term.paste_encode("one\ntwo", false).unwrap(),
            vec![b'o', b'n', b'e', b'\r', b't', b'w', b'o']
        );
        assert_eq!(
            term.paste_encode("one\ntwo", true).unwrap(),
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'o', b'n', b'e', b'\n', b't', b'w', b'o',
                0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );

        // Exact input: a NUL b ESC DEL c BEL BS TAB LF CR d
        let controls = "a\0b\x1b\x7fc\x07\x08\t\n\rd";
        assert_eq!(controls.len(), 12);
        assert_eq!(
            term.paste_encode(controls, false).unwrap(),
            vec![b'a', b' ', b'b', b' ', b' ', b'c', 0x07, b' ', b'\t', b'\r', b'\r', b'd']
        );
        assert_eq!(
            term.paste_encode(controls, true).unwrap(),
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'a', b' ', b'b', b' ', b' ', b'c', 0x07, b' ',
                b'\t', b'\n', b'\r', b'd', 0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );

        let terminator = "a\x1b[201~b";
        assert_eq!(
            term.paste_encode(terminator, false).unwrap(),
            vec![b'a', b' ', b'[', b'2', b'0', b'1', b'~', b'b']
        );
        let framed = term.paste_encode(terminator, true).unwrap();
        assert_eq!(
            framed,
            vec![
                0x1b, b'[', b'2', b'0', b'0', b'~', b'a', b' ', b'[', b'2', b'0', b'1', b'~', b'b',
                0x1b, b'[', b'2', b'0', b'1', b'~'
            ]
        );
        assert!(term.paste_encode("", false).unwrap().is_empty());
        assert_eq!(
            term.paste_encode("", true).unwrap(),
            vec![0x1b, b'[', b'2', b'0', b'0', b'~', 0x1b, b'[', b'2', b'0', b'1', b'~']
        );
    }

    #[test]
    fn paste_and_mode_query_failure_seams_are_fail_closed() {
        let term = terminal();

        term.fail_next_paste_encode();
        let err = term.paste_encode("a", false).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_paste_encode",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(term.paste_encode("a", false).unwrap(), b"a".to_vec());

        term.fail_next_mode_query();
        assert!(term.try_bracketed_paste_mode().is_err());
        assert!(!term.bracketed_paste_mode());
        assert!(!term.try_bracketed_paste_mode().unwrap());
    }

    #[test]
    fn key_event_raii_frees_exactly_once_on_success_and_failure() {
        let mut term = terminal();
        let up = PhysicalKey::Code(KeyCode::ArrowUp);
        let empty = ModifiersState::empty();

        KEY_EVENT_FREES.with(|count| count.set(0));
        assert_eq!(
            encode_outcome(&mut term, up, None, true, false, empty).unwrap(),
            KeyEncodeOutcome::Encoded(vec![0x1b, b'[', b'A'])
        );
        assert_eq!(KEY_EVENT_FREES.with(|c| c.get()), 1);

        term.fail_next_key_after_new();
        let err = encode_outcome(&mut term, up, None, true, false, empty).unwrap_err();
        assert!(
            matches!(
                err,
                GhosttyError::Result {
                    op: "ghostty_key_event_set_key",
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(KEY_EVENT_FREES.with(|c| c.get()), 2);
    }
}

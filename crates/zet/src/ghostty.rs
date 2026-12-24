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
    fn ghostty_key_event_set_unshifted_codepoint(
        event: GhosttyKeyEventHandle,
        cp: u32,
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
        let mode = if ansi {
            mode_value | (1 << 15)
        } else {
            mode_value
        };
        let mut cfg = GhosttyTerminalModeConfig { mode, value: false };
        unsafe {
            check_result(
                "ghostty_terminal_get(mode)",
                ghostty_terminal_get(self.term, 37, &mut cfg as *mut _ as *mut c_void),
            )?;
        }
        Ok(cfg.value)
    }

    pub fn bracketed_paste_mode(&self) -> bool {
        self.mode_enabled(2004, false).unwrap_or(false)
    }

    /// Encode a winit key event using Ghostty's authoritative keyboard
    /// encoding. Returns None when the event produces no bytes.
    pub fn encode_key(
        &mut self,
        logical: &winit::keyboard::Key,
        text: Option<&str>,
        pressed: bool,
        repeat: bool,
        mods: &winit::keyboard::ModifiersState,
    ) -> Result<KeyEncodeOutcome, GhosttyError> {
        unsafe {
            const RESULT_OUT_OF_SPACE: i32 = -3;
            let mut ev: GhosttyKeyEventHandle = std::ptr::null_mut();
            check_result(
                "ghostty_key_event_new",
                ghostty_key_event_new(std::ptr::null(), &mut ev),
            )?;
            let ev = check_handle("ghostty_key_event_new", ev)?;
            let action = if !pressed {
                0
            } else if repeat {
                2
            } else {
                1
            };
            check_result(
                "ghostty_key_event_set_action",
                ghostty_key_event_set_action(ev, action),
            )?;
            let key_code = map_key(logical);
            check_result(
                "ghostty_key_event_set_key",
                ghostty_key_event_set_key(ev, key_code),
            )?;
            let mut gmods: u16 = 0;
            if mods.contains(winit::keyboard::ModifiersState::SHIFT) {
                gmods |= 1;
            }
            if mods.contains(winit::keyboard::ModifiersState::CONTROL) {
                gmods |= 1 << 1;
            }
            if mods.contains(winit::keyboard::ModifiersState::ALT) {
                gmods |= 1 << 2;
            }
            if mods.contains(winit::keyboard::ModifiersState::SUPER) {
                gmods |= 1 << 3;
            }
            check_result(
                "ghostty_key_event_set_mods",
                ghostty_key_event_set_mods(ev, gmods),
            )?;
            if let Some(t) = text {
                let s = GhosttyString {
                    ptr: t.as_ptr(),
                    len: t.len(),
                };
                check_result(
                    "ghostty_key_event_set_utf8",
                    ghostty_key_event_set_utf8(ev, s),
                )?;
                if let Some(c) = t.chars().next() {
                    check_result(
                        "ghostty_key_event_set_unshifted_codepoint",
                        ghostty_key_event_set_unshifted_codepoint(ev, c as u32),
                    )?;
                }
            }
            check_result(
                "ghostty_key_encoder_set_from_terminal",
                ghostty_key_encoder_set_from_terminal(self.key_encoder, self.term),
            )?;
            let mut needed = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                ev,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
            if r == RESULT_SUCCESS {
                ghostty_key_event_free(ev);
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            if r != RESULT_OUT_OF_SPACE {
                ghostty_key_event_free(ev);
                return Err(GhosttyError::Result {
                    op: "ghostty_key_encoder_encode",
                    code: r,
                });
            }
            if needed == 0 {
                ghostty_key_event_free(ev);
                return Ok(KeyEncodeOutcome::NoOutput);
            }
            let mut buf = vec![0u8; needed];
            let mut written = 0usize;
            let r = ghostty_key_encoder_encode(
                self.key_encoder,
                ev,
                buf.as_mut_ptr(),
                buf.len(),
                &mut written,
            );
            ghostty_key_event_free(ev);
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

    /// Authoritative paste encoding/sanitization via libghostty-vt.
    pub fn paste_encode(&self, text: &str, bracketed: bool) -> Result<Vec<u8>, GhosttyError> {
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

fn map_key(logical: &winit::keyboard::Key) -> i32 {
    use winit::keyboard::Key;
    use winit::keyboard::NamedKey;
    match logical {
        Key::Named(NamedKey::Enter) => 58,
        Key::Named(NamedKey::Backspace) => 53,
        Key::Named(NamedKey::Tab) => 64,
        Key::Named(NamedKey::Escape) => 120,
        Key::Named(NamedKey::ArrowUp) => 78,
        Key::Named(NamedKey::ArrowDown) => 75,
        Key::Named(NamedKey::ArrowLeft) => 76,
        Key::Named(NamedKey::ArrowRight) => 77,
        Key::Named(NamedKey::Home) => 71,
        Key::Named(NamedKey::End) => 69,
        Key::Named(NamedKey::Delete) => 68,
        Key::Named(NamedKey::Insert) => 72,
        Key::Named(NamedKey::PageUp) => 74,
        Key::Named(NamedKey::PageDown) => 73,
        Key::Named(NamedKey::F1) => 121,
        Key::Named(NamedKey::F2) => 122,
        Key::Named(NamedKey::F3) => 123,
        Key::Named(NamedKey::F4) => 124,
        Key::Named(NamedKey::F5) => 125,
        Key::Named(NamedKey::F6) => 126,
        Key::Named(NamedKey::F7) => 127,
        Key::Named(NamedKey::F8) => 128,
        Key::Named(NamedKey::F9) => 129,
        Key::Named(NamedKey::F10) => 130,
        Key::Named(NamedKey::F11) => 131,
        Key::Named(NamedKey::F12) => 132,
        _ => 0, // unidentified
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

    /// The `#[repr(C)]` mirrors must match the sizes the C ABI promises.
    #[test]
    fn abi_layouts_match_the_pinned_header() {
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
}

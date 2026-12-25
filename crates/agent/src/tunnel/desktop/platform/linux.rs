//! Linux screen capture and input injection over X11 (`x11rb` + XTEST).
//!
//! Deliberately pure Rust: xcap/enigo's Linux backends pull in PipeWire and
//! xkbcommon system libraries, which break the agent's static-musl release
//! build. This backend captures the X11 root window with `GetImage` and injects
//! input through the XTEST extension.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{self, ImageFormat, ImageOrder, Window};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

use super::common::{self, Frame, ScrollAccumulator, UnicodePending};

const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FAKE_COORD: i16 = i16::MAX;

pub(crate) struct Input {
    tx: Sender<InputCmd>,
    pending_unicode: UnicodePending,
    scroll_x: ScrollAccumulator,
    scroll_y: ScrollAccumulator,
}

enum InputCmd {
    Key {
        keycode: u8,
        pressed: bool,
    },
    Text(char),
    MoveAbs {
        x: u16,
        y: u16,
    },
    MoveRel {
        dx: i32,
        dy: i32,
    },
    Button {
        button: u8,
        pressed: bool,
    },
    ButtonRel {
        button: u8,
        pressed: bool,
        dx: i32,
        dy: i32,
    },
    Wheel {
        button: u8,
        count: i32,
    },
}

struct CaptureInit {
    first: Frame,
}

pub(crate) fn start() -> Result<(super::Display, Input), String> {
    let (init_tx, init_rx) = mpsc::channel::<Result<CaptureInit, String>>();
    let (frame_tx, frame_rx) = common::frame_channel();
    thread::Builder::new()
        .name("rdp-capture".to_string())
        .spawn(move || capture_thread(init_tx, frame_tx))
        .map_err(|e| format!("failed to start capture thread: {e}"))?;

    let init = match init_rx.recv_timeout(INIT_TIMEOUT) {
        Ok(Ok(init)) => init,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("timed out waiting for initial screen capture".to_string()),
    };

    let (input_tx, input_rx) = mpsc::channel::<InputCmd>();
    thread::Builder::new()
        .name("rdp-input".to_string())
        .spawn(move || input_worker(input_rx))
        .map_err(|e| format!("failed to start input thread: {e}"))?;

    let display = super::Display::new(init.first, frame_rx);
    let input = Input {
        tx: input_tx,
        pending_unicode: UnicodePending::new(),
        scroll_x: ScrollAccumulator::new(),
        scroll_y: ScrollAccumulator::new(),
    };
    Ok((display, input))
}

struct CaptureContext {
    conn: RustConnection,
    root: Window,
    width: u16,
    height: u16,
    bytes_per_pixel: usize,
    stride: usize,
    lsb_first: bool,
}

fn setup_capture() -> Result<(CaptureContext, Frame), String> {
    let (conn, screen_num) =
        RustConnection::connect(None).map_err(|e| format!("failed to connect to X11: {e}"))?;
    let setup = conn.setup();
    let screen = setup
        .roots
        .get(screen_num)
        .ok_or_else(|| "X11 screen index out of range".to_string())?;
    let root = screen.root;
    let width = screen.width_in_pixels;
    let height = screen.height_in_pixels;
    if width == 0 || height == 0 {
        return Err("X11 screen has zero size".to_string());
    }
    let depth = screen.root_depth;
    let format = setup
        .pixmap_formats
        .iter()
        .find(|f| f.depth == depth)
        .ok_or_else(|| format!("no X11 pixmap format for depth {depth}"))?;
    let bytes_per_pixel = usize::from(format.bits_per_pixel) / 8;
    if !(bytes_per_pixel == 3 || bytes_per_pixel == 4) {
        return Err(format!(
            "unsupported X11 bits_per_pixel: {}",
            format.bits_per_pixel
        ));
    }
    let pad = usize::from(format.scanline_pad).max(1);
    let stride_bits =
        (usize::from(width) * usize::from(format.bits_per_pixel) + pad - 1) / pad * pad;
    let stride = stride_bits / 8;
    let lsb_first = setup.image_byte_order == ImageOrder::LSB_FIRST;

    let mut ctx = CaptureContext {
        conn,
        root,
        width,
        height,
        bytes_per_pixel,
        stride,
        lsb_first,
    };
    let first_data = capture_frame(&mut ctx)?;
    let first = Frame::new(u32::from(width), u32::from(height), first_data)?;
    Ok((ctx, first))
}

fn capture_thread(
    init_tx: Sender<Result<CaptureInit, String>>,
    frame_tx: tokio::sync::mpsc::Sender<Frame>,
) {
    let (mut ctx, first) = match setup_capture() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    let _ = init_tx.send(Ok(CaptureInit { first }));

    let mut last: Option<Vec<u8>> = None;
    loop {
        thread::sleep(common::frame_interval());
        let data = match capture_frame(&mut ctx) {
            Ok(data) => data,
            Err(e) => {
                tracing::debug!("Linux screen capture failed: {e}");
                continue;
            }
        };
        if last.as_deref() == Some(data.as_slice()) {
            continue;
        }
        last = Some(data.clone());
        let frame = match Frame::new(u32::from(ctx.width), u32::from(ctx.height), data) {
            Ok(frame) => frame,
            Err(e) => {
                tracing::debug!("Linux capture frame skipped: {e}");
                continue;
            }
        };
        match frame_tx.try_send(frame) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

fn capture_frame(ctx: &mut CaptureContext) -> Result<Vec<u8>, String> {
    let reply = xproto::get_image(
        &ctx.conn,
        ImageFormat::Z_PIXMAP,
        ctx.root,
        0,
        0,
        ctx.width,
        ctx.height,
        !0,
    )
    .map_err(|e| format!("GetImage request failed: {e}"))?
    .reply()
    .map_err(|e| format!("GetImage reply failed: {e}"))?;
    convert_pixels(
        &reply.data,
        usize::from(ctx.width),
        usize::from(ctx.height),
        ctx.bytes_per_pixel,
        ctx.stride,
        ctx.lsb_first,
    )
}

fn convert_pixels(
    data: &[u8],
    width: usize,
    height: usize,
    bpp: usize,
    stride: usize,
    lsb_first: bool,
) -> Result<Vec<u8>, String> {
    let needed = stride
        .checked_mul(height - 1)
        .and_then(|v| v.checked_add(width * bpp))
        .ok_or_else(|| "screen size overflow".to_string())?;
    if data.len() < needed {
        return Err(format!(
            "short GetImage data: got {} bytes, need {needed}",
            data.len()
        ));
    }
    let mut out = vec![0u8; width * height * 4];
    for y in 0..height {
        let src_row = &data[y * stride..y * stride + width * bpp];
        let dst_row = &mut out[y * width * 4..(y + 1) * width * 4];
        for x in 0..width {
            let (r, g, b) = match (bpp, lsb_first) {
                (4, true) => {
                    let p = &src_row[x * 4..x * 4 + 4];
                    (p[2], p[1], p[0])
                }
                (4, false) => {
                    let p = &src_row[x * 4..x * 4 + 4];
                    (p[1], p[2], p[3])
                }
                (3, true) => {
                    let p = &src_row[x * 3..x * 3 + 3];
                    (p[2], p[1], p[0])
                }
                (3, false) => {
                    let p = &src_row[x * 3..x * 3 + 3];
                    (p[0], p[1], p[2])
                }
                _ => return Err(format!("unsupported bytes_per_pixel {bpp}")),
            };
            let d = &mut dst_row[x * 4..x * 4 + 4];
            d[0] = r;
            d[1] = g;
            d[2] = b;
            d[3] = 255;
        }
    }
    Ok(out)
}

impl Input {
    fn send(&self, cmd: InputCmd) {
        if self.tx.send(cmd).is_err() {
            tracing::debug!("Linux input worker stopped; dropping event");
        }
    }
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Pressed { code, extended, .. } => {
                if let Some(keycode) = keycode_from_scancode(code, extended) {
                    self.send(InputCmd::Key {
                        keycode,
                        pressed: true,
                    });
                }
            }
            KeyboardEvent::Released { code, extended, .. } => {
                if let Some(keycode) = keycode_from_scancode(code, extended) {
                    self.send(InputCmd::Key {
                        keycode,
                        pressed: false,
                    });
                }
            }
            KeyboardEvent::UnicodePressed(unit) => {
                if let Some(c) = self.pending_unicode.push(unit) {
                    self.send(InputCmd::Text(c));
                }
            }
            KeyboardEvent::UnicodeReleased(unit) => self.pending_unicode.release(unit),
            KeyboardEvent::Synchronize(_) => {}
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        match event {
            MouseEvent::Move { x, y } => self.send(InputCmd::MoveAbs { x, y }),
            MouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                self.send(InputCmd::MoveAbs { x, y });
                if let Some(button) = x11_button(button) {
                    self.send(InputCmd::Button { button, pressed });
                }
            }
            MouseEvent::RelMove { x, y } => self.send(InputCmd::MoveRel { dx: x, dy: y }),
            MouseEvent::ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                if let Some(button) = x11_button(button) {
                    self.send(InputCmd::ButtonRel {
                        button,
                        pressed,
                        dx: x,
                        dy: y,
                    });
                }
            }
            MouseEvent::VerticalScroll { value } => {
                let notches = self.scroll_y.push(i32::from(value));
                if notches > 0 {
                    // X11 button 4 = wheel up.
                    self.send(InputCmd::Wheel {
                        button: 4,
                        count: notches,
                    });
                } else if notches < 0 {
                    self.send(InputCmd::Wheel {
                        button: 5,
                        count: -notches,
                    });
                }
            }
            MouseEvent::HorizontalScroll { value } => {
                let notches = self.scroll_x.push(i32::from(value));
                if notches > 0 {
                    // Positive RDP horizontal scroll maps to wheel left (X11
                    // button 6), matching the macOS/Windows mapping.
                    self.send(InputCmd::Wheel {
                        button: 6,
                        count: notches,
                    });
                } else if notches < 0 {
                    self.send(InputCmd::Wheel {
                        button: 7,
                        count: -notches,
                    });
                }
            }
            _ => {}
        }
    }
}

fn x11_button(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Right => Some(3),
        MouseButton::Middle => Some(2),
        MouseButton::X1 => Some(8),
        MouseButton::X2 => Some(9),
        _ => None,
    }
}

/// Translate a PS/2 set-1 scancode to an X11 keycode. Standard keys are
/// scancode + 8; extended (E0-prefixed) keys have dedicated evdev keycodes.
fn keycode_from_scancode(code: u8, extended: bool) -> Option<u8> {
    if extended {
        return match code {
            0x1C => Some(104), // keypad enter
            0x1D => Some(105), // right control
            0x35 => Some(106), // keypad divide
            0x38 => Some(108), // right alt
            0x47 => Some(110), // home
            0x48 => Some(111), // up
            0x49 => Some(112), // page up
            0x4B => Some(113), // left
            0x4D => Some(114), // right
            0x4F => Some(115), // end
            0x50 => Some(116), // down
            0x51 => Some(117), // page down
            0x52 => Some(118), // insert
            0x53 => Some(119), // delete
            0x5B => Some(133), // left meta
            0x5C => Some(134), // right meta
            0x5D => Some(135), // menu
            _ => None,
        };
    }
    code.checked_add(8)
}

struct Keymap {
    conn: RustConnection,
    root: Window,
    min_keycode: u8,
    max_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: Vec<u32>,
}

impl Keymap {
    fn connect() -> Result<Self, String> {
        let (conn, screen_num) =
            RustConnection::connect(None).map_err(|e| format!("failed to connect to X11: {e}"))?;
        let setup = conn.setup();
        let root = setup
            .roots
            .get(screen_num)
            .ok_or_else(|| "X11 screen index out of range".to_string())?
            .root;
        let min_keycode = setup.min_keycode;
        let max_keycode = setup.max_keycode;
        let count = u8::from(max_keycode)
            .saturating_sub(u8::from(min_keycode))
            .saturating_add(1);
        let reply = xproto::get_keyboard_mapping(&conn, min_keycode, count)
            .map_err(|e| format!("GetKeyboardMapping request failed: {e}"))?
            .reply()
            .map_err(|e| format!("GetKeyboardMapping reply failed: {e}"))?;
        Ok(Self {
            conn,
            root,
            min_keycode,
            max_keycode,
            keysyms_per_keycode: reply.keysyms_per_keycode,
            keysyms: reply.keysyms,
        })
    }

    fn find_keysym(&self, keysym: u32) -> Option<(u8, bool)> {
        let per = usize::from(self.keysyms_per_keycode);
        if per == 0 {
            return None;
        }
        let count = usize::from(self.max_keycode)
            .saturating_sub(usize::from(self.min_keycode))
            .saturating_add(1);
        for idx in 0..count {
            let base = idx * per;
            if base + per > self.keysyms.len() {
                break;
            }
            for col in 0..per.min(2) {
                if self.keysyms[base + col] == keysym {
                    let keycode = self.min_keycode.saturating_add(idx as u8);
                    return Some((keycode, col == 1));
                }
            }
        }
        None
    }

    fn shift_keycode(&self) -> Option<u8> {
        // Shift_L keysym = 0xFFE1.
        self.find_keysym(0xFFE1).map(|(keycode, _)| keycode)
    }

    fn fake(&self, type_: u8, detail: u8, root_x: i16, root_y: i16) -> Result<(), String> {
        xtest::fake_input(&self.conn, type_, detail, 0, self.root, root_x, root_y, 0)
            .map_err(|e| format!("XTEST FakeInput failed: {e}"))?;
        self.conn
            .flush()
            .map_err(|e| format!("X11 flush failed: {e}"))
    }

    fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
        let type_ = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.fake(type_, keycode, 0, 0)
    }

    fn tap_keycode(&self, keycode: u8) -> Result<(), String> {
        self.key_event(keycode, true)?;
        self.key_event(keycode, false)
    }

    fn type_char(&self, c: char) -> Result<(), String> {
        let keysym = if (c as u32) <= 0xFF {
            c as u32
        } else {
            0x0100_0000 | (c as u32)
        };
        let Some((keycode, needs_shift)) = self.find_keysym(keysym) else {
            tracing::debug!("no X11 keycode for character U+{:04X}", c as u32);
            return Ok(());
        };
        if needs_shift {
            if let Some(shift) = self.shift_keycode() {
                self.key_event(shift, true)?;
                let result = self.tap_keycode(keycode);
                let _ = self.key_event(shift, false);
                result?;
                return Ok(());
            }
        }
        self.tap_keycode(keycode)
    }

    fn move_pointer(&self, x: u16, y: u16) -> Result<(), String> {
        let x = i16::try_from(x).unwrap_or(MAX_FAKE_COORD);
        let y = i16::try_from(y).unwrap_or(MAX_FAKE_COORD);
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x, y)
    }

    fn move_pointer_rel(&self, dx: i32, dy: i32) -> Result<(), String> {
        let dx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let dy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        self.fake(xproto::MOTION_NOTIFY_EVENT, 1, dx, dy)
    }

    fn button(&self, button: u8, pressed: bool) -> Result<(), String> {
        let type_ = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.fake(type_, button, 0, 0)
    }

    fn wheel(&self, button: u8, count: i32) -> Result<(), String> {
        for _ in 0..count.clamp(0, 20) {
            self.button(button, true)?;
            self.button(button, false)?;
        }
        Ok(())
    }
}

fn input_worker(rx: Receiver<InputCmd>) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    // X11 may not be ready yet when the client-mode agent starts at login, or
    // DISPLAY/XAUTHORITY may become usable slightly later. Keep the worker
    // alive and retry instead of discarding all later input events.
    let mut keymap: Option<Keymap> = None;
    let mut last_warn: Option<Instant> = None;

    loop {
        if keymap.is_none() {
            match Keymap::connect() {
                Ok(value) => {
                    tracing::info!("Linux input injection ready");
                    keymap = Some(value);
                }
                Err(e) => {
                    if last_warn.map_or(true, |at| at.elapsed() >= Duration::from_secs(30)) {
                        tracing::warn!(
                            "Linux input injection unavailable; check DISPLAY/XAUTHORITY and the XTEST extension: {e}"
                        );
                        last_warn = Some(Instant::now());
                    }
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(_) | Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        }

        let Ok(cmd) = rx.recv() else { break };
        let keymap = keymap.as_ref().expect("initialized above");
        let result = match cmd {
            InputCmd::Key { keycode, pressed } => keymap.key_event(keycode, pressed),
            InputCmd::Text(c) => keymap.type_char(c),
            InputCmd::MoveAbs { x, y } => keymap.move_pointer(x, y),
            InputCmd::MoveRel { dx, dy } => keymap.move_pointer_rel(dx, dy),
            InputCmd::Button { button, pressed } => keymap.button(button, pressed),
            InputCmd::ButtonRel {
                button,
                pressed,
                dx,
                dy,
            } => keymap
                .move_pointer_rel(dx, dy)
                .and_then(|()| keymap.button(button, pressed)),
            InputCmd::Wheel { button, count } => keymap.wheel(button, count),
        };
        if let Err(e) = result {
            tracing::debug!("Linux input injection failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_lsb_32bpp_bgrx_to_rgba() {
        // 2x1 pixels: BGRX (1,2,3,0) and (4,5,6,7).
        let data = [1, 2, 3, 0, 4, 5, 6, 7];
        let out = convert_pixels(&data, 2, 1, 4, 8, true).unwrap();
        assert_eq!(out, vec![3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn converts_padded_24bpp_rows() {
        // One pixel per row of 3 bytes padded to 4-byte stride.
        let data = [1, 2, 3, 0, 4, 5, 6, 0];
        let out = convert_pixels(&data, 1, 2, 3, 4, true).unwrap();
        assert_eq!(out, vec![3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn maps_scancodes_to_x11_keycodes() {
        assert_eq!(keycode_from_scancode(0x1E, false), Some(38)); // A
        assert_eq!(keycode_from_scancode(0x1D, true), Some(105)); // right ctrl
        assert_eq!(keycode_from_scancode(0x48, true), Some(111)); // up
    }
}

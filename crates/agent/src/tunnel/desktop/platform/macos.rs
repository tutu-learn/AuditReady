//! macOS screen capture (`xcap`) and input injection (`enigo`).

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use enigo::{
    Axis, Button as EnigoButton, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings,
};
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use xcap::Monitor;

use super::common::{self, Frame, ScrollAccumulator, UnicodePending};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

/// macOS gates screen capture behind the Screen Recording privacy permission.
/// Without it xcap may return black frames or fail, which looks like a broken
/// remote desktop session. Check up front and trigger the system prompt once.
fn check_screen_recording_permission() -> Result<(), String> {
    // SAFETY: both functions take no arguments and are safe to call from any
    // thread; they only query/request the current process's TCC permission.
    if unsafe { CGPreflightScreenCaptureAccess() } {
        return Ok(());
    }
    let granted_now = unsafe { CGRequestScreenCaptureAccess() };
    if granted_now {
        return Ok(());
    }
    tracing::warn!(
        "macOS Screen Recording permission is not granted; remote desktop cannot capture the screen"
    );
    Err(
        "Screen Recording permission is required for remote desktop. Grant it to AuditReady in \
         System Settings > Privacy & Security > Screen Recording, then retry the remote session."
            .to_string(),
    )
}

pub(crate) struct Input {
    tx: Sender<InputCmd>,
    geometry: InputGeometry,
    pending_unicode: UnicodePending,
    scroll_x: ScrollAccumulator,
    scroll_y: ScrollAccumulator,
}

enum InputCmd {
    Key { keycode: u16, pressed: bool },
    Text(char),
    MoveAbs { x: i32, y: i32 },
    MoveRel { dx: i32, dy: i32 },
    Button { button: EnigoButton, pressed: bool },
    Scroll { axis: Axis, notches: i32 },
}

pub(crate) fn start() -> Result<(super::Display, Input), String> {
    check_screen_recording_permission()?;

    let mut monitors = Monitor::all().map_err(|e| format!("failed to enumerate monitors: {e}"))?;
    if monitors.is_empty() {
        return Err("no monitor found".to_string());
    }
    let primary_idx = monitors
        .iter()
        .position(|m| m.is_primary().unwrap_or(false))
        .unwrap_or(0);
    let monitor = monitors.swap_remove(primary_idx);

    let origin_x = monitor.x().map_err(|e| format!("monitor x: {e}"))?;
    let origin_y = monitor.y().map_err(|e| format!("monitor y: {e}"))?;
    let logical_width = monitor.width().map_err(|e| format!("monitor width: {e}"))?;
    let logical_height = monitor
        .height()
        .map_err(|e| format!("monitor height: {e}"))?;
    if logical_width == 0 || logical_height == 0 {
        return Err("monitor has zero size".to_string());
    }

    let image = monitor
        .capture_image()
        .map_err(|e| format!("initial screen capture failed: {e}"))?;
    let (pixel_width, pixel_height) = image.dimensions();
    let first = Frame::new(pixel_width, pixel_height, image.into_raw())?;

    let (frame_tx, frame_rx) = common::frame_channel();
    thread::Builder::new()
        .name("rdp-capture".to_string())
        .spawn(move || {
            let mut last: Option<Vec<u8>> = None;
            loop {
                thread::sleep(common::frame_interval());
                let image = match monitor.capture_image() {
                    Ok(image) => image,
                    Err(e) => {
                        tracing::debug!("macOS screen capture failed: {e}");
                        continue;
                    }
                };
                let (width, height) = image.dimensions();
                let data = image.into_raw();
                if last.as_deref() == Some(data.as_slice()) {
                    continue;
                }
                last = Some(data.clone());
                let frame = match Frame::new(width, height, data) {
                    Ok(frame) => frame,
                    Err(e) => {
                        tracing::debug!("macOS capture frame skipped: {e}");
                        continue;
                    }
                };
                match frame_tx.try_send(frame) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        })
        .map_err(|e| format!("failed to start capture thread: {e}"))?;

    let (input_tx, input_rx) = mpsc::channel::<InputCmd>();
    thread::Builder::new()
        .name("rdp-input".to_string())
        .spawn(move || input_worker(input_rx))
        .map_err(|e| format!("failed to start input thread: {e}"))?;

    let display = super::Display::new(first, frame_rx);
    let scale_x = f64::from(pixel_width) / f64::from(logical_width);
    let scale_y = f64::from(pixel_height) / f64::from(logical_height);
    let input = Input {
        tx: input_tx,
        geometry: InputGeometry {
            origin_x,
            origin_y,
            logical_width: i32::try_from(logical_width).unwrap_or(i32::MAX),
            logical_height: i32::try_from(logical_height).unwrap_or(i32::MAX),
            scale_x,
            scale_y,
        },
        pending_unicode: UnicodePending::new(),
        scroll_x: ScrollAccumulator::new(),
        scroll_y: ScrollAccumulator::new(),
    };
    Ok((display, input))
}

struct InputGeometry {
    origin_x: i32,
    origin_y: i32,
    logical_width: i32,
    logical_height: i32,
    scale_x: f64,
    scale_y: f64,
}

impl InputGeometry {
    fn to_logical(&self, x: u16, y: u16) -> (i32, i32) {
        let lx = self.origin_x + (f64::from(x) / self.scale_x.max(f64::EPSILON)).round() as i32;
        let ly = self.origin_y + (f64::from(y) / self.scale_y.max(f64::EPSILON)).round() as i32;
        let max_x = self.origin_x + self.logical_width.saturating_sub(1).max(0);
        let max_y = self.origin_y + self.logical_height.saturating_sub(1).max(0);
        (
            lx.clamp(self.origin_x, max_x),
            ly.clamp(self.origin_y, max_y),
        )
    }
}

impl Input {
    fn send(&self, cmd: InputCmd) {
        if self.tx.send(cmd).is_err() {
            tracing::debug!("macOS input worker stopped; dropping event");
        }
    }

    fn send_move(&self, x: u16, y: u16) {
        let (x, y) = self.geometry.to_logical(x, y);
        self.send(InputCmd::MoveAbs { x, y });
    }
}

#[cfg(test)]
static INPUT_EVENTS_RECEIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number of RDP keyboard/mouse callbacks delivered to the platform input
/// handler during this test process. Used by the end-to-end desktop test to
/// prove browser input reaches the agent's input layer without requiring the
/// OS-level Accessibility permission to already be granted.
#[cfg(test)]
pub(crate) fn input_events_received() -> u64 {
    INPUT_EVENTS_RECEIVED.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
fn record_input_event() {
    INPUT_EVENTS_RECEIVED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        #[cfg(test)]
        record_input_event();
        match event {
            KeyboardEvent::Pressed { code, extended, .. } => {
                if let Some(keycode) = scancode_to_keycode(code, extended) {
                    self.send(InputCmd::Key {
                        keycode,
                        pressed: true,
                    });
                }
            }
            KeyboardEvent::Released { code, extended, .. } => {
                if let Some(keycode) = scancode_to_keycode(code, extended) {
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
        #[cfg(test)]
        record_input_event();
        match event {
            MouseEvent::Move { x, y } => self.send_move(x, y),
            MouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                self.send_move(x, y);
                if let Some(button) = enigo_button(button) {
                    self.send(InputCmd::Button { button, pressed });
                }
            }
            MouseEvent::ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                self.send(InputCmd::MoveRel { dx: x, dy: y });
                if let Some(button) = enigo_button(button) {
                    self.send(InputCmd::Button { button, pressed });
                }
            }
            MouseEvent::RelMove { x, y } => {
                self.send(InputCmd::MoveRel { dx: x, dy: y });
            }
            MouseEvent::VerticalScroll { value } => {
                let notches = self.scroll_y.push(i32::from(value));
                if notches != 0 {
                    self.send(InputCmd::Scroll {
                        axis: Axis::Vertical,
                        notches: -notches,
                    });
                }
            }
            MouseEvent::HorizontalScroll { value } => {
                let notches = self.scroll_x.push(i32::from(value));
                if notches != 0 {
                    self.send(InputCmd::Scroll {
                        axis: Axis::Horizontal,
                        notches: -notches,
                    });
                }
            }
            _ => {}
        }
    }
}

fn input_worker(rx: Receiver<InputCmd>) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    // Input injection needs the Accessibility permission. Ask for it once and
    // keep retrying in the background: the user can grant it in System
    // Settings while the session is already showing the screen, and input
    // starts working as soon as macOS starts trusting this process.
    let mut enigo: Option<Enigo> = None;
    let mut prompt = true;
    let mut last_warn: Option<Instant> = None;

    loop {
        if enigo.is_none() {
            let settings = Settings {
                open_prompt_to_get_permissions: prompt,
                ..Settings::default()
            };
            prompt = false;
            match Enigo::new(&settings) {
                Ok(value) => {
                    tracing::info!("macOS input injection ready");
                    enigo = Some(value);
                }
                Err(e) => {
                    if last_warn.map_or(true, |at| at.elapsed() >= Duration::from_secs(30)) {
                        tracing::warn!(
                            "macOS input injection unavailable; grant Accessibility permission to AuditReady in System Settings > Privacy & Security > Accessibility: {e}"
                        );
                        last_warn = Some(Instant::now());
                    }
                    // Drop input while unavailable instead of replaying stale
                    // mouse moves later; wake up periodically to retry.
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(_) | Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        }

        let Ok(cmd) = rx.recv() else { break };
        let enigo = enigo.as_mut().expect("initialized above");
        let result = match cmd {
            InputCmd::Key { keycode, pressed } => enigo.raw(
                keycode,
                if pressed {
                    Direction::Press
                } else {
                    Direction::Release
                },
            ),
            InputCmd::Text(c) => enigo.key(Key::Unicode(c), Direction::Click),
            InputCmd::MoveAbs { x, y } => enigo.move_mouse(x, y, Coordinate::Abs),
            InputCmd::MoveRel { dx, dy } => enigo.move_mouse(dx, dy, Coordinate::Rel),
            InputCmd::Button { button, pressed } => enigo.button(
                button,
                if pressed {
                    Direction::Press
                } else {
                    Direction::Release
                },
            ),
            InputCmd::Scroll { axis, notches } => enigo.scroll(notches, axis),
        };
        if let Err(e) = result {
            tracing::debug!("macOS input injection failed: {e}");
        }
    }
}

fn enigo_button(button: MouseButton) -> Option<EnigoButton> {
    match button {
        MouseButton::Left => Some(EnigoButton::Left),
        MouseButton::Right => Some(EnigoButton::Right),
        MouseButton::Middle => Some(EnigoButton::Middle),
        MouseButton::X1 => Some(EnigoButton::Back),
        MouseButton::X2 => Some(EnigoButton::Forward),
        _ => None,
    }
}

/// Translate a PS/2 set-1 scancode to a macOS virtual keycode (US layout).
fn scancode_to_keycode(code: u8, extended: bool) -> Option<u16> {
    if extended {
        return match code {
            0x1C => Some(76),  // keypad enter
            0x1D => Some(62),  // right control
            0x35 => Some(75),  // keypad divide
            0x38 => Some(61),  // right option
            0x47 => Some(115), // home
            0x48 => Some(126), // up
            0x49 => Some(116), // page up
            0x4B => Some(123), // left
            0x4D => Some(124), // right
            0x4F => Some(119), // end
            0x50 => Some(125), // down
            0x51 => Some(121), // page down
            0x52 => Some(114), // insert/help
            0x53 => Some(117), // forward delete
            0x5B => Some(55),  // left command
            0x5C => Some(54),  // right command
            _ => None,
        };
    }

    let keycode = match code {
        0x01 => 53,  // escape
        0x02 => 18,  // 1
        0x03 => 19,  // 2
        0x04 => 20,  // 3
        0x05 => 21,  // 4
        0x06 => 23,  // 5
        0x07 => 22,  // 6
        0x08 => 26,  // 7
        0x09 => 28,  // 8
        0x0A => 25,  // 9
        0x0B => 29,  // 0
        0x0C => 27,  // -
        0x0D => 24,  // =
        0x0E => 51,  // backspace
        0x0F => 48,  // tab
        0x10 => 12,  // Q
        0x11 => 13,  // W
        0x12 => 14,  // E
        0x13 => 15,  // R
        0x14 => 17,  // T
        0x15 => 16,  // Y
        0x16 => 32,  // U
        0x17 => 34,  // I
        0x18 => 31,  // O
        0x19 => 35,  // P
        0x1A => 33,  // [
        0x1B => 30,  // ]
        0x1C => 36,  // return
        0x1D => 59,  // left control
        0x1E => 0,   // A
        0x1F => 1,   // S
        0x20 => 2,   // D
        0x21 => 3,   // F
        0x22 => 5,   // G
        0x23 => 4,   // H
        0x24 => 38,  // J
        0x25 => 40,  // K
        0x26 => 37,  // L
        0x27 => 41,  // ;
        0x28 => 39,  // '
        0x29 => 50,  // `
        0x2A => 56,  // left shift
        0x2B => 42,  // backslash
        0x2C => 6,   // Z
        0x2D => 7,   // X
        0x2E => 8,   // C
        0x2F => 9,   // V
        0x30 => 11,  // B
        0x31 => 45,  // N
        0x32 => 46,  // M
        0x33 => 43,  // ,
        0x34 => 47,  // .
        0x35 => 44,  // /
        0x36 => 60,  // right shift
        0x37 => 67,  // keypad multiply
        0x38 => 58,  // left option
        0x39 => 49,  // space
        0x3A => 57,  // caps lock
        0x3B => 122, // F1
        0x3C => 120, // F2
        0x3D => 99,  // F3
        0x3E => 118, // F4
        0x3F => 96,  // F5
        0x40 => 97,  // F6
        0x41 => 98,  // F7
        0x42 => 100, // F8
        0x43 => 101, // F9
        0x44 => 109, // F10
        0x45 => 71,  // num lock / clear
        0x47 => 89,  // keypad 7
        0x48 => 91,  // keypad 8
        0x49 => 92,  // keypad 9
        0x4A => 78,  // keypad -
        0x4B => 86,  // keypad 4
        0x4C => 87,  // keypad 5
        0x4D => 88,  // keypad 6
        0x4E => 69,  // keypad +
        0x4F => 83,  // keypad 1
        0x50 => 84,  // keypad 2
        0x51 => 85,  // keypad 3
        0x52 => 82,  // keypad 0
        0x53 => 65,  // keypad .
        0x57 => 103, // F11
        0x58 => 111, // F12
        _ => return None,
    };
    Some(keycode)
}

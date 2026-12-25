//! Windows screen capture (`xcap`) and input injection (`enigo`).

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use enigo::{
    Axis, Button as EnigoButton, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings,
};
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use xcap::Monitor;

use super::common::{self, Frame, ScrollAccumulator, UnicodePending};

const INIT_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct Input {
    tx: Sender<InputCmd>,
    geometry: InputGeometry,
    pending_unicode: UnicodePending,
    scroll_x: ScrollAccumulator,
    scroll_y: ScrollAccumulator,
}

enum InputCmd {
    Key { scan: u16, pressed: bool },
    Text(char),
    MoveAbs { x: i32, y: i32 },
    MoveRel { dx: i32, dy: i32 },
    Button { button: EnigoButton, pressed: bool },
    Scroll { axis: Axis, notches: i32 },
}

struct CaptureInit {
    first: Frame,
    geometry: InputGeometry,
}

pub(crate) fn start() -> Result<(super::Display, Input), String> {
    let _ = enigo::set_dpi_awareness();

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
        geometry: init.geometry,
        pending_unicode: UnicodePending::new(),
        scroll_x: ScrollAccumulator::new(),
        scroll_y: ScrollAccumulator::new(),
    };
    Ok((display, input))
}

fn capture_thread(
    init_tx: Sender<Result<CaptureInit, String>>,
    frame_tx: tokio::sync::mpsc::Sender<Frame>,
) {
    let setup = (|| -> Result<(Monitor, CaptureInit), String> {
        let monitors = Monitor::all().map_err(|e| format!("failed to enumerate monitors: {e}"))?;
        if monitors.is_empty() {
            return Err("no monitor found".to_string());
        }
        let primary_idx = monitors
            .iter()
            .position(|m| m.is_primary().unwrap_or(false))
            .unwrap_or(0);
        let monitor = monitors
            .into_iter()
            .nth(primary_idx)
            .expect("index in range");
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
        let geometry = InputGeometry {
            origin_x,
            origin_y,
            logical_width: i32::try_from(logical_width).unwrap_or(i32::MAX),
            logical_height: i32::try_from(logical_height).unwrap_or(i32::MAX),
            scale_x: f64::from(pixel_width) / f64::from(logical_width),
            scale_y: f64::from(pixel_height) / f64::from(logical_height),
        };
        Ok((monitor, CaptureInit { first, geometry }))
    })();

    let (monitor, init) = match setup {
        Ok(pair) => pair,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    let _ = init_tx.send(Ok(init));

    let mut last: Option<Vec<u8>> = None;
    loop {
        thread::sleep(common::frame_interval());
        let image = match monitor.capture_image() {
            Ok(image) => image,
            Err(e) => {
                tracing::debug!("Windows screen capture failed: {e}");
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
                tracing::debug!("Windows capture frame skipped: {e}");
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
            tracing::debug!("Windows input worker stopped; dropping event");
        }
    }

    fn send_move(&self, x: u16, y: u16) {
        let (x, y) = self.geometry.to_logical(x, y);
        self.send(InputCmd::MoveAbs { x, y });
    }
}

impl RdpServerInputHandler for Input {
    fn keyboard(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Pressed { code, extended, .. } => {
                let scan = u16::from(code) | if extended { enigo::EXT } else { 0 };
                self.send(InputCmd::Key {
                    scan,
                    pressed: true,
                });
            }
            KeyboardEvent::Released { code, extended, .. } => {
                let scan = u16::from(code) | if extended { enigo::EXT } else { 0 };
                self.send(InputCmd::Key {
                    scan,
                    pressed: false,
                });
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
    use std::time::Instant;

    // Enigo can fail transiently (for example while the desktop is locked or
    // still switching sessions). Keep the worker alive and retry instead of
    // discarding all later input events.
    let mut enigo: Option<Enigo> = None;
    let mut last_warn: Option<Instant> = None;

    loop {
        if enigo.is_none() {
            let settings = Settings {
                open_prompt_to_get_permissions: false,
                ..Settings::default()
            };
            match Enigo::new(&settings) {
                Ok(value) => {
                    tracing::info!("Windows input injection ready");
                    enigo = Some(value);
                }
                Err(e) => {
                    if last_warn.map_or(true, |at| at.elapsed() >= Duration::from_secs(30)) {
                        tracing::warn!("Windows input injection unavailable: {e}");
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
        let enigo = enigo.as_mut().expect("initialized above");
        let result = match cmd {
            InputCmd::Key { scan, pressed } => enigo.raw(
                scan,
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
            tracing::debug!("Windows input injection failed: {e}");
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

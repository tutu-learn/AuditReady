//! Display/update plumbing shared by the platform capture backends.
//!
//! Each platform only has to produce [`Frame`]s of RGBA pixels on a blocking
//! worker thread. This module turns those frames into IronRDP `RdpServerDisplay`
//! updates and converts RDP scroll deltas into wheel notches.

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayContext, DisplayUpdate, PixelFormat, RdpServerDisplay,
    RdpServerDisplayUpdates, ServerResult,
};
use tokio::sync::mpsc;

/// Capture rate. Screenshots are expensive to encode; 8 fps is responsive
/// enough for support work without saturating the tunnel.
pub(crate) const CAPTURE_FPS: u64 = 8;

/// A captured desktop image in RGBA (R, G, B, A) byte order.
pub(crate) struct Frame {
    pub width: NonZeroU16,
    pub height: NonZeroU16,
    pub data: Vec<u8>,
}

impl Frame {
    /// Build a frame from pixel bytes, validating dimensions and buffer size.
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Result<Self, String> {
        let width = u16::try_from(width)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| format!("invalid desktop width {width}"))?;
        let height = u16::try_from(height)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| format!("invalid desktop height {height}"))?;
        let expected = usize::from(width.get()) * usize::from(height.get()) * 4;
        if data.len() != expected {
            return Err(format!(
                "unexpected frame size: got {} bytes, expected {expected}",
                data.len()
            ));
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    fn into_update(self) -> DisplayUpdate {
        let stride = NonZeroUsize::new(usize::from(self.width.get()) * 4).expect("nonzero");
        DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            format: PixelFormat::RgbA32,
            data: Bytes::from(self.data),
            stride,
        })
    }
}

pub(crate) fn frame_interval() -> Duration {
    Duration::from_millis(1000 / CAPTURE_FPS)
}

/// Create the bounded frame channel used between the capture thread and the
/// RDP server display handler. Old frames are dropped when the tunnel lags.
pub(crate) fn frame_channel() -> (mpsc::Sender<Frame>, mpsc::Receiver<Frame>) {
    mpsc::channel::<Frame>(2)
}

/// `RdpServerDisplay` backed by a capture worker thread and its initial frame.
pub(crate) struct CaptureDisplay {
    size: DesktopSize,
    first: Option<Frame>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Frame>>>,
}

impl CaptureDisplay {
    pub fn new(first: Frame, rx: mpsc::Receiver<Frame>) -> Self {
        Self {
            size: DesktopSize {
                width: first.width.get(),
                height: first.height.get(),
            },
            first: Some(first),
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
        }
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for CaptureDisplay {
    async fn size(&mut self) -> DesktopSize {
        self.size
    }

    async fn updates(
        &mut self,
        _ctx: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(CaptureUpdates {
            first: self.first.take(),
            rx: self.rx.clone(),
        }))
    }
}

struct CaptureUpdates {
    first: Option<Frame>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Frame>>>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for CaptureUpdates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        if let Some(frame) = self.first.take() {
            return Ok(Some(frame.into_update()));
        }
        let mut rx = self.rx.lock().await;
        match rx.recv().await {
            Some(frame) => Ok(Some(frame.into_update())),
            None => Ok(None),
        }
    }
}

/// Convert RDP pixel scroll deltas into wheel notches.
///
/// IronRDP's browser client converts wheel events to pixel deltas (about
/// 50 px per line, 100 px per wheel click on most systems) and a
/// positive vertical value means scrolling up while a negative horizontal
/// value means scrolling right, matching the protocol. Consumers call
/// [`ScrollAccumulator::push`] with the RDP value and use the returned
/// notches with their platform's scroll API.
pub(crate) const SCROLL_PIXELS_PER_NOTCH: i32 = 120;

pub(crate) struct ScrollAccumulator {
    remainder: i32,
}

impl ScrollAccumulator {
    pub fn new() -> Self {
        Self { remainder: 0 }
    }

    pub fn push(&mut self, delta: i32) -> i32 {
        self.remainder += delta;
        let notches = self.remainder / SCROLL_PIXELS_PER_NOTCH;
        self.remainder %= SCROLL_PIXELS_PER_NOTCH;
        notches
    }
}

/// Combine UTF-16 code units from RDP Unicode keyboard events into `char`s.
pub(crate) struct UnicodePending {
    high: Option<u16>,
}

impl UnicodePending {
    pub fn new() -> Self {
        Self { high: None }
    }

    pub fn push(&mut self, unit: u16) -> Option<char> {
        if let Some(high) = self.high.take() {
            let combined = (u32::from(high) << 10) | (u32::from(unit) & 0x03FF);
            let combined = combined + 0x1_0000 - (0xD800 << 10);
            if let Some(c) = char::from_u32(combined) {
                return Some(c);
            }
        }
        if (0xD800..=0xDBFF).contains(&unit) {
            self.high = Some(unit);
            return None;
        }
        char::from_u32(u32::from(unit))
    }

    pub fn release(&mut self, unit: u16) {
        if self.high == Some(unit) {
            self.high = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bmp_and_surrogate_pairs() {
        let mut pending = UnicodePending::new();
        assert_eq!(pending.push(b'A' as u16), Some('A'));
        assert_eq!(pending.push(0xD83D), None);
        assert_eq!(pending.push(0xDE00), Some('\u{1F600}'));
    }

    #[test]
    fn accumulates_scroll_notches() {
        let mut scroll = ScrollAccumulator::new();
        assert_eq!(scroll.push(60), 0);
        assert_eq!(scroll.push(60), 1);
        assert_eq!(scroll.push(-120), -1);
    }
}

//! Audit Ready brand assets: the red shield mark with the white GPL360 clover,
//! plus the full mark + wordmark lockup shown in the dashboard header.
//!
//! PNGs in `crates/agent/assets/` are rendered from the GPL360 "Audit Ready"
//! logo sheet (`auditready-mark.svg` is the source mark).

use image::ImageFormat;

const TRAY_PNG: &[u8] = include_bytes!("../../../assets/auditready-tray-32.png");
const MARK_PNG: &[u8] = include_bytes!("../../../assets/auditready-mark.png");
const LOGO_LIGHT_PNG: &[u8] = include_bytes!("../../../assets/auditready-logo-light.png");
const LOGO_DARK_PNG: &[u8] = include_bytes!("../../../assets/auditready-logo-dark.png");

fn decode_png(bytes: &[u8]) -> image::RgbaImage {
    image::load_from_memory_with_format(bytes, ImageFormat::Png)
        .expect("embedded brand PNG is valid")
        .to_rgba8()
}

pub fn tray_icon_image() -> tray_icon::Icon {
    let img = decode_png(TRAY_PNG);
    let (w, h) = img.dimensions();
    tray_icon::Icon::from_rgba(img.into_raw(), w, h).expect("valid tray icon buffer")
}

/// Brand mark used as the dashboard window icon (taskbar / titlebar).
pub fn window_icon() -> Option<iced::window::Icon> {
    let img = decode_png(MARK_PNG);
    let (w, h) = img.dimensions();
    iced::window::icon::from_rgba(img.into_raw(), w, h).ok()
}

/// Full Audit Ready lockup (mark + wordmark) for the dashboard header.
pub fn logo_light() -> iced::widget::image::Handle {
    iced::widget::image::Handle::from_bytes(LOGO_LIGHT_PNG)
}

/// White-wordmark lockup for the dark dashboard theme.
pub fn logo_dark() -> iced::widget::image::Handle {
    iced::widget::image::Handle::from_bytes(LOGO_DARK_PNG)
}

//! Sebrus portal theme (light palette, shared with the Sebrus Time Keeper
//! front end: neutral slate brand, white surfaces, 8px radii, system sans).

use std::sync::atomic::{AtomicBool, Ordering};

use iced::widget::{button, container};
use iced::{theme::Palette, Background, Border, Color, Font, Shadow, Theme, Vector};

static DARK: AtomicBool = AtomicBool::new(false);

fn pick(light: u32, dark: u32) -> Color {
    let v = if DARK.load(Ordering::Relaxed) {
        dark
    } else {
        light
    };
    Color::from_rgb8((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

/// Re-reads the OS light/dark preference (override with
/// `AUDITREADY_THEME=dark|light`). Cheap enough to call when a window opens.
pub fn refresh() {
    let dark = match std::env::var("AUDITREADY_THEME").ok().as_deref() {
        Some("dark") => true,
        Some("light") => false,
        _ => system_prefers_dark(),
    };
    DARK.store(dark, Ordering::Relaxed);
}

/// Whether the dashboard is currently rendering with the dark palette.
pub fn is_dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

#[cfg(target_os = "macos")]
fn system_prefers_dark() -> bool {
    std::process::Command::new("defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .eq_ignore_ascii_case("dark")
        })
        .unwrap_or(false)
}

#[cfg(windows)]
fn system_prefers_dark() -> bool {
    use crate::cmd::CommandExtNoWindow;
    std::process::Command::new("reg")
        .args([
            "query",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "/v",
            "AppsUseLightTheme",
        ])
        // The tray UI is a windowless process; without this the registry query
        // flashes a console over the desktop while the app starts.
        .no_window()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("0x0"))
        .unwrap_or(false)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn system_prefers_dark() -> bool {
    false
}

#[allow(non_snake_case)]
pub fn BG() -> Color {
    pick(0xf4f5f6, 0x141619)
}
#[allow(non_snake_case)]
pub fn PANEL() -> Color {
    pick(0xffffff, 0x1c1f23)
}
#[allow(non_snake_case)]
pub fn SURFACE_2() -> Color {
    pick(0xf7f8f9, 0x23272c)
}
#[allow(non_snake_case)]
pub fn BORDER() -> Color {
    pick(0xdcdfe3, 0x30353b)
}
#[allow(non_snake_case)]
pub fn BORDER_STRONG() -> Color {
    pick(0xbcc1c7, 0x454b53)
}
#[allow(non_snake_case)]
pub fn TEXT() -> Color {
    pick(0x1c1f23, 0xe8eaed)
}
#[allow(non_snake_case)]
pub fn DIM() -> Color {
    pick(0x6b7178, 0x8e949b)
}
/// Brand slate (kept under the old name so call sites read as "accent").
#[allow(non_snake_case)]
pub fn CYAN() -> Color {
    pick(0x3f4650, 0xc9ced4)
}
#[allow(non_snake_case)]
pub fn BRAND_HOVER() -> Color {
    pick(0x2b3038, 0xe1e4e8)
}
/// Text on a filled brand button.
#[allow(non_snake_case)]
pub fn BRAND_INK() -> Color {
    pick(0xffffff, 0x15181b)
}
#[allow(non_snake_case)]
pub fn GREEN() -> Color {
    pick(0x1b7548, 0x5cc995)
}
#[allow(non_snake_case)]
pub fn RED() -> Color {
    pick(0xb42318, 0xf2776d)
}
#[allow(non_snake_case)]
pub fn AMBER() -> Color {
    pick(0x855000, 0xe8b660)
}
/// System UI font (the web theme uses Segoe UI / system-ui, not monospace).
pub const MONO: Font = Font::DEFAULT;

pub fn sebrus_theme() -> Theme {
    Theme::custom(
        "Sebrus".to_string(),
        Palette {
            background: BG(),
            text: TEXT(),
            primary: CYAN(),
            success: GREEN(),
            warning: AMBER(),
            danger: RED(),
        },
    )
}

pub fn root_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG())),
        text_color: Some(TEXT()),
        ..container::Style::default()
    }
}

pub fn tile_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(PANEL())),
        border: Border {
            color: BORDER(),
            width: 1.0,
            radius: 8.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba8(
                0x10,
                0x18,
                0x28,
                if DARK.load(Ordering::Relaxed) {
                    0.0
                } else {
                    0.06
                },
            ),
            offset: Vector::new(0.0, 1.0),
            blur_radius: 2.0,
        },
        ..container::Style::default()
    }
}

pub fn chip_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Background::Color(Color { a: 0.10, ..color })),
        border: Border {
            color,
            width: 1.0,
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}

/// Secondary ("alt") button: white surface, strong border.
pub fn button_style(_theme: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        background: Some(Background::Color(PANEL())),
        border: Border {
            color: BORDER_STRONG(),
            width: 1.0,
            radius: 6.0.into(),
        },
        text_color: TEXT(),
        ..button::Style::default()
    };
    match status {
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(Background::Color(SURFACE_2())),
            border: Border {
                color: DIM(),
                ..base.border
            },
            ..base
        },
        _ => base,
    }
}

/// Primary button: filled brand slate with white text.
pub fn primary_button_style(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => BRAND_HOVER(),
        _ => CYAN(),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            color: bg,
            width: 1.0,
            radius: 6.0.into(),
        },
        text_color: BRAND_INK(),
        ..button::Style::default()
    }
}

/// Markdown styling for the policy viewer (links/code follow the palette).
pub fn markdown_style() -> iced::widget::markdown::Style {
    iced::widget::markdown::Style::from_palette(sebrus_theme().palette())
}

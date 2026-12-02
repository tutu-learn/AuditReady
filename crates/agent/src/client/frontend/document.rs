//! Policy document support for action popups: download a PDF or Markdown
//! file referenced by `payload.document_url`, and render it in-app so the user
//! can read it before accepting.
//!
//! Loading is split in two so nothing non-`Send` crosses threads:
//! [`fetch`] runs on a blocking thread and returns raw bytes/PNG pages
//! ([`Loaded`]); [`Document::from_loaded`] then builds the iced handles on the
//! UI thread.

use std::io::Read;

use iced::widget::{column, container, image, markdown, scrollable, text};
use iced::{Element, Length};

use super::theme;
use crate::client::actions::build_http_url;

/// Refuse documents larger than this (bytes).
const MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Render at most this many PDF pages.
const MAX_PAGES: usize = 80;
/// PDF render scale (1.0 = 72 dpi); 1.6 stays crisp at window width.
const PDF_SCALE: f32 = 1.6;

/// Result of the blocking download/render step. All `Send`.
#[derive(Debug, Clone)]
pub enum Loaded {
    Markdown(String),
    /// One PNG per page.
    Pdf(Vec<Vec<u8>>),
}

/// A document ready to display.
pub enum Document {
    Markdown(markdown::Content),
    Pdf(Vec<image::Handle>),
}

impl Document {
    pub fn from_loaded(loaded: Loaded) -> Self {
        match loaded {
            Loaded::Markdown(text) => Document::Markdown(markdown::Content::parse(&text)),
            Loaded::Pdf(pages) => {
                Document::Pdf(pages.into_iter().map(image::Handle::from_bytes).collect())
            }
        }
    }

    /// Short documents never produce a scroll event, so they count as read
    /// straight away.
    pub fn fits_without_scrolling(&self) -> bool {
        match self {
            Document::Markdown(c) => c.items().len() <= 6,
            Document::Pdf(_) => false,
        }
    }

    /// The scrollable document body. `on_scroll` receives the vertical
    /// relative offset (0.0 top .. 1.0 bottom).
    pub fn view<'a, M: Clone + 'a>(
        &'a self,
        on_scroll: impl Fn(f32) -> M + 'a,
        on_link: impl Fn(String) -> M + 'a,
    ) -> Element<'a, M> {
        let body: Element<'a, M> = match self {
            Document::Markdown(content) => container(
                markdown::view(
                    content.items(),
                    markdown::Settings::with_text_size(14, theme::markdown_style()),
                )
                .map(on_link),
            )
            .padding(16)
            .width(Length::Fill)
            .into(),
            Document::Pdf(pages) => {
                let mut col = column![].spacing(10).padding(10).width(Length::Fill);
                for page in pages {
                    col = col.push(
                        container(image(page.clone()).width(Length::Fill))
                            .style(theme::tile_style)
                            .padding(1),
                    );
                }
                col.into()
            }
        };
        scrollable(body)
            .on_scroll(move |v| on_scroll(v.relative_offset().y))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

pub fn loading_view<'a, M: 'a>(msg: &'a str, color: iced::Color) -> Element<'a, M> {
    container(text(msg).size(13).color(color))
        .center(Length::Fill)
        .into()
}

/// Download `url` (absolute, or relative to the server domain) and prepare it
/// for display. Blocking.
pub fn fetch(domain: &str, token: &str, url: &str) -> Result<Loaded, String> {
    let resolved = if url.starts_with("http://") || url.starts_with("https://") {
        url.to_string()
    } else {
        build_http_url(domain, url)
    };

    let mut req = ureq::get(&resolved);
    // Only send the bearer token to our own server, never to third parties.
    if resolved.starts_with(build_http_url(domain, "").trim_end_matches('/')) {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    let resp = req.call().map_err(|e| format!("download failed: {e}"))?;
    let content_type = resp.content_type().to_ascii_lowercase();

    let mut bytes = Vec::new();
    resp.into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("download failed: {e}"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("document is too large to display".into());
    }

    let path = resolved
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_pdf =
        bytes.starts_with(b"%PDF") || content_type.contains("pdf") || path.ends_with(".pdf");

    if is_pdf {
        render_pdf(bytes).map(Loaded::Pdf)
    } else {
        String::from_utf8(bytes)
            .map(Loaded::Markdown)
            .map_err(|_| "unsupported document type (expected PDF or Markdown)".to_string())
    }
}

fn render_pdf(bytes: Vec<u8>) -> Result<Vec<Vec<u8>>, String> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_syntax::Pdf;
    use hayro::vello_cpu::color::palette::css::WHITE;
    use hayro::{render, PixmapSettings, RenderCache, RenderSettings};

    let pdf = Pdf::new(bytes).map_err(|e| format!("could not open PDF: {e:?}"))?;
    let interpreter = InterpreterSettings::default();
    let render_settings = RenderSettings::default();
    let pixmap_settings = PixmapSettings {
        x_scale: PDF_SCALE,
        y_scale: PDF_SCALE,
        bg_color: WHITE,
    };
    let cache = RenderCache::new();

    let mut pages = Vec::new();
    for page in pdf.pages().iter().take(MAX_PAGES) {
        let pixmap = render(
            page,
            &cache,
            &interpreter,
            &render_settings,
            &pixmap_settings,
        );
        pages.push(
            pixmap
                .into_png()
                .map_err(|e| format!("PNG encode failed: {e}"))?,
        );
    }
    if pages.is_empty() {
        return Err("PDF has no pages".into());
    }
    Ok(pages)
}

//! Connectors' attribution (`lines_feed::extension::Attribution`): the logos and notices a
//! data source or broker added to this build requires Lines to show (a vendor's terms).
//!
//! - **The strip**: a row at the bottom of every window (main windows under their footer,
//!   popped-out pane windows under their pane, Settings and Download days under their bottom
//!   bar) with each required logo, in the theme's
//!   variant, and a Notices link. It shows only while it is owed: a running feed holds that
//!   source's data (live, a Test, or a replay of a recording made from it), or that broker's
//!   venue reports it connected. Otherwise nothing is drawn and no room is kept (no clutter).
//! - **Settings › Connections**: the same logos on that connector's card, always.
//! - **Settings › About › Notices**: each connector's logos and notices, then Lines' own. The
//!   strip's link and the palette ("Settings: Notices…") open it.
//!
//! Images are decoded once at startup (full size, premultiplied). Each is drawn at its own
//! aspect ratio, sized by height: resampled once from the full-size art to the exact device
//! pixels it takes ([`device_box`]) and kept per size, so the GPU draws it 1:1 (never stretched,
//! never scaled twice). Never in a pane's paint. A logo that can't be decoded shows as its
//! words, never as nothing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use gpui::{
    AnyElement, InteractiveElement, IntoElement, MouseButton, ParentElement, RenderImage, Styled,
    div,
};
use lines_feed::extension::{Attribution, Logo, SourceExtension};
use lines_trading::extension::BrokerExtension;

use crate::theme::Theme;

/// The strip's height at 100 % (`crate::zoom`): a logo row with 4 px above and below.
pub const STRIP_H_100: f32 = 30.0;
/// A logo's height in the strip, at 100 % (a word-mark's small text stays legible at 1.0).
pub const STRIP_LOGO_H: f32 = 22.0;
/// A logo's height on a connection card and in Notices, at 100 %.
pub const PAGE_LOGO_H: f32 = 22.0;
/// Sizes of one logo kept at once (zoom and DPI changes add one each).
const KEPT_SIZES: usize = 8;
/// Most connectors that can be marked shown at once (a bit each).
const MAX_MARKS: usize = 64;

/// Lines' own notices, after every connector's.
pub const LINES_NOTICES: &[&str] = &[
    "Lines is licensed under the Functional Source License, Version 1.1, ALv2 Future License \
     (LICENSE.md, shipped with Lines).",
    "Third-party software notices and licenses: THIRD_PARTY_LICENSES.txt, shipped with Lines \
     (IBM Plex fonts: SIL Open Font License 1.1; Lucide icons: ISC License, and MIT License for those from Feather).",
];

/// Renditions made so far: (device width, height) → image.
type Renditions = Vec<((u32, u32), Arc<RenderImage>)>;

/// One theme's artwork: the full-size image, premultiplied (`None`: not decodable), and the
/// device-pixel renditions made from it so far.
#[derive(Clone)]
struct Art {
    full: Option<Arc<image::RgbaImage>>,
    sizes: Arc<Mutex<Renditions>>,
}

impl Art {
    fn none() -> Art {
        Art {
            full: None,
            sizes: Arc::default(),
        }
    }

    /// Its width over its height (1 when not decodable).
    fn aspect(&self) -> f32 {
        self.full
            .as_ref()
            .map_or(1.0, |f| f.width() as f32 / f.height() as f32)
    }

    /// Drawn `h` logical px tall at device `scale`: the rendition for its [`device_box`] (made
    /// once per size, from the full-size art) and that box in logical px.
    fn at(&self, h: f32, scale: f32) -> Option<(Arc<RenderImage>, (f32, f32))> {
        let full = self.full.as_ref()?;
        let (dw, dh) = device_box((full.width(), full.height()), h, scale);
        let logical = (dw as f32 / scale, dh as f32 / scale);
        let mut sizes = self.sizes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, img)) = sizes.iter().find(|(k, _)| *k == (dw, dh)) {
            return Some((img.clone(), logical));
        }
        let img = Arc::new(rendition(full, dw, dh));
        if sizes.len() >= KEPT_SIZES {
            sizes.remove(0);
        }
        sizes.push(((dw, dh), img.clone()));
        Some((img, logical))
    }
}

/// The device pixels a logo of `src` (width, height) takes drawn `h` logical px tall at
/// device `scale`: its height rounded to whole pixels, its width from the source's own aspect
/// ratio (rounded), never 0. Pure: the box never stretches the art.
pub fn device_box(src: (u32, u32), h: f32, scale: f32) -> (u32, u32) {
    let dh = (h * scale).round().max(1.0) as u32;
    let dw = ((dh as f64 * src.0 as f64 / src.1.max(1) as f64).round() as u32).max(1);
    (dw, dh)
}

/// `full` (premultiplied) resampled once to `w`×`h` device pixels, straight alpha, BGRA.
fn rendition(full: &image::RgbaImage, w: u32, h: u32) -> RenderImage {
    let mut out = if (w, h) == full.dimensions() {
        full.clone()
    } else {
        image::imageops::resize(full, w, h, image::imageops::FilterType::Lanczos3)
    };
    for p in out.pixels_mut() {
        let a = u32::from(p.0[3]);
        for c in &mut p.0[..3] {
            // Fully transparent: no color to restore.
            if let Some(v) = (u32::from(*c) * 255 + a / 2).checked_div(a) {
                *c = v.min(255) as u8;
            }
        }
        // GPUI draws BGRA.
        p.0.swap(0, 2);
    }
    RenderImage::new(vec![image::Frame::new(out)])
}

/// A logo, decoded for both themes.
#[derive(Clone)]
pub struct LogoArt {
    dark: Art,
    light: Art,
    pub alt: &'static str,
    /// The connector's bytes for it (a source and a broker of one vendor share a logo: shown
    /// once, compared by content).
    key: (&'static [u8], &'static [u8]),
}

/// A connector's attribution, ready to draw.
pub struct Mark {
    /// The source's `--source` name or the broker's name (its Connections card).
    pub owner: String,
    /// A source's provider id: its data is this source's (live or replayed).
    provider: Option<&'static str>,
    /// A broker: owed while its venue reports it connected.
    broker: Option<Arc<dyn BrokerExtension>>,
    pub logos: Vec<LogoArt>,
    pub notices: Vec<String>,
}

fn table() -> &'static RwLock<Vec<Arc<Mark>>> {
    static T: OnceLock<RwLock<Vec<Arc<Mark>>>> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Which marks the strip shows now (bit `i`: `marks()[i]`), set by [`refresh`].
static SHOWN: AtomicU64 = AtomicU64::new(0);

/// Screenshots: show replays' data as source `name`'s (a recording made from it would be:
/// its provider id on their stores, so its strip, notices and header word), without
/// connecting to it.
pub fn attribute_as(name: &str) {
    lines_feed::extension::set_replays_as(Some(name));
}

/// Decode a PNG once, at full size, premultiplied (so resampling never fringes an edge with
/// transparent pixels' color).
fn decode(png: &[u8], what: &str) -> Art {
    let mut img = match image::load_from_memory_with_format(png, image::ImageFormat::Png) {
        Ok(i) => i.into_rgba8(),
        Err(e) => {
            tracing::warn!("{what}: logo not decoded ({e}); its words show instead");
            return Art::none();
        }
    };
    if img.width() == 0 || img.height() == 0 {
        return Art::none();
    }
    for p in img.pixels_mut() {
        let a = u16::from(p.0[3]);
        for c in &mut p.0[..3] {
            *c = ((u16::from(*c) * a + 127) / 255) as u8;
        }
    }
    Art {
        full: Some(Arc::new(img)),
        sizes: Arc::default(),
    }
}

fn mark(
    owner: &str,
    provider: Option<&'static str>,
    broker: Option<Arc<dyn BrokerExtension>>,
    a: Attribution,
) -> Mark {
    let logos = a
        .logos
        .iter()
        .map(|l: &Logo| LogoArt {
            dark: decode(l.dark, owner),
            light: decode(l.light, owner),
            alt: l.alt,
            key: (l.dark, l.light),
        })
        .collect();
    Mark {
        owner: owner.to_owned(),
        provider,
        broker,
        logos,
        notices: a.notices,
    }
}

/// Read every registered source's and broker's attribution once (startup), decoding its art.
pub fn install(sources: &[Arc<dyn SourceExtension>], brokers: &[Arc<dyn BrokerExtension>]) {
    let mut v: Vec<Arc<Mark>> = Vec::new();
    for s in sources {
        if let Some(a) = s.attribution() {
            v.push(Arc::new(mark(s.name(), Some(s.provider().id()), None, a)));
        }
    }
    for b in brokers {
        if let Some(a) = b.attribution() {
            v.push(Arc::new(mark(b.name(), None, Some(b.clone()), a)));
        }
    }
    if v.len() > MAX_MARKS {
        tracing::warn!(
            "{} connectors with attribution: only {MAX_MARKS} kept",
            v.len()
        );
        v.truncate(MAX_MARKS);
    }
    *table().write().unwrap_or_else(|e| e.into_inner()) = v;
    lines_feed::extension::set_replays_as(None);
    SHOWN.store(0, Ordering::Relaxed);
}

/// Every connector's attribution, in registration order (sources, then brokers).
pub fn marks() -> Vec<Arc<Mark>> {
    table().read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Which marks are owed now, as bits (pure): `providers` are the running feeds' provider ids
/// (whose data they hold: a stored session replays under the source it was stored from,
/// `lines_feed::extension::origin`; `None`: a feed busy this instant, which keeps what `prev`
/// said), `connected` each mark's broker state.
pub fn owed(
    marks: &[Arc<Mark>],
    providers: &[Option<&str>],
    connected: &dyn Fn(&Mark) -> bool,
    prev: u64,
) -> u64 {
    let mut bits = 0u64;
    for (i, m) in marks.iter().enumerate().take(MAX_MARKS) {
        let bit = 1u64 << i;
        let data = m.provider.is_some_and(|p| {
            providers.iter().any(|f| match f {
                Some(f) => *f == p,
                // Busy: never hide a strip that is owed on a guess.
                None => prev & bit != 0,
            })
        });
        if data || (m.broker.is_some() && connected(m)) {
            bits |= bit;
        }
    }
    bits
}

/// Look again at what is owed (every running feed, every broker's venue). `true`: the strip
/// changed (redraw every window). Never waits on a feed.
pub(crate) fn refresh(cx: &gpui::App) -> bool {
    let marks = marks();
    if marks.is_empty() {
        return false;
    }
    let stores = crate::feeds::Feeds::registry(cx).stores();
    let providers: Vec<Option<&str>> = stores
        .iter()
        .map(|s| s.try_read().map(|d| d.provider))
        .collect();
    let prev = SHOWN.load(Ordering::Relaxed);
    let bits = owed(
        &marks,
        &providers,
        &|m| {
            m.broker
                .as_ref()
                .and_then(|b| b.accounts().status())
                .is_some_and(|s| s.connected)
        },
        prev,
    );
    SHOWN.swap(bits, Ordering::Relaxed) != bits
}

/// The strip's height now (logical px at the zoom, never under its 100 % size: its link is
/// a hit target): 0 while none is owed.
pub fn strip_h() -> f32 {
    if SHOWN.load(Ordering::Relaxed) == 0 {
        0.0
    } else {
        f32::from(crate::zoom::hit(STRIP_H_100))
    }
}

/// The room a window keeps for the strip in its least size (logical px at 100 %): the strip's
/// height when this build has a connector that may require it, else none.
pub fn min_h_100() -> f32 {
    if table().read().unwrap_or_else(|e| e.into_inner()).is_empty() {
        0.0
    } else {
        STRIP_H_100
    }
}

/// The "Notices" link's width at 100 % (its words at 11 px and its padding).
const LINK_W_100: f32 = 52.0;

/// How tall the strip's logos are (at 100 %) for a window `width` logical px wide: 18 px, or
/// smaller so every logo and the link fit beside each other (never under 8 px; a logo is never
/// cut or dropped). Pure.
pub fn logo_h_for(width: f32, zoom: f32, aspects: &[f32]) -> f32 {
    let gaps = 12.0 * aspects.len() as f32;
    let fixed = (2.0 * 12.0 + gaps + LINK_W_100) * zoom;
    let per_px: f32 = aspects.iter().sum::<f32>() * zoom;
    if per_px <= 0.0 {
        return STRIP_LOGO_H;
    }
    ((width - fixed) / per_px).clamp(8.0, STRIP_LOGO_H)
}

/// The logos to show for these marks, each once (a source and a broker of one vendor).
fn unique_logos(marks: &[Arc<Mark>]) -> Vec<LogoArt> {
    let mut out: Vec<LogoArt> = Vec::new();
    for m in marks {
        for l in &m.logos {
            if !out.iter().any(|o| o.key == l.key) {
                out.push(l.clone());
            }
        }
    }
    out
}

/// One logo `h` px tall (at 100 %) in the theme's variant at its own aspect ratio, drawn 1:1
/// on device `scale`, or its words if it has no image.
fn logo(l: &LogoArt, t: &Theme, h: f32, scale: f32) -> AnyElement {
    let art = if t.is_dark() { &l.dark } else { &l.light };
    match art.at(crate::zoom::f(h), scale) {
        Some((img, (w, h))) => gpui::img(img)
            .flex_none()
            .w(gpui::px(w))
            .h(gpui::px(h))
            .into_any_element(),
        None => div()
            .flex_none()
            .text_color(t.text_main)
            .child(l.alt)
            .into_any_element(),
    }
}

fn logo_row(logos: &[LogoArt], t: &Theme, h: f32, scale: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(crate::zoom::ui(12.0))
        .children(logos.iter().map(|l| logo(l, t, h, scale)))
}

/// Open Settings › About at Notices (the strip's link; the palette has its own row).
pub fn open_notices(cx: &mut gpui::App) {
    crate::settings_view::open(
        crate::settings_schema::index_of(crate::settings_schema::NOTICES_LIST),
        cx,
    );
}

/// The strip for the bottom of a window `width` logical px wide at device `scale`, or `None`
/// while none is owed (nothing drawn, no room kept). The same in every window; narrow, its
/// logos get smaller.
pub(crate) fn strip(t: &Theme, width: f32, scale: f32) -> Option<AnyElement> {
    let bits = SHOWN.load(Ordering::Relaxed);
    if bits == 0 {
        return None;
    }
    let shown: Vec<Arc<Mark>> = marks()
        .into_iter()
        .enumerate()
        .filter(|(i, _)| *i < MAX_MARKS && bits & (1u64 << i) != 0)
        .map(|(_, m)| m)
        .collect();
    if shown.is_empty() {
        return None;
    }
    let logos = unique_logos(&shown);
    let aspects: Vec<f32> = logos
        .iter()
        .map(|l| {
            if t.is_dark() {
                l.dark.aspect()
            } else {
                l.light.aspect()
            }
        })
        .collect();
    let h = logo_h_for(width, crate::zoom::get(), &aspects);
    let link = div()
        .id("attribution-notices")
        .flex_none()
        .h_full()
        .flex()
        .items_center()
        .px_1()
        .text_color(t.text_main)
        .cursor_pointer()
        .hover(|s| s.text_color(t.accent))
        .child("Notices")
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
            open_notices(cx);
        });
    Some(
        div()
            .id("attribution")
            .h(gpui::px(strip_h()))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .px_3()
            .gap(crate::zoom::ui(12.0))
            .overflow_hidden()
            .text_size(crate::zoom::ui(11.0))
            .bg(t.panel)
            .border_t_1()
            .border_color(t.axis_line)
            .child(logo_row(&logos, t, h, scale).flex_nowrap())
            .child(link)
            .into_any_element(),
    )
}

/// The logos on `owner`'s card in Settings › Connections (`None`: it requires none).
pub(crate) fn card_logos(owner: &str, t: &Theme, scale: f32) -> Option<AnyElement> {
    let marks: Vec<Arc<Mark>> = marks().into_iter().filter(|m| m.owner == owner).collect();
    let logos = unique_logos(&marks);
    (!logos.is_empty()).then(|| {
        logo_row(&logos, t, PAGE_LOGO_H, scale)
            .mt_2()
            .into_any_element()
    })
}

/// The notices in the order Notices lists them: each connector's (logos, paragraphs), one
/// entry for connectors that say the same (a vendor's source and broker), then Lines' own.
pub fn notice_entries(marks: &[Arc<Mark>]) -> Vec<(Vec<LogoArt>, Vec<String>)> {
    let mut out: Vec<(Vec<LogoArt>, Vec<String>)> = Vec::new();
    for m in marks {
        match out.iter_mut().find(|(_, n)| *n == m.notices) {
            Some((logos, _)) => {
                for l in &m.logos {
                    if !logos.iter().any(|o| o.key == l.key) {
                        logos.push(l.clone());
                    }
                }
            }
            None => out.push((unique_logos(std::slice::from_ref(m)), m.notices.clone())),
        }
    }
    out.push((
        Vec::new(),
        LINES_NOTICES.iter().map(|s| (*s).to_owned()).collect(),
    ));
    out
}

/// Settings › About › Notices: each connector's logos and notices, then Lines' own.
pub(crate) fn notices(t: &Theme, scale: f32) -> AnyElement {
    let mut out = div()
        .flex()
        .flex_col()
        .gap_3()
        .mt_1()
        .pr_3()
        .text_size(crate::zoom::ui(12.0))
        .text_color(t.text_main);
    for (logos, paragraphs) in notice_entries(&marks()) {
        let mut block = div().flex().flex_col().gap_1();
        if !logos.is_empty() {
            block = block.child(logo_row(&logos, t, PAGE_LOGO_H, scale).mb_1());
        }
        for p in paragraphs {
            block = block.child(div().child(p));
        }
        out = out.child(block);
    }
    out.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic logo (never vendor artwork): a `w`×`h` PNG of one color.
    pub(crate) fn png(w: u32, h: u32, rgba: [u8; 4]) -> &'static [u8] {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba(rgba));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        Box::leak(out.into_inner().into_boxed_slice())
    }

    fn source_mark(owner: &str, provider: &'static str, notices: &[&str]) -> Arc<Mark> {
        let dark = png(120, 16, [200, 200, 200, 255]);
        Arc::new(mark(
            owner,
            Some(provider),
            None,
            Attribution {
                logos: vec![Logo {
                    dark,
                    light: png(120, 16, [20, 20, 20, 255]),
                    alt: "Example logo",
                }],
                notices: notices.iter().map(|s| (*s).to_owned()).collect(),
            },
        ))
    }

    /// Owed iff a running feed holds the source's data (its provider), or it is attributed so
    /// for a screenshot; a busy feed keeps what was owed (never hidden on a guess).
    #[test]
    fn owed_only_while_its_data_runs() {
        let m = vec![
            source_mark("acme", "acme-feed", &["A"]),
            source_mark("other", "other-feed", &["B"]),
        ];
        let never = |_: &Mark| false;
        assert_eq!(owed(&m, &[], &never, 0), 0, "nothing running");
        assert_eq!(owed(&m, &[Some("coinbase")], &never, 0), 0);
        assert_eq!(owed(&m, &[Some("acme-feed")], &never, 0), 0b01);
        assert_eq!(
            owed(&m, &[Some("other-feed"), Some("acme-feed")], &never, 0),
            0b11
        );
        assert_eq!(owed(&m, &[None], &never, 0b10), 0b10, "busy keeps");
        assert_eq!(owed(&m, &[None], &never, 0), 0);
    }

    /// A broker's mark is owed while its venue reports it connected, and only then.
    #[test]
    fn a_broker_is_owed_while_connected() {
        struct B;
        impl BrokerExtension for B {
            fn name(&self) -> &str {
                "acme-orders"
            }
            fn label(&self) -> &str {
                "Acme"
            }
            fn capabilities(&self) -> lines_trading::broker::BrokerCaps {
                unimplemented!()
            }
            fn accounts(&self) -> Arc<dyn lines_trading::extension::AccountSource> {
                unimplemented!()
            }
            fn open(&self) -> anyhow::Result<Box<dyn lines_trading::broker::Broker>> {
                anyhow::bail!("never")
            }
        }
        let m = vec![Arc::new(mark(
            "acme-orders",
            None,
            Some(Arc::new(B)),
            Attribution::default(),
        ))];
        assert_eq!(owed(&m, &[Some("acme-feed")], &|_| false, 0), 0);
        assert_eq!(owed(&m, &[], &|_| true, 0), 1);
    }

    /// Notices: each connector's, in registration order, one entry for connectors that say
    /// the same (logos merged, each once), then Lines' own, last.
    #[test]
    fn notices_list_connectors_then_lines() {
        let a = source_mark("acme", "acme-feed", &["Acme © 2026", "Acme™"]);
        let b = source_mark("beta", "beta-feed", &["Beta © 2026"]);
        let a2 = source_mark("acme-orders", "x", &["Acme © 2026", "Acme™"]);
        let e = notice_entries(&[a, b, a2]);
        let texts: Vec<Vec<String>> = e.iter().map(|(_, n)| n.clone()).collect();
        assert_eq!(texts.len(), 3);
        assert_eq!(texts[0], ["Acme © 2026", "Acme™"]);
        assert_eq!(texts[1], ["Beta © 2026"]);
        assert_eq!(texts[2], LINES_NOTICES);
        assert_eq!(
            e[0].0.len(),
            1,
            "acme's and acme-orders' logo: the same art (equal bytes, not one address), once"
        );
        assert!(e[2].0.is_empty());
        assert_eq!(notice_entries(&[]).len(), 1, "Lines' own, always");
    }

    /// The strip's logos keep 18 px when they fit, get smaller in a narrow window so every
    /// logo and the link fit (never cut), and stop at 8 px.
    #[test]
    fn logos_shrink_to_fit_a_narrow_window() {
        let aspects = [7.5, 6.57];
        assert_eq!(logo_h_for(1400.0, 1.0, &aspects), STRIP_LOGO_H);
        for w in [240.0f32, 280.0, 320.0] {
            let h = logo_h_for(w, 1.0, &aspects);
            let used = 2.0 * 12.0 + 24.0 + LINK_W_100 + h * (7.5 + 6.57);
            assert!(h < STRIP_LOGO_H && used <= w + 0.01, "{w}: {h}");
        }
        assert_eq!(logo_h_for(100.0, 1.0, &aspects), 8.0);
        assert_eq!(logo_h_for(300.0, 1.0, &[]), STRIP_LOGO_H);
    }

    /// Every logo is drawn at its source's own aspect ratio (within 1 device px), sized by its
    /// height: the vendor's 863×115 and 230×35 art, at the strip's and pages' heights, every
    /// zoom and DPI; the rendition is made from the full-size art at exactly that box.
    #[test]
    fn a_logo_keeps_its_source_aspect_ratio() {
        for src in [(863u32, 115u32), (230, 35), (120, 16)] {
            for h in [STRIP_LOGO_H, PAGE_LOGO_H, 8.0, 13.5, 17.6, 26.4] {
                for scale in [1.0f32, 1.25, 1.5, 2.0] {
                    let (w, dh) = device_box(src, h, scale);
                    let exact = dh as f64 * src.0 as f64 / src.1 as f64;
                    assert!(
                        (w as f64 - exact).abs() <= 1.0,
                        "{src:?} at {h}×{scale}: {w}×{dh}"
                    );
                    assert!((dh as f32 - h * scale).abs() <= 0.5);
                }
            }
        }
        let a = decode(png(863, 115, [1, 2, 3, 255]), "t");
        assert!((a.aspect() - 863.0 / 115.0).abs() < 1e-4);
        let (img, (w, h)) = a.at(22.0, 1.0).expect("decoded");
        let size = img.size(0);
        assert_eq!((i32::from(size.width), i32::from(size.height)), (165, 22));
        assert_eq!((w, h), (165.0, 22.0), "drawn 1:1");
        let (again, _) = a.at(22.0, 1.0).unwrap();
        assert!(Arc::ptr_eq(&img, &again), "made once per size");
        // Straight alpha, BGRA, as GPUI draws it.
        assert_eq!(&img.as_bytes(0).unwrap()[..4], &[3, 2, 1, 255]);
        let (_, (w2, h2)) = a.at(22.0, 2.0).unwrap();
        assert_eq!((w2, h2), (165.0, 22.0), "44 device px tall at 2×");
        assert!(decode(b"not a png", "t").at(22.0, 1.0).is_none());
    }
}

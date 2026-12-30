//! Unrotated gallery artwork. Coordinates below are CSS pixels inside the card.

use super::super::{
    BatteryStatus, CardDisplay, PhotoCardAppearance, Snapshot, ThemeId, Tokens, card_display,
    card_icon, logic, photo_band_rgba,
};
use image::{GrayImage, Pixel, Rgba, RgbaImage, imageops};

mod layout;

pub(super) use layout::clear as clear_artwork;
use std::sync::Arc;

pub(super) const W: f32 = 162.0;
pub(super) const H: f32 = 243.0;
pub(super) const RADIUS: f32 = 14.0;
const PAD: f32 = 12.0;

/// Full-width title artwork for cards whose title overflows 134 px: the gallery
/// scrolls this strip horizontally inside the title box (marquee).
pub(super) struct TitleStrip {
    pub image: RgbaImage,
    /// Natural text width in design pixels.
    pub text_w: f32,
    /// Blank gap between the two copies in the strip.
    pub gap: f32,
}

/// Straight-alpha RGBA. Face includes 12 design pixels of shadow on every side.
/// Origins locate the two-texel padded tiles in the unpadded card, before motion.
pub(super) struct Layers {
    pub face: RgbaImage,
    pub artwork: Option<Arc<layout::Artwork>>,
    pub link: Option<RgbaImage>,
    pub chip: RgbaImage,
    pub link_origin: (f32, f32),
    pub chip_origin: (f32, f32),
    /// Ripple ring colour (tone mixed toward the card line), only when no device picture.
    pub ripple: Option<Rgba<u8>>,
    /// Marquee title strip when the title is wider than the title box.
    pub title: Option<TitleStrip>,
}

pub(super) fn render(
    status: &BatteryStatus,
    snap: &Snapshot,
    tokens: &'static Tokens,
    density: f32,
) -> Layers {
    let fields = card_display(status, snap.good, snap.warn);
    let tone = rgba(photo_band_rgba(fields.level, status, snap, tokens));
    let card = snap
        .photo_cards
        .as_ref()
        .and_then(|cards| cards.get(&status.id));
    compose_card(&fields, card_icon(status), card, tone, tokens, density)
}

fn rgba(color: gpui::Rgba) -> Rgba<u8> {
    Rgba([color.r, color.g, color.b, color.a].map(|v| (v * 255.0).round() as u8))
}

/// Render-path wrapper: pull the committed draft and decoded picture out of the
/// (non-`Send`) appearance, then compose. The background pre-bake calls
/// [`compose`] directly with `Send` parts.
fn compose_card(
    fields: &CardDisplay,
    icon: logic::DeviceIcon,
    card: Option<&PhotoCardAppearance>,
    tone: Rgba<u8>,
    tokens: &'static Tokens,
    density: f32,
) -> Layers {
    let saved = card.filter(|a| !a.preview).map(|a| &a.draft);
    let source = card
        .and_then(|a| a.media.as_ref())
        .and_then(|m| m.source.borrow().clone());
    compose(fields, icon, saved, source.as_ref(), tone, tokens, density)
}

pub(super) fn compose(
    fields: &CardDisplay,
    icon: logic::DeviceIcon,
    saved: Option<&crate::views::surfaces::inspector::InspectorDraft>,
    source: Option<&Arc<RgbaImage>>,
    tone: Rgba<u8>,
    tokens: &'static Tokens,
    density: f32,
) -> Layers {
    // Bound both the RGBA allocation and the dimensions passed to the GDI DIB.
    let d = if density > 0.0 && density <= 16.0 {
        density
    } else {
        1.0
    };
    let dark = tokens.theme() == ThemeId::Dark;
    let ink = |light, color| if dark { rgba(color) } else { light };
    // Only committed labels apply; even an inspector preview shares the decoded source.
    let watermark = saved.map_or(icon.watermark(), |a| a.wm.as_str());
    let show_link = saved.is_none_or(|a| a.link);
    let mut face = Face::new(d, dark);
    let wm = ink(Rgba([18, 39, 72, 18]), tokens.color("pcard-wm"));
    if let Some(mask) = glyphs(watermark, 33.0, 800, 229.0, d, false) {
        let rotated = imageops::rotate90(&mask);
        face.mask(
            &rotated,
            144.0 - rotated.width() as f32 * 0.5 / d,
            H / 2.0,
            wm,
        );
    }
    let artwork = source.and_then(|source| layout::prepare(source, icon, d));
    let ripple = if artwork.is_none() {
        face.orb(tone, fields.low);
        Some(ripple_color(tone, tokens, fields))
    } else {
        None
    };

    // 设备名称比其余文本略深；其余文本统一与“USB 供电中”同字号/同色。
    let title_ink = ink(Rgba([28, 38, 56, 255]), tokens.ink2());
    let body_ink = ink(Rgba([63, 77, 100, 255]), tokens.ink2());
    let model = saved.map_or(fields.model.as_str(), |a| a.name.as_str());
    // 长标题不再压缩进 134px：改为全宽条带，由画廊在标题框内裁剪并水平滚动。
    let title_w = glyphs(model, 11.5, 500, 4096.0, d, false).map(|mask| mask.width() as f32 / d);
    let marquee = title_w.filter(|w| *w > 134.0);
    if marquee.is_none() {
        face.text(model, (14.0, 25.0), 134.0, 11.5, 500, title_ink);
    }
    if fields.usb_powered {
        // No battery: replace the battery glyph + percent row with a USB power label.
        face.text("USB 供电中", (14.0, 45.0), 134.0, 10.5, 500, body_ink);
    } else {
        let outline = ink(Rgba([100, 110, 124, 235]), tokens.ink3());
        face.round_rect([14.0, 43.5, 19.0, 10.0], 2.6, outline, 1.0);
        face.round_rect([33.0, 46.3, 1.8, 4.4], 0.8, outline, 0.0);
        if let Some(level) = fields.level.filter(|v| *v > 0.0) {
            face.round_rect(
                [16.1, 45.7, 14.8 * level.min(100.0) / 100.0, 5.6],
                1.0,
                tone,
                0.0,
            );
        }
        face.text(
            &logic::percent(fields.level.map(f64::from)),
            (38.0, 48.9),
            90.0,
            10.5,
            500,
            body_ink,
        );
    }

    const TRAVEL: f32 = 13.0;
    let left = 14.0;
    let right = W - 14.0;
    let chip = fields.chip;
    let bg = if chip.tone == logic::CardTone::Live {
        if dark {
            Rgba([30, 72, 61, 255])
        } else {
            Rgba([218, 244, 235, 255])
        }
    } else if fields.low && fields.live {
        rgba(tokens.color("danger-bg"))
    } else if dark {
        Rgba([56, 65, 81, 255])
    } else {
        Rgba([229, 233, 241, 255])
    };
    // 用真实字形宽度定胶囊宽度：按字符数估算会把 "USB 供电" 这类中英混排算宽约 30px，
    // 挤掉左侧"连接方式"的可用宽度。
    let chip_text_w = glyphs(chip.text, 10.5, 500, 200.0, d, false)
        .map(|mask| mask.width() as f32 / d)
        .unwrap_or_else(|| chip.text.chars().count() as f32 * 10.5);
    let chip_w = (chip_text_w + 12.0).ceil();
    let x = right - chip_w;
    let mut label = Face::tile(chip_w, 18.0, d);
    label.round_rect([0.0, 0.0, chip_w, 18.0], 6.0, bg, 0.0);
    label.text(chip.text, (6.0, 9.0), chip_w - 11.0, 10.5, 500, body_ink);
    let (chip, chip_origin) = label.trim(x, 211.0);
    let (link, link_origin) = if show_link {
        // Only one side shifts at a time (link right / chip left), so reserve one travel inset.
        let available = x - left - TRAVEL - 6.0;
        let mut label = Face::tile(available, 33.0, d);
        label.text("连接方式", (0.0, 7.0), available, 10.5, 500, body_ink);
        label.text(&fields.link, (0.0, 22.8), available, 10.5, 500, body_ink);
        let (tile, origin) = label.trim(left, 196.0);
        (Some(tile), origin)
    } else {
        (None, (0.0, 0.0))
    };
    const TITLE_H: f32 = 18.0;
    const TITLE_GAP: f32 = 28.0;
    let title = marquee.map(|text_w| {
        let strip_w = ((text_w * 2.0 + TITLE_GAP + 1.0) * d).ceil().max(1.0) as u32;
        let strip_h = (TITLE_H * d).ceil().max(1.0) as u32;
        let mut image = RgbaImage::from_pixel(strip_w, strip_h, Rgba([0, 0, 0, 0]));
        if let Some(mask) = glyphs(model, 11.5, 500, text_w + 1.0, d, false) {
            let y = (strip_h as i32 - mask.height() as i32) / 2;
            blit_mask(&mut image, &mask, 0, y, title_ink);
            let second_x = ((text_w + TITLE_GAP) * d).round() as i32;
            blit_mask(&mut image, &mask, second_x, y, title_ink);
        }
        TitleStrip {
            image,
            text_w,
            gap: TITLE_GAP,
        }
    });
    Layers {
        face: face.finish(dark),
        artwork,
        link,
        chip,
        link_origin,
        chip_origin,
        ripple,
        title,
    }
}

/// Composite a coverage mask onto `image` with straight-alpha `paint` blending.
fn blit_mask(image: &mut RgbaImage, mask: &GrayImage, x: i32, y: i32, color: Rgba<u8>) {
    for (i, j, p) in mask.enumerate_pixels() {
        if p[0] == 0 {
            continue;
        }
        let (px, py) = (x + i as i32, y + j as i32);
        if px < 0 || py < 0 {
            continue;
        }
        if let Some(pixel) = image.get_pixel_mut_checked(px as u32, py as u32) {
            paint(pixel, color, f32::from(p[0]) / 255.0);
        }
    }
}

/// Ripple ring colour at the 1.6× orb ceiling; the gallery animates it with
/// scene-driven SVG transforms without repainting the view.
fn ripple_color(tone: Rgba<u8>, tokens: &'static Tokens, fields: &CardDisplay) -> Rgba<u8> {
    let k = if fields.level.is_none() {
        0.14
    } else if fields.low {
        0.26
    } else {
        0.18
    };
    let line = rgba(tokens.color("card-line"));
    let mix = |a: u8, b: u8| (f32::from(a) * (1.0 - k) + f32::from(b) * k).round() as u8;
    Rgba([
        mix(tone[0], line[0]),
        mix(tone[1], line[1]),
        mix(tone[2], line[2]),
        255,
    ])
}

struct Face {
    image: RgbaImage,
    d: f32,
}

// Signed distance from the edge of a rounded rectangle centred at the origin.
fn distance(x: f32, y: f32, w: f32, h: f32, radius: f32) -> f32 {
    let u = x.abs() - w * 0.5 + radius;
    let v = y.abs() - h * 0.5 + radius;
    if u > 0.0 && v > 0.0 {
        (u * u + v * v).sqrt() - radius
    } else {
        u.max(v) - radius
    }
}

fn paint(pixel: &mut Rgba<u8>, mut color: Rgba<u8>, coverage: f32) {
    color[3] = (f32::from(color[3]) * coverage.clamp(0.0, 1.0)).round() as u8;
    if color[3] != 0 {
        pixel.blend(&color);
    }
}

impl Face {
    fn new(d: f32, dark: bool) -> Self {
        let width = ((W + 2.0 * PAD) * d).round() as u32;
        let height = ((H + 2.0 * PAD) * d).round() as u32;
        let image = RgbaImage::from_fn(width, height, |x, y| {
            // CSS linear-gradient(150deg, white 5%, #f7f9fc 52%, white).
            let x = (x as f32 + 0.5) / d - PAD;
            let y = (y as f32 + 0.5) / d - PAD;
            let t = (0.5 * x + 0.866 * y) / (0.5 * W + 0.866 * H);
            let f = if t < 0.52 {
                (t - 0.05) / 0.47
            } else {
                (1.0 - t) / 0.48
            }
            .clamp(0.0, 1.0);
            let shade = |base: f32, delta: f32| (base - f * delta).round() as u8;
            if dark {
                Rgba([shade(34.0, 8.0), shade(39.0, 8.0), shade(50.0, 9.0), 255])
            } else {
                Rgba([shade(253.0, 4.0), shade(253.0, 3.0), shade(254.0, 2.0), 255])
            }
        });
        Self { image, d }
    }

    fn tile(w: f32, h: f32, d: f32) -> Self {
        let size = |n: f32| ((n + 2.0 * PAD) * d).ceil() as u32;
        Self {
            image: RgbaImage::new(size(w), size(h)),
            d,
        }
    }

    fn trim(self, x: f32, y: f32) -> (RgbaImage, (f32, f32)) {
        const EDGE: u32 = 2;
        let Some((left, top, w, h)) = layout::bounds(&self.image) else {
            return (RgbaImage::new(2 * EDGE, 2 * EDGE), (x, y));
        };
        let mut tile = RgbaImage::new(w + 2 * EDGE, h + 2 * EDGE);
        let crop = imageops::crop_imm(&self.image, left, top, w, h);
        imageops::replace(&mut tile, &*crop, EDGE.into(), EDGE.into());
        let offset = |n: u32| (n as f32 - EDGE as f32) / self.d - PAD;
        (tile, (x + offset(left), y + offset(top)))
    }

    fn finish(mut self, dark: bool) -> RgbaImage {
        let border = if dark { Rgba([255, 255, 255, 26]) } else { Rgba([15, 23, 42, 26]) };
        for (i, j, pixel) in self.image.enumerate_pixels_mut() {
            let x = (i as f32 + 0.5) / self.d - PAD - W / 2.0;
            let y = (j as f32 + 0.5) / self.d - PAD - H / 2.0;
            let edge = distance(x, y, W, H, RADIUS);
            if edge < -1.5 - 0.5 / self.d {
                continue;
            }
            paint(pixel, border, (edge + 1.5) * self.d + 0.5);
            let coverage = 0.5 - edge * self.d;
            if coverage >= 1.0 {
                continue;
            }
            // CSS 0 12px 23px -11px shadow, faded to clear before the outermost texel.
            let gap = distance(x, y - 12.0, W - 22.0, H - 22.0, 6.0);
            let falloff = (0.5 - gap / 43.0).clamp(0.0, 1.0);
            let fade = ((PAD - edge - 1.0 / self.d) / 6.0).clamp(0.0, 1.0);
            let mut shadow = if dark {
                Rgba([0, 0, 0, 80])
            } else {
                Rgba([15, 23, 42, 44])
            };
            shadow[3] = (f32::from(shadow[3]) * falloff * falloff * (3.0 - 2.0 * falloff) * fade)
                .round() as u8;
            if shadow[3] == 0 {
                shadow = Rgba([0; 4]);
            }
            paint(&mut shadow, *pixel, coverage);
            *pixel = shadow;
        }
        self.image
    }

    fn region(&mut self, [x, y, w, h]: [f32; 4], mut draw: impl FnMut(&mut Rgba<u8>, f32, f32)) {
        let d = self.d;
        let x0 = (PAD + x) * d;
        let y0 = (PAD + y) * d;
        let right = ((x0 + w * d).ceil() as u32).min(self.image.width());
        let bottom = ((y0 + h * d).ceil() as u32).min(self.image.height());
        for j in y0 as u32..bottom {
            for i in x0 as u32..right {
                draw(
                    &mut self.image[(i, j)],
                    (i as f32 + 0.5 - x0) / d,
                    (j as f32 + 0.5 - y0) / d,
                );
            }
        }
    }

    fn round_rect(&mut self, rect: [f32; 4], radius: f32, color: Rgba<u8>, stroke: f32) {
        let [_, _, w, h] = rect;
        let d = self.d;
        self.region(rect, |pixel, x, y| {
            let edge = distance(x - w / 2.0, y - h / 2.0, w, h, radius.min(w / 2.0));
            let edge = if stroke > 0.0 {
                edge.max(-stroke - edge)
            } else {
                edge
            };
            paint(pixel, color, 0.5 - edge * d);
        });
    }

    /// Only the bolt + (low battery) inner glow are baked; the rounded-square
    /// border is left to the live ripple rings so no fixed outline remains
    /// (matches the devices-page orb).
    fn orb(&mut self, tone: Rgba<u8>, fill: bool) {
        let d = self.d;
        if fill {
            self.region([27.0, 86.0, 108.0, 108.0], |pixel, x, y| {
                let (x, y) = (x - 54.0, y - 54.0);
                let edge = distance(x, y, 86.0, 86.0, 30.96);
                if edge <= 0.0 {
                    paint(pixel, tone, 0.07 * (1.0 - (x * x + y * y).sqrt() / 60.81));
                }
            });
        }
        // Horizontal spans of the Arc 24 × 24 bolt path, sampled at 4 subpixel rows.
        self.region([60.0, 119.0, 42.0, 42.0], |pixel, x, y| {
            let mut coverage = 0.0;
            for row in 0..4 {
                let v = (y + (row as f32 - 1.5) / (4.0 * d)) / 1.75;
                if !(1.0..23.0).contains(&v) {
                    continue;
                }
                let l = if v < 14.0 {
                    13.0 - (v - 1.0) * 10.0 / 13.0
                } else {
                    10.0 - (v - 14.0) / 9.0
                };
                let r = if v < 9.0 {
                    15.0 - (v - 1.0) / 4.0
                } else {
                    21.0 - (v - 9.0) * 12.0 / 14.0
                };
                coverage += (0.5 + (x - l * 1.75).min(r * 1.75 - x) * d).clamp(0.0, 1.0);
            }
            paint(pixel, tone, coverage / 4.0);
        });
    }

    fn text(
        &mut self,
        text: &str,
        pos: (f32, f32),
        width: f32,
        size: f32,
        weight: i32,
        color: Rgba<u8>,
    ) {
        if let Some(mask) = glyphs(text, size, weight, width, self.d, false) {
            self.mask(&mask, pos.0, pos.1, color);
        }
    }

    fn text_ellipsis(
        &mut self,
        text: &str,
        pos: (f32, f32),
        width: f32,
        size: f32,
        weight: i32,
        color: Rgba<u8>,
    ) {
        if let Some(mask) = glyphs(text, size, weight, width, self.d, true) {
            self.mask(&mask, pos.0, pos.1, color);
        }
    }

    fn mask(&mut self, mask: &GrayImage, left: f32, center_y: f32, color: Rgba<u8>) {
        let x = ((PAD + left) * self.d).round() as u32;
        let y = ((PAD + center_y) * self.d - mask.height() as f32 / 2.0).round() as u32;
        for (i, j, p) in mask.enumerate_pixels() {
            if p[0] != 0
                && let Some(pixel) = self.image.get_pixel_mut_checked(x + i, y + j)
            {
                paint(pixel, color, f32::from(p[0]) / 255.0);
            }
        }
    }
}

/// 超宽时按字符边界截断并追加「…」，直到测量宽度不超过上限。
fn fit_with_ellipsis(
    text: &str,
    limit: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> String {
    if measure(text) <= limit {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let mut candidate: String = chars.iter().collect();
        candidate.push('…');
        if measure(&candidate) <= limit {
            return candidate;
        }
    }
    "…".to_owned()
}

// Like services::vertical_text, rasterise white on black. Keep only coverage:
// GDI's unused fourth byte is not alpha, and GPUI's BGRA conversion happens later.
fn glyphs(text: &str, size: f32, weight: i32, width: f32, d: f32, ellipsis: bool) -> Option<GrayImage> {
    use windows::Win32::Foundation::{COLORREF, SIZE};
    use windows::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetTextExtentPoint32W, HDC, HGDIOBJ,
        OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextCharacterExtra, SetTextColor,
        TRANSPARENT, TextOutW,
    };
    use windows::core::w;

    struct Run {
        dc: HDC,
        font: HGDIOBJ,
        bitmap: HGDIOBJ,
    }
    impl Drop for Run {
        fn drop(&mut self) {
            // SAFETY: the private memory DC is the only user of these objects.
            // Destroying it first releases both selections, including on failure.
            unsafe {
                let _ = DeleteDC(self.dc);
                if !self.bitmap.0.is_null() {
                    let _ = DeleteObject(self.bitmap);
                }
                if !self.font.0.is_null() {
                    let _ = DeleteObject(self.font);
                }
            }
        }
    }

    if text.is_empty() || width <= 0.0 {
        return None;
    }
    // GDI only sees the base family of the registered static Mi Lanting face;
    // weights are synthesised from the requested height/weight.
    let face = w!("MI LANTING");
    let limit = (width * d).round().max(1.0) as u32;
    let make_font = |px: i32| {
        // SAFETY: `face` is a static UTF-16 font name.
        unsafe {
            CreateFontW(
                -px,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                u32::from(DEFAULT_PITCH.0),
                face,
            )
        }
    };
    // SAFETY: font names are static UTF-16 strings. The text and SIZE outlive
    // every call. Run owns the handles until the DIB has been copied and flushed.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return None;
        }
        let px = (size * d).round().max(1.0) as i32;
        let font = make_font(px);
        let mut run = Run {
            dc,
            font: font.into(),
            bitmap: HGDIOBJ::default(),
        };
        if run.font.0.is_null() || SelectObject(dc, run.font).0.is_null() {
            return None;
        }
        if weight == 800 {
            SetTextCharacterExtra(dc, -(1.5 * d).round() as i32);
        }
        let measure = |value: &str| -> f32 {
            let wide: Vec<u16> = value.encode_utf16().take(256).collect();
            let mut extent = SIZE::default();
            // SAFETY: `dc` is the live memory DC with the selected font.
            if wide.is_empty() || !GetTextExtentPoint32W(dc, &wide, &mut extent).as_bool() {
                0.0
            } else {
                extent.cx as f32
            }
        };
        let display = if ellipsis {
            fit_with_ellipsis(text, limit as f32, measure)
        } else {
            text.to_owned()
        };
        let chars: Vec<char> = display.chars().take(256).collect();
        let mut text_u16: Vec<u16> = chars.iter().collect::<String>().encode_utf16().collect();
        let mut extent = SIZE::default();
        if !GetTextExtentPoint32W(dc, &text_u16, &mut extent).as_bool()
            || extent.cx <= 0
            || extent.cy <= 0
        {
            return None;
        }
        // 超宽时先均匀缩小字号，保持字形比例：横向压扁会让长标题看起来像另一种字体。
        if extent.cx as u32 > limit {
            let min_px = (10.0 * d).round().max(1.0) as i32;
            let ideal = (f64::from(px) * f64::from(limit) / f64::from(extent.cx) * 0.97).floor() as i32;
            let target = ideal.clamp(min_px.min(px), px);
            if target < px {
                let scaled = make_font(target);
                if !scaled.0.is_null() {
                    let previous = SelectObject(dc, scaled.into());
                    if !previous.0.is_null() {
                        let _ = DeleteObject(run.font);
                        run.font = scaled.into();
                        if weight == 800 {
                            SetTextCharacterExtra(dc, -(1.5 * d).round() as i32);
                        }
                        if !GetTextExtentPoint32W(dc, &text_u16, &mut extent).as_bool()
                            || extent.cx <= 0
                            || extent.cy <= 0
                        {
                            return None;
                        }
                    } else {
                        let _ = DeleteObject(scaled.into());
                    }
                }
            }
        }
        // 最小字号仍放不下：截断并加省略号，同样不压扁字形。
        if extent.cx as u32 > limit && chars.len() > 1 {
            let mut fitted = None;
            for keep in (1..chars.len()).rev() {
                let mut candidate: Vec<u16> =
                    chars[..keep].iter().collect::<String>().encode_utf16().collect();
                candidate.push('…' as u16);
                if !GetTextExtentPoint32W(dc, &candidate, &mut extent).as_bool()
                    || extent.cx <= 0
                    || extent.cy <= 0
                {
                    break;
                }
                if extent.cx as u32 <= limit {
                    fitted = Some(candidate);
                    break;
                }
            }
            match fitted {
                Some(candidate) => {
                    text_u16 = candidate;
                }
                None => {
                    if !GetTextExtentPoint32W(dc, &text_u16, &mut extent).as_bool()
                        || extent.cx <= 0
                        || extent.cy <= 0
                    {
                        return None;
                    }
                }
            }
        }
        let w = (extent.cx as u32).min(limit * 3);
        let h = extent.cy as u32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -extent.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        run.bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .ok()?
            .into();
        if bits.is_null() || SelectObject(dc, run.bitmap).0.is_null() {
            return None;
        }
        // A 32-bit top-down DIB has exactly w*4 bytes per scanline and no gap.
        let len = w as usize * h as usize * 4;
        bits.cast::<u8>().write_bytes(0, len);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00ff_ffff));
        if !TextOutW(dc, 0, 0, &text_u16).as_bool() || !GdiFlush().as_bool() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(bits.cast::<u8>(), len);
        let mask = GrayImage::from_raw(
            w,
            h,
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0].max(p[1]).max(p[2]))
                .collect(),
        )?;
        // 半号加粗：按字重向右膨胀一部分设备像素，近似 MiLan Pro 的中间字重。
        let strength: u16 = match weight {
            600.. => 255,
            500..=599 => 190,
            400..=499 => 135,
            _ => 0,
        };
        let mask = if strength > 0 {
            let (mw, mh) = mask.dimensions();
            let mut bold = GrayImage::new(mw, mh);
            for y in 0..mh {
                let mut previous = 0u8;
                for x in 0..mw {
                    let value = mask.get_pixel(x, y)[0];
                    let bleed = (u16::from(previous) * strength / 255) as u8;
                    bold.put_pixel(x, y, image::Luma([value.max(bleed)]));
                    previous = value;
                }
            }
            bold
        } else {
            mask
        };
        Some(if w > limit {
            imageops::resize(&mask, limit, h, imageops::FilterType::Triangle)
        } else {
            mask
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> CardDisplay {
        CardDisplay {
            brand: "罗技".into(),
            model: "G Pro X 2 鼠标".into(),
            level: Some(67.0),
            live: true,
            link: "2.4G".into(),
            ident: String::new(),
            power: "电池供电",
            low: false,
            usb_powered: false,
            chip: logic::CardChip {
                tone: logic::CardTone::Live,
                text: "实时",
            },
        }
    }

    fn sample(density: f32, tokens: &'static Tokens) -> Layers {
        compose_card(
            &fields(),
            logic::DeviceIcon::Mouse,
            None,
            Rgba([195, 106, 5, 255]),
            tokens,
            density,
        )
    }

    #[test]
    fn fit_with_ellipsis_keeps_short_names_and_truncates_long_ones() {
        fn measure(value: &str) -> f32 {
            value.chars().count() as f32 * 10.0
        }
        assert_eq!(
            fit_with_ellipsis("PRO X2 SUPERSTRIKE", 190.0, measure),
            "PRO X2 SUPERSTRIKE"
        );
        assert_eq!(
            fit_with_ellipsis("PRO X2 SUPERSTRIKE", 120.0, measure),
            "PRO X2 SUPE…"
        );
        assert_eq!(fit_with_ellipsis("鼠标键盘", 30.0, measure), "鼠标…");
        assert_eq!(fit_with_ellipsis("键盘", 20.0, measure), "键盘");
        let fitted = fit_with_ellipsis("PRO X SUPERLIGHT 2", 120.0, measure);
        assert!(fitted.ends_with('…'));
        assert_eq!(fitted.chars().count(), 12);
    }

    #[test]
    fn rounded_face_has_a_fading_shadow_inside_transparent_padding() {
        let image = sample(1.5, Tokens::light()).face;
        assert_eq!(image.dimensions(), (279, 401));
        assert_eq!(image[(0, 0)][3], 0);
        assert!(image[(18, 18)][3] < 32);
        assert_eq!(image[(139, 19)][3], 255);
        assert!((1..100).contains(&image[(139, 385)][3]));
        assert_eq!(image[(139, 400)][3], 0);
    }

    #[test]
    fn missing_picture_uses_the_same_rgba_tone_as_the_battery_on_both_themes() {
        for tokens in [Tokens::light(), Tokens::dark()] {
            let image = sample(2.0, tokens).face;
            assert_eq!(image.dimensions(), (372, 534));
            let tone = Rgba([195, 106, 5, 255]);
            assert_eq!(image[(66, 121)], tone, "battery fill");
            assert_ne!(image[(82, 121)], tone, "unfilled battery");
            assert_eq!(image[(186, 304)], tone, "lightning bolt");
        }
    }

    #[test]
    fn card_text_uses_theme_ink_in_both_themes() {
        for (tokens, light_theme) in [(Tokens::light(), true), (Tokens::dark(), false)] {
            let layers = sample(2., tokens);
            let is_ink = |p: &Rgba<u8>| {
                let rgb_ok = if light_theme {
                    p.0[..3].iter().all(|&c| c < 170)
                } else {
                    p.0[..3].iter().all(|&c| c > 170)
                };
                p[3] > 200 && rgb_ok
            };
            for (x, y, w, h) in [(52, 70, 200, 36), (106, 112, 90, 35)] {
                let area = imageops::crop_imm(&layers.face, x, y, w, h).to_image();
                assert!(area.pixels().any(is_ink), "text at ({x},{y})");
            }
            let link = layers.link.expect("connection label and value");
            for y in [0, link.height() / 2] {
                let row =
                    imageops::crop_imm(&link, 0, y, link.width(), link.height() / 2).to_image();
                assert!(row.pixels().any(is_ink), "connection row at {y}");
            }
            assert!(layers.chip.pixels().any(is_ink));
            assert!(
                link.pixels().any(|p| {
                    (1..255).contains(&p[3])
                        && if light_theme {
                            p.0[..3].iter().all(|&c| c < 170)
                        } else {
                            p.0[..3].iter().all(|&c| c > 170)
                        }
                }),
                "straight alpha at glyph edges"
            );
        }
    }
    #[test]
    fn gdi_draws_the_header_readout_and_vertical_watermark() {
        let image = sample(2.0, Tokens::light()).face;
        let has_ink = |x, y, w, h, threshold| {
            imageops::crop_imm(&image, x, y, w, h)
                .to_image()
                .pixels()
                .any(|p| p[0] < threshold)
        };
        assert!(has_ink(52, 70, 200, 36, 140), "model");
        assert!(has_ink(106, 112, 90, 35, 100), "percentage");
        assert!(has_ink(300, 170, 40, 190, 240), "watermark");
    }

    #[test]
    fn compact_footers_clear_each_other_even_at_both_travel_limits() {
        let mut fields = fields();
        fields.link = "Bluetooth Low Energy".into();
        fields.chip.text = "读取失败";
        for d in [1.0, 1.25, 1.5, 2.5] {
            let layers = compose_card(
                &fields,
                logic::DeviceIcon::Mouse,
                None,
                Rgba([0; 4]),
                Tokens::light(),
                d,
            );
            let link = layers.link.expect("link layer");
            let chip = layers.chip;
            for image in [&link, &chip] {
                let (w, h) = image.dimensions();
                let mut bounds = [w, h, 0, 0];
                for (x, y, _) in image.enumerate_pixels().filter(|(_, _, p)| p[3] != 0) {
                    bounds = [
                        bounds[0].min(x),
                        bounds[1].min(y),
                        bounds[2].max(x),
                        bounds[3].max(y),
                    ];
                }
                assert_eq!(bounds, [2, 2, w - 3, h - 3]);
            }
            let (lx, ly) = layers.link_origin;
            let (cx, cy) = layers.chip_origin;
            assert!((lx + 2.0 / d - 14.0).abs() < 2.0 && (ly + 2.0 / d - 198.0).abs() < 3.0);
            assert!((cx + (chip.width() - 2) as f32 / d - 148.0).abs() <= 1.0);
            assert!((cy + 2.0 / d - 211.0).abs() <= 1.0);
            assert!(lx + link.width() as f32 / d + 13.0 < cx);
        }
    }

    #[test]
    fn face_excludes_footer_ink() {
        let face = sample(1.0, Tokens::light()).face;
        assert!((208..242).all(|y| (26..160).all(|x| face[(x, y)][0] > 180)));
    }

    #[test]
    fn keyboard_ignores_device_page_geometry_and_transparent_margins() {
        use super::super::super::PhotoMedia;
        use std::{rc::Rc, sync::Arc};

        let media = Rc::new(PhotoMedia::default());
        let mut source = RgbaImage::new(280, 480);
        imageops::replace(
            &mut source,
            &RgbaImage::from_pixel(150, 50, Rgba([255, 0, 0, 255])),
            20,
            330,
        );
        *media.source.borrow_mut() = Some(Arc::new(source));
        let mut card = PhotoCardAppearance {
            draft: Default::default(),
            media: Some(media),
            preview: false,
        };
        let face = compose_card(
            &fields(),
            logic::DeviceIcon::Keyboard,
            Some(&card),
            Rgba([0; 4]),
            Tokens::light(),
            1.5,
        )
        .face;
        assert!(
            !face.pixels().any(|p| p[0] > 200 && p[1] < 20 && p[2] < 20),
            "device image was baked into the card face"
        );
        let draw = |card: &PhotoCardAppearance| {
            compose_card(
                &fields(),
                logic::DeviceIcon::Keyboard,
                Some(card),
                Rgba([0; 4]),
                Tokens::light(),
                1.5,
            )
            .artwork
            .expect("decoded photo")
        };
        let before = draw(&card);
        card.draft.rotation = 90.0;
        card.draft.ratio = 20.0;
        card.draft.dx = 42.0;
        card.draft.dy = -27.0;
        card.draft.shadow = !card.draft.shadow;
        card.draft.glow = !card.draft.glow;
        let after = draw(&card);
        assert!(
            Arc::ptr_eq(&before, &after),
            "device editor changed gallery photo"
        );
        assert_eq!(after.degrees, -17.);
        assert_eq!(after.image.size(0).width.0, 154);
        assert_eq!(after.image.size(0).height.0, 54);
    }

    #[test]
    fn hidden_link_and_transparent_photo_leave_only_chip_and_bolt() {
        use super::super::super::PhotoMedia;
        use std::{rc::Rc, sync::Arc};
        let media = Rc::new(PhotoMedia::default());
        *media.source.borrow_mut() = Some(Arc::new(RgbaImage::new(130, 150)));
        let mut card = PhotoCardAppearance {
            draft: Default::default(),
            media: Some(media),
            preview: false,
        };
        card.draft.link = false;
        let tone = Rgba([195, 106, 5, 255]);
        let layers = compose_card(
            &fields(),
            logic::DeviceIcon::Mouse,
            Some(&card),
            tone,
            Tokens::light(),
            1.0,
        );
        assert!(layers.link.is_none());
        assert_eq!(layers.face[(93, 152)], tone);
        assert!(layers.chip.pixels().any(|p| p[3] == 255));
    }
}

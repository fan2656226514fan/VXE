//! Surface/display primitives (Step 4b2).
//!
//! Everything here is a *static* frame primitive: motion phases are passed in by
//! the driver, never scheduled inside the library. The primitives cover:
//!
//! - [`glass_card`] — baked `card_bg` glass texture + `--card-bg` gradient,
//!   1 px hairline, inset top highlight, hover border/shadow/static lift;
//! - [`photo_card_surface`] — photo cards with animated `--card-shadow` hover;
//! - [`ring_gauge`] — the 150°→390° arc via [`gpui::PathBuilder`];
//! - [`battery_orb`] — three ripple rings plus the lightning core, sampled by phase;
//! - [`scroll_view`] — clipped content plus a 4 px thumb in an 8 px gutter that is
//!   visible only while `ScrollViewState` says the caller is scrolling;
//! - [`tracked_text`] — per-glyph shaped text with CSS-style letter spacing.
//!
//! # GPU painting
//!
//! GPUI does not expose a DOM-style `backdrop-filter`, but a primitive *can* paint
//! the baked glass layers: [`gpui::canvas`] gives a paint callback with
//! `&mut Window`, and `Window::paint_image(bounds, image_bounds, corner_radii, …)`
//! crops the window-sized [`crate::glass::GlassTextures::card_bg`] into the card
//! bounds while applying the card radius. `window_size` is therefore the window's
//! **logical** size (the same coordinate space as element bounds); the texture
//! itself is device-pixel sized and GPUI scales it to `image_bounds`.
//!
//! # Sizing convention
//!
//! Parameters named `*_design` and the sizes in [`RingGaugeSpec`] and
//! [`glass_card_radius`] are design pixels and are multiplied by [`Metrics::s`]
//! inside the primitive. Plain sizes ([`battery_orb`]'s `size`, [`scroll_view`]'s
//! thumb math) are layout pixels: callers pass `metrics.s(design)` when a design
//! size is meant. `tracked_text` takes an already-scaled [`TextSpec`] because its
//! signature has no [`Metrics`] argument.
//!
//! # Known GPUI limits (documented, not silently dropped)
//!
//! - `gpui::Style` has no `transform`/`transition`, so a hover lift cannot be
//!   tweened. Hover uses a static `top: -1 × zoom` offset plus the CSS border and
//!   inset-shadow changes; the caller can add a future animated variant.
//! - `drop-shadow()` is not a GPUI paint primitive. The low-tone orb "glow" is a
//!   soft translucent disc behind the core instead of a Gaussian bloom.
//! - `mask-image` is unavailable; rounded clipping comes from
//!   `paint_image`'s `corner_radii` and rounded gradient/border layers.
//! - GPUI's own `overflow_y_scroll` scrollbars are platform-drawn, so
//!   [`scroll_view`] clips content itself and draws the VXE 4 px thumb. The
//!   caller owns `ScrollViewState` (offset / content height / fade deadline).

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::Location;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Bounds, BoxShadow, Corners, Div, Element, ElementId, FontWeight, GlobalElementId, Hsla,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, LineCap, LineJoin,
    ParentElement, PathBuilder, PathStyle, Pixels, ScrollDelta, ShapedLine, SharedString,
    StrokeOptions, Style, Styled, TextAlign, TextStyle, Transformation, Window, canvas, div,
    linear_color_stop, linear_gradient, point, px, size as gpui_size, svg,
};

use super::controls::ControlStyle;
use super::hover::{hover_fade, lerp_color};
use crate::glass::GlassTextures;
use crate::metrics::Metrics;
use crate::motion::{OrbFrame, orb};
use crate::text::{TextSpec, tracked_advance};
use crate::theme::Theme;

// ---------------------------------------------------------------------------
// Shared constants
// ---------------------------------------------------------------------------

/// Card hairline width in design pixels.
pub const CARD_LINE_PX: f32 = 1.0;
/// Hover lift in design pixels (`--lift: -1px`).
pub const CARD_LIFT_PX: f32 = 1.0;
/// Scrollbar thumb width (4 px thumb inside an 8 px gutter).
pub const SCROLL_THUMB_PX: f32 = 4.0;
/// Scrollbar gutter width.
pub const SCROLL_TRACK_PX: f32 = 8.0;
/// Smallest thumb accepted by the math (keeps tiny lists draggable).
pub const SCROLL_MIN_THUMB_PX: f32 = 12.0;
/// Fade-out deadline after the last wheel event (900 ms).
pub const SCROLL_HIDE_DELAY_MS: f64 = 900.0;
/// One "line" of wheel delta in layout pixels.
pub const SCROLL_LINE_PX: f32 = 20.0;

/// Lightning bolt path (24×24 viewBox).
const ORB_BOLT_SVG: &str = concat!(
    r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">"#,
    r#"<path d="M13.5 2.5 L6 13.5 H11 L10 21.5 L18 10.5 H12.5 L13.5 2.5 Z" "#,
    r#"fill="currentColor" stroke="currentColor" stroke-width="2.5" "#,
    r#"stroke-linejoin="round" stroke-linecap="round"/></svg>"#
);

// ---------------------------------------------------------------------------
// Color helpers
// ---------------------------------------------------------------------------

/// Linear channel mix, matching CSS `color-mix(in srgb, a weight_a%, b)`.
///
/// CSS mixes gamma-encoded channels with premultiplied alpha (same rule as
/// `tokens::mix`), so a translucent colour doesn't wash out the opaque one.
pub fn color_mix(a: Hsla, b: Hsla, weight_a: f32) -> Hsla {
    let weight = if weight_a.is_finite() {
        weight_a.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (a, b) = (rgba_of(a), rgba_of(b));
    let alpha = a.a * weight + b.a * (1.0 - weight);
    if alpha <= f32::EPSILON {
        return gpui::Rgba::default().into();
    }
    gpui::Rgba {
        r: (a.r * a.a * weight + b.r * b.a * (1.0 - weight)) / alpha,
        g: (a.g * a.a * weight + b.g * b.a * (1.0 - weight)) / alpha,
        b: (a.b * a.a * weight + b.b * b.a * (1.0 - weight)) / alpha,
        a: alpha,
    }
    .into()
}

fn rgba_of(color: Hsla) -> gpui::Rgba {
    color.into()
}

/// Theme token color as `Hsla` (unknown tokens are transparent, never panics).
fn token_color(theme: &Theme, name: &str) -> Hsla {
    theme.tokens.color(name).into()
}

/// `--card-bg`'s two stops, from the typed `--card-top` / `--card-bottom` values.
///
/// Dark: 13 % → 7 % white; light: 54 % → 46 % white. The primitive paints this
/// gradient **over** the baked `card_bg` texture, exactly like CSS paints the
/// background over the backdrop-filter result.
pub fn card_gradient_stops(theme: &Theme) -> (Hsla, Hsla) {
    (
        token_color(theme, "card-top"),
        token_color(theme, "card-bottom"),
    )
}

/// The `--card-bg` overlay as a GPUI linear gradient (CSS 180deg = top→bottom).
pub fn card_gradient(theme: &Theme) -> gpui::Background {
    let (top, bottom) = card_gradient_stops(theme);
    linear_gradient(
        180.0,
        linear_color_stop(top, 0.0),
        linear_color_stop(bottom, 1.0),
    )
}

/// Map a design radius through the surface zoom (`16 → 12.8` at main zoom 0.8).
pub fn glass_card_radius(metrics: Metrics, radius_design: f32) -> f32 {
    if radius_design.is_finite() {
        metrics.s(radius_design).max(0.0)
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Glass card / panel
// ---------------------------------------------------------------------------

/// Glass card: baked card backdrop + `--card-bg` gradient + hairline + highlight.
///
/// `textures.card_bg` is sampled with
/// `paint_image(bounds = card, image_bounds = window, corner_radii = radius)` so
/// the blurred, saturated backdrop is cropped from the correct window position.
/// `window_size` must be in **logical** pixels (device-window size / scale).
///
/// `radius_design` is scaled by `metrics`. The child fills the card and is drawn
/// above the gradient; the card itself has no intrinsic size, so the caller sets
/// width/height.
pub fn glass_card(
    theme: &Theme,
    metrics: Metrics,
    textures: &GlassTextures,
    window_size: (f32, f32),
    radius_design: f32,
    child: impl IntoElement,
) -> impl IntoElement {
    let lift = metrics.s(CARD_LIFT_PX);
    let edge_hover = token_color(theme, "card-line-hover");
    glass_card_static(theme, metrics, textures, window_size, radius_design, child).hover(
        move |style| {
            style
                .border_color(edge_hover)
                .top(px(-lift))
                .shadow(vec![inset_highlight(metrics, edge_hover)])
        },
    )
}

/// The static card paint used by [`glass_card`].
pub fn glass_card_static(
    theme: &Theme,
    metrics: Metrics,
    textures: &GlassTextures,
    window_size: (f32, f32),
    radius_design: f32,
    child: impl IntoElement,
) -> Div {
    textured_card(
        ControlStyle::new(*theme, metrics),
        textures,
        window_size,
        radius_design,
        card_gradient(theme),
        child,
    )
    .shadow(vec![inset_highlight(
        metrics,
        token_color(theme, "card-line"),
    )])
}

/// Photo and empty photo cards: theme-specific `--pcard-bg` over the baked glass,
/// with the `--card-shadow` highlight painted above the texture and gradient.
pub fn photo_card_surface(
    id: impl Into<ElementId>,
    style: ControlStyle,
    textures: &GlassTextures,
    window_size: (f32, f32),
    child: impl IntoElement,
) -> impl IntoElement {
    let radius_design = style.tokens().r_panel();
    let id = id.into();
    let overlay_id = id.clone();
    let line = style.px(CARD_LINE_PX);
    let radius = style.px(radius_design);
    let edge = style.tokens().color("card-line");
    let edge_hover = style.tokens().color("card-line-hover");
    let base_shadow = style.shadows("card-shadow");
    let hover_shadow = style.shadows("card-shadow-hover");
    let overlay = hover_fade(id, 260.0, move |progress| {
        let mut shadow = base_shadow.clone();
        for (base, hover) in shadow.iter_mut().zip(&hover_shadow) {
            base.color = lerp_color(base.color.into(), hover.color.into(), progress).into();
        }
        div()
            .id(overlay_id.clone())
            .absolute()
            .inset_0()
            .rounded(radius)
            .border(line)
            .border_color(lerp_color(edge, edge_hover, progress))
            .shadow(shadow)
    });
    div()
        .relative()
        .child(
            textured_card(
                style,
                textures,
                window_size,
                radius_design,
                style.background("pcard-bg", "card"),
                child,
            )
            .border_color(Hsla::default()),
        )
        .child(overlay)
}

fn textured_card(
    style: ControlStyle,
    textures: &GlassTextures,
    window_size: (f32, f32),
    radius_design: f32,
    background_paint: gpui::Background,
    child: impl IntoElement,
) -> Div {
    let radius = glass_card_radius(style.metrics, radius_design);
    let line = style.metrics.s(CARD_LINE_PX);
    let edge = style.color("card-line");
    let image = textures.card_bg.clone();
    let background = canvas(
        move |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
            if f32::from(bounds.size.width) <= 0.0 || f32::from(bounds.size.height) <= 0.0 {
                return;
            }
            let image_bounds = Bounds {
                origin: point(px(0.0), px(0.0)),
                size: gpui_size(px(window_size.0.max(0.0)), px(window_size.1.max(0.0))),
            };
            if f32::from(image_bounds.size.width) <= 0.0
                || f32::from(image_bounds.size.height) <= 0.0
            {
                return;
            }
            let corners = Corners {
                top_left: px(radius),
                top_right: px(radius),
                bottom_right: px(radius),
                bottom_left: px(radius),
            };
            let _ = window.paint_image(bounds, image_bounds, corners, image, 0, false);
        },
    )
    .absolute()
    .inset_0();

    div()
        .relative()
        .rounded(px(radius))
        .border(px(line))
        .border_color(edge)
        .child(background)
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(px(radius))
                .bg(background_paint),
        )
        .child(div().relative().size_full().child(child))
}

/// Full-window wallpaper texture clipped to the window's rounded corners.
///
/// GPUI's `overflow_hidden()` clips children to **square** bounds
/// (`ContentMask` has no corner radii), so tiling the baked window texture with
/// a plain `<img>` child paints into the window's corner cutouts. Painting the
/// texture through `paint_image` with explicit radii — the same mechanism as
/// [`glass_card`] — keeps the corners transparent.
pub fn window_texture(
    image: std::sync::Arc<gpui::RenderImage>,
    window_size: (f32, f32),
    radius_design: f32,
    metrics: Metrics,
) -> impl IntoElement {
    let radius = glass_card_radius(metrics, radius_design);
    let width = window_size.0.max(0.0);
    let height = window_size.1.max(0.0);
    canvas(
        move |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
            if f32::from(bounds.size.width) <= 0.0 || f32::from(bounds.size.height) <= 0.0 {
                return;
            }
            let image_bounds = Bounds {
                origin: bounds.origin,
                size: gpui_size(px(width), px(height)),
            };
            if f32::from(image_bounds.size.width) <= 0.0
                || f32::from(image_bounds.size.height) <= 0.0
            {
                return;
            }
            let corners = Corners {
                top_left: px(radius),
                top_right: px(radius),
                bottom_right: px(radius),
                bottom_left: px(radius),
            };
            let _ = window.paint_image(bounds, image_bounds, corners, image, 0, false);
        },
    )
    .absolute()
    .inset_0()
}

fn inset_highlight(metrics: Metrics, color: Hsla) -> BoxShadow {
    BoxShadow::new(px(0.0), px(metrics.s(CARD_LINE_PX)), color).inset()
}


// ---------------------------------------------------------------------------
// Ring gauge
// ---------------------------------------------------------------------------

/// Pure arc geometry for [`ring_gauge`].
///
/// The old component maps directly onto the SVG arc flags used by
/// `PathBuilder::arc_to`: radius `(size − thickness)/2`, stroke
/// `min(thickness, size)`, `large_arc = |sweep| > 180`, `sweep_flag = sweep ≥ 0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ArcGeometry {
    /// Arc centre x (pixels).
    pub center_x: f32,
    /// Arc centre y (pixels).
    pub center_y: f32,
    /// Arc radius.
    pub radius: f32,
    /// Stroke width (`min(thickness, size)`).
    pub stroke_width: f32,
    /// Start angle in degrees.
    pub start_deg: f32,
    /// Sweep in degrees (negative = counter-clockwise).
    pub sweep_deg: f32,
    /// Start point.
    pub start: (f32, f32),
    /// End point.
    pub end: (f32, f32),
    /// SVG large-arc flag.
    pub large_arc: bool,
    /// SVG sweep flag.
    pub sweep_flag: bool,
}

/// Normalise an angle to `[0, 360)` for stable end-point comparison.
fn normalize_deg(deg: f32) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    let mut value = deg % 360.0;
    if value < 0.0 {
        value += 360.0;
    }
    value
}

fn polar(center_x: f32, center_y: f32, radius: f32, deg: f32) -> (f32, f32) {
    let radians = deg.to_radians();
    (
        center_x + radius * radians.cos(),
        center_y + radius * radians.sin(),
    )
}

/// Exact arc geometry from the old `BatteryRing` math.
pub fn ring_arc_geometry(size: f32, thickness: f32, start_deg: f32, sweep_deg: f32) -> ArcGeometry {
    let size = if size.is_finite() { size.max(0.0) } else { 0.0 };
    let thickness = if thickness.is_finite() {
        thickness.max(0.0)
    } else {
        0.0
    };
    let center = size / 2.0;
    let radius = ((size - thickness) / 2.0).max(0.1);
    let stroke_width = thickness.min(size).max(0.1);
    let start_deg = normalize_deg(start_deg);
    let sweep_deg = if sweep_deg.is_finite() {
        sweep_deg
    } else {
        0.0
    };
    ArcGeometry {
        center_x: center,
        center_y: center,
        radius,
        stroke_width,
        start_deg,
        sweep_deg,
        start: polar(center, center, radius, start_deg),
        end: polar(center, center, radius, start_deg + sweep_deg),
        large_arc: sweep_deg.abs() > 180.0,
        sweep_flag: sweep_deg >= 0.0,
    }
}

/// Sweep used for the progress arc: `sweep × clamp(level)/100`, `0` when null.
pub fn ring_progress_span(level: Option<f32>, sweep_deg: f32) -> f32 {
    let sweep = if sweep_deg.is_finite() {
        sweep_deg
    } else {
        0.0
    };
    match level {
        Some(value) if value.is_finite() => {
            let pct = value.clamp(0.0, 100.0);
            sweep * pct / 100.0
        }
        _ => 0.0,
    }
}

/// Gauge geometry, with the default sizing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RingGaugeSpec {
    /// Outer diameter in design pixels (scaled by `metrics`).
    pub size: f32,
    /// Ring stroke width in design pixels (scaled by `metrics`).
    pub thickness: f32,
    /// Start angle, default 150°.
    pub start_deg: f32,
    /// Total sweep, default 240° (the lower 240° of the circle).
    pub sweep_deg: f32,
    /// Draw the centred percentage text.
    pub show_text: bool,
    /// Family/weight for the percentage (size is `size × 0.28`, as in the old SVG).
    pub font: TextSpec,
}

impl Default for RingGaugeSpec {
    fn default() -> Self {
        Self {
            size: 72.0,
            thickness: 8.0,
            start_deg: 150.0,
            sweep_deg: 240.0,
            show_text: false,
            font: TextSpec::num().with_weight(FontWeight::MEDIUM),
        }
    }
}

/// Battery ring gauge drawn with stroked `PathBuilder` arcs.
///
/// Track always spans `start_deg..start_deg + sweep_deg` (omitted only for a
/// degenerate sweep, like the old `v-if="trackPath"`), progress spans
/// `sweep × level/100`. Text is `round(level)` at `size × 0.28`.
pub fn ring_gauge(
    theme: &Theme,
    metrics: Metrics,
    level: Option<f32>,
    color: impl Into<Hsla>,
    track: impl Into<Hsla>,
    spec: RingGaugeSpec,
) -> impl IntoElement {
    let color: Hsla = color.into();
    let track: Hsla = track.into();
    let ink = token_color(theme, "ink");
    let size = metrics.s(if spec.size.is_finite() {
        spec.size.max(0.0)
    } else {
        0.0
    });
    let thickness = metrics.s(if spec.thickness.is_finite() {
        spec.thickness.max(0.0)
    } else {
        0.0
    });
    let start = spec.start_deg;
    let sweep = spec.sweep_deg;

    let arcs = canvas(
        move |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _: &mut App| {
            if sweep.abs() >= 0.1 {
                paint_arc(bounds, size, thickness, start, sweep, track, window);
            }
            let span = ring_progress_span(level, sweep);
            if span.abs() >= 0.1 {
                paint_arc(bounds, size, thickness, start, span, color, window);
            }
        },
    )
    .absolute()
    .inset_0();

    let text_size = size * 0.28;
    let pct = level.filter(|value| value.is_finite());

    div()
        .relative()
        .flex_none()
        .size(px(size))
        .child(arcs)
        .when(spec.show_text && pct.is_some(), |gauge| {
            gauge.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(text_size))
                            .font_family(spec.font.family)
                            .font_weight(spec.font.weight)
                            .text_color(ink)
                            .child(format!("{}", pct.unwrap_or(0.0).round() as i32)),
                    ),
            )
        })
}

fn paint_arc(
    bounds: Bounds<Pixels>,
    size: f32,
    thickness: f32,
    start_deg: f32,
    sweep_deg: f32,
    color: Hsla,
    window: &mut Window,
) {
    let geometry = ring_arc_geometry(size, thickness, start_deg, sweep_deg);
    let origin = bounds.origin;
    let mut builder = PathBuilder::stroke(px(geometry.stroke_width)).with_style(PathStyle::Stroke(
        StrokeOptions {
            line_width: geometry.stroke_width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            miter_limit: 4.0,
        },
    ));
    builder.move_to(point(
        origin.x + px(geometry.start.0),
        origin.y + px(geometry.start.1),
    ));
    builder.arc_to(
        point(px(geometry.radius), px(geometry.radius)),
        px(0.0),
        geometry.large_arc,
        geometry.sweep_flag,
        point(origin.x + px(geometry.end.0), origin.y + px(geometry.end.1)),
    );
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

// ---------------------------------------------------------------------------
// Battery orb
// ---------------------------------------------------------------------------

/// Orb tone (`BatteryBand | 'none'`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrbTone {
    /// Healthy battery.
    Good,
    /// Medium battery.
    Mid,
    /// Low battery: stronger rings, glow and core blink.
    Low,
    /// No reading: three static, faint rings and a dimmed core.
    None,
}

/// Ring `(scale, opacity)` triples across the 0 / 1.3 / 2.6 s delays.
///
/// `None` returns the static composition from `.orb--none`; other tones sample
/// [`crate::motion::orb`] at `phase_ms` (no timers).
pub fn orb_ring_states(tone: OrbTone, phase_ms: f32) -> [(f32, f32); 3] {
    match tone {
        OrbTone::None => [(0.82, 0.28), (1.12, 0.20), (1.42, 0.12)],
        _ => {
            let frame: OrbFrame = orb(phase_ms);
            [
                (frame.rings[0].scale, frame.rings[0].opacity),
                (frame.rings[1].scale, frame.rings[1].opacity),
                (frame.rings[2].scale, frame.rings[2].opacity),
            ]
        }
    }
}

/// Core opacity: low tone blinks (`1 → .3 → 1` every 2.4 s), no-reading holds
/// the `.orb--none` 0.72, otherwise opaque.
pub fn orb_core_opacity(tone: OrbTone, phase_ms: f32) -> f32 {
    match tone {
        OrbTone::Low => orb(phase_ms).blink_opacity,
        OrbTone::None => 0.72,
        _ => 1.0,
    }
}

/// Approximate low-tone glow strength: drop-shadow 5→13 px mapped to a soft
/// translucent disc alpha (GPUI has no `drop-shadow` paint primitive).
pub fn orb_glow_alpha(tone: OrbTone, phase_ms: f32) -> f32 {
    if tone != OrbTone::Low {
        return 0.0;
    }
    let blur = orb(phase_ms).glow_blur_px;
    (((blur - 5.0) / 8.0).clamp(0.0, 1.0)) * 0.18 + 0.02
}

/// Ripple rings + lightning core, composed by the orb.
pub fn battery_orb(
    theme: &Theme,
    metrics: Metrics,
    tone: OrbTone,
    color: impl Into<Hsla>,
    size: f32,
    phase_ms: f32,
) -> impl IntoElement {
    battery_orb_with_rings(
        theme,
        metrics,
        tone,
        color.into(),
        size,
        phase_ms,
        orb_ring_states(tone, phase_ms),
    )
}

pub fn photo_card_orb(
    theme: &Theme,
    metrics: Metrics,
    tone: OrbTone,
    color: impl Into<Hsla>,
    size: f32,
    phase_ms: f32,
) -> impl IntoElement {
    let states = if tone == OrbTone::None {
        orb_ring_states(tone, phase_ms)
    } else {
        crate::motion::photo_card_rings(phase_ms).map(|ring| (ring.scale, ring.opacity))
    };
    battery_orb_with_rings(theme, metrics, tone, color.into(), size, phase_ms, states)
}

fn battery_orb_with_rings(
    theme: &Theme,
    metrics: Metrics,
    tone: OrbTone,
    color: Hsla,
    size: f32,
    phase_ms: f32,
    states: [(f32, f32); 3],
) -> impl IntoElement {
    let card_line = token_color(theme, "card-line");
    let size = if size.is_finite() { size.max(0.0) } else { 0.0 };
    let ring_color = match tone {
        OrbTone::None => color_mix(color, card_line, 0.45),
        OrbTone::Low => color_mix(color, card_line, 0.68),
        _ => color_mix(color, card_line, 0.52),
    };
    let mut root = div().relative().flex_none().size(px(size));

    // Glow sits behind the rings so the ripple strokes stay crisp.
    let glow = orb_glow_alpha(tone, phase_ms);
    if glow > 0.0 {
        let glow_size = size * 0.92;
        let offset = (size - glow_size) / 2.0;
        root = root.child(
            div()
                .absolute()
                .top(px(offset))
                .left(px(offset))
                .size(px(glow_size))
                .rounded_full()
                .bg(color.opacity(glow)),
        );
    }

    for (scale, opacity) in states {
        if opacity <= 0.0 {
            continue;
        }
        // CSS scales a fixed rounded-square border with `transform: scale()`.
        // Repainting a differently-sized quad each frame made the stroke crawl
        // across pixels; paint one cached SVG at the 1.6× ring ceiling and use
        // a paint-only transformation, exactly like the web transform.
        let max_ring = size * 1.6;
        let stroke_units = if max_ring > 0.0 {
            metrics.s(1.5) * 160.0 / max_ring
        } else {
            0.0
        };
        let svg_data = format!(
            concat!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">"#,
                r#"<rect x="{half:.3}" y="{half:.3}" width="{side:.3}" height="{side:.3}" "#,
                r#"rx="34" fill="none" stroke="currentColor" stroke-width="{stroke:.3}"/>"#,
                "</svg>"
            ),
            half = stroke_units / 2.0,
            side = 100.0 - stroke_units,
            stroke = stroke_units,
        );
        let transform = Transformation::scale(gpui_size(scale / 1.6, scale / 1.6))
            .with_alpha(opacity.clamp(0.0, 1.0));
        let offset = -(max_ring - size) / 2.0;
        root = root.child(
            div()
                .absolute()
                .top(px(offset))
                .left(px(offset))
                .size(px(max_ring))
                .child(
                    svg()
                        .data(svg_data.as_bytes())
                        .size_full()
                        .text_color(ring_color)
                        .with_transformation(transform),
                ),
        );
    }

    let core_size = size * 0.6;
    let core_offset = (size - core_size) / 2.0;
    root.child(
        div()
            .absolute()
            .top(px(core_offset))
            .left(px(core_offset))
            .size(px(core_size))
            .flex()
            .items_center()
            .justify_center()
            .opacity(orb_core_opacity(tone, phase_ms))
            .child(
                svg()
                    .data(ORB_BOLT_SVG.as_bytes())
                    .size(px(core_size))
                    .text_color(color),
            ),
    )
}

// ---------------------------------------------------------------------------
// Scroll view
// ---------------------------------------------------------------------------

/// Caller-owned scroll state. The primitive never starts timers; the caller
/// updates the offset and calls [`ScrollViewState::mark_scrolled`] when a wheel
/// event arrives, then passes `now_ms` to [`scroll_view`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollViewState {
    /// Current scroll offset in layout pixels (clamped by the geometry math).
    pub offset: f32,
    /// Content height in layout pixels.
    pub content_height: f32,
    /// Viewport height in layout pixels.
    pub viewport_height: f32,
    /// Absolute time (ms) until which the thumb stays visible.
    pub scroll_active_until_ms: f64,
}

impl ScrollViewState {
    /// New state for a viewport of `viewport_height` layout pixels.
    pub fn new(viewport_height: f32) -> Self {
        Self {
            viewport_height: viewport_height.max(0.0),
            ..Self::default()
        }
    }

    /// Set the content height (builder style).
    #[cfg(test)]
    pub fn with_content_height(mut self, content_height: f32) -> Self {
        self.content_height = content_height.max(0.0);
        self
    }

    /// Mark a scroll at `now_ms`; the thumb hides after [`SCROLL_HIDE_DELAY_MS`].
    pub fn mark_scrolled(&mut self, now_ms: f64) {
        if now_ms.is_finite() {
            self.scroll_active_until_ms = now_ms + SCROLL_HIDE_DELAY_MS;
        }
    }

    /// True while the thumb should be visible (overflowing and recently scrolled).
    #[cfg(test)]
    pub fn thumb_visible(&self, now_ms: f64) -> bool {
        self.content_height > self.viewport_height + 0.5 && now_ms < self.scroll_active_until_ms
    }

    /// Maximum offset (`content − viewport`, never negative).
    pub fn max_offset(&self) -> f32 {
        (self.content_height - self.viewport_height).max(0.0)
    }

    /// Clamp the offset into the legal range.
    pub fn clamp_offset(&mut self) {
        self.offset = self.offset.clamp(0.0, self.max_offset());
    }

    /// Set an absolute offset, clamped.
    pub fn set_offset(&mut self, offset: f32) {
        self.offset = if offset.is_finite() { offset } else { 0.0 };
        self.clamp_offset();
    }

    /// Add a wheel delta, clamped.
    pub fn scroll_by(&mut self, delta: f32) {
        if delta.is_finite() {
            self.set_offset(self.offset + delta);
        }
    }

    /// Thumb geometry for this state.
    pub fn thumb(&self) -> ScrollThumbGeometry {
        scroll_thumb_geometry(self.viewport_height, self.content_height, self.offset)
    }
}

/// Pure scrollbar math (content/viewport/offset), independent of GPUI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollThumbGeometry {
    /// True when the content overflows the viewport.
    pub visible: bool,
    /// Gutter width (`SCROLL_TRACK_PX`).
    pub track_width: f32,
    /// Thumb width (`SCROLL_THUMB_PX`).
    pub thumb_width: f32,
    /// Thumb height.
    pub thumb_height: f32,
    /// Thumb top offset inside the viewport.
    pub thumb_offset: f32,
    /// Clamped maximum scroll offset.
    pub max_offset: f32,
}

/// Thumb geometry from content, viewport and offset.
///
/// `thumb_height = viewport² / content` (clamped to the 12 px minimum and the
/// viewport) and `thumb_offset = (viewport − thumb_height) × offset / max_offset`.
pub fn scroll_thumb_geometry(
    viewport_height: f32,
    content_height: f32,
    offset: f32,
) -> ScrollThumbGeometry {
    let viewport = if viewport_height.is_finite() {
        viewport_height.max(0.0)
    } else {
        0.0
    };
    let content = if content_height.is_finite() {
        content_height.max(0.0)
    } else {
        0.0
    };
    let visible = content > viewport + 0.5;
    let max_offset = (content - viewport).max(0.0);
    if !visible {
        return ScrollThumbGeometry {
            visible: false,
            track_width: SCROLL_TRACK_PX,
            thumb_width: SCROLL_THUMB_PX,
            thumb_height: viewport,
            thumb_offset: 0.0,
            max_offset: 0.0,
        };
    }
    let natural = if content > 0.0 {
        viewport * viewport / content
    } else {
        viewport
    };
    let thumb_height = natural
        .clamp(SCROLL_MIN_THUMB_PX.min(viewport), viewport)
        .max(0.0);
    let travel = (viewport - thumb_height).max(0.0);
    let clamped_offset = if offset.is_finite() {
        offset.clamp(0.0, max_offset)
    } else {
        0.0
    };
    let thumb_offset = if max_offset > 0.0 {
        travel * (clamped_offset / max_offset)
    } else {
        0.0
    };
    ScrollThumbGeometry {
        visible,
        track_width: SCROLL_TRACK_PX,
        thumb_width: SCROLL_THUMB_PX,
        thumb_height,
        thumb_offset,
        max_offset,
    }
}

/// Convert a GPUI wheel delta to a content offset (positive scrolls down).
pub fn scroll_delta_px(delta: ScrollDelta) -> f32 {
    match delta {
        ScrollDelta::Pixels(delta) => {
            if f32::from(delta.y).is_finite() {
                -f32::from(delta.y)
            } else {
                0.0
            }
        }
        ScrollDelta::Lines(delta) => {
            if delta.y.is_finite() {
                -delta.y * SCROLL_LINE_PX
            } else {
                0.0
            }
        }
    }
}

/// Clipped scroll area with the VXE 4 px thumb / 8 px gutter.
///
/// `height_design` is the viewport height in design pixels (scaled by `metrics`);
/// `content` is laid out unconstrained and shifted by `state.offset`. The thumb
/// is drawn only while the content overflows and the state is still active.
pub fn scroll_view(
    theme: &Theme,
    metrics: Metrics,
    state: ScrollViewState,
    now_ms: f64,
    height_design: f32,
    content: impl IntoElement,
) -> impl IntoElement {
    build_scroll_view(theme, metrics, state, now_ms, height_design, content)
}

fn build_scroll_view(
    theme: &Theme,
    metrics: Metrics,
    state: ScrollViewState,
    now_ms: f64,
    height_design: f32,
    content: impl IntoElement,
) -> impl IntoElement {
    let viewport = metrics.s(height_design.max(0.0));
    let offset = if state.offset.is_finite() {
        state
            .offset
            .clamp(0.0, (state.content_height - viewport).max(0.0))
    } else {
        0.0
    };
    let geometry = scroll_thumb_geometry(viewport, state.content_height, offset);
    let thumb_color = token_color(theme, "thumb");
    let track = metrics.s(SCROLL_TRACK_PX);
    let thumb = metrics.s(SCROLL_THUMB_PX);

    let mut root = div()
        .relative()
        .w_full()
        .h(px(viewport))
        .overflow_hidden()
        .child(div().relative().top(px(-offset)).w_full().child(content));

    if geometry.visible
        && state.content_height > viewport + 0.5
        && now_ms < state.scroll_active_until_ms
    {
        root = root.child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(track))
                .bg(thumb_color.opacity(0.20))
                .child(
                    div()
                        .absolute()
                        .right(px((track - thumb) / 2.0))
                        .top(px(geometry.thumb_offset))
                        .w(px(thumb))
                        .h(px(geometry.thumb_height))
                        .rounded_full()
                        .bg(thumb_color),
                ),
        );
    }

    root
}

// ---------------------------------------------------------------------------
// Tracked text
// ---------------------------------------------------------------------------

/// One shaped glyph plus the advance to the next glyph and its vertical metrics.
struct TrackedGlyph {
    line: ShapedLine,
    advance: Pixels,
    ascent: Pixels,
    descent: Pixels,
}

/// Shaped tracked run: glyphs, total width, common baseline and line box.
struct TrackedRun {
    glyphs: Vec<TrackedGlyph>,
    width: Pixels,
    ascent: Pixels,
    line_height: Pixels,
}

impl TrackedRun {
    fn empty(size: f32) -> Self {
        Self {
            glyphs: Vec::new(),
            width: px(0.0),
            ascent: px(size.max(0.0)),
            line_height: px(size.max(0.0)),
        }
    }
}

/// Custom element that shapes every glyph separately and advances a pen.
///
/// This is the GPUI glyph-painting path the 4a text module anticipated:
/// `WindowTextSystem::shape_line` provides `ShapedLine::width()` and
/// `ShapedLine::paint`, so the only missing CSS feature (letter-spacing) is
/// reproduced by adding [`tracked_advance`] between glyphs.
struct TrackedTextElement {
    text: SharedString,
    spec: TextSpec,
    tracking_em: f32,
    color: Hsla,
}

impl Element for TrackedTextElement {
    type RequestLayoutState = TrackedRun;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let run = shape_tracked_run(&self.text, self.spec, self.tracking_em, self.color, window);
        let mut style = Style::default();
        style.size.width = run.width.into();
        style.size.height = run.line_height.into();
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, run)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _run: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        run: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut x = bounds.origin.x;
        let baseline = bounds.origin.y + run.ascent;
        for glyph in &run.glyphs {
            let line_height = glyph.ascent + glyph.descent;
            let _ = glyph.line.paint(
                point(x, baseline - glyph.ascent),
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            x += glyph.advance;
        }
    }
}

#[derive(Clone)]
struct CachedGlyph {
    line: ShapedLine,
    width: f32,
    ascent: f32,
    descent: f32,
}

type GlyphKey = (char, usize, u32, u32, u32);

thread_local! {
    static GLYPH_CACHE: RefCell<HashMap<GlyphKey, CachedGlyph>> = RefCell::new(HashMap::new());
}

fn color_bits(color: Hsla) -> u32 {
    let rgba: gpui::Rgba = color.into();
    (u32::from((rgba.r * 255.0).round() as u8) << 24)
        | (u32::from((rgba.g * 255.0).round() as u8) << 16)
        | (u32::from((rgba.b * 255.0).round() as u8) << 8)
        | u32::from((rgba.a * 255.0).round() as u8)
}

fn shape_tracked_run(
    text: &str,
    spec: TextSpec,
    tracking_em: f32,
    color: Hsla,
    window: &mut Window,
) -> TrackedRun {
    let size = if spec.size.is_finite() {
        spec.size.max(0.0)
    } else {
        0.0
    };
    let count = text.chars().count();
    if size <= 0.0 || count == 0 {
        return TrackedRun::empty(size);
    }

    let style = TextStyle {
        font_family: spec.family.into(),
        font_size: px(size).into(),
        font_weight: spec.weight,
        color,
        ..TextStyle::default()
    };
    let family_key = spec.family.as_ptr() as usize;
    let color_key = color_bits(color);

    let mut glyphs = Vec::with_capacity(count);
    let mut width = 0.0f32;
    let mut ascent = 0.0f32;
    let mut descent = 0.0f32;
    for (index, ch) in text.chars().enumerate() {
        let key: GlyphKey = (
            ch,
            family_key,
            size.to_bits(),
            spec.weight.0.to_bits(),
            color_key,
        );
        let cached = GLYPH_CACHE.with_borrow(|cache| cache.get(&key).cloned());
        let glyph = match cached {
            Some(glyph) => glyph,
            None => {
                let glyph_text: SharedString = ch.to_string().into();
                let run = style.to_run(glyph_text.len());
                let line = window.text_system().shape_line(
                    glyph_text,
                    px(size),
                    std::slice::from_ref(&run),
                    None,
                );
                let glyph = CachedGlyph {
                    width: f32::from(line.width()),
                    ascent: f32::from(line.ascent),
                    descent: f32::from(line.descent),
                    line,
                };
                GLYPH_CACHE.with_borrow_mut(|cache| {
                    if cache.len() >= 512 {
                        cache.clear();
                    }
                    cache.insert(key, glyph.clone());
                });
                glyph
            }
        };
        let advance = tracked_advance(glyph.width, size, tracking_em, index, count);
        width += advance;
        ascent = ascent.max(glyph.ascent);
        descent = descent.max(glyph.descent);
        glyphs.push(TrackedGlyph {
            line: glyph.line,
            advance: px(advance),
            ascent: px(glyph.ascent),
            descent: px(glyph.descent),
        });
    }

    let line_height = (ascent + descent).max(0.0);
    TrackedRun {
        glyphs,
        width: px(width),
        ascent: px(ascent),
        line_height: px(if line_height > 0.0 { line_height } else { size }),
    }
}

/// Text shaped glyph-by-glyph with CSS-style letter spacing.
///
/// `spec` must already be scaled for the surface (`spec.scaled(metrics)`);
/// `tracking_em` is applied between glyphs only (no trailing tracking), matching
/// `TEXT-SPEC.md`. The element measures itself from the shaped glyph widths, so
/// no external width is needed.
pub fn tracked_text(
    text: impl Into<SharedString>,
    spec: TextSpec,
    tracking_em: f32,
    color: impl Into<Hsla>,
) -> impl IntoElement {
    TrackedTextElement {
        text: text.into(),
        spec,
        tracking_em: if tracking_em.is_finite() {
            tracking_em
        } else {
            0.0
        },
        color: color.into(),
    }
}

/// Width of a tracked run from measured advances: `Σ tracked_advance(aᵢ)`.
fn tracked_run_width(advances: &[f32], size: f32, tracking_em: f32) -> f32 {
    advances
        .iter()
        .enumerate()
        .map(|(index, advance)| tracked_advance(*advance, size, tracking_em, index, advances.len()))
        .sum()
}

/// Approximate tracked width for layout estimates before shaping exists.
///
/// Uses per-character advance estimates (ASCII ≈ 0.55 em, CJK ≈ 1 em,
/// whitespace ≈ 0.3 em). For pixel-exact width, shape the run (as
/// [`tracked_text`] does) or sum [`tracked_advance`] over real advances.
pub fn tracked_text_width(text: &str, spec: TextSpec, tracking_em: f32) -> f32 {
    let size = if spec.size.is_finite() {
        spec.size.max(0.0)
    } else {
        0.0
    };
    let advances: Vec<f32> = text
        .chars()
        .map(|ch| estimated_glyph_advance(ch, size))
        .collect();
    tracked_run_width(&advances, size, tracking_em)
}

fn estimated_glyph_advance(ch: char, size: f32) -> f32 {
    if ch.is_ascii_whitespace() {
        size * 0.3
    } else if (ch as u32) >= 0x2E80 {
        size
    } else if ch.is_ascii() {
        size * 0.55
    } else {
        size * 0.6
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{TRACK_BRAND, TRACK_LOGO, TrackedText};
    use vxe_core::surface::SurfaceId;

    fn approx(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "got {actual}, want {expected}"
        );
    }

    fn approx_pair(actual: (f32, f32), expected: (f32, f32)) {
        approx(actual.0, expected.0);
        approx(actual.1, expected.1);
    }

    #[test]
    fn ring_arc_geometry_matches_battery_ring() {
        let geometry = ring_arc_geometry(72.0, 8.0, 150.0, 240.0);
        approx(geometry.center_x, 36.0);
        approx(geometry.center_y, 36.0);
        approx(geometry.radius, 32.0);
        approx(geometry.stroke_width, 8.0);
        approx(geometry.start_deg, 150.0);
        approx(geometry.sweep_deg, 240.0);
        // 150° → (36 − 32·cos30, 36 + 32·sin30) = (8.2872, 52)
        approx_pair(geometry.start, (36.0 - 32.0 * 0.866_025_4, 52.0));
        // 390° ≡ 30° → (36 + 32·cos30, 52)
        approx_pair(geometry.end, (36.0 + 32.0 * 0.866_025_4, 52.0));
        assert!(geometry.large_arc, "240° needs the large-arc flag");
        assert!(geometry.sweep_flag, "positive sweep is clockwise");
    }

    #[test]
    fn ring_arc_flags_and_negative_sweep() {
        let geometry = ring_arc_geometry(72.0, 8.0, 150.0, -240.0);
        assert!(geometry.large_arc);
        assert!(!geometry.sweep_flag);
        approx_pair(geometry.end, (36.0, 4.0)); // 150 − 240 = −90° → top

        let half = ring_arc_geometry(72.0, 8.0, 150.0, 180.0);
        assert!(!half.large_arc, "exactly 180° stays on the small arc");

        let wrapped = ring_arc_geometry(72.0, 8.0, 390.0, 240.0);
        approx(wrapped.start_deg, 30.0);
        let base30 = ring_arc_geometry(72.0, 8.0, 30.0, 240.0);
        approx_pair(wrapped.start, base30.start);
    }

    #[test]
    fn ring_geometry_clamps_degenerate_inputs() {
        let tiny = ring_arc_geometry(4.0, 8.0, 150.0, 240.0);
        approx(tiny.radius, 0.1);
        approx(tiny.stroke_width, 4.0);

        let zero_stroke = ring_arc_geometry(72.0, 0.0, 150.0, 240.0);
        approx(zero_stroke.stroke_width, 0.1);
        approx(zero_stroke.radius, 36.0);

        let zero_size = ring_arc_geometry(0.0, 8.0, 150.0, 240.0);
        approx(zero_size.radius, 0.1);
        approx(zero_size.stroke_width, 0.1);
        approx(zero_size.center_x, 0.0);
    }

    #[test]
    fn ring_progress_span_clamps_level() {
        approx(ring_progress_span(None, 240.0), 0.0);
        approx(ring_progress_span(Some(50.0), 240.0), 120.0);
        approx(ring_progress_span(Some(-10.0), 240.0), 0.0);
        approx(ring_progress_span(Some(150.0), 240.0), 240.0);
        approx(ring_progress_span(Some(f32::NAN), 240.0), 0.0);
        approx(ring_progress_span(Some(100.0), -240.0), -240.0);
    }

    #[test]
    fn orb_ring_states_sample_the_ripple_delays() {
        let start = orb_ring_states(OrbTone::Good, 0.0);
        approx(start[0].0, 0.8);
        approx(start[0].1, 0.85);
        approx(start[1].0, 1.0);
        approx(start[1].1, 1.0);
        approx(start[2].1, 1.0);

        let second = orb_ring_states(OrbTone::Mid, 1300.0);
        approx(second[1].0, 0.8);
        approx(second[1].1, 0.85);

        let third = orb_ring_states(OrbTone::Low, 2600.0);
        approx(third[2].0, 0.8);
        approx(third[2].1, 0.85);
    }

    #[test]
    fn orb_endpoints_and_static_none() {
        let none = orb_ring_states(OrbTone::None, 9999.0);
        approx(none[0].0, 0.82);
        approx(none[0].1, 0.28);
        approx(none[2].0, 1.42);
        approx(none[2].1, 0.12);

        approx(orb_core_opacity(OrbTone::Low, 0.0), 1.0);
        approx(orb_core_opacity(OrbTone::Low, 1200.0), 0.3);
        approx(orb_core_opacity(OrbTone::None, 1200.0), 0.72);
        approx(orb_core_opacity(OrbTone::Good, 1200.0), 1.0);
        assert!(orb_glow_alpha(OrbTone::Good, 0.0) == 0.0);
        assert!(orb_glow_alpha(OrbTone::Low, 1200.0) > orb_glow_alpha(OrbTone::Low, 0.0));
    }

    #[test]
    fn scroll_thumb_math_follows_content_viewport_offset() {
        let top = scroll_thumb_geometry(100.0, 400.0, 0.0);
        assert!(top.visible);
        approx(top.max_offset, 300.0);
        approx(top.thumb_height, 25.0);
        approx(top.thumb_offset, 0.0);
        approx(top.track_width, 8.0);
        approx(top.thumb_width, 4.0);

        let middle = scroll_thumb_geometry(100.0, 400.0, 150.0);
        approx(middle.thumb_offset, 37.5);

        let bottom = scroll_thumb_geometry(100.0, 400.0, 9999.0);
        approx(bottom.thumb_offset, 75.0);

        let no_overflow = scroll_thumb_geometry(100.0, 100.0, 20.0);
        assert!(!no_overflow.visible);
        approx(no_overflow.thumb_height, 100.0);
        approx(no_overflow.thumb_offset, 0.0);
    }

    #[test]
    fn scroll_state_clamps_offset_and_fades() {
        let mut state = ScrollViewState::new(100.0).with_content_height(400.0);
        approx(state.max_offset(), 300.0);
        state.set_offset(120.0);
        approx(state.offset, 120.0);
        state.scroll_by(1000.0);
        approx(state.offset, 300.0);
        state.scroll_by(-1000.0);
        approx(state.offset, 0.0);

        state.mark_scrolled(1000.0);
        assert!(state.thumb_visible(1001.0));
        assert!(state.thumb_visible(1899.0));
        assert!(!state.thumb_visible(1900.0), "900 ms fade deadline");

        let mut no_overflow = ScrollViewState::new(100.0).with_content_height(50.0);
        no_overflow.mark_scrolled(0.0);
        assert!(!no_overflow.thumb_visible(1.0));
    }

    #[test]
    fn scroll_delta_converts_lines_and_pixels() {
        approx(
            scroll_delta_px(ScrollDelta::Pixels(point(px(0.0), px(12.5)))),
            -12.5,
        );
        approx(
            scroll_delta_px(ScrollDelta::Lines(point(0.0, 2.0))),
            -2.0 * SCROLL_LINE_PX,
        );
        approx(
            scroll_delta_px(ScrollDelta::Pixels(point(px(0.0), px(f32::NAN)))),
            0.0,
        );
    }

    #[test]
    fn tracked_advance_and_width_agree() {
        let bases = [10.0f32, 12.0, 14.0];
        let width = tracked_run_width(&bases, 30.0, TRACK_LOGO);
        // 36 + two gaps × 0.02 em × 30
        approx(width, 36.0 + 2.0 * TRACK_LOGO * 30.0);

        let single = tracked_run_width(&[10.0], 30.0, TRACK_LOGO);
        approx(single, 10.0);

        let negative = tracked_run_width(&[10.0, 10.0], 30.0, TRACK_BRAND);
        approx(negative, 20.0 + TRACK_BRAND * 30.0);
    }

    #[test]
    fn tracked_text_width_matches_tracked_text_extra() {
        let spec = TextSpec::title();
        let plain = tracked_text_width("VXE", spec, 0.0);
        let tracked = tracked_text_width("VXE", spec, TRACK_LOGO);
        let expected =
            TrackedText::new("VXE", spec.with_tracking(TRACK_LOGO)).extra_tracking_advance();
        approx(tracked - plain, expected);
        approx(tracked_text_width("", spec, TRACK_LOGO), 0.0);
        approx(
            tracked_text_width("星岚", spec, TRACK_BRAND) - tracked_text_width("星岚", spec, 0.0),
            TrackedText::new("星岚", spec.with_tracking(TRACK_BRAND)).extra_tracking_advance(),
        );
    }

    #[test]
    fn glass_radius_mapping_uses_surface_zoom() {
        approx(glass_card_radius(Metrics::main(1.0), 16.0), 12.8);
        approx(
            glass_card_radius(Metrics::surface(SurfaceId::Popup, 1.25), 16.0),
            20.0,
        );
        approx(glass_card_radius(Metrics::main(1.0), -4.0), 0.0);
        approx(glass_card_radius(Metrics::main(1.0), f32::NAN), 0.0);
        approx(Theme::dark().tokens.r_card(), 14.0);
    }

    #[test]
    fn card_gradient_uses_card_top_and_bottom() {
        for theme in [Theme::dark(), Theme::light()] {
            let (top, bottom) = card_gradient_stops(&theme);
            approx(top.a, token_color(&theme, "card-top").a);
            approx(bottom.a, token_color(&theme, "card-bottom").a);
            assert!(top.a > bottom.a, "the card tint fades downward");
        }
    }

    #[test]
    fn color_mix_matches_weighted_channels() {
        let red: Hsla = gpui::red();
        let blue: Hsla = gpui::blue();
        let mixed = color_mix(red, blue, 0.5);
        let rgba: gpui::Rgba = mixed.into();
        approx(rgba.r, 0.5);
        approx(rgba.g, 0.0);
        approx(rgba.b, 0.5);

        let opaque: gpui::Rgba = color_mix(red, blue, 2.0).into();
        let red_rgba: gpui::Rgba = red.into();
        approx(opaque.r, red_rgba.r);
        approx(opaque.g, red_rgba.g);
        approx(opaque.b, red_rgba.b);
    }
}

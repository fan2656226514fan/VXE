mod card;
mod motion;
mod readout;
mod rotate;

use super::{
    BatteryStatus, FONT_BODY, LineIconName, MainView, MarqueeActivity, Metrics, Snapshot, TextSpec,
    Theme, ThemeId, band_tone_rgba, bump_lift, card_display, card_icon, now_ms, page_height_design,
    photo_band_rgba, render_texture, statuses_for_display, summary_content_width, text_el,
    visible_ids,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Easing, Entity, FontWeight, Hsla, LineCap, LineJoin, MouseButton,
    MouseMoveEvent, MouseUpEvent, PathBuilder, PathStyle, StrokeOptions, Task, TimedTransformation,
    Transformation, Window, canvas, div, px, radians, svg,
};
use image::RgbaImage;
use motion::{Motion, Pose, slots};
use std::{
    cell::Cell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::Duration,
};
use vxe_core::ui_logic as logic;
use vxe_ui::veil::RefreshFx;

/// `Send` snapshot of one card's render inputs, for background theme pre-baking.
pub(super) struct BakeCard {
    pub status: BatteryStatus,
    pub saved: Option<crate::views::surfaces::inspector::InspectorDraft>,
    pub source: Option<Arc<RgbaImage>>,
}

/// Stamp identifying a pre-baked tile set: theme, card revision, density bits.
pub(super) type BakeStamp = (ThemeId, u64, u32);

/// A finished background tile set, ready for the foreground to adopt.
pub(super) type PrebakedTiles = (BakeStamp, HashMap<usize, TileSet>);

pub(super) struct TileSet {
    layers: Vec<Layer>,
    ripple: Option<gpui::Rgba>,
}

fn rgba(color: gpui::Rgba) -> image::Rgba<u8> {
    image::Rgba([color.r, color.g, color.b, color.a].map(|v| (v * 255.0).round() as u8))
}

fn gpui_rgba(color: image::Rgba<u8>) -> gpui::Rgba {
    gpui::Rgba {
        r: f32::from(color[0]) / 255.,
        g: f32::from(color[1]) / 255.,
        b: f32::from(color[2]) / 255.,
        a: f32::from(color[3]) / 255.,
    }
}

const RIPPLE_TILE: f32 = 161.6;

/// Ring SVG at the 1.6× orb ceiling; scene animation scales and fades it
/// without repainting the gallery view.
fn ripple_tile_svg() -> &'static str {
    static SVG: OnceLock<String> = OnceLock::new();
    SVG.get_or_init(|| {
        let outer = 86.0 * 1.6;
        let stroke = 1.5 * 1.6;
        let radius = 30.96 * 1.6 - stroke / 2.0;
        let inset = 12.0 + stroke / 2.0;
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {RIPPLE_TILE:.3} {RIPPLE_TILE:.3}"><rect x="{inset:.3}" y="{inset:.3}" width="{w:.3}" height="{w:.3}" rx="{radius:.3}" fill="none" stroke="currentColor" stroke-width="{stroke:.3}"/></svg>"#,
            w = outer - stroke,
        )
    })
}

fn ripple_ring_animation(
    pose_scale: f32,
    pose_angle: f32,
    delay_ms: f32,
    active_ms: f32,
    period_ms: f32,
) -> TimedTransformation {
    let turn = radians(pose_angle.to_radians());
    let start = Transformation::scale(gpui::size(pose_scale * 0.5, pose_scale * 0.5))
        .with_alpha(0.85)
        .with_rotation(turn);
    let end = Transformation::scale(gpui::size(pose_scale, pose_scale))
        .with_alpha(0.0)
        .with_rotation(turn);
    TimedTransformation::new(Duration::from_millis(period_ms.max(0.0) as u64))
        .from(start)
        .to(end)
        .with_easing(Easing::CubicBezier(0.2, 0.6, 0.4, 1.0))
        .with_active_duration(Duration::from_millis(active_ms.max(0.0) as u64))
        .with_start_delay(Duration::from_millis(delay_ms.max(0.0) as u64))
}

fn paint_card_ring(
    window: &mut Window,
    center: gpui::Point<gpui::Pixels>,
    angle_deg: f32,
    scale: f32,
    width: f32,
    height: f32,
    radius: f32,
    thickness: f32,
    color: Hsla,
) {
    let line = thickness * scale;
    if !line.is_finite() || line <= 0.0 {
        return;
    }
    let radius = radius.min(width * 0.5).min(height * 0.5).max(0.01);
    let half_w = width * 0.5;
    let half_h = height * 0.5;
    let k = radius * 0.552_284_8;
    let (sin, cos) = angle_deg.to_radians().sin_cos();
    let map = |x: f32, y: f32| {
        gpui::point(
            center.x + px((x * cos - y * sin) * scale),
            center.y + px((x * sin + y * cos) * scale),
        )
    };
    let mut builder = PathBuilder::stroke(px(line)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: line,
        line_cap: LineCap::Butt,
        line_join: LineJoin::Round,
        miter_limit: 4.0,
    }));
    builder.move_to(map(-half_w + radius, -half_h));
    builder.line_to(map(half_w - radius, -half_h));
    builder.cubic_bezier_to(
        map(half_w, -half_h + radius),
        map(half_w - radius + k, -half_h),
        map(half_w, -half_h + radius - k),
    );
    builder.line_to(map(half_w, half_h - radius));
    builder.cubic_bezier_to(
        map(half_w - radius, half_h),
        map(half_w, half_h - radius + k),
        map(half_w - radius + k, half_h),
    );
    builder.line_to(map(-half_w + radius, half_h));
    builder.cubic_bezier_to(
        map(-half_w, half_h - radius),
        map(-half_w + radius - k, half_h),
        map(-half_w, half_h - radius + k),
    );
    builder.line_to(map(-half_w, -half_h + radius));
    builder.cubic_bezier_to(
        map(-half_w + radius, -half_h),
        map(-half_w, -half_h + radius - k),
        map(-half_w + radius - k, -half_h),
    );
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_card_refresh(
    window: &mut Window,
    origin: gpui::Point<gpui::Pixels>,
    pose: Pose,
    m: Metrics,
    fx: RefreshFx,
) {
    if fx.glow <= 0.001 && fx.pulse.is_none() {
        return;
    }
    let scale = m.zoom * pose.scale;
    if scale <= 0.0 {
        return;
    }
    let center = origin + gpui::point(px(m.s(408.0 + pose.x)), px(m.s(pose.y)));
    if fx.glow > 0.001 {
        let halo = Hsla::from(gpui::Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.45 * fx.glow,
        });
        paint_card_ring(
            window,
            center,
            pose.angle,
            scale,
            card::W + 1.5,
            card::H + 1.5,
            card::RADIUS + 0.75,
            1.5,
            halo,
        );
        let border = Hsla::from(gpui::Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.85 * fx.glow,
        });
        paint_card_ring(
            window,
            center,
            pose.angle,
            scale,
            card::W - 1.0,
            card::H - 1.0,
            card::RADIUS - 0.5,
            1.0,
            border,
        );
    }
    if let Some((spread, alpha)) = fx.pulse
        && spread > 0.05
        && alpha > 0.001
    {
        let halo = Hsla::from(gpui::Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: alpha,
        });
        paint_card_ring(
            window,
            center,
            pose.angle,
            scale,
            card::W + spread,
            card::H + spread,
            card::RADIUS + spread * 0.5,
            spread,
            halo,
        );
    }
}

/// Assemble the painted layers of one card (shared by live render and pre-bake).
fn build_layers(images: card::Layers, density: f32) -> TileSet {
    let mut layers = Vec::with_capacity(4);
    layers.push(Layer::new(images.face, (-12., -12.), density, Part::Face));
    if let Some(art) = images.artwork {
        layers.push(Layer {
            image: art.image.clone(),
            origin: (0., 0.),
            size: art.size,
            part: Part::Photo(art.degrees),
        });
    }
    if let Some(link) = images.link {
        layers.push(Layer::new(link, images.link_origin, density, Part::Link));
    }
    layers.push(Layer::new(images.chip, images.chip_origin, density, Part::Chip));
    if let Some(title) = images.title {
        layers.push(Layer::new(
            title.image,
            (14., 16.),
            density,
            Part::Title {
                text_w: title.text_w,
                gap: title.gap,
                density,
            },
        ));
    }
    TileSet {
        layers,
        ripple: images.ripple.map(gpui_rgba),
    }
}

/// Bake every visible card's layers for `theme` on a background thread. Returns
/// `Send` layers (no `Rc`); the foreground wraps them when adopting.
pub(super) fn prebake_tiles(
    cards: Vec<BakeCard>,
    good: i32,
    warn: i32,
    band_colors: logic::BandColors,
    theme: ThemeId,
    density: f32,
) -> HashMap<usize, TileSet> {
    let tokens = super::theme_static(theme).tokens();
    let mut tiles = HashMap::new();
    for (index, card) in cards.iter().enumerate() {
        let fields = card_display(&card.status, good, warn);
        let tone = rgba(band_tone_rgba(
            fields.level,
            &card.status.colors,
            good,
            warn,
            &band_colors,
            tokens,
        ));
        let images = card::compose(
            &fields,
            card_icon(&card.status),
            card.saved.as_ref(),
            card.source.as_ref(),
            tone,
            tokens,
            density,
        );
        tiles.insert(index, build_layers(images, density));
    }
    tiles
}

pub(super) struct Gallery {
    motion: Motion,
    ids: Vec<String>,
    hover: Option<usize>,
    active: bool,
    timer: Option<Task<()>>,
    tiles: HashMap<usize, Rc<TileSet>>,
    stamp: Option<(ThemeId, u64, u32)>,
    readings: Vec<Reading>,
    readings_key: Option<ReadingsKey>,
    ids_key: Option<(u64, String)>,
    density: f32,
    direction: i32,
    notice: Option<(i32, f64)>,
    notice_timer: Option<Task<()>>,
    reduced: bool,
}

impl Default for Gallery {
    fn default() -> Self {
        Self {
            motion: Motion::default(),
            ids: Vec::new(),
            hover: None,
            active: false,
            timer: None,
            tiles: HashMap::new(),
            stamp: None,
            readings: Vec::new(),
            readings_key: None,
            ids_key: None,
            density: 0.,
            direction: -1,
            notice: None,
            notice_timer: None,
            reduced: false,
        }
    }
}

#[derive(PartialEq)]
struct ReadingsKey {
    statuses_revision: u64,
    revision: u64,
    theme: ThemeId,
    good: i32,
    warn: i32,
    display_summary: String,
    photo_cards: usize,
    /// 卡片图片异步加载完成后 source 指针会变化，需纳入读数缓存键。
    media_fingerprint: u64,
}

fn media_fingerprint(snap: &Snapshot) -> u64 {
    let Some(cards) = snap.photo_cards.as_ref() else {
        return 0;
    };
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for (id, card) in cards.iter() {
        let ptr = card
            .media
            .as_ref()
            .and_then(|media| {
                media
                    .source
                    .borrow()
                    .as_ref()
                    .map(|source| std::sync::Arc::as_ptr(source) as usize)
            })
            .unwrap_or(0);
        for byte in id.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= ptr as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(PartialEq)]
struct Reading {
    source: Option<*const RgbaImage>,
    level: Option<f32>,
    chip: &'static str,
    color: gpui::Rgba,
    low: bool,
    link: String,
}

pub(super) struct Layer {
    image: std::sync::Arc<gpui::RenderImage>,
    origin: (f32, f32),
    size: (f32, f32),
    part: Part,
}

enum Part {
    Face,
    Photo(f32),
    Link,
    Chip,
    /// Wide marquee title texture; the visible 134×18 box samples a moving region.
    Title {
        text_w: f32,
        gap: f32,
        density: f32,
    },
}

impl Layer {
    fn new(mut pixels: RgbaImage, origin: (f32, f32), density: f32, part: Part) -> Self {
        let size = match part {
            Part::Face => (186., 267.),
            Part::Title { .. } => (134., 18.),
            _ => (
                pixels.width() as f32 / density,
                pixels.height() as f32 / density,
            ),
        };
        rotate::prepare(&mut pixels);
        Self {
            image: render_texture(pixels),
            origin,
            size,
            part,
        }
    }

    fn transform(&self, angle: f32, inset: f32) -> (f32, f32, f32) {
        let shift = match self.part {
            Part::Photo(tilt) => return (0., 0., angle + tilt),
            Part::Face | Part::Title { .. } => 0.,
            Part::Link => inset.max(0.),
            Part::Chip => inset.min(0.),
        };
        let (x, y) = rotate::center((self.origin.0 + shift, self.origin.1), self.size, angle);
        (x, y, angle)
    }

    fn paint(
        &self,
        pose: Pose,
        origin: gpui::Point<gpui::Pixels>,
        m: Metrics,
        window: &mut Window,
        now: f64,
    ) {
        let (x, y, angle) = self.transform(pose.angle, pose.inset);
        let (w, h) = self.size;
        let scale = m.zoom * pose.scale;
        let rect = gpui::Bounds::new(
            origin
                + gpui::point(
                    px(m.s(408. + pose.x) + (x - w / 2.) * scale),
                    px(m.s(pose.y) + (y - h / 2.) * scale),
                ),
            gpui::size(px(w * scale), px(h * scale)),
        );
        let result = if let Part::Title {
            text_w,
            gap,
            density,
        } = self.part
        {
            // Loop seamlessly: strip = text + gap + text.
            const TITLE_SPEED: f32 = 22.0; // design px per second
            let cycle = (text_w + gap).max(1.0);
            let offset = if now > 0.0 {
                // `now` is epoch milliseconds (~1.8e12): convert only after the
                // modulo, since f32 loses sub-minute precision at that magnitude.
                ((now / 1000.0 * f64::from(TITLE_SPEED)) % f64::from(cycle)) as f32
            } else {
                0.0
            };
            let source = gpui::Bounds::new(
                gpui::point(offset * density, 0.0),
                gpui::size(134.0 * density, 18.0 * density),
            );
            window.paint_rotated_image_region(rect, angle.to_radians(), &self.image, source)
        } else {
            window.paint_rotated_image(rect, angle.to_radians(), &self.image)
        };
        if let Err(err) = result {
            eprintln!("[gallery] {err}");
        }
    }
}

fn drop_layers(layers: &[Layer], window: &mut Window) {
    for layer in layers {
        let _ = window.drop_image(layer.image.clone());
    }
}

impl Drop for Gallery {
    fn drop(&mut self) {
        card::clear_artwork();
    }
}

impl Gallery {
    fn clear(&mut self, window: &mut Window) {
        for (_, tile) in self.tiles.drain() {
            drop_layers(&tile.layers, window);
        }
    }
    pub(super) fn stop(&mut self, window: &mut Window) {
        let _ = window;
        self.timer = None;
        self.notice_timer = None;
        self.notice = None;
        self.active = false;
        self.motion.settle(self.ids.len());
        // Keep the baked card tiles cached: switching away and back reuses them
        // instead of re-composing every card synchronously during the transition.
        self.hover = None;
    }
    pub(super) fn step(&mut self, dir: i32) -> bool {
        if !self.active || self.ids.len() <= slots(self.ids.len()) {
            return false;
        }
        self.timer = None;
        self.motion.step(self.ids.len(), dir, now_ms());
        true
    }
    fn set_direction(&mut self, dir: i32, now: f64) {
        self.direction = dir;
        self.notice = Some((dir, now));
    }
    fn notice_dir(&self, now: f64) -> Option<i32> {
        self.notice
            .filter(|(_, at)| now - at < 3000.)
            .map(|(dir, _)| dir)
    }
    pub(super) fn update(
        &mut self,
        snap: &Snapshot,
        revision: u64,
        now: f64,
        reduced: bool,
        prebaked: Option<(BakeStamp, HashMap<usize, TileSet>)>,
        window: &mut Window,
        cx: &mut Context<MainView>,
    ) {
        let ids_key_changed = self.ids_key.as_ref().is_none_or(|(rev, display)| {
            *rev != snap.statuses_revision || display != &snap.display_summary
        });
        if ids_key_changed {
            let ids = visible_ids(&snap.statuses, &snap.display_summary);
            self.ids_key = Some((snap.statuses_revision, snap.display_summary.clone()));
            if ids != self.ids {
                let old = self.ids.get(
                    (self.motion.pos.round() as isize)
                        .rem_euclid(self.ids.len().max(1) as isize)
                        as usize,
                );
                let paused = self.motion.paused && ids.len() >= 4;
                self.motion = Motion::default();
                self.motion.paused = paused;
                self.motion.pos = ids.iter().position(|id| Some(id) == old).unwrap_or(0) as f32;
                self.timer = None;
                self.ids = ids;
                self.hover = None;
                self.clear(window);
            }
        }
        let n = self.ids.len();
        self.active = true;
        let density =
            (Metrics::main(snap.ui_scale).zoom * window.scale_factor() * 1.5).clamp(1.25, 2.5);
        let stamp = (snap.theme, revision, density.to_bits());
        if self.stamp != Some(stamp) {
            self.clear(window);
            self.stamp = Some(stamp);
            self.density = density;
            // Adopt the background pre-bake when it matches this exact stamp.
            if let Some((pre_stamp, tiles)) = prebaked
                && pre_stamp == stamp
            {
                self.tiles = tiles
                    .into_iter()
                    .map(|(index, tile)| (index, Rc::new(tile)))
                    .collect();
            }
        }
        let tokens = super::theme_static(snap.theme).tokens();
        let photo_cards = snap
            .photo_cards
            .as_ref()
            .map_or(0, |cards| std::rc::Rc::as_ptr(cards) as usize);
        let media_fingerprint = media_fingerprint(snap);
        let readings_changed = self.readings_key.as_ref().is_none_or(|key| {
            key.statuses_revision != snap.statuses_revision
                || key.revision != revision
                || key.theme != snap.theme
                || key.good != snap.good
                || key.warn != snap.warn
                || key.display_summary != snap.display_summary
                || key.photo_cards != photo_cards
                || key.media_fingerprint != media_fingerprint
        });
        if readings_changed {
            let readings: Vec<_> = snap
                .statuses
                .iter()
                .filter(|s| super::is_shown(s, &snap.display_summary))
                .map(|s| {
                    let source = snap
                        .photo_cards
                        .as_ref()
                        .and_then(|c| c.get(&s.id))
                        .and_then(|c| c.media.as_ref())
                        .and_then(|m| m.source.borrow().as_ref().map(std::sync::Arc::as_ptr));
                    let fields = card_display(s, snap.good, snap.warn);
                    Reading {
                        source,
                        level: fields.level,
                        chip: fields.chip.text,
                        color: photo_band_rgba(fields.level, s, snap, tokens),
                        low: fields.low,
                        link: fields.link,
                    }
                })
                .collect();
            self.tiles.retain(|index, tile| {
                if self.readings.get(*index) == readings.get(*index) {
                    return true;
                }
                drop_layers(&tile.layers, window);
                false
            });
            self.readings = readings;
            self.readings_key = Some(ReadingsKey {
                statuses_revision: snap.statuses_revision,
                revision,
                theme: snap.theme,
                good: snap.good,
                warn: snap.warn,
                display_summary: snap.display_summary.clone(),
                photo_cards,
                media_fingerprint,
            });
        }
        self.reduced = reduced;
        if reduced && self.motion.moving() {
            self.motion.settle(n);
        }
        self.motion.tick(n, now);
        if self.motion.moving() {
            window.request_animation_frame();
        }
        if !self.motion.can_play(n) {
            self.timer = None;
        } else if self.timer.is_none() {
            self.timer = Some(cx.spawn_in(window, async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(3500))
                    .await;
                let _ = cx.update(|window, app| {
                    let _ = weak.update(app, |view, cx| {
                        let gallery = &mut view.gallery;
                        gallery.timer = None;
                        if window.is_visible()
                            && gallery.active
                            && gallery.motion.can_play(gallery.ids.len())
                        {
                            gallery.step(gallery.direction);
                            cx.notify();
                        }
                    });
                });
            }));
        }
    }
}

impl Gallery {
    pub(super) fn has_marquee(&self) -> bool {
        self.tiles
            .values()
            .any(|tile| tile.layers.iter().any(|l| matches!(l.part, Part::Title { .. })))
    }

    fn draw_card(
        &mut self,
        pose: Pose,
        status: &BatteryStatus,
        snap: &Snapshot,
        m: Metrics,
        now: f64,
    ) -> AnyElement {
        let density = self.density.max(1.);
        let mut pose = pose;
        pose.y += bump_lift(snap.refresh_fx.bump_weight());
        let refresh_fx = snap.refresh_fx;
        let tile = self
            .tiles
            .entry(pose.index)
            .or_insert_with(|| {
                let images = card::render(
                    status,
                    snap,
                    super::theme_static(snap.theme).tokens(),
                    density,
                );
                Rc::new(build_layers(images, density))
            })
            .clone();
        let layers = tile.clone();
        let mut card = div()
            .absolute()
            .inset_0()
            .opacity(pose.alpha)
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        for layer in layers.layers.iter() {
                            layer.paint(pose, bounds.origin, m, window, now);
                        }
                        paint_card_refresh(window, bounds.origin, pose, m, refresh_fx);
                    },
                )
                .size_full(),
            );
        if let Some(color) = tile.ripple && !self.reduced {
            let scale = m.zoom * pose.scale;
            let (sin, cos) = pose.angle.to_radians().sin_cos();
            let (rx, ry) = (-18.5 * sin, 18.5 * cos);
            let base = m.s(RIPPLE_TILE);
            let left = m.s(408. + pose.x) + rx * scale - base * 0.5;
            let top = m.s(pose.y) + ry * scale - base * 0.5;
            let svg_data = ripple_tile_svg();
            let mut rings = div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .size(px(base));
            for (delay_ms, active_ms, period_ms) in vxe_ui::motion::photo_card_ring_schedule() {
                let timed =
                    ripple_ring_animation(pose.scale, pose.angle, delay_ms, active_ms, period_ms);
                rings = rings.child(
                    div().absolute().inset_0().child(
                        svg()
                            .data(svg_data.as_bytes())
                            .size_full()
                            .text_color(color)
                            .with_timed_transformation(timed),
                    ),
                );
            }
            card = card.child(rings);
        }
        card.into_any_element()
    }

    pub(super) fn render(
        &mut self,
        snap: &Snapshot,
        theme: &'static Theme,
        metrics: Metrics,
        size: (f32, f32),
        view: &Entity<MainView>,
        window: &mut Window,
        marquee: &MarqueeActivity,
    ) -> AnyElement {
        let visible = statuses_for_display(&snap.statuses, &snap.display_summary);
        let n = visible.len();
        let tokens = theme.tokens();
        let width = summary_content_width(size.0, metrics, snap.sidebar_w);
        let height = page_height_design(size.1, metrics);
        let fit = (width / 816.).min(height / 624.).min(1.);
        let m = Metrics {
            zoom: metrics.zoom * fit,
            ..metrics
        };
        let p = |v| px(m.s(v));
        let poses = motion::frame(n, self.motion.pos, self.motion.speed);
        self.tiles.retain(|&index, tile| {
            if poses.iter().any(|p| {
                let d = index.abs_diff(p.index);
                d <= 1 || d == n - 1
            }) {
                return true;
            }
            drop_layers(&tile.layers, window);
            false
        });
        let origin = Rc::new(Cell::new(gpui::Point::<gpui::Pixels>::default()));
        let mut deck = div()
            .id("arc-deck")
            .relative()
            .w_full()
            .h(p(466.))
            .overflow_hidden();
        let now = if self.reduced { 0.0 } else { now_ms() };
        for pose in &poses {
            deck = deck.child(self.draw_card(*pose, &visible[pose.index], snap, m, now));
        }
        if n == 0 {
            deck = deck.flex().items_center().justify_center().child(text_el(
                "暂无可显示的设备",
                TextSpec::new(FONT_BODY, 18., FontWeight::NORMAL).scaled(m),
                tokens.ink2().into(),
            ));
        }
        let interactive = n > slots(n);
        if interactive {
            let press_view = view.clone();
            let press_origin = origin.clone();
            let press_poses = poses.clone();
            deck = deck.cursor_pointer().on_mouse_down(MouseButton::Left, move |e, _, cx| {
                let point = e.position - press_origin.get();
                let x = f32::from(point.x) / m.zoom - 408.;
                let y = f32::from(point.y) / m.zoom;
                let hit = press_poses
                    .iter()
                    .rev()
                    .find(|pose| pose.contains(x, y))
                    .map(|pose| pose.index);
                press_view.update(cx, |v, cx| {
                    v.gallery
                        .motion
                        .press(f32::from(e.position.x) / m.zoom, hit);
                    v.gallery.timer = None;
                    cx.notify();
                });
            });
        }
        let location = origin.clone();
        let move_view = view.clone();
        let move_poses = poses.clone();
        deck = deck.child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    location.set(bounds.origin);
                    let moved = move_view.clone();
                    let hovered = move_view.clone();
                    let hover_origin = origin.clone();
                    let hover_poses = move_poses.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                        if !phase.bubble() {
                            return;
                        }
                        if interactive && moved.read(cx).gallery.motion.dragging() {
                            moved.update(cx, |v, cx| {
                                if e.pressed_button == Some(MouseButton::Left) {
                                    v.gallery.motion.drag(f32::from(e.position.x) / m.zoom);
                                } else {
                                    v.gallery.motion.release(n, now_ms());
                                }
                                cx.notify();
                            });
                            return;
                        }
                        let point = e.position - hover_origin.get();
                        let x = f32::from(point.x) / m.zoom - 408.;
                        let y = f32::from(point.y) / m.zoom;
                        let hit = hover_poses
                            .iter()
                            .rev()
                            .find(|pose| pose.contains(x, y))
                            .map(|pose| pose.index);
                        hovered.update(cx, |v, cx| {
                            if v.gallery.hover != hit {
                                v.gallery.hover = hit;
                                cx.notify();
                            }
                        });
                    });
                    let released = move_view.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                        if interactive
                            && phase.bubble()
                            && e.button == MouseButton::Left
                            && released.read(cx).gallery.motion.dragging()
                        {
                            released.update(cx, |v, cx| {
                                v.gallery.motion.release(n, now_ms());
                                cx.notify();
                            });
                        }
                    });
                },
            )
            .absolute()
            .inset_0(),
        );
        let hover_tip = self.hover.and_then(|index| {
            let status = visible.get(index)?;
            let fields = card_display(status, snap.good, snap.warn);
            let name = snap
                .photo_cards
                .as_ref()
                .and_then(|cards| cards.get(&status.id))
                .filter(|appearance| !appearance.preview)
                .map_or(fields.model.as_str(), |appearance| {
                    appearance.draft.name.as_str()
                });
            let pose = poses.iter().find(|pose| pose.index == index)?;
            (!name.trim().is_empty()).then(|| (name.to_owned(), *pose))
        });
        let mut gallery = div()
            .id("arc-gallery")
            .relative()
            .w(p(816.))
            .h(p(588.))
            .child(deck)
            .child(readout::render(
                &visible,
                snap,
                theme,
                m,
                tokens,
                self.motion.pos,
                marquee,
            ));
        if let Some((name, pose)) = &hover_tip {
            let center = 408.0 + pose.x;
            let top = (pose.y - 243.0 * pose.scale * 0.5 - 14.0).max(2.0);
            let width = (name.chars().count() as f32 * 7.2 + 22.0).clamp(48.0, 780.0);
            let left = (center - width / 2.0).clamp(4.0, 816.0 - width - 4.0).max(4.0);
            let tip_bg: Hsla = tokens.color("menu-solid").into();
            let tip_line: Hsla = tokens.color("card-line-hover").into();
            let tip_ink: Hsla = tokens.ink().into();
            gallery = gallery.child(
                div()
                    .id("arc-name-tip")
                    .absolute()
                    .left(p(left))
                    .top(p(top))
                    .px(p(9.))
                    .py(p(5.))
                    .rounded(p(8.))
                    .border_1()
                    .border_color(tip_line)
                    .bg(tip_bg)
                    .child(text_el(
                        name.clone(),
                        TextSpec::new(FONT_BODY, 12.0, FontWeight::NORMAL).scaled(m),
                        tip_ink,
                    )),
            );
        }
        if n > slots(n) {
            let notice = self.notice_dir(now_ms());
            for side in [-1, 1] {
                // The arrow points along the flow: left arrow flows left (+1).
                let dir = -side;
                let inset = if slots(n) == 2 { 32. } else { 189. };
                let left = if side < 0 { inset } else { 776. - inset };
                let action = view.clone();
                let glyph = vxe_ui::icons::line_svg(LineIconName::Chevron, m.s(18.));
                gallery =
                    gallery.child(
                        div()
                            .id(if side < 0 { "arc-prev" } else { "arc-next" })
                            .absolute()
                            .left(p(left))
                            .top(p(483.))
                            .size(p(40.))
                            .rounded_full()
                            .bg(tokens.color("card-hi"))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|el| el.bg(tokens.color("card")))
                            .child(
                                svg()
                                    .data(glyph.as_bytes())
                                    .size(p(18.))
                                    .text_color(tokens.ink2())
                                    .with_transformation(Transformation::rotate(radians(
                                        if side < 0 { std::f32::consts::PI } else { 0. },
                                    ))),
                            )
                            .on_click(move |_, window, cx| {
                                action.update(cx, |v, cx| {
                                    let now = now_ms();
                                    v.gallery.set_direction(dir, now);
                                    v.gallery.notice_timer =
                                        Some(cx.spawn_in(window, async move |weak, cx| {
                                            cx.background_executor()
                                                .timer(Duration::from_millis(3000))
                                                .await;
                                            let _ = cx.update(|_, app| {
                                                let _ = weak.update(app, |v, cx| {
                                                    if v.gallery.notice == Some((dir, now)) {
                                                        v.gallery.notice = None;
                                                        v.gallery.notice_timer = None;
                                                        cx.notify();
                                                    }
                                                });
                                            });
                                        }));
                                    v.gallery.step(dir);
                                    cx.notify();
                                })
                            }),
                    );
                if notice == Some(dir) {
                    gallery = gallery.child(
                        div()
                            .absolute()
                            .left(p(left - 50.))
                            .top(p(529.))
                            .w(p(140.))
                            .flex()
                            .justify_center()
                            .child(text_el(
                                direction_label(dir),
                                TextSpec::new(FONT_BODY, 12., FontWeight::NORMAL).scaled(m),
                                tokens.ink2().into(),
                            )),
                    );
                }
            }
        }
        let active =
            ((self.motion.pos + 0.5).floor() as isize).rem_euclid(n.max(1) as isize) as usize;
        let mut dots = div()
            .absolute()
            .bottom(p(0.))
            .left(p(0.))
            .w_full()
            .h(p(26.))
            .flex()
            .items_center()
            .justify_center();
        let ink: Hsla = tokens.ink2().into();
        let start = active.saturating_sub(20).min(n.saturating_sub(41));
        for i in start..(start + 41).min(n) {
            let focused = self.motion.focused(i, n);
            let action = view.clone();
            let width = if !focused {
                7.
            } else if slots(n) == 2 {
                16.
            } else {
                23.
            };
            dots = dots.child(
                div()
                    .id(gpui::ElementId::named_usize("arc-dot", i))
                    .h_full()
                    .px(p(4.))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .w(p(width))
                            .h(p(7.))
                            .rounded_full()
                            .bg(ink.opacity(if focused { 1. } else { 0.3 })),
                    )
                    .when(n > slots(n), |el| {
                        el.cursor_pointer().on_click(move |_, _, cx| {
                            action.update(cx, |v, cx| {
                                v.gallery.motion.select(i, n, now_ms());
                                v.gallery.timer = None;
                                cx.notify();
                            })
                        })
                    }),
            );
        }
        let footer = format!(
            "上次刷新 {} · 自动刷新 {} 秒",
            snap.last_refresh.as_deref().unwrap_or("--:--:--"),
            snap.refresh_seconds
        );
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .child(gallery.child(dots))
            .child({
                let style=TextSpec::new(FONT_BODY,11.5,FontWeight::NORMAL).scaled(m);
                let color:Hsla=tokens.ink3().into();
                div().absolute().bottom(p(8.)).left(p(0.)).right(p(0.)).flex().items_center().justify_between()
                    .child(text_el(footer,style,color))
                    .when(self.motion.paused && n>=4, |row|row.child(
                        div().flex().items_center().gap(p(5.)).child(
                            svg().data(br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect x="3.5" y="2" width="3" height="12" rx="1"/><rect x="9.5" y="2" width="3" height="12" rx="1"/></svg>"#).size(p(14.)).text_color(color)
                        ).child(text_el("轮播已暂停",style,color))
                    ))
            })
            .into_any_element()
    }
}

fn direction_label(dir: i32) -> &'static str {
    if dir < 0 {
        "轮播方向：从左向右"
    } else {
        "轮播方向：从右向左"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_picture_is_centered_on_the_whole_card() {
        for tilt in [26., -17.] {
            let art = Layer {
                image: render_texture(RgbaImage::new(8, 12)),
                origin: (0., 0.),
                size: (87., 111.),
                part: Part::Photo(tilt),
            };
            for angle in [-40., -0.3, 0., 22.5] {
                for inset in [-13., 0., 13.] {
                    assert_eq!(art.transform(angle, inset), (0., 0., angle + tilt));
                }
            }
        }
    }
    #[test]
    fn carousel_defaults_to_left_to_right() {
        assert_eq!(Gallery::default().direction, -1);
    }
    #[test]
    fn direction_notice_shows_on_every_press_and_expires_after_three_seconds() {
        let mut g = Gallery::default();
        g.set_direction(-1, 1000.);
        assert_eq!(g.notice_dir(1000.), Some(-1));
        assert_eq!(g.notice_dir(3999.), Some(-1));
        assert_eq!(g.notice_dir(4000.), None);
        g.set_direction(1, 5000.);
        assert_eq!(g.direction, 1);
        assert_eq!(g.notice_dir(5000.), Some(1));
        g.set_direction(1, 6000.);
        assert_eq!(g.notice_dir(6000.), Some(1));
        assert_eq!(g.notice_dir(9000.), None);
    }
    #[test]
    fn ripple_ring_svg_keeps_the_baked_geometry_and_animation_staggers() {
        let data = ripple_tile_svg();
        assert!(data.contains(r#"viewBox="0 0 161.600 161.600""#), "{data}");
        assert!(data.contains(r#"width="135.200""#), "{data}");
        assert!(data.contains(r#"rx="48.336""#), "{data}");
        assert!(data.contains(r#"stroke-width="2.400""#), "{data}");
        assert!(data.contains(r#"stroke="currentColor""#), "{data}");
        let first = ripple_ring_animation(1., 20., 0., 4000., 8000.);
        let second = ripple_ring_animation(1., 20., 2600., 4000., 8000.);
        assert_ne!(first, second);
    }
    #[test]
    fn arrows_point_along_the_flow() {
        assert_eq!(direction_label(1), "轮播方向：从右向左");
        assert_eq!(direction_label(-1), "轮播方向：从左向右");
    }
}

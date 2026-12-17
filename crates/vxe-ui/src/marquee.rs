//! Horizontally scrolling text for titles that overflow their container.
//!
//! [`marquee_text`] shapes the full string and, when it is wider than
//! `max_width`, clips it to the available box and scrolls it left at a constant
//! speed (looping seamlessly with a gap between copies). Views drive the
//! animation by reading [`MarqueeActivity::take`] each frame and requesting
//! another frame while it was true.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    App, Bounds, ContentMask, Element, ElementId, GlobalElementId, Hsla, InspectorElementId,
    IntoElement, LayoutId, Pixels, ShapedLine, SharedString, Style, TextAlign, TextStyle, Window,
    point, px,
};

use crate::text::TextSpec;

/// Pixels per second the title scrolls.
const SPEED: f64 = 22.0;
/// Blank gap between the two copies in the scroll loop.
const GAP_EM: f32 = 2.0;

/// Shared flag set during layout when a marquee is overflowing, so the owning
/// view knows it must keep repainting.
#[derive(Clone, Default)]
pub struct MarqueeActivity(Rc<Cell<bool>>);

impl MarqueeActivity {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read and clear the overflow flag.
    pub fn take(&self) -> bool {
        self.0.replace(false)
    }
}

struct Run {
    line: ShapedLine,
    text_w: Pixels,
    line_height: Pixels,
    overflow: bool,
    gap: Pixels,
}

/// Text that scrolls horizontally when it does not fit `max_width`.
pub fn marquee_text(
    text: impl Into<SharedString>,
    spec: TextSpec,
    color: impl Into<Hsla>,
    max_width: Pixels,
    line_height_em: f32,
    activity: &MarqueeActivity,
) -> impl IntoElement {
    MarqueeTextElement {
        text: text.into(),
        spec,
        color: color.into(),
        max_width,
        line_height_em,
        activity: activity.0.clone(),
    }
}

struct MarqueeTextElement {
    text: SharedString,
    spec: TextSpec,
    color: Hsla,
    max_width: Pixels,
    line_height_em: f32,
    activity: Rc<Cell<bool>>,
}

impl Element for MarqueeTextElement {
    type RequestLayoutState = Run;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let size = if self.spec.size.is_finite() {
            self.spec.size.max(0.0)
        } else {
            0.0
        };
        let style = TextStyle {
            font_family: self.spec.family.into(),
            font_size: px(size).into(),
            font_weight: self.spec.weight,
            color: self.color,
            ..TextStyle::default()
        };
        let run = style.to_run(self.text.len());
        let line = window
            .text_system()
            .shape_line(self.text.clone(), px(size), std::slice::from_ref(&run), None);
        let text_w = line.width();
        let line_height = line.ascent + line.descent;
        let max = self.max_width.max(px(1.0));
        let overflow = text_w > max;
        let visible_w = if overflow { max } else { text_w };
        let layout_height = px((size * self.line_height_em.max(1.0)).max(f32::from(line_height)));
        if overflow {
            self.activity.set(true);
        }
        let mut layout = Style::default();
        layout.size.width = visible_w.into();
        layout.size.height = layout_height.into();
        let layout_id = window.request_layout(layout, [], cx);
        (
            layout_id,
            Run {
                line,
                text_w,
                line_height,
                overflow,
                gap: px(size * GAP_EM),
            },
        )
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
        let y = bounds.origin.y + (bounds.size.height - run.line_height) / 2.0;
        if !run.overflow {
            let _ = run.line.paint(
                point(bounds.origin.x, y),
                run.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            return;
        }
        // Seamless loop: [text][gap] repeats; when offset reaches text+gap the
        // second copy sits exactly where the first started.
        let cycle = run.text_w + run.gap;
        let cycle_f = f32::from(cycle).max(1.0) as f64;
        let now = clock_ms();
        let offset = ((now / 1000.0 * SPEED) % cycle_f) as f32;
        let mask = ContentMask { bounds };
        window.with_content_mask(Some(mask), |window| {
            for copy in 0..2 {
                let x = bounds.origin.x - px(offset) + cycle * copy as f32;
                let _ = run.line.paint(
                    point(x, y),
                    run.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        });
    }
}

/// Monotonic milliseconds since first use (f64 avoids epoch precision loss).
fn clock_ms() -> f64 {
    use std::sync::OnceLock;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

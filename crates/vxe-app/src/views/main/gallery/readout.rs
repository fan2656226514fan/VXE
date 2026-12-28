use super::super::{
    BatteryStatus, Div, FONT_BODY, FONT_NUM, FontWeight, Hsla, MarqueeActivity, Metrics,
    RingGaugeSpec, Snapshot, TextSpec, Theme, Tokens, band_rgba, bump_lift, bumped_pct_color,
    card_display, div, logic, marquee_text, photo_band_rgba, px, ring_gauge, summary_figures_for,
    text_el,
};
use super::motion::{ease, slots};
use gpui::prelude::*;

fn display_name(status: &BatteryStatus, snap: &Snapshot) -> String {
    if let Some(card) = snap
        .photo_cards
        .as_ref()
        .and_then(|cards| cards.get(&status.id))
    {
        let name = card.draft.name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    let fields = card_display(status, snap.good, snap.warn);
    if fields.brand.is_empty() {
        fields.model
    } else {
        format!("{} {}", fields.brand, fields.model)
    }
}

fn detail(
    status: &BatteryStatus,
    snap: &Snapshot,
    m: Metrics,
    tokens: &'static Tokens,
    paired: bool,
    marquee: &MarqueeActivity,
) -> Div {
    let fields = card_display(status, snap.good, snap.warn);
    let model = display_name(status, snap);
    let p = |v| px(m.s(v));
    let ink: Hsla = tokens.ink().into();
    let ink3: Hsla = tokens.ink3().into();
    let tone: Hsla = photo_band_rgba(fields.level, status, snap, tokens).into();
    let mut meta = vec![fields.link.as_str()];
    if fields.ident != fields.link && fields.ident != "—" {
        meta.push(&fields.ident);
    }
    if fields.live {
        meta.push(fields.power);
    }
    meta.push(if fields.live {
        "在线"
    } else {
        fields.chip.text
    });
    if !fields.live && fields.level.is_some() && fields.chip.text != "缓存" {
        meta.push("缓存");
    }
    let title_size = if paired { 17.0 } else { 19.0 };
    let chip = || {
        div()
            .flex()
            .items_center()
            .rounded(px(m.s(6.0)))
            .px(px(m.s(7.0)))
            .py(px(m.s(3.0)))
            .gap(px(m.s(5.0)))
    };
    div()
        .w(p(360.))
        .flex()
        .flex_col()
        .items_center()
        .gap(p(5.))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .gap(p(8.))
                .child(
                    div().max_w(p(240.)).truncate().child(marquee_text(
                        model,
                        TextSpec::new(FONT_BODY, title_size, FontWeight::MEDIUM).scaled(m),
                        ink,
                        p(240.),
                        1.25,
                        marquee,
                    )),
                )
                .child(
                    chip()
                        .flex_none()
                        .bg(tone.opacity(0.12))
                        .child(div().size(p(6.)).rounded_full().bg(tone))
                        .child(text_el(
                            logic::percent(fields.level.map(f64::from)),
                            TextSpec::new(FONT_NUM, 12.0, FontWeight::SEMIBOLD).scaled(m),
                            tone,
                        )),
                ),
        )
        .child(
            text_el(
                meta.join("  ·  "),
                TextSpec::new(FONT_BODY, 11.5, FontWeight::NORMAL).scaled(m),
                ink3,
            )
            .max_w_full()
            .truncate(),
        )
}

pub(super) fn render(
    visible: &[BatteryStatus],
    snap: &Snapshot,
    theme: &'static Theme,
    m: Metrics,
    tokens: &'static Tokens,
    position: f32,
    marquee: &MarqueeActivity,
) -> Div {
    let stats = summary_figures_for(visible);
    let low_label = "最低电量".to_owned();
    let p = |v| px(m.s(v));
    let ink: Hsla = tokens.ink().into();
    let muted: Hsla = tokens.ink3().into();
    let tone: Hsla = band_rgba(stats.avg_level(), snap, tokens).into();
    let track: Hsla = tokens.color("track").into();
    let bump_w = snap.refresh_fx.bump_weight();
    let num_color = bumped_pct_color(ink, tokens.accent().into(), bump_w);
    let label = |s: String, size| {
        text_el(
            s,
            TextSpec::new(FONT_BODY, size, FontWeight::NORMAL).scaled(m),
            muted,
        )
    };
    let num = |s: String, size| {
        text_el(
            s,
            TextSpec::new(FONT_NUM, size, FontWeight::SEMIBOLD).scaled(m),
            num_color,
        )
        .relative()
        .top(p(bump_lift(bump_w)))
    };
    let dot = |color: gpui::Rgba, size: f32| div().flex_none().size(p(size)).rounded_full().bg(color);
    let divider = || div().flex_none().w(px(m.s(1.))).h(p(34.)).bg(muted.opacity(0.16));

    let mut row = div()
        .absolute()
        .top(p(0.))
        .left(p(0.))
        .w(p(816.))
        .h(p(555.))
        .child(
            div()
                .absolute()
                .top(p(372.))
                .left(p(0.))
                .w(p(816.))
                .h(p(96.))
                .flex()
                .items_center()
                .justify_center()
                .gap(p(26.))
                .child(
                    div()
                        .w(p(170.))
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(p(4.))
                        .child(label("在线设备".into(), 11.5))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(p(6.))
                                .child(dot(
                                    tokens.color(if stats.online > 0 { "good" } else { "gray" }),
                                    7.,
                                ))
                                .child(num(format!("{} / {}", stats.online, stats.total), 18.)),
                        ),
                )
                .child(divider())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(p(4.))
                        .child(
                            div()
                                .relative()
                                .size(p(80.))
                                .child(ring_gauge(
                                    theme,
                                    m,
                                    stats.avg_level(),
                                    tone,
                                    track,
                                    RingGaugeSpec {
                                        size: 80.,
                                        thickness: 6.0,
                                        start_deg: -90.,
                                        // A single arc with coincident endpoints degenerates; round caps close this gap.
                                        sweep_deg: 359.9,
                                        ..Default::default()
                                    },
                                ))
                                .child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            div()
                                                .relative()
                                                .child(num(
                                                    stats
                                                        .avg
                                                        .map_or_else(|| "--".into(), |v| v.to_string()),
                                                    24.,
                                                ))
                                                .child(
                                                    div()
                                                        .absolute()
                                                        .right(p(-11.))
                                                        .bottom(p(3.))
                                                        .child(label("%".into(), 11.)),
                                                ),
                                        ),
                                ),
                        )
                        .child(label("平均电量".into(), 11.)),
                )
                .child(divider())
                .child(
                    div()
                        .w(p(180.))
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(p(4.))
                        .child(label(low_label, 11.5).max_w(p(180.)).truncate())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(p(6.))
                                .child(dot(
                                    band_rgba(stats.min.map(|v| v as f32), snap, tokens),
                                    7.,
                                ))
                                .child(num(stats.min_text(), 18.)),
                        ),
                ),
        );
    let count = slots(visible.len());
    let active = (position + 0.5).floor();
    let fraction = position - active;
    let mut info = div()
        .absolute()
        .top(p(492. + fraction * 15.))
        .left(p(0.))
        .w_full()
        .flex()
        .justify_center()
        .items_center()
        .opacity((1. - ease((fraction.abs() - 0.18) / 0.32)).clamp(0., 1.));
    for slot in 0..count {
        let index = (active as isize + slot as isize).rem_euclid(visible.len() as isize) as usize;
        if slot > 0 {
            info = info.child(div().w(px(1.)).h(p(46.)).bg(muted.opacity(0.16)));
        }
        info = info.child(detail(&visible[index], snap, m, tokens, count == 2, marquee));
    }
    row = row.child(info);
    row
}

//! No document text, syntax or clipboard access. Draw a bounded set of bars
//! and the position of the current logical editor viewport.
use super::{label, Cmd, Face, Frame, Hit, Interact, Model, Rect, Text};
use crate::{
    minimap::{Paint, Viewport, LEVELS},
    theme::*,
};

pub(super) fn draw(f: &mut Frame, m: &Model, t: &mut Text, i: &Interact, paint: Paint<'_>) {
    let panel = f.layout.minimap;
    let geo = Viewport::new(f.layout, m.zoom, m.visible_rows(), m.first_row);
    let focused = m.overlay.is_none() && i.focus == Some(Cmd::MinimapFocus);
    f.scene.clip(panel);
    f.scene.box_(panel, 0., PANEL);
    f.scene
        .box_(Rect::new(panel.x, panel.y, 1., panel.h), 0., BORDER);
    label(
        t,
        &mut f.scene,
        panel.x + 8.,
        panel.y + 2.,
        panel.w - 16.,
        21.,
        Cmd::MinimapFocus.label(m.lang),
        Face::Medium,
        12.,
        SECONDARY,
    );
    let caption = match paint {
        Paint::Pending => m.lang.t("Preparing…", "Подготовка…", "生成中…"),
        Paint::Unavailable => m.lang.t("Unavailable", "Недоступно", "不可用"),
        Paint::Density(_) => m.lang.t("Approx. density", "Плотность ≈", "近似行密度"),
    };
    label(
        t,
        &mut f.scene,
        panel.x + 8.,
        panel.y + 21.,
        panel.w - 16.,
        14.,
        caption,
        Face::Ui,
        10.,
        MUTED,
    );

    f.scene.box_(geo.thumb, 2., HIGHLIGHT);
    if let Paint::Density(summary) = paint {
        const BAR: Ink = Ink::rgb(0x777e8a);
        f.scene.clip(geo.track);
        let dy = geo.track.h / geo.total.max(1) as f32;
        for (start, end, level) in summary.bands(geo.total).filter(|(_, _, v)| *v > 0) {
            let band_h = dy * (end - start) as f32;
            let height = (band_h * 0.64).clamp(1.0 / f.scene.scale, 3.);
            let y = geo.track.y + dy * start as f32 + (band_h - height) * 0.5;
            let width = geo.track.w * f32::from(level) / f32::from(LEVELS);
            f.scene
                .box_(Rect::new(geo.track.x, y, width, height), 0., BAR);
        }
        f.scene.clip(panel);
    }
    let mark = Ink(245, 185, 66, 162);
    f.scene.box_(
        Rect::new(geo.thumb.x, geo.thumb.y, 2., geo.thumb.h),
        0.,
        mark,
    );
    if focused {
        let r = panel.inset(2., 2.);
        for x in [r.x, r.right() - 1.] {
            f.scene.box_(Rect::new(x, r.y, 1., r.h), 0., AMBER);
        }
        for y in [r.y, r.bottom() - 1.] {
            f.scene.box_(Rect::new(r.x, y, r.w, 1.), 0., AMBER);
        }
    }
    f.scene.full_clip();
    if m.overlay.is_none() {
        f.hits.push(Hit {
            rect: geo.track,
            cmd: Cmd::MinimapFocus,
            enabled: m.can(Cmd::MinimapFocus) && geo.max_top > 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        layout::Layout,
        minimap::{Hub, Key, Plan},
        scene::Scene,
    };
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    #[test]
    #[ignore = "manual release timing of synthetic Carbon display-list generation"]
    fn perf_minimap_scene() {
        let mut m = Model::new();
        m.minimap = true;
        let lines = "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM\n".repeat(16_384);
        m.doc = forma_text::Document::from_bytes(lines.as_bytes()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut hub = Hub::new(move |r| {
            let _ = tx.send(r);
        });
        let key = Some(Key {
            tab: 1,
            generation: 1,
            fold_projection: 1,
        });
        let now = Instant::now();
        hub.observe(now, key);
        assert!(!hub.launch_due(now + Duration::from_secs(1), || {
            Some((m.doc.line_lengths(), Plan::new(m.doc.line_count(), Some)?))
        }));
        assert!(hub.accept(key, rx.recv_timeout(Duration::from_secs(2)).unwrap()));
        let paint = hub.paint(key);
        assert!(matches!(paint, Paint::Density(_)));
        let mut f = Frame {
            layout: Layout::new(1180., 740., true, m.doc.line_count()).with_minimap(true),
            animating: false,
            terminal_size: None,
            find_field: None,
            editor_capture: true,
            cell_step: 9.,
            review_max: 0,
            byte_cells: Vec::new(),
            hex_review: None,
            hex_receipt: None,
            scene: Scene::new(1180, 740, 1.),
            hits: Vec::new(),
            rows: Vec::new(),
            caret: Rect::default(),
        };
        let mut text = Text::new();
        let i = Interact::default();
        let mut data = Vec::new();
        for n in 0..110 {
            f.scene.quads.clear();
            f.hits.clear();
            text.begin();
            m.first_row = n * 117;
            let start = Instant::now();
            draw(&mut f, &m, &mut text, &i, paint);
            let elapsed = start.elapsed().as_nanos();
            assert!(f.scene.quads.len() >= 128 && f.scene.quads.len() < 220);
            if n >= 10 {
                data.push(elapsed);
            }
        }
        data.sort_unstable();
        println!(
            "synthetic minimap additional display-list generation n=100 ns: median={} p95={}",
            data[50], data[94]
        );
    }
}

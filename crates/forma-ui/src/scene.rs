use crate::{layout::Rect, theme::Ink};
/// An oriented rectangle in native pixels. The glyph mask and geometry share
/// the exact same transform, clipping and painter's order on both backends.
#[derive(Clone, Copy, Debug)]
pub struct Quad {
    pub center: [f32; 2],
    pub half: [f32; 2],
    pub dir: [f32; 2],
    pub radius: f32,
    pub clip: Rect,
    pub ink: Ink,
    /// Glyph atlas texel coordinates; None selects the rounded-box SDF.
    pub mask: Option<[u16; 4]>,
}
impl Quad {
    pub fn extent(self) -> Rect {
        let w = self.dir[0].abs() * self.half[0] + self.dir[1].abs() * self.half[1];
        let h = self.dir[1].abs() * self.half[0] + self.dir[0].abs() * self.half[1];
        Rect::new(self.center[0] - w, self.center[1] - h, 2. * w, 2. * h)
    }
}
pub struct Scene {
    pub w: u32,
    pub h: u32,
    pub scale: f32,
    pub quads: Vec<Quad>,
    clip: Rect,
}
impl Scene {
    pub fn new(w: u32, h: u32, scale: f32) -> Self {
        Self {
            w,
            h,
            scale,
            quads: Vec::with_capacity(1500),
            clip: Rect::new(0., 0., w as f32, h as f32),
        }
    }
    pub fn clip(&mut self, r: Rect) {
        self.clip =
            r.scaled(self.scale)
                .intersection(Rect::new(0., 0., self.w as f32, self.h as f32));
    }
    pub fn full_clip(&mut self) {
        self.clip = Rect::new(0., 0., self.w as f32, self.h as f32);
    }
    pub fn box_(&mut self, r: Rect, radius: f32, ink: Ink) {
        let r = r.scaled(self.scale);
        let x = r.x.round();
        let y = r.y.round();
        let w = r.right().round() - x;
        let h = r.bottom().round() - y;
        self.push(Quad {
            center: [x + w / 2., y + h / 2.],
            half: [w / 2., h / 2.],
            dir: [1., 0.],
            radius: (radius * self.scale).min(w / 2.).min(h / 2.),
            clip: self.clip,
            ink,
            mask: None,
        });
    }
    pub fn border(&mut self, r: Rect, radius: f32, width: f32, edge: Ink, fill: Ink) {
        self.box_(r, radius, edge);
        self.box_(r.inset(width, width), (radius - width).max(0.), fill);
    }
    pub fn line(&mut self, a: [f32; 2], b: [f32; 2], width: f32, ink: Ink) {
        let s = self.scale;
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let len = dx.hypot(dy);
        if len <= 0.01 {
            return;
        }
        self.push(Quad {
            center: [(a[0] + b[0]) * s / 2., (a[1] + b[1]) * s / 2.],
            half: [(len + width) * s / 2., width * s / 2.],
            dir: [dx / len, dy / len],
            radius: width * s / 2.,
            clip: self.clip,
            ink,
            mask: None,
        });
    }
    pub fn glyph(&mut self, x: f32, y: f32, uv: [u16; 4], ink: Ink) {
        let w = f32::from(uv[2]);
        let h = f32::from(uv[3]);
        self.push(Quad {
            center: [x + w / 2., y + h / 2.],
            half: [w / 2., h / 2.],
            dir: [1., 0.],
            radius: 0.,
            clip: self.clip,
            ink,
            mask: Some(uv),
        });
    }
    fn push(&mut self, q: Quad) {
        if q.half[0] > 0. && q.half[1] > 0. && q.clip.intersects(q.extent()) {
            self.quads.push(q);
        }
    }
}
// Original, compact 24-unit line icons. Each point is in the same design grid.
// Separate paths are split explicitly; glyph characters are never used as icons.
#[derive(Clone, Copy)]
pub enum Icon {
    Database,
    Terminal,
    Play,
    Stop,
    Test,
    Copy,
    Eraser,
    Brand,
    Folder,
    File,
    Save,
    Search,
    Undo,
    Redo,
    Keyboard,
    Globe,
    Panel,
    Chevron,
    LeftChevron,
    Down,
    Monitor,
    Code,
    Plus,
    Close,
}
pub fn icon(s: &mut Scene, k: Icon, r: Rect, c: Ink) {
    let n = r.w.min(r.h) / 24.;
    let pt = |p: (f32, f32)| {
        [
            r.x + (r.w - 24. * n) / 2. + n * p.0,
            r.y + (r.h - 24. * n) / 2. + n * p.1,
        ]
    };
    let mut path = |p: &[(f32, f32)]| {
        for q in p.windows(2) {
            s.line(pt(q[0]), pt(q[1]), 1.65 * n, c)
        }
    };
    match k {
        Icon::Database => {
            path(&[
                (4., 7.),
                (6., 4.),
                (12., 3.),
                (18., 4.),
                (20., 7.),
                (18., 10.),
                (12., 11.),
                (6., 10.),
                (4., 7.),
                (4., 17.),
                (6., 20.),
                (12., 21.),
                (18., 20.),
                (20., 17.),
                (20., 7.),
            ]);
            path(&[(4., 12.), (6., 15.), (12., 16.), (18., 15.), (20., 12.)]);
        }
        Icon::Terminal => {
            path(&[(3., 5.), (21., 5.), (21., 19.), (3., 19.), (3., 5.)]);
            path(&[(6., 9.), (9., 12.), (6., 15.)]);
            path(&[(12., 15.), (17., 15.)]);
        }
        Icon::Play => path(&[(6., 4.), (20., 12.), (6., 20.), (6., 4.)]),
        Icon::Stop => path(&[(5., 5.), (19., 5.), (19., 19.), (5., 19.), (5., 5.)]),
        Icon::Test => {
            path(&[
                (8., 3.),
                (16., 3.),
                (14., 3.),
                (14., 9.),
                (20., 19.),
                (19., 21.),
                (5., 21.),
                (4., 19.),
                (10., 9.),
                (10., 3.),
            ]);
            path(&[(8., 15.), (16., 15.)]);
        }
        Icon::Copy => {
            path(&[(5., 16.), (3., 16.), (3., 3.), (15., 3.), (15., 5.)]);
            path(&[(8., 7.), (20., 7.), (20., 21.), (8., 21.), (8., 7.)]);
        }
        Icon::Eraser => {
            path(&[
                (4., 14.),
                (13., 4.),
                (20., 10.),
                (11., 20.),
                (9., 20.),
                (4., 16.),
                (4., 14.),
            ]);
            path(&[(8., 11.), (15., 17.)]);
        }
        Icon::Brand => {
            path(&[(3., 20.), (3., 7.), (9., 3.), (20., 3.)]);
            path(&[(7., 18.), (7., 10.), (11., 7.), (18., 7.)]);
            path(&[(10., 14.), (15., 10.), (19., 10.)]);
        }
        Icon::Folder => path(&[
            (3., 7.),
            (3., 5.),
            (9., 5.),
            (11., 7.),
            (21., 7.),
            (21., 19.),
            (3., 19.),
            (3., 7.),
        ]),
        Icon::File => {
            path(&[
                (5., 3.),
                (14., 3.),
                (19., 8.),
                (19., 21.),
                (5., 21.),
                (5., 3.),
            ]);
            path(&[(14., 3.), (14., 8.), (19., 8.)]);
            path(&[(8., 13.), (15., 13.)]);
            path(&[(8., 16.), (13., 16.)]);
        }
        Icon::Save => {
            path(&[
                (4., 3.),
                (17., 3.),
                (21., 7.),
                (21., 21.),
                (3., 21.),
                (3., 3.),
                (4., 3.),
            ]);
            path(&[(7., 3.), (7., 9.), (16., 9.), (16., 3.)]);
            path(&[(7., 21.), (7., 14.), (17., 14.), (17., 21.)]);
        }
        Icon::Search => {
            let points: Vec<_> = (0..=20)
                .map(|i| {
                    let a = i as f32 * std::f32::consts::TAU / 20.;
                    (10. + 6.2 * a.cos(), 10. + 6.2 * a.sin())
                })
                .collect();
            path(&points);
            path(&[(15., 15.), (21., 21.)]);
        }
        Icon::Undo => {
            path(&[(8., 5.), (3., 10.), (8., 14.)]);
            path(&[(3., 10.), (14., 10.), (18., 11.), (20., 14.), (20., 18.)]);
        }
        Icon::Redo => {
            path(&[(16., 5.), (21., 10.), (16., 14.)]);
            path(&[(21., 10.), (10., 10.), (6., 11.), (4., 14.), (4., 18.)]);
        }
        Icon::Keyboard => {
            path(&[(2., 5.), (22., 5.), (22., 19.), (2., 19.), (2., 5.)]);
            for x in [6., 10., 14., 18.] {
                path(&[(x, 9.), (x + 0.3, 9.)]);
            }
            path(&[(8., 15.), (16., 15.)]);
        }
        Icon::Globe => {
            let circle: Vec<_> = (0..=24)
                .map(|i| {
                    let a = i as f32 * std::f32::consts::TAU / 24.;
                    (12. + 8.5 * a.cos(), 12. + 8.5 * a.sin())
                })
                .collect();
            path(&circle);
            path(&[(4., 12.), (20., 12.)]);
            path(&[
                (12., 4.),
                (9., 8.),
                (8., 12.),
                (9., 16.),
                (12., 20.),
                (15., 16.),
                (16., 12.),
                (15., 8.),
                (12., 4.),
            ]);
        }
        Icon::Panel => {
            path(&[(3., 4.), (21., 4.), (21., 20.), (3., 20.), (3., 4.)]);
            path(&[(9., 4.), (9., 20.)]);
        }
        Icon::LeftChevron => path(&[(15., 7.), (10., 12.), (15., 17.)]),
        Icon::Chevron => path(&[(9., 7.), (14., 12.), (9., 17.)]),
        Icon::Down => path(&[(7., 9.), (12., 14.), (17., 9.)]),
        Icon::Monitor => {
            path(&[(3., 4.), (21., 4.), (21., 16.), (3., 16.), (3., 4.)]);
            path(&[(12., 16.), (12., 20.)]);
            path(&[(8., 20.), (16., 20.)]);
        }
        Icon::Code => {
            path(&[(8., 6.), (3., 12.), (8., 18.)]);
            path(&[(16., 6.), (21., 12.), (16., 18.)]);
        }
        Icon::Plus => {
            path(&[(12., 5.), (12., 19.)]);
            path(&[(5., 12.), (19., 12.)]);
        }
        Icon::Close => {
            path(&[(6., 6.), (18., 18.)]);
            path(&[(18., 6.), (6., 18.)]);
        }
    }
}

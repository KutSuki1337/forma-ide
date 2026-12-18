//! Non-SHM X11 fallback: a full framebuffer may exceed the server's maximum
//! PutImage size. Split into complete scanline strips; never shrink the window,
//! skip a strip, or treat a failed request as a successful present.
use crate::{render::raster, scene::Scene, text::Text};
use std::error::Error;
use winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::xproto::{ConnectionExt, CreateGCAux, ImageFormat, ImageOrder, VisualClass},
    rust_connection::RustConnection,
};
type AnyErr = Box<dyn Error>;

#[derive(Clone, Copy)]
struct Format {
    masks: [u32; 3],
    bpp: usize,
    pad: usize,
    little: bool,
    opaque: u32,
}
impl Format {
    fn stride(self, w: usize) -> usize {
        (w * self.bpp).div_ceil(self.pad) * self.pad / 8
    }
    fn native(self) -> bool {
        self.bpp == 32
            && self.masks == [0xff0000, 0xff00, 0xff]
            && self.opaque == 0
            && self.little == cfg!(target_endian = "little")
    }
    fn pixel(self, val: u32) -> u32 {
        let input = [(val >> 16) & 255, (val >> 8) & 255, val & 255];
        self.masks
            .iter()
            .zip(input)
            .fold(self.opaque, |acc, (mask, value)| {
                let shift = mask.trailing_zeros();
                let part = ((u64::from(value) * u64::from(mask >> shift) + 127) / 255) as u32;
                acc | (part << shift)
            })
    }
    fn encode(self, src: &[u32], out: &mut [u8], width: usize, stride: usize) {
        let n = self.bpp / 8;
        for (src_row, row) in src.chunks_exact(width).zip(out.chunks_exact_mut(stride)) {
            for (&val, dst) in src_row.iter().zip(row.chunks_exact_mut(n)) {
                let p = self.pixel(val);
                if self.little {
                    dst.copy_from_slice(&p.to_le_bytes()[..n]);
                } else {
                    dst.copy_from_slice(&p.to_be_bytes()[4 - n..]);
                }
            }
        }
    }
}
/// Restrict each request to the smaller of the X server limit (with space for
/// BIG-REQUESTS framing/padding) and a bounded two-MiB staging buffer.
fn strip_rows(max_request: usize, stride: usize) -> Option<usize> {
    let bytes = max_request.checked_sub(64)?.min(2 * 1024 * 1024);
    (stride > 0 && stride <= bytes).then(|| bytes / stride)
}
pub(super) struct Tiles {
    conn: RustConnection,
    window: u32,
    gc: u32,
    depth: u8,
    fmt: Format,
    pixels: Vec<u32>,
    wire: Vec<u8>,
}
impl Tiles {
    pub fn new(window: &Window) -> Result<Self, AnyErr> {
        let id = match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(h) => u32::try_from(h.window)?,
            RawWindowHandle::Xcb(h) => h.window.get(),
            _ => return Err("not an X11 window".into()),
        };
        // Same user-selected DISPLAY and Xauthority as winit, no credentials in
        // logs. This independent connection targets the already-created window.
        let (conn, _) = x11rb::connect(None)?;
        let geom = conn.get_geometry(id)?.reply()?;
        let attrs = conn.get_window_attributes(id)?.reply()?;
        let setup = conn.setup();
        let visual = setup
            .roots
            .iter()
            .find(|r| r.root == geom.root)
            .and_then(|r| {
                r.allowed_depths
                    .iter()
                    .flat_map(|d| &d.visuals)
                    .find(|v| v.visual_id == attrs.visual)
            })
            .ok_or("missing visual")?;
        if visual.class != VisualClass::TRUE_COLOR {
            return Err("unsupported X11 visual".into());
        }
        let pix = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == geom.depth)
            .ok_or("missing X11 pixmap format")?;
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        if !matches!(pix.bits_per_pixel, 16 | 24 | 32)
            || !matches!(pix.scanline_pad, 8 | 16 | 32)
            || masks.iter().any(|m| {
                *m == 0 || {
                    let v = *m >> m.trailing_zeros();
                    v & (v.wrapping_add(1)) != 0
                }
            })
        {
            return Err("unsupported X11 pixel packing".into());
        }
        let fmt = Format {
            masks,
            bpp: usize::from(pix.bits_per_pixel),
            pad: usize::from(pix.scanline_pad),
            little: setup.image_byte_order == ImageOrder::LSB_FIRST,
            opaque: if geom.depth == 32 {
                !(masks[0] | masks[1] | masks[2])
            } else {
                0
            },
        };
        let gc = conn.generate_id()?;
        conn.create_gc(gc, id, &CreateGCAux::new())?.check()?;
        Ok(Self {
            conn,
            window: id,
            gc,
            depth: geom.depth,
            fmt,
            pixels: Vec::new(),
            wire: Vec::new(),
        })
    }
    pub fn draw(&mut self, s: &Scene, text: &Text, window: &Window) -> Result<(), AnyErr> {
        let w = u16::try_from(s.w)?;
        let h = u16::try_from(s.h)?;
        if w == 0 || h == 0 {
            return Ok(());
        }
        // Destination y fields in PutImage are i16, not u16.
        if h > i16::MAX as u16 {
            return Err("X11 window too tall".into());
        }
        let width = usize::from(w);
        let height = usize::from(h);
        let stride = self.fmt.stride(width);
        let rows = strip_rows(self.conn.maximum_request_bytes(), stride)
            .ok_or("X11 image row is too wide")?;
        let count = width.checked_mul(height).ok_or("frame too large")?;
        if count > 64 * 1024 * 1024 {
            return Err("frame too large".into());
        }
        if count > self.pixels.len() {
            self.pixels.try_reserve(count - self.pixels.len())?;
        }
        self.pixels.resize(count, 0);
        raster(s, &text.atlas, &mut self.pixels);
        let direct = self.fmt.native() && stride == width * 4;
        let mut pending = Vec::new();
        window.pre_present_notify();
        for y in (0..height).step_by(rows) {
            let height = rows.min(height - y);
            let src = &self.pixels[y * width..(y + height) * width];
            let bytes = if direct {
                bytemuck::cast_slice(src)
            } else {
                self.wire.resize(stride * height, 0);
                self.fmt.encode(src, &mut self.wire, width, stride);
                &self.wire
            };
            pending.push(self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                w,
                height as u16,
                0,
                y as i16,
                0,
                self.depth,
                bytes,
            )?);
        }
        self.conn.flush()?;
        for request in pending {
            request.check()?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wide_frames_split_safely() {
        for (w, h) in [(3440, 1440), (3840, 2160), (1366, 768)] {
            for max in [262_140usize, 16_777_212] {
                let stride = w * 4;
                let per = strip_rows(max, stride).unwrap();
                assert!(per >= 1 && per * stride + 64 <= max);
                let mut covered = 0;
                for y in (0..h).step_by(per) {
                    assert_eq!(y, covered);
                    covered += per.min(h - y);
                }
                assert_eq!(covered, h);
            }
        }
        assert_eq!(strip_rows(60, 40), None);
        assert_eq!(strip_rows(262140, 0), None);
    }
    #[test]
    fn packs_rgb565_and_24bit_big_endian() {
        let a = Format {
            masks: [0xf800, 0x07e0, 0x1f],
            bpp: 16,
            pad: 32,
            little: true,
            opaque: 0,
        };
        let mut buf = [0; 4];
        a.encode(&[0xFF8000], &mut buf, 1, a.stride(1));
        assert_eq!(buf, [0x00, 0xfc, 0, 0]);
        let b = Format {
            masks: [0xff0000, 0xff00, 0xff],
            bpp: 24,
            pad: 32,
            little: false,
            opaque: 0,
        };
        b.encode(&[0x123456], &mut buf, 1, b.stride(1));
        assert_eq!(buf, [0x12, 0x34, 0x56, 0]);
    }
}

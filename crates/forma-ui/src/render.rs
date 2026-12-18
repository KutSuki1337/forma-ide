use crate::{
    scene::Scene,
    text::{Text, ATLAS_SIZE},
};
use bytemuck::{Pod, Zeroable};
use std::borrow::Cow;
use std::num::NonZeroU32;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use winit::window::Window;
type ErrBox = Box<dyn std::error::Error>;

/// A recoverable surface retry is not a displayed frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Presentation {
    Presented,
    Retry,
}

pub enum Presenter {
    #[cfg(target_os = "linux")]
    X11Tiles(Box<crate::x11_tiles::Tiles>),
    Gpu(Box<Gpu>),
    Cpu(softbuffer::Surface<Arc<Window>, Arc<Window>>),
}
impl Presenter {
    pub fn new(window: Arc<Window>) -> Result<Self, ErrBox> {
        if std::env::var("FORMA_RENDERER").as_deref() != Ok("cpu") {
            match pollster::block_on(Gpu::new(window.clone())) {
                Ok(g) => return Ok(Self::Gpu(Box::new(g))),
                Err(_) => eprintln!("forma: GPU unavailable: switching to software rendering"),
            }
        }
        Self::cpu(window)
    }
    pub fn cpu(window: Arc<Window>) -> Result<Self, ErrBox> {
        let ctx = softbuffer::Context::new(window.clone())?;
        let surface = softbuffer::Surface::new(&ctx, window)?;
        eprintln!("forma: renderer=cpu");
        Ok(Self::Cpu(surface))
    }
    pub fn present(
        &mut self,
        scene: &Scene,
        text: &Text,
        window: &Window,
    ) -> Result<Presentation, ErrBox> {
        if scene.w == 0 || scene.h == 0 {
            return Ok(Presentation::Retry);
        }
        match self {
            Self::Gpu(g) => g.draw(scene, text, window),
            #[cfg(target_os = "linux")]
            Self::X11Tiles(v) => v
                .draw(scene, text, window)
                .map(|()| Presentation::Presented),
            Self::Cpu(surface) => {
                let sent = (|| -> Result<(), ErrBox> {
                    surface.resize(
                        NonZeroU32::new(scene.w).expect("positive width"),
                        NonZeroU32::new(scene.h).expect("positive height"),
                    )?;
                    let mut buf = surface.buffer_mut()?;
                    raster(scene, &text.atlas, &mut buf);
                    window.pre_present_notify();
                    buf.present()?;
                    Ok(())
                })();
                #[cfg(target_os = "linux")]
                if sent.is_err() {
                    // Without MIT-SHM, softbuffer 0.4 uses one PutImage, even
                    // for present_with_damage. Retry the *whole* scene via
                    // sized row strips, only on the failed native X11 path.
                    if let Ok(mut tiled) = crate::x11_tiles::Tiles::new(window) {
                        tiled.draw(scene, text, window)?;
                        *self = Self::X11Tiles(Box::new(tiled));
                        eprintln!("forma: renderer=cpu transport=x11-tiled");
                        return Ok(Presentation::Presented);
                    }
                }
                sent.map(|()| Presentation::Presented)
            }
        }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    p: [f32; 2],
    local: [f32; 2],
    extent: [f32; 2],
    uv: [f32; 2],
    clip: [f32; 4],
    params: [f32; 2],
    color: [u8; 4],
}
pub struct Gpu {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    group: wgpu::BindGroup,
    atlas: wgpu::Texture,
    generation: u64,
    verts: Vec<Vertex>,
    vb: wgpu::Buffer,
    capacity: u64,
    lost: Arc<AtomicBool>,
}
impl Gpu {
    async fn new(window: Arc<Window>) -> Result<Self, ErrBox> {
        let backends = wgpu::util::backend_bits_from_env().unwrap_or(wgpu::Backends::all());
        let inst = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        // In wgpu-core 0.19 a surface cannot be created if every HAL backend
        // failed to initialize (e.g. no Vulkan ICD). Guard before WSI so the
        // normal software presenter gets this case without a panic hook.
        if inst.enumerate_adapters(backends).is_empty() {
            return Err("no graphics adapters for the available backends".into());
        }
        let (w, h) = (
            window.inner_size().width.max(1),
            window.inner_size().height.max(1),
        );
        let surface = inst.create_surface(window)?;
        let options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        };
        let a = inst
            .request_adapter(&options)
            .await
            .ok_or("no compatible graphics adapter")?;
        let (device, queue) = a
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("Carbon device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_defaults()
                        .using_resolution(a.limits()),
                },
                None,
            )
            .await?;
        let lost = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&lost);
        device.set_device_lost_callback(move |_, _| {
            flag.store(true, Ordering::Release);
        });
        let mut config = surface
            .get_default_config(&a, w, h)
            .ok_or("adapter has no supported surface format")?;
        if let Some(fmt) = surface.get_capabilities(&a).formats.into_iter().find(|f| {
            matches!(
                f,
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
            )
        }) {
            config.format = fmt;
        }
        if w > device.limits().max_texture_dimension_2d
            || h > device.limits().max_texture_dimension_2d
        {
            return Err("surface too large for adapter".into());
        }
        surface.configure(&device, &config);
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Carbon glyph mask atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE as u32,
                height: ATLAS_SIZE as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph atlas layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("glyph atlas"),
            layout: &layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &atlas.create_view(&Default::default()),
                ),
            }],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Carbon pipeline layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let src = if config.format.is_srgb() {
            Cow::Owned(include_str!("carbon.wgsl").replacen("bool = false", "bool = true", 1))
        } else {
            Cow::Borrowed(include_str!("carbon.wgsl"))
        };
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Carbon UI shader"),
            source: wgpu::ShaderSource::Wgsl(src),
        });
        let attrs = wgpu::vertex_attr_array![0=>Float32x2,1=>Float32x2,2=>Float32x2,3=>Float32x2,4=>Float32x4,5=>Float32x2,6=>Unorm8x4];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Carbon painter"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs",
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &attrs,
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "fs",
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
        });
        let capacity = 256 * 1024;
        let vb = Self::buffer(&device, capacity);
        let info = a.get_info();
        eprintln!(
            "forma: renderer=wgpu backend={:?} type={:?}",
            info.backend, info.device_type
        );
        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            group,
            atlas,
            generation: 0,
            verts: Vec::new(),
            vb,
            capacity,
            lost,
        })
    }
    fn buffer(d: &wgpu::Device, len: u64) -> wgpu::Buffer {
        d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("visible carbon quads"),
            size: len,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }
    fn draw(&mut self, s: &Scene, t: &Text, window: &Window) -> Result<Presentation, ErrBox> {
        if self.lost.load(Ordering::Acquire) {
            return Err("GPU device lost".into());
        }
        if (s.w, s.h) != (self.config.width, self.config.height) {
            if s.w > self.device.limits().max_texture_dimension_2d
                || s.h > self.device.limits().max_texture_dimension_2d
            {
                return Err("surface exceeds GPU limit".into());
            }
            self.config.width = s.w;
            self.config.height = s.h;
            self.surface.configure(&self.device, &self.config);
        }
        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Lost) => {
                self.surface.configure(&self.device, &self.config);
                window.request_redraw();
                return Ok(Presentation::Retry);
            }
            Err(wgpu::SurfaceError::Timeout) => {
                window.request_redraw();
                return Ok(Presentation::Retry);
            }
            Err(e) => return Err(e.into()),
        };
        if t.generation != self.generation {
            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: &self.atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &t.atlas,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(ATLAS_SIZE as u32),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: ATLAS_SIZE as u32,
                    height: ATLAS_SIZE as u32,
                    depth_or_array_layers: 1,
                },
            );
            self.generation = t.generation;
        }
        self.verts.clear();
        self.verts.reserve(s.quads.len() * 6);
        for q in &s.quads {
            let uv = q.mask.unwrap_or([0; 4]);
            for (u, v) in [(0., 0.), (1., 0.), (0., 1.), (0., 1.), (1., 0.), (1., 1.)] {
                let lx = (2. * u - 1.) * q.half[0];
                let ly = (2. * v - 1.) * q.half[1];
                let xx = q.center[0] + q.dir[0] * lx - q.dir[1] * ly;
                let yy = q.center[1] + q.dir[1] * lx + q.dir[0] * ly;
                self.verts.push(Vertex {
                    p: [2. * xx / s.w as f32 - 1., 1. - 2. * yy / s.h as f32],
                    local: [lx, ly],
                    extent: q.half,
                    uv: [
                        f32::from(uv[0]) + u * f32::from(uv[2]),
                        f32::from(uv[1]) + v * f32::from(uv[3]),
                    ],
                    params: [q.radius, if q.mask.is_some() { 1. } else { 0. }],
                    clip: [q.clip.x, q.clip.y, q.clip.right(), q.clip.bottom()],
                    color: q.ink.bytes(),
                });
            }
        }
        let bytes = bytemuck::cast_slice(&self.verts);
        if bytes.len() as u64 > self.capacity {
            self.capacity = (bytes.len() as u64).next_power_of_two();
            self.vb = Self::buffer(&self.device, self.capacity);
        }
        if !bytes.is_empty() {
            self.queue.write_buffer(&self.vb, 0, bytes);
        }
        let target = frame.texture.create_view(&Default::default());
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Carbon frame"),
            });
        {
            let mut p = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Carbon paint"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            p.set_pipeline(&self.pipeline);
            p.set_bind_group(0, &self.group, &[]);
            p.set_vertex_buffer(0, self.vb.slice(..));
            p.draw(0..self.verts.len() as u32, 0..1);
        }
        self.queue.submit(Some(enc.finish()));
        window.pre_present_notify();
        frame.present();
        Ok(Presentation::Presented)
    }
}
/// CPU fallback, pixel centers + same rounded-box distance field as WGSL.
pub fn raster(s: &Scene, atlas: &[u8], buf: &mut [u32]) {
    buf.fill(0);
    for q in &s.quads {
        let r = q.extent().intersection(q.clip);
        let x0 = r.x.floor().max(0.) as usize;
        let y0 = r.y.floor().max(0.) as usize;
        let x1 = r.right().ceil().clamp(0., s.w as f32) as usize;
        let y1 = r.bottom().ceil().clamp(0., s.h as f32) as usize;
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        let rgb = u32::from(q.ink.0) << 16 | u32::from(q.ink.1) << 8 | u32::from(q.ink.2);
        // Large, completely opaque backgrounds avoid per-pixel distance math.
        if q.mask.is_none() && q.radius == 0. && q.dir == [1., 0.] && q.ink.3 == 255 {
            let (x0, x1) = (
                (r.x - 0.5).ceil().max(0.) as usize,
                (r.right() - 0.5).ceil().clamp(0., s.w as f32) as usize,
            );
            let (y0, y1) = (
                (r.y - 0.5).ceil().max(0.) as usize,
                (r.bottom() - 0.5).ceil().clamp(0., s.h as f32) as usize,
            );
            if x1 > x0 {
                for y in y0..y1 {
                    buf[y * s.w as usize + x0..y * s.w as usize + x1].fill(rgb);
                }
            }
            continue;
        }
        for y in y0..y1 {
            for x in x0..x1 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                if !q.clip.contains(px, py) {
                    continue;
                }
                let dx = px - q.center[0];
                let dy = py - q.center[1];
                let lx = dx * q.dir[0] + dy * q.dir[1];
                let ly = dy * q.dir[0] - dx * q.dir[1];
                if lx.abs() > q.half[0] || ly.abs() > q.half[1] {
                    continue;
                }
                let coverage = if let Some([u, v, w, h]) = q.mask {
                    let tx = (lx + q.half[0]).floor().clamp(0., f32::from(w - 1)) as usize;
                    let ty = (ly + q.half[1]).floor().clamp(0., f32::from(h - 1)) as usize;
                    u32::from(atlas[(usize::from(v) + ty) * ATLAS_SIZE + usize::from(u) + tx])
                } else if q.radius == 0. {
                    255
                } else {
                    let a = lx.abs() - q.half[0] + q.radius;
                    let b = ly.abs() - q.half[1] + q.radius;
                    let d = a.max(0.).hypot(b.max(0.)) + a.max(b).min(0.) - q.radius;
                    ((0.5 - d).clamp(0., 1.) * 255.).round() as u32
                };
                let alpha = (coverage * u32::from(q.ink.3) + 127) / 255;
                if alpha == 0 {
                    continue;
                }
                let dst = &mut buf[y * s.w as usize + x];
                if alpha == 255 {
                    *dst = rgb;
                } else {
                    let c = |shift: u32| {
                        let a = (rgb >> shift) & 255;
                        let b = (*dst >> shift) & 255;
                        ((a * alpha + b * (255 - alpha) + 127) / 255) << shift
                    };
                    *dst = c(16) | c(8) | c(0);
                }
            }
        }
    }
}

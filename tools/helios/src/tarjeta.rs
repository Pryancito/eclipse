//! The card itself: the device, the surface and the three pipelines.
//!
//! Everything that talks to wgpu is here, and everything that decides what a
//! scene looks like is not. The seam is [`crate::pintor_gpu::Cuadro`]: a
//! frame recorded as instances, with no GPU in it.

use std::ptr::NonNull;

use raw_window_handle::{
    RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
};
use wayland_client::{protocol::wl_surface::WlSurface, Connection, Proxy};

use crate::atlas::{celda_de, Estanteria};
use crate::escena::Escena;
use crate::estado::Estado;
use crate::medidas::Medidas;
use crate::pintor::{self, Lienzo};
use crate::pintor_gpu::{Cuadro, Forma, Letra, Paso, Vertice};

/// Side of the glyph atlas, in texels. A scene's text is tens of characters
/// at a handful of sizes; this holds hundreds of them at any size a scene
/// can name.
const ATLAS: u32 = 2048;

/// The atlas' blank corner: one texel of nothing, kept under a key no size
/// and no character can ever be, so that a glyph the face does not have has
/// somewhere harmless to point.
const BLANCO: (u32, char) = (0, '\0');

/// What is asked of the card: little, except for the size of a texture.
///
/// `downlevel_defaults` stops at 2048 pixels on a side, and a window is a
/// texture: maximised on a 2560 monitor it went over, and wgpu closed the
/// window. The size is asked for as large as the card itself says.
pub fn limites(suyos: wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::downlevel_defaults().using_resolution(suyos)
}

/// The card, the window's surface on it, and what it takes to draw a frame.
pub struct Grafico {
    dispositivo: wgpu::Device,
    /// Encendida, esta tarjeta ya no pinta mas y la ventana sigue por CPU.
    rota: std::sync::Arc<std::sync::atomic::AtomicBool>,
    cola: wgpu::Queue,
    superficie: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    formato: wgpu::TextureFormat,
    tuberia_formas: wgpu::RenderPipeline,
    tuberia_malla: wgpu::RenderPipeline,
    tuberia_letras: wgpu::RenderPipeline,
    vista: wgpu::Buffer,
    grupo_vista: wgpu::BindGroup,
    grupo_atlas: wgpu::BindGroup,
    textura_atlas: wgpu::Texture,
    estanteria: Estanteria,
    multimuestra: Option<wgpu::TextureView>,
    buf_formas: Buf,
    buf_vertices: Buf,
    buf_letras: Buf,
    cuadro: Cuadro,
    /// Los controles de LunUI, que llegan pintados: su tuberia, como se le da
    /// una imagen y la que hay ahora, con lo que mide.
    tuberia_capa: wgpu::RenderPipeline,
    disposicion_capa: wgpu::BindGroupLayout,
    capa: Option<(wgpu::Texture, wgpu::BindGroup, (u32, u32))>,
    /// What the card is, for the line Helios says when the window opens.
    pub nombre: String,
}

/// What came of asking the surface for somewhere to draw.
enum Marco {
    Hay(wgpu::SurfaceTexture),
    /// Not this time; the window is still there.
    Luego,
    /// The card has lost this window for good.
    Nunca,
}

/// A vertex buffer that grows and is never shrunk.
struct Buf {
    buffer: wgpu::Buffer,
    bytes: u64,
    uso: wgpu::BufferUsages,
}

impl Buf {
    fn nuevo(d: &wgpu::Device, bytes: u64) -> Self {
        let uso = wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST;
        Self {
            buffer: d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("helios"),
                size: bytes.max(256),
                usage: uso,
                mapped_at_creation: false,
            }),
            bytes: bytes.max(256),
            uso,
        }
    }

    /// Put `datos` in it, growing the buffer when the frame is bigger than
    /// any frame so far. A scene's size settles in the first frames and this
    /// stops being hit.
    fn escribe(&mut self, d: &wgpu::Device, q: &wgpu::Queue, datos: &[u8]) {
        if datos.is_empty() {
            return;
        }
        if datos.len() as u64 > self.bytes {
            self.bytes = (datos.len() as u64).next_power_of_two();
            self.buffer = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some("helios"),
                size: self.bytes,
                usage: self.uso,
                mapped_at_creation: false,
            });
        }
        q.write_buffer(&self.buffer, 0, datos);
    }
}

/// The attributes of one instance of a shape, for the vertex layout.
pub(crate) const ATRIBUTOS_FORMA: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
    0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Uint32
];
pub(crate) const ATRIBUTOS_MALLA: [wgpu::VertexAttribute; 2] =
    wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4];
pub(crate) const ATRIBUTOS_LETRA: [wgpu::VertexAttribute; 3] =
    wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4];

impl Grafico {
    /// Open the card for this window, or answer `None` and leave Helios with
    /// the CPU painter.
    ///
    /// Every step that can fail answers `None` with a line saying what it
    /// was: a person whose scenes went back to being drawn by the CPU has to
    /// be able to find out why without rebuilding anything.
    pub fn nuevo(conn: &Connection, sup: &WlSurface, w: u32, h: u32, dmabuf: bool) -> Option<Self> {
        if !dmabuf {
            // Say which global is missing, not just «no card»: this is the
            // one line that tells a person why the same binary draws on the
            // GPU under labwc and by CPU under nested Helios.
            eprintln!(
                "helios: this compositor offers no zwp_linux_dmabuf_v1, which is how a\n\
                 card hands over a frame, so the CPU painter draws this"
            );
            return None;
        }
        if !lunarbar::vtext::available() {
            // Without the vector face there are no glyph outlines to
            // rasterise, and the CPU painter has a bitmap fallback that this
            // one does not. Text is most of what a scene says.
            eprintln!("helios: no vector font here, so the CPU painter draws this");
            return None;
        }
        let instancia = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        // One card, the one `gpu::candidatos` chose. A card that is there
        // can still REFUSE to open -- his card 0 answered «Not enough memory
        // left.» on a machine where it had been painting hours before -- and
        // Helios does NOT then move to the next one on its own: his two 2060
        // SUPERs are not interchangeable, one of them computes wrong in the
        // SM 26, and a scene drawn there would look right and be wrong. The
        // CPU painter is slower and honest. What the message does is name
        // the other card, so the choice is his.
        let mut ultimo = String::new();
        for (adaptador, nombre) in crate::gpu::candidatos(&instancia) {
            match Self::abre(&instancia, conn, sup, adaptador, &nombre, w, h) {
                Ok(g) => return Some(g),
                Err(e) => {
                    eprintln!("helios: {nombre} is no good ({e})");
                    ultimo = e;
                }
            }
        }
        if !ultimo.is_empty() {
            eprintln!("helios: no card took this window ({ultimo}); CPU painter");
            for otra in crate::gpu::las_demas() {
                eprintln!(
                    "helios: there is also {otra}; «HELIOS_TARJETA=...» draws on it.\n\
                     Helios does not change cards on its own: they are not the same card."
                );
            }
        }
        None
    }

    /// Open one card for this window, or say what it refused with.
    #[allow(clippy::too_many_arguments)]
    fn abre(
        instancia: &wgpu::Instance,
        conn: &Connection,
        sup: &WlSurface,
        adaptador: wgpu::Adapter,
        nombre: &str,
        w: u32,
        h: u32,
    ) -> Result<Self, String> {
        let nombre = nombre.to_string();
        // One surface per attempt: it costs no device and no card memory, and
        // a surface already handed to a device that then refused is not one
        // to reuse.
        let superficie = Self::superficie(instancia, conn, sup)
            .ok_or_else(|| "this window has no Vulkan surface".to_string())?;
        let caps = superficie.get_capabilities(&adaptador);
        if caps.formats.is_empty() {
            return Err("it cannot draw on this window".into());
        }
        // A plain 8-bit format, never an sRGB one: the scene's colours are
        // the bytes the model wrote, and tiny-skia puts them on screen
        // unchanged. An sRGB target would have the card convert them and the
        // same scene would come out paler on the GPU than on the CPU.
        let formato = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let (dispositivo, cola) =
            pollster::block_on(adaptador.request_device(&wgpu::DeviceDescriptor {
                label: Some("helios"),
                required_features: wgpu::Features::empty(),
                required_limits: limites(adaptador.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                trace: wgpu::Trace::Off,
            }))
            .map_err(|e| format!("it refused a device ({e})"))?;
        let lado = dispositivo.limits().max_texture_dimension_2d;
        if w.max(h) > lado {
            return Err(format!(
                "it draws up to {lado} pixels on a side and this window is {w}x{h}"
            ));
        }
        // **Un error de la tarjeta no puede cerrar la ventana.** Sin nadie que
        // los recoja, wgpu entra en panico con el primero; asi se dice y el
        // cuadro siguiente lo pinta la CPU.
        let rota = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let avisa = rota.clone();
        dispositivo.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
            if !avisa.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("helios: the card failed ({e}); the CPU draws from here on");
            }
        }));

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: formato,
            width: w.max(1),
            height: h.max(1),
            // **No waiting for the monitor**: Moebius' decision of 27-dic.
            // `Immediate` where the driver has it, and whatever it offers
            // otherwise -- `Fifo` is always there and is the one that waits.
            present_mode: if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
                wgpu::PresentMode::Immediate
            } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
                wgpu::PresentMode::Mailbox
            } else {
                wgpu::PresentMode::Fifo
            },
            desired_maximum_frame_latency: 2,
            alpha_mode: caps
                .alpha_modes
                .iter()
                .copied()
                .find(|m| *m == wgpu::CompositeAlphaMode::Opaque)
                .unwrap_or(caps.alpha_modes[0]),
            view_formats: vec![],
        };
        superficie.configure(&dispositivo, &config);

        let modulo = dispositivo.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("escena"),
            source: wgpu::ShaderSource::Wgsl(include_str!("escena.wgsl").into()),
        });

        let vista = dispositivo.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vista"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let disposicion_vista =
            dispositivo.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("vista"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });
        let grupo_vista = dispositivo.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vista"),
            layout: &disposicion_vista,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: vista.as_entire_binding(),
            }],
        });

        let textura_atlas = dispositivo.create_texture(&wgpu::TextureDescriptor {
            label: Some("atlas"),
            size: wgpu::Extent3d {
                width: ATLAS,
                height: ATLAS,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let vista_atlas = textura_atlas.create_view(&wgpu::TextureViewDescriptor::default());
        // Nearest, not linear: every glyph is rasterised at the size it is
        // drawn, so one texel is one pixel and filtering would only blur it.
        let muestreador = dispositivo.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("atlas"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let disposicion_atlas =
            dispositivo.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("atlas"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: false },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
                        count: None,
                    },
                ],
            });
        let grupo_atlas = dispositivo.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("atlas"),
            layout: &disposicion_atlas,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&vista_atlas),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&muestreador),
                },
            ],
        });

        let solo_vista = dispositivo.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("formas"),
            bind_group_layouts: &[&disposicion_vista],
            push_constant_ranges: &[],
        });
        let con_atlas = dispositivo.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("letras"),
            bind_group_layouts: &[&disposicion_vista, &disposicion_atlas],
            push_constant_ranges: &[],
        });

        let disposicion_capa =
            dispositivo.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("capa"),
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
        let con_capa = dispositivo.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("capa"),
            bind_group_layouts: &[&disposicion_vista, &disposicion_capa],
            push_constant_ranges: &[],
        });

        let tuberia = |etiqueta: &str,
                       disposicion: &wgpu::PipelineLayout,
                       vs: &str,
                       fs: &str,
                       paso: wgpu::VertexStepMode,
                       zancada: u64,
                       atributos: &[wgpu::VertexAttribute],
                       mezcla: wgpu::BlendState| {
            let destino = [Some(wgpu::ColorTargetState {
                format: formato,
                blend: Some(mezcla),
                write_mask: wgpu::ColorWrites::ALL,
            })];
            let vertices = [wgpu::VertexBufferLayout {
                array_stride: zancada,
                step_mode: paso,
                attributes: atributos,
            }];
            dispositivo.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(etiqueta),
                layout: Some(disposicion),
                vertex: wgpu::VertexState {
                    module: &modulo,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers: if atributos.is_empty() { &[] } else { &vertices },
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    // A polygon from a model can be wound either way, and the
                    // painter rotates shapes, which flips the winding of
                    // anything turned past a half circle. Culling would make
                    // those disappear.
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: 4,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                fragment: Some(wgpu::FragmentState {
                    module: &modulo,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &destino,
                }),
                multiview: None,
                cache: None,
            })
        };
        let tuberia_formas = tuberia(
            "formas",
            &solo_vista,
            "vs_forma",
            "fs_forma",
            wgpu::VertexStepMode::Instance,
            std::mem::size_of::<Forma>() as u64,
            &ATRIBUTOS_FORMA,
            wgpu::BlendState::ALPHA_BLENDING,
        );
        let tuberia_malla = tuberia(
            "malla",
            &solo_vista,
            "vs_malla",
            "fs_malla",
            wgpu::VertexStepMode::Vertex,
            std::mem::size_of::<Vertice>() as u64,
            &ATRIBUTOS_MALLA,
            wgpu::BlendState::ALPHA_BLENDING,
        );
        let tuberia_letras = tuberia(
            "letras",
            &con_atlas,
            "vs_letra",
            "fs_letra",
            wgpu::VertexStepMode::Instance,
            std::mem::size_of::<Letra>() as u64,
            &ATRIBUTOS_LETRA,
            wgpu::BlendState::ALPHA_BLENDING,
        );

        let tuberia_capa = tuberia(
            "capa",
            &con_capa,
            "vs_capa",
            "fs_capa",
            wgpu::VertexStepMode::Vertex,
            0,
            &[],
            wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
        );

        let buf_formas = Buf::nuevo(&dispositivo, 64 * 1024);
        let buf_vertices = Buf::nuevo(&dispositivo, 64 * 1024);
        let buf_letras = Buf::nuevo(&dispositivo, 64 * 1024);
        let mut g = Self {
            dispositivo,
            rota,
            cola,
            superficie,
            config,
            formato,
            tuberia_formas,
            tuberia_malla,
            tuberia_letras,
            vista,
            grupo_vista,
            grupo_atlas,
            textura_atlas,
            estanteria: Estanteria::nueva(ATLAS),
            multimuestra: None,
            buf_formas,
            buf_vertices,
            buf_letras,
            cuadro: Cuadro::default(),
            tuberia_capa,
            disposicion_capa,
            capa: None,
            nombre,
        };
        g.multimuestra = Some(g.crea_multimuestra());
        g.blanco();
        Ok(g)
    }

    /// Reserve and clear the atlas' blank texel.
    ///
    /// A texture starts out as zeroes, but this does not rely on that: the
    /// texel is written, and the corner is claimed in the shelf so no glyph
    /// is ever packed on top of it.
    fn blanco(&mut self) {
        self.estanteria.mete(BLANCO.0, BLANCO.1, 1, 1);
        self.cola.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.textura_atlas,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[0u8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(1),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
    }

    /// The two C pointers wgpu asks for: the connection's `wl_display` and
    /// this window's `wl_surface`.
    ///
    /// They exist at all because Helios' Wayland stack is the one that goes
    /// through libwayland (`wayland-backend/client_system`, loaded with
    /// dlopen). The pure-Rust backend the rest of `tools/` uses has no such
    /// pointers to give, and Vulkan's `VK_KHR_wayland_surface` wants the real
    /// ones.
    fn superficie(
        instancia: &wgpu::Instance,
        conn: &Connection,
        sup: &WlSurface,
    ) -> Option<wgpu::Surface<'static>> {
        let dpy = NonNull::new(conn.backend().display_ptr() as *mut std::ffi::c_void)?;
        let ventana = NonNull::new(sup.id().as_ptr() as *mut std::ffi::c_void)?;
        // SAFETY: both pointers come from the live connection and from a
        // surface this process owns, and the surface outlives the `Grafico`:
        // `Ventana` drops it after this.
        unsafe {
            instancia.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(dpy)),
                raw_window_handle: RawWindowHandle::Wayland(WaylandWindowHandle::new(ventana)),
            })
        }
        .map_err(|e| eprintln!("helios: no surface for the card ({e}); CPU painter"))
        .ok()
    }

    fn crea_multimuestra(&self) -> wgpu::TextureView {
        self.dispositivo
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("multimuestra"),
                size: wgpu::Extent3d {
                    width: self.config.width.max(1),
                    height: self.config.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 4,
                dimension: wgpu::TextureDimension::D2,
                format: self.formato,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default())
    }

    /// The window changed size.
    pub fn redimensiona(&mut self, w: u32, h: u32) {
        // Mas grande de lo que la tarjeta pinta: que siga la CPU.
        if w.max(h) > self.dispositivo.limits().max_texture_dimension_2d {
            self.rota.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        if w == 0 || h == 0 || (w == self.config.width && h == self.config.height) {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.superficie.configure(&self.dispositivo, &self.config);
        self.multimuestra = Some(self.crea_multimuestra());
    }

    /// La capa de los controles, que va encima de todo lo demas hasta que
    /// llegue otra: RGBA con el alfa ya multiplicado.
    pub fn pon_la_capa(&mut self, capa: &[u8], w: u32, h: u32) {
        let lado = self.dispositivo.limits().max_texture_dimension_2d;
        if w == 0 || h == 0 || w.max(h) > lado || capa.len() < (w * h * 4) as usize {
            return;
        }
        let tam = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        if self.capa.as_ref().is_none_or(|(_, _, t)| *t != (w, h)) {
            let textura = self.dispositivo.create_texture(&wgpu::TextureDescriptor {
                label: Some("capa"),
                size: tam,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let vista = textura.create_view(&wgpu::TextureViewDescriptor::default());
            let grupo = self
                .dispositivo
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("capa"),
                    layout: &self.disposicion_capa,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&vista),
                    }],
                });
            self.capa = Some((textura, grupo, (w, h)));
        }
        if let Some((textura, _, _)) = &self.capa {
            self.cola.write_texture(
                textura.as_image_copy(),
                capa,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(h),
                },
                tam,
            );
        }
    }

    /// Draw one frame of `es` and put it on screen.
    ///
    /// `false` means the frame was not drawn and the caller should fall back
    /// to the CPU painter for good: a surface that is gone does not come
    /// back, and a window that shows nothing is the worst outcome of all.
    pub fn pinta(&mut self, es: &Escena, m: &Medidas, est: &Estado) -> bool {
        if self.rota.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        self.cuadro.clear((0, 0, 0));
        pintor::pintar(&mut self.cuadro, es, m, est);
        self.atlas_al_dia();
        let marco = match self.marco() {
            Marco::Hay(m) => m,
            // Nothing drawn this time, but the window is still ours.
            Marco::Luego => return true,
            Marco::Nunca => return false,
        };
        let tam: [f32; 4] = [
            self.config.width as f32,
            self.config.height as f32,
            0.0,
            0.0,
        ];
        self.cola
            .write_buffer(&self.vista, 0, bytemuck::bytes_of(&tam));
        self.buf_formas
            .escribe(&self.dispositivo, &self.cola, self.cuadro.formas());
        self.buf_vertices
            .escribe(&self.dispositivo, &self.cola, self.cuadro.vertices());
        self.buf_letras
            .escribe(&self.dispositivo, &self.cola, self.cuadro.letras());

        let destino = marco
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let Some(multi) = self.multimuestra.as_ref() else {
            return true;
        };
        let fondo = self.cuadro.fondo();
        let mut orden = self
            .dispositivo
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("escena"),
            });
        {
            let mut paso = orden.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("escena"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: multi,
                    depth_slice: None,
                    resolve_target: Some(&destino),
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: fondo[0] as f64,
                            g: fondo[1] as f64,
                            b: fondo[2] as f64,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            paso.set_bind_group(0, &self.grupo_vista, &[]);
            for p in self.cuadro.pasos() {
                match *p {
                    Paso::Formas(a, b) => {
                        paso.set_pipeline(&self.tuberia_formas);
                        paso.set_vertex_buffer(0, self.buf_formas.buffer.slice(..));
                        paso.draw(0..6, a..b);
                    }
                    Paso::Malla(a, b) => {
                        paso.set_pipeline(&self.tuberia_malla);
                        paso.set_vertex_buffer(0, self.buf_vertices.buffer.slice(..));
                        paso.draw(a..b, 0..1);
                    }
                    Paso::Letras(a, b) => {
                        paso.set_pipeline(&self.tuberia_letras);
                        paso.set_bind_group(1, &self.grupo_atlas, &[]);
                        paso.set_vertex_buffer(0, self.buf_letras.buffer.slice(..));
                        paso.draw(0..6, a..b);
                    }
                }
            }
            if let (Some((_, grupo, _)), true) = (&self.capa, est.son_de_lunui()) {
                paso.set_pipeline(&self.tuberia_capa);
                paso.set_bind_group(1, grupo, &[]);
                paso.draw(0..3, 0..1);
            }
        }
        self.cola.submit(Some(orden.finish()));
        marco.present();
        // An error found while drawing THIS frame counts for it: a still
        // window draws one frame, and there may be no other to notice in.
        !self.rota.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The next frame to draw into, with one retry.
    ///
    /// The retry is not politeness: a surface comes back `Outdated` right
    /// after a resize, and **a still scene is drawn only when something
    /// happens**. Giving up on the first answer would leave a dial or a
    /// calculator blank until the window was touched again.
    fn marco(&mut self) -> Marco {
        for intento in 0..2 {
            match self.superficie.get_current_texture() {
                Ok(m) => return Marco::Hay(m),
                Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                    self.superficie.configure(&self.dispositivo, &self.config);
                }
                Err(wgpu::SurfaceError::Timeout) => {
                    if intento == 1 {
                        return Marco::Luego;
                    }
                }
                Err(e) => {
                    eprintln!("helios: the card lost the window ({e}); CPU painter from here");
                    return Marco::Nunca;
                }
            }
        }
        Marco::Luego
    }

    /// Make sure every glyph this frame asks for is in the atlas, and tell
    /// the frame where each one landed.
    fn atlas_al_dia(&mut self) {
        let pedidas = self.cuadro.pedidas().to_vec();
        for (px, ch) in pedidas {
            if self.estanteria.busca(px, ch).is_some() {
                continue;
            }
            let (celda, alto) = celda_de(px);
            let Some((w, h, datos)) =
                lunartext::coverage(ch, lunartext::Weight::Regular, celda, alto)
            else {
                continue; // a character this face does not have
            };
            if self.estanteria.mete(px, ch, w, h).is_none() {
                // Full. Everything in it is about to be re-asked for by this
                // same frame, so emptying it costs one frame of re-upload and
                // never grows without bound.
                self.estanteria.vacia();
                self.blanco();
                if self.estanteria.mete(px, ch, w, h).is_none() {
                    continue;
                }
            }
            let Some(c) = self.estanteria.busca(px, ch) else {
                continue;
            };
            self.cola.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.textura_atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: c.x,
                        y: c.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &datos,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.cuadro.coloca_letras(&self.estanteria, BLANCO);
    }
}

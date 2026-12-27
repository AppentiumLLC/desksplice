use crate::capture::{DecodedFrame, MediaError};
use desksplice_protocol::{DisplayRect, InputEvent, KeyCode, MouseButton};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton as WinitMouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Fullscreen, Window, WindowId};

const SHADER_WGSL: &str = r#"
struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
    );
    var out: VertexOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

@group(0) @binding(0) var frame_tex: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    return textureSample(frame_tex, frame_sampler, in.uv);
}
"#;

pub struct ViewerConfig {
    pub title: String,
    pub borderless: bool,
    pub fullscreen: bool,
    pub initial_size: (u32, u32),
}

struct GpuState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: Option<(wgpu::Texture, wgpu::BindGroup, u32, u32)>,
}

impl GpuState {
    fn new(window: Arc<Window>) -> Result<Self, MediaError> {
        let size = window.inner_size();
        let instance = wgpu::Instance::default();
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| MediaError::Viewer(e.to_string()))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: Some(&surface),
                force_fallback_adapter: true,
            }))
        })
        .ok_or_else(|| MediaError::Viewer("no compatible GPU adapter found".into()))?;

        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default(), None))
                .map_err(|e| MediaError::Viewer(e.to_string()))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoNoVsync,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("frame-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        multisampled: false,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("frame-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("frame-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("frame-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Ok(Self {
            window,
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group_layout,
            sampler,
            texture: None,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn upload_frame(&mut self, frame: &DecodedFrame) {
        let needs_recreate = match &self.texture {
            Some((_, _, w, h)) => *w != frame.width || *h != frame.height,
            None => true,
        };
        if needs_recreate {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("remote-frame"),
                size: wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("frame-bind-group"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.texture = Some((tex, bind_group, frame.width, frame.height));
        }

        if let Some((tex, _, _, _)) = &self.texture {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * frame.width),
                    rows_per_image: Some(frame.height),
                },
                wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    fn render(&mut self) {
        let output = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return;
            }
            Err(err) => {
                tracing::warn!("surface acquire failed: {err}");
                return;
            }
        };
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("render-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let Some((_, bind_group, _, _)) = &self.texture {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        output.present();
    }
}

struct ViewerApp {
    config: ViewerConfig,
    frames: watch::Receiver<Option<Arc<DecodedFrame>>>,
    status: watch::Receiver<String>,
    remote_display: watch::Receiver<Option<DisplayRect>>,
    input_tx: mpsc::UnboundedSender<InputEvent>,
    gpu: Option<GpuState>,
    remote_size: (u32, u32),
    cached_display: Option<DisplayRect>,
    modifiers: ModifiersState,
    last_cursor: Option<(i32, i32)>,
    last_cursor_sent: std::time::Instant,
}

impl ApplicationHandler for ViewerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title(&self.config.title)
            .with_decorations(!self.config.borderless && !self.config.fullscreen)
            .with_inner_size(LogicalSize::new(
                self.config.initial_size.0,
                self.config.initial_size.1,
            ));
        if self.config.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        match event_loop.create_window(attrs) {
            Ok(window) => {
                let window = Arc::new(window);
                match GpuState::new(window) {
                    Ok(mut gpu) => {
                        let title = self.status.borrow_and_update().clone();
                        gpu.window.set_title(&title);
                        let initial = self.frames.borrow_and_update().clone();
                        if let Some(frame) = initial {
                            self.remote_size = (frame.width, frame.height);
                            gpu.upload_frame(&frame);
                        }
                        gpu.window.request_redraw();
                        self.gpu = Some(gpu);
                    }
                    Err(err) => {
                        tracing::error!("viewer GPU init failed: {err}");
                    }
                }
            }
            Err(err) => {
                tracing::error!("viewer window creation failed: {err}");
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            std::time::Instant::now() + std::time::Duration::from_millis(8),
        ));
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        if self.status.has_changed().unwrap_or(false) {
            let title = self.status.borrow_and_update().clone();
            gpu.window.set_title(&title);
        }
        if self.remote_display.has_changed().unwrap_or(false) {
            self.cached_display = *self.remote_display.borrow_and_update();
        }
        if self.frames.has_changed().unwrap_or(false) {
            let latest = self.frames.borrow_and_update().clone();
            if let Some(frame) = latest {
                self.remote_size = (frame.width, frame.height);
                gpu.upload_frame(&frame);
                gpu.window.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                    gpu.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.render();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(gpu) = &self.gpu {
                    let size = gpu.window.inner_size();
                    if size.width > 0 && size.height > 0 {
                        let nx = (position.x / size.width as f64).clamp(0.0, 1.0);
                        let ny = (position.y / size.height as f64).clamp(0.0, 1.0);
                        let (rx, ry) = if let Some(rect) = self.cached_display {
                            (
                                rect.x + (nx * rect.width as f64) as i32,
                                rect.y + (ny * rect.height as f64) as i32,
                            )
                        } else {
                            (
                                (nx * self.remote_size.0 as f64) as i32,
                                (ny * self.remote_size.1 as f64) as i32,
                            )
                        };
                        let changed = self.last_cursor != Some((rx, ry));
                        self.last_cursor = Some((rx, ry));
                        if changed && self.last_cursor_sent.elapsed() >= std::time::Duration::from_millis(8) {
                            self.last_cursor_sent = std::time::Instant::now();
                            let _ = self.input_tx.send(InputEvent::MouseMoveAbs { x: rx, y: ry });
                        }
                    }
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // Alt/Option + Left-Click drags a borderless remote window natively on the local desktop.
                if self.config.borderless
                    && state == ElementState::Pressed
                    && button == WinitMouseButton::Left
                    && self.modifiers.alt_key()
                    && let Some(gpu) = &self.gpu
                {
                    let _ = gpu.window.drag_window();
                    return;
                }
                if let Some((rx, ry)) = self.last_cursor {
                    self.last_cursor_sent = std::time::Instant::now();
                    let _ = self.input_tx.send(InputEvent::MouseMoveAbs { x: rx, y: ry });
                }
                let btn = match button {
                    WinitMouseButton::Left => Some(MouseButton::Left),
                    WinitMouseButton::Right => Some(MouseButton::Right),
                    WinitMouseButton::Middle => Some(MouseButton::Middle),
                    _ => None,
                };
                if let Some(button) = btn {
                    let _ = self.input_tx.send(InputEvent::MouseButton {
                        button,
                        pressed: state == ElementState::Pressed,
                    });
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x as i32, y as i32),
                    MouseScrollDelta::PixelDelta(p) => ((p.x / 20.0) as i32, (p.y / 20.0) as i32),
                };
                if dx != 0 || dy != 0 {
                    let _ = self.input_tx.send(InputEvent::MouseScroll { dx, dy });
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    let is_exit_chord = self.modifiers.alt_key()
                        && (self.modifiers.control_key() || self.modifiers.super_key())
                        && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("q"));
                    if is_exit_chord {
                        event_loop.exit();
                        return;
                    }
                    if matches!(event.logical_key, Key::Named(NamedKey::F11))
                        && let Some(gpu) = &self.gpu
                    {
                        let next = if gpu.window.fullscreen().is_some() {
                            None
                        } else {
                            Some(Fullscreen::Borderless(None))
                        };
                        gpu.window.set_fullscreen(next);
                        return;
                    }
                }
                let code = map_winit_key(&event.logical_key).or_else(|| {
                    event
                        .text
                        .as_deref()
                        .and_then(|s| s.chars().next())
                        .filter(|c| !c.is_control())
                        .map(KeyCode::Char)
                });
                if let Some(code) = code {
                    let _ = self.input_tx.send(InputEvent::Key {
                        code,
                        pressed: event.state == ElementState::Pressed,
                    });
                }
            }
            _ => {}
        }
    }
}

fn map_winit_key(key: &Key) -> Option<KeyCode> {
    match key {
        Key::Character(s) => s.chars().next().map(KeyCode::Char),
        Key::Named(named) => Some(match named {
            NamedKey::Enter => KeyCode::Enter,
            NamedKey::Tab => KeyCode::Tab,
            NamedKey::Space => KeyCode::Space,
            NamedKey::Backspace => KeyCode::Backspace,
            NamedKey::Delete => KeyCode::Delete,
            NamedKey::Escape => KeyCode::Escape,
            NamedKey::ArrowLeft => KeyCode::Left,
            NamedKey::ArrowRight => KeyCode::Right,
            NamedKey::ArrowUp => KeyCode::Up,
            NamedKey::ArrowDown => KeyCode::Down,
            NamedKey::Home => KeyCode::Home,
            NamedKey::End => KeyCode::End,
            NamedKey::PageUp => KeyCode::PageUp,
            NamedKey::PageDown => KeyCode::PageDown,
            NamedKey::Shift => KeyCode::Shift,
            NamedKey::Control => KeyCode::Control,
            NamedKey::Alt => KeyCode::Alt,
            NamedKey::Super => KeyCode::Meta,
            NamedKey::CapsLock => KeyCode::CapsLock,
            NamedKey::F1 => KeyCode::F(1),
            NamedKey::F2 => KeyCode::F(2),
            NamedKey::F3 => KeyCode::F(3),
            NamedKey::F4 => KeyCode::F(4),
            NamedKey::F5 => KeyCode::F(5),
            NamedKey::F6 => KeyCode::F(6),
            NamedKey::F7 => KeyCode::F(7),
            NamedKey::F8 => KeyCode::F(8),
            NamedKey::F9 => KeyCode::F(9),
            NamedKey::F10 => KeyCode::F(10),
            NamedKey::F11 => KeyCode::F(11),
            NamedKey::F12 => KeyCode::F(12),
            _ => return None,
        }),
        _ => None,
    }
}

pub fn run_viewer(
    config: ViewerConfig,
    frames: watch::Receiver<Option<Arc<DecodedFrame>>>,
    status: watch::Receiver<String>,
    remote_display: watch::Receiver<Option<DisplayRect>>,
    input_tx: mpsc::UnboundedSender<InputEvent>,
) -> Result<(), MediaError> {
    let event_loop = EventLoop::new().map_err(|e| MediaError::Viewer(e.to_string()))?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        std::time::Instant::now() + std::time::Duration::from_millis(8),
    ));
    let cached_display = *remote_display.borrow();
    let mut app = ViewerApp {
        remote_size: config.initial_size,
        config,
        frames,
        status,
        remote_display,
        input_tx,
        gpu: None,
        cached_display,
        modifiers: ModifiersState::empty(),
        last_cursor: None,
        last_cursor_sent: std::time::Instant::now() - std::time::Duration::from_secs(1),
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| MediaError::Viewer(e.to_string()))
}

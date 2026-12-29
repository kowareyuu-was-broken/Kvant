//! Внутриигровой оверлей.
//!
//! Панель рисуется в задний буфер игры до `Present`: только так её видно
//! в эксклюзивном полном экране. Содержимое (цифры, строки, статус
//! записи) приходит от агента через общий блок управления.
//!
//! ## Почему GDI и простая текстура
//!
//! Панель — это прямоугольник с текстом и рамкой. GDI уже есть в Windows,
//! умеет шрифты с кириллицей и не требует тащить в игру Direct2D с его
//! инициализацией COM. Готовая картинка загружается в текстуру и рисуется
//! одной парой треугольников. Обновляется она только когда агент прислал
//! новые цифры — несколько раз в секунду.
//!
//! ## Что не попадает в запись
//!
//! По умолчанию оверлей рисуется после копирования кадра агенту, поэтому
//! в записи его нет. Если пользователь включил «попадает в запись»,
//! агент ставит флаг, и оверлей рисуется до копирования.

use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use kv_hook_proto as proto;
use kv_hook_proto::Control;
use windows::core::{s, Interface};
use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11ClassInstance, ID3D11DepthStencilState,
    ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC, D3D11_INPUT_PER_VERTEX_DATA,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC,
    D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_STENCIL_OP_KEEP,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DeleteDC, DeleteObject,
    FillRect, GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW,
    ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, FW_NORMAL, FW_SEMIBOLD, HFONT, HGDIOBJ,
    OUT_DEFAULT_PRECIS, TRANSPARENT,
};

const HUD_VERTEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hud_vertex.bin"));
const HUD_PIXEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hud_pixel.bin"));

/// Одновременно живёт только один оверлей: Present идёт из одного потока.
static STATE: Mutex<Option<Hud>> = Mutex::new(None);

/// Снимок данных агента, собранный между двумя проверками счётчика.
struct Snapshot {
    seq: u32,
    title: String,
    lines: Vec<(String, String)>,
    position: u32,
    scale: f32,
    opacity: f32,
    recording: bool,
    paused: bool,
    replay: bool,
    seconds: u32,
    crosshair: Option<CrosshairSnapshot>,
}

struct CrosshairSnapshot {
    style: u32,
    size: u32,
    thickness: u32,
    gap: u32,
    color: u32,
    outline: bool,
    opacity: f32,
}

struct Panel {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

struct PanelTexture {
    width: u32,
    height: u32,
    _texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
}

struct Gpu {
    device: usize,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    vertices: ID3D11Buffer,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
}

struct Hud {
    gpu: Option<Gpu>,
    panel: Option<PanelTexture>,
    panel_seq: u32,
    panel_size: (u32, u32),
    crosshair: Option<PanelTexture>,
    crosshair_key: u64,
    rtv: Option<(usize, ID3D11RenderTargetView)>,
}

impl Hud {
    fn new() -> Self {
        Self {
            gpu: None,
            panel: None,
            panel_seq: 0,
            panel_size: (0, 0),
            crosshair: None,
            crosshair_key: 0,
            rtv: None,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    position: [f32; 2],
    uv: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct HudConstants {
    opacity: f32,
    padding: [f32; 3],
}

/// Рисует оверлей в текущий задний буфер.
///
/// Вызывается из перехвата `Present`. Возвращает управление, если
/// оверлей выключен, формат кадра не поддержан или данных ещё нет.
pub(crate) fn draw(control: *mut Control, swapchain: &IDXGISwapChain) {
    let desc = match unsafe { swapchain.GetDesc() } {
        Ok(desc) => desc,
        Err(_) => return,
    };
    if desc.BufferDesc.Width == 0 || desc.BufferDesc.Height == 0 {
        return;
    }
    if desc.BufferDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        && desc.BufferDesc.Format
            != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM
    {
        return;
    }
    if desc.SampleDesc.Count != 1 {
        return;
    }
    if !super::select_main(swapchain, &desc) {
        return;
    }

    let Some(snapshot) = read_snapshot(control) else {
        return;
    };
    let has_panel = !snapshot.lines.is_empty()
        || !snapshot.title.is_empty()
        || snapshot.recording
        || snapshot.replay;
    if !has_panel && snapshot.crosshair.is_none() {
        return;
    }

    let device: ID3D11Device = match unsafe { swapchain.GetDevice() } {
        Ok(device) => device,
        Err(_) => return,
    };
    let context: ID3D11DeviceContext = match unsafe { device.GetImmediateContext() } {
        Ok(context) => context,
        Err(_) => return,
    };
    let backbuffer: ID3D11Texture2D = match unsafe { swapchain.GetBuffer(0) } {
        Ok(buffer) => buffer,
        Err(_) => return,
    };

    let mut guard = STATE.lock().unwrap_or_else(|poison| poison.into_inner());
    let hud = guard.get_or_insert_with(Hud::new);

    if hud
        .gpu
        .as_ref()
        .is_some_and(|gpu| gpu.device != device.as_raw() as usize)
    {
        hud.gpu = None;
        hud.panel = None;
        hud.crosshair = None;
        hud.rtv = None;
    }

    let scale =
        snapshot.scale.clamp(0.5, 3.0) * (desc.BufferDesc.Height as f32 / 1080.0).clamp(0.4, 4.0);
    if has_panel {
        let needs_panel = hud.panel.is_none()
            || hud.panel_seq != snapshot.seq
            || hud.panel_size != (desc.BufferDesc.Width, desc.BufferDesc.Height);
        if needs_panel {
            let Some(panel) = render_panel(
                &snapshot,
                scale,
                desc.BufferDesc.Width,
                desc.BufferDesc.Height,
            ) else {
                return;
            };
            match create_panel_texture(&device, &panel) {
                Ok(texture) => {
                    hud.panel = Some(texture);
                    hud.panel_seq = snapshot.seq;
                    hud.panel_size = (desc.BufferDesc.Width, desc.BufferDesc.Height);
                }
                Err(error) => {
                    super::log(&format!("оверлей: текстура не создалась: {error}"));
                    return;
                }
            }
        }
    }

    if let Some(cross) = snapshot.crosshair.as_ref() {
        let key = crosshair_key(cross);
        if hud.crosshair.is_none() || hud.crosshair_key != key {
            let Some(panel) = crosshair_image(cross) else {
                return;
            };
            match create_panel_texture(&device, &panel) {
                Ok(texture) => {
                    hud.crosshair = Some(texture);
                    hud.crosshair_key = key;
                }
                Err(error) => {
                    super::log(&format!("оверлей: прицел не создался: {error}"));
                    return;
                }
            }
        }
    }

    if hud.gpu.is_none() {
        match create_gpu(&device) {
            Ok(gpu) => hud.gpu = Some(gpu),
            Err(error) => {
                super::log(&format!("оверлей: шейдеры не создались: {error}"));
                return;
            }
        }
    }

    let Some(gpu) = hud.gpu.as_ref() else {
        return;
    };

    let backbuffer_ptr = backbuffer.as_raw() as usize;
    if hud
        .rtv
        .as_ref()
        .is_none_or(|(ptr, _)| *ptr != backbuffer_ptr)
    {
        let mut view = None;
        if unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&mut view)) }.is_err() {
            return;
        }
        let Some(view) = view else {
            return;
        };
        hud.rtv = Some((backbuffer_ptr, view));
    }
    let Some((_, target_view)) = hud.rtv.as_ref() else {
        return;
    };

    let screen = (desc.BufferDesc.Width as f32, desc.BufferDesc.Height as f32);

    // SAFETY: снимаем состояние контекста до первой отрисовки.
    let saved = unsafe { SavedState::capture(&context) };

    if has_panel {
        if let Some(panel) = hud.panel.as_ref() {
            let margin = (18.0 * scale).round().max(6.0);
            let panel_width = panel.width as f32;
            let panel_height = panel.height as f32;
            let x = match snapshot.position {
                1 | 3 => screen.0 - panel_width - margin,
                _ => margin,
            };
            let y = match snapshot.position {
                2 | 3 => screen.1 - panel_height - margin,
                _ => margin,
            };
            // SAFETY: все ресурсы созданы на этом устройстве и живы.
            unsafe {
                draw_quad(
                    &context,
                    gpu,
                    target_view,
                    screen,
                    (x, y, panel_width, panel_height),
                    &panel.view,
                    snapshot.opacity,
                );
            }
        }
    }

    if let Some(cross) = snapshot.crosshair.as_ref() {
        if let Some(texture) = hud.crosshair.as_ref() {
            let x = (screen.0 - texture.width as f32) * 0.5;
            let y = (screen.1 - texture.height as f32) * 0.5;
            // SAFETY: все ресурсы созданы на этом устройстве и живы.
            unsafe {
                draw_quad(
                    &context,
                    gpu,
                    target_view,
                    screen,
                    (x, y, texture.width as f32, texture.height as f32),
                    &texture.view,
                    cross.opacity,
                );
            }
        }
    }

    // SAFETY: значения сняты с этого же контекста до отрисовки.
    unsafe {
        saved.restore(&context);
    }
}

/// Рисует один прямоугольник с текстурой поверх кадра.
///
/// Все координаты — в пикселях заднего буфера.
#[allow(clippy::too_many_arguments)]
unsafe fn draw_quad(
    context: &ID3D11DeviceContext,
    gpu: &Gpu,
    target_view: &ID3D11RenderTargetView,
    screen: (f32, f32),
    rect: (f32, f32, f32, f32),
    view: &ID3D11ShaderResourceView,
    opacity: f32,
) {
    let (x, y, width, height) = rect;
    let x0 = 2.0 * x / screen.0 - 1.0;
    let x1 = 2.0 * (x + width) / screen.0 - 1.0;
    let y0 = 1.0 - 2.0 * y / screen.1;
    let y1 = 1.0 - 2.0 * (y + height) / screen.1;
    let vertices = [
        Vertex {
            position: [x0, y0],
            uv: [0.0, 0.0],
        },
        Vertex {
            position: [x1, y0],
            uv: [1.0, 0.0],
        },
        Vertex {
            position: [x0, y1],
            uv: [0.0, 1.0],
        },
        Vertex {
            position: [x1, y0],
            uv: [1.0, 0.0],
        },
        Vertex {
            position: [x1, y1],
            uv: [1.0, 1.0],
        },
        Vertex {
            position: [x0, y1],
            uv: [0.0, 1.0],
        },
    ];

    // SAFETY: все ресурсы созданы на этом устройстве и живы до конца кадра.
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if context
            .Map(
                &gpu.vertices,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )
            .is_ok()
        {
            std::ptr::copy_nonoverlapping(
                vertices.as_ptr().cast::<u8>(),
                mapped.pData.cast::<u8>(),
                std::mem::size_of_val(&vertices),
            );
            context.Unmap(&gpu.vertices, 0);
        }

        let params = HudConstants {
            opacity: opacity.clamp(0.1, 1.0),
            padding: [0.0; 3],
        };
        if context
            .Map(
                &gpu.constants,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )
            .is_ok()
        {
            std::ptr::copy_nonoverlapping(
                (&params as *const HudConstants).cast::<u8>(),
                mapped.pData.cast::<u8>(),
                std::mem::size_of::<HudConstants>(),
            );
            context.Unmap(&gpu.constants, 0);
        }

        let stride = std::mem::size_of::<Vertex>() as u32;
        let buffers = [Some(gpu.vertices.clone())];
        let strides = [stride];
        let offsets = [0u32];
        context.IASetVertexBuffers(
            0,
            1,
            Some(buffers.as_ptr()),
            Some(strides.as_ptr()),
            Some(offsets.as_ptr()),
        );
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context.IASetInputLayout(&gpu.layout);
        context.VSSetShader(&gpu.vertex, None);
        context.PSSetShader(&gpu.pixel, None);
        context.VSSetConstantBuffers(0, Some(&[Some(gpu.constants.clone())]));
        context.PSSetConstantBuffers(0, Some(&[Some(gpu.constants.clone())]));
        context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
        context.PSSetSamplers(0, Some(&[Some(gpu.sampler.clone())]));
        context.OMSetRenderTargets(
            Some(&[Some(target_view.clone())]),
            None::<&windows::Win32::Graphics::Direct3D11::ID3D11DepthStencilView>,
        );
        context.OMSetDepthStencilState(&gpu.depth, 0);
        context.RSSetState(&gpu.rasterizer);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: screen.0,
            Height: screen.1,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        context.RSSetViewports(Some(&[viewport]));
        context.OMSetBlendState(&gpu.blend, None, u32::MAX);
        context.Draw(6, 0);
    }
}

/// Предел числа одновременных целей вывода Direct3D 11.
const MAX_RENDER_TARGETS: usize = 8;
/// Предел числа видовых окон конвейера.
const MAX_VIEWPORTS: usize = 16;
/// Предел числа экземпляров классов шейдера.
const MAX_CLASS_INSTANCES: usize = 256;

/// Состояние конвейера игры, которое оверлей меняет под себя.
///
/// Снимается до отрисовки и возвращается после неё. Без этого игра
/// получила бы наши шейдеры, блендер и видовое окно: движки, которые
/// не пересвязывают состояние каждый кадр, рисовали бы с артефактами.
pub(crate) struct SavedState {
    render_targets: Vec<Option<ID3D11RenderTargetView>>,
    depth_view: Option<ID3D11DepthStencilView>,
    blend: Option<ID3D11BlendState>,
    blend_factor: [f32; 4],
    sample_mask: u32,
    depth_state: Option<ID3D11DepthStencilState>,
    stencil_ref: u32,
    rasterizer: Option<ID3D11RasterizerState>,
    viewports: Vec<D3D11_VIEWPORT>,
    vertex_shader: Option<ID3D11VertexShader>,
    vertex_classes: Vec<Option<ID3D11ClassInstance>>,
    pixel_shader: Option<ID3D11PixelShader>,
    pixel_classes: Vec<Option<ID3D11ClassInstance>>,
    vertex_constant: Option<ID3D11Buffer>,
    pixel_constant: Option<ID3D11Buffer>,
    pixel_resource: Option<ID3D11ShaderResourceView>,
    pixel_sampler: Option<ID3D11SamplerState>,
    vertex_buffer: Option<ID3D11Buffer>,
    vertex_stride: u32,
    vertex_offset: u32,
    input_layout: Option<ID3D11InputLayout>,
    topology: D3D_PRIMITIVE_TOPOLOGY,
}

impl SavedState {
    /// Снимает состояние контекста перед отрисовкой оверлея.
    ///
    /// Читаются только те слоты, которые оверлей перезаписывает: нулевой
    /// у буферов, ресурсов, сэмплеров и вершинного буфера — цели вывода,
    /// блендер, глубину, растеризатор и видовые окна он меняет целиком.
    pub(crate) unsafe fn capture(context: &ID3D11DeviceContext) -> Self {
        let mut render_targets = vec![None::<ID3D11RenderTargetView>; MAX_RENDER_TARGETS];
        let mut depth_view: Option<ID3D11DepthStencilView> = None;
        let mut blend: Option<ID3D11BlendState> = None;
        let mut blend_factor = [0.0f32; 4];
        let mut sample_mask = 0u32;
        let mut depth_state: Option<ID3D11DepthStencilState> = None;
        let mut stencil_ref = 0u32;
        let rasterizer: Option<ID3D11RasterizerState>;
        let mut viewports = vec![D3D11_VIEWPORT::default(); MAX_VIEWPORTS];
        let mut viewport_count = MAX_VIEWPORTS as u32;
        let mut vertex_shader: Option<ID3D11VertexShader> = None;
        let mut vertex_classes = vec![None::<ID3D11ClassInstance>; MAX_CLASS_INSTANCES];
        let mut vertex_class_count = MAX_CLASS_INSTANCES as u32;
        let mut pixel_shader: Option<ID3D11PixelShader> = None;
        let mut pixel_classes = vec![None::<ID3D11ClassInstance>; MAX_CLASS_INSTANCES];
        let mut pixel_class_count = MAX_CLASS_INSTANCES as u32;
        let mut vertex_constant = [None::<ID3D11Buffer>];
        let mut pixel_constant = [None::<ID3D11Buffer>];
        let mut pixel_resource = [None::<ID3D11ShaderResourceView>];
        let mut pixel_sampler = [None::<ID3D11SamplerState>];
        let mut vertex_buffer: Option<ID3D11Buffer> = None;
        let mut vertex_stride = 0u32;
        let mut vertex_offset = 0u32;
        let input_layout: Option<ID3D11InputLayout>;
        let topology: D3D_PRIMITIVE_TOPOLOGY;

        // SAFETY: вызовы только читают состояние контекста; все буферы
        // лежат на стеке и живут дольше вызовов.
        unsafe {
            context.OMGetRenderTargets(
                Some(&mut render_targets[..]),
                Some(&mut depth_view as *mut _),
            );
            context.OMGetBlendState(
                Some(&mut blend as *mut _),
                Some(&mut blend_factor),
                Some(&mut sample_mask as *mut _),
            );
            context.OMGetDepthStencilState(
                Some(&mut depth_state as *mut _),
                Some(&mut stencil_ref as *mut _),
            );
            rasterizer = context.RSGetState().ok();
            context.RSGetViewports(
                &mut viewport_count as *mut u32,
                Some(viewports.as_mut_ptr()),
            );
            viewports.truncate(viewport_count as usize);
            context.VSGetShader(
                &mut vertex_shader as *mut _,
                Some(vertex_classes.as_mut_ptr()),
                Some(&mut vertex_class_count as *mut u32),
            );
            vertex_classes.truncate(vertex_class_count as usize);
            context.PSGetShader(
                &mut pixel_shader as *mut _,
                Some(pixel_classes.as_mut_ptr()),
                Some(&mut pixel_class_count as *mut u32),
            );
            pixel_classes.truncate(pixel_class_count as usize);
            context.VSGetConstantBuffers(0, Some(&mut vertex_constant[..]));
            context.PSGetConstantBuffers(0, Some(&mut pixel_constant[..]));
            context.PSGetShaderResources(0, Some(&mut pixel_resource[..]));
            context.PSGetSamplers(0, Some(&mut pixel_sampler[..]));
            context.IAGetVertexBuffers(
                0,
                1,
                Some(&mut vertex_buffer as *mut _),
                Some(&mut vertex_stride as *mut _),
                Some(&mut vertex_offset as *mut _),
            );
            input_layout = context.IAGetInputLayout().ok();
            topology = context.IAGetPrimitiveTopology();
        }

        Self {
            render_targets,
            depth_view,
            blend,
            blend_factor,
            sample_mask,
            depth_state,
            stencil_ref,
            rasterizer,
            viewports,
            vertex_shader,
            vertex_classes,
            pixel_shader,
            pixel_classes,
            vertex_constant: vertex_constant[0].take(),
            pixel_constant: pixel_constant[0].take(),
            pixel_resource: pixel_resource[0].take(),
            pixel_sampler: pixel_sampler[0].take(),
            vertex_buffer,
            vertex_stride,
            vertex_offset,
            input_layout,
            topology,
        }
    }

    /// Возвращает контексту состояние игры.
    pub(crate) unsafe fn restore(self, context: &ID3D11DeviceContext) {
        // SAFETY: значения сняты с этого же контекста до отрисовки.
        unsafe {
            context.OMSetRenderTargets(Some(&self.render_targets[..]), self.depth_view.as_ref());
            context.OMSetBlendState(
                self.blend.as_ref(),
                Some(&self.blend_factor),
                self.sample_mask,
            );
            context.OMSetDepthStencilState(self.depth_state.as_ref(), self.stencil_ref);
            context.RSSetState(self.rasterizer.as_ref());
            context.RSSetViewports(Some(&self.viewports[..]));
            let vertex_classes =
                (!self.vertex_classes.is_empty()).then(|| &self.vertex_classes[..]);
            context.VSSetShader(self.vertex_shader.as_ref(), vertex_classes);
            let pixel_classes = (!self.pixel_classes.is_empty()).then(|| &self.pixel_classes[..]);
            context.PSSetShader(self.pixel_shader.as_ref(), pixel_classes);
            context.VSSetConstantBuffers(0, Some(&[self.vertex_constant]));
            context.PSSetConstantBuffers(0, Some(&[self.pixel_constant]));
            context.PSSetShaderResources(0, Some(&[self.pixel_resource]));
            context.PSSetSamplers(0, Some(&[self.pixel_sampler]));
            let buffers = [self.vertex_buffer];
            let strides = [self.vertex_stride];
            let offsets = [self.vertex_offset];
            context.IASetVertexBuffers(
                0,
                1,
                Some(buffers.as_ptr()),
                Some(strides.as_ptr()),
                Some(offsets.as_ptr()),
            );
            context.IASetInputLayout(self.input_layout.as_ref());
            context.IASetPrimitiveTopology(self.topology);
        }
    }
}

fn crosshair_key(cross: &CrosshairSnapshot) -> u64 {
    (cross.style as u64)
        | ((cross.size as u64) << 2)
        | ((cross.thickness as u64) << 8)
        | ((cross.gap as u64) << 12)
        | ((cross.color as u64) << 18)
        | ((u64::from(cross.outline)) << 42)
}

/// Рисует прицел в память: маленькая текстура с прозрачным фоном.
fn crosshair_image(cross: &CrosshairSnapshot) -> Option<Panel> {
    let reach = cross.size.max(2) as i32;
    let thickness = cross.thickness.max(1) as i32;
    let gap = cross.gap.min(64) as i32;
    let window = ((reach + gap + thickness + 10) * 2).clamp(80, 320) as usize;
    if window == 0 {
        return None;
    }
    let mut pixels = vec![0u8; window * window * 4];
    let center = (window / 2) as i32;
    let color = [
        (cross.color & 0xFF) as u8,
        ((cross.color >> 8) & 0xFF) as u8,
        ((cross.color >> 16) & 0xFF) as u8,
        255,
    ];
    let black = [0, 0, 0, 255];

    let draw_cross = |pixels: &mut [u8], width: i32, color: [u8; 4]| {
        let half = (width / 2).max(1);
        for (left, top, right, bottom) in [
            (
                center - gap - reach,
                center - half,
                center - gap,
                center + half,
            ),
            (
                center + gap,
                center - half,
                center + gap + reach,
                center + half,
            ),
            (
                center - half,
                center - gap - reach,
                center + half,
                center - gap,
            ),
            (
                center - half,
                center + gap,
                center + half,
                center + gap + reach,
            ),
        ] {
            fill_rect(pixels, window, left, top, right, bottom, color);
        }
    };
    let dot = |pixels: &mut [u8], radius: i32, color: [u8; 4]| {
        fill_circle(pixels, window, center, center, radius, color);
    };
    let circle = |pixels: &mut [u8], width: i32, color: [u8; 4]| {
        stroke_circle(pixels, window, center, center, reach, width, color);
    };

    match cross.style {
        0 => {
            if cross.outline {
                draw_cross(&mut pixels, thickness + 2, black);
            }
            draw_cross(&mut pixels, thickness, color);
        }
        1 => {
            let radius = (thickness * 2).max(2);
            if cross.outline {
                dot(&mut pixels, radius + 1, black);
            }
            dot(&mut pixels, radius, color);
        }
        2 => {
            if cross.outline {
                circle(&mut pixels, thickness + 2, black);
            }
            circle(&mut pixels, thickness, color);
            dot(&mut pixels, (thickness / 2).max(1), color);
        }
        _ => {
            if cross.outline {
                draw_cross(&mut pixels, thickness + 2, black);
                dot(&mut pixels, thickness.max(2) + 1, black);
            }
            draw_cross(&mut pixels, thickness, color);
            dot(&mut pixels, thickness.max(2), color);
        }
    }

    Some(Panel {
        width: window as u32,
        height: window as u32,
        pixels,
    })
}

fn fill_rect(
    pixels: &mut [u8],
    size: usize,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    color: [u8; 4],
) {
    let size_i = size as i32;
    for y in top.max(0)..bottom.min(size_i) {
        for x in left.max(0)..right.min(size_i) {
            put_pixel(pixels, size, x, y, color);
        }
    }
}

fn fill_circle(pixels: &mut [u8], size: usize, cx: i32, cy: i32, radius: i32, color: [u8; 4]) {
    let radius = radius.max(1);
    for y in (cy - radius)..=(cy + radius) {
        for x in (cx - radius)..=(cx + radius) {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= radius * radius {
                put_pixel(pixels, size, x, y, color);
            }
        }
    }
}

fn stroke_circle(
    pixels: &mut [u8],
    size: usize,
    cx: i32,
    cy: i32,
    radius: i32,
    thickness: i32,
    color: [u8; 4],
) {
    let outer = radius as f32 + thickness as f32 / 2.0;
    let inner = radius as f32 - thickness as f32 / 2.0;
    let bound = outer.ceil() as i32;
    for y in (cy - bound)..=(cy + bound) {
        for x in (cx - bound)..=(cx + bound) {
            let dx = (x - cx) as f32;
            let dy = (y - cy) as f32;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance >= inner && distance <= outer {
                put_pixel(pixels, size, x, y, color);
            }
        }
    }
}

fn put_pixel(pixels: &mut [u8], size: usize, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 {
        return;
    }
    let index = (y as usize * size + x as usize) * 4;
    pixels[index..index + 4].copy_from_slice(&color);
}

fn read_snapshot(control: *mut Control) -> Option<Snapshot> {
    // SAFETY: блок управления отображён и живёт до выгрузки DLL. Строки
    // защищены счётчиком: пока агент пишет, счётчик нечётный.
    unsafe {
        if Control::hud_active_at(control).load(Ordering::Acquire) == 0 {
            return None;
        }
        let seq = Control::hud_seq_at(control).load(Ordering::Acquire);
        if seq & 1 != 0 {
            return None;
        }
        let flags = Control::hud_flags_at(control).load(Ordering::Relaxed);
        let position = Control::hud_position_at(control).load(Ordering::Relaxed);
        let scale = f32::from_bits(Control::hud_scale_bits_at(control).load(Ordering::Relaxed));
        let opacity = f32::from_bits(Control::hud_opacity_bits_at(control).load(Ordering::Relaxed));
        let recording = Control::hud_recording_at(control).load(Ordering::Relaxed) != 0;
        let paused = Control::hud_paused_at(control).load(Ordering::Relaxed) != 0;
        let replay = Control::hud_replay_at(control).load(Ordering::Relaxed) != 0;
        let seconds = Control::hud_seconds_at(control).load(Ordering::Relaxed);
        let count = Control::hud_line_count_at(control)
            .load(Ordering::Relaxed)
            .min(proto::HUD_LINES as u32) as usize;
        let crosshair = if Control::hud_crosshair_at(control).load(Ordering::Relaxed) != 0 {
            Some(CrosshairSnapshot {
                style: Control::hud_crosshair_style_at(control)
                    .load(Ordering::Relaxed)
                    .min(3),
                size: Control::hud_crosshair_size_at(control)
                    .load(Ordering::Relaxed)
                    .clamp(2, 64),
                thickness: Control::hud_crosshair_thickness_at(control)
                    .load(Ordering::Relaxed)
                    .clamp(1, 16),
                gap: Control::hud_crosshair_gap_at(control)
                    .load(Ordering::Relaxed)
                    .min(64),
                color: Control::hud_crosshair_color_at(control).load(Ordering::Relaxed)
                    & 0x00FF_FFFF,
                outline: Control::hud_crosshair_outline_at(control).load(Ordering::Relaxed) != 0,
                opacity: f32::from_bits(
                    Control::hud_crosshair_opacity_bits_at(control).load(Ordering::Relaxed),
                )
                .clamp(0.1, 1.0),
            })
        } else {
            None
        };

        let title = if flags & 1 != 0 {
            read_utf16((*control).hud_title.as_ptr(), proto::HUD_TITLE_UNITS)
        } else {
            String::new()
        };
        let mut lines = Vec::with_capacity(count);
        for index in 0..count {
            let line = &(*control).hud_lines[index];
            let label = read_utf16(line.label.as_ptr(), proto::HUD_LABEL_UNITS);
            let value = read_utf16(line.value.as_ptr(), proto::HUD_VALUE_UNITS);
            if !label.is_empty() {
                lines.push((label, value));
            }
        }

        let after = Control::hud_seq_at(control).load(Ordering::Acquire);
        if seq != after {
            return None;
        }
        Some(Snapshot {
            seq,
            title,
            lines,
            position,
            scale,
            opacity,
            recording,
            paused,
            replay,
            seconds,
            crosshair,
        })
    }
}

unsafe fn read_utf16(pointer: *const u16, units: usize) -> String {
    // SAFETY: указатель смотрит в массив нужной длины внутри блока.
    let slice = unsafe { std::slice::from_raw_parts(pointer, units) };
    let end = slice.iter().position(|&value| value == 0).unwrap_or(units);
    String::from_utf16_lossy(&slice[..end])
}

fn render_panel(
    snapshot: &Snapshot,
    scale: f32,
    screen_width: u32,
    screen_height: u32,
) -> Option<Panel> {
    let padding = (12.0 * scale).round().max(6.0) as i32;
    let margin = (18.0 * scale).round().max(6.0) as i32;
    let accent = (3.0 * scale).round().max(2.0) as i32;
    let row_height = (20.0 * scale).round().max(14.0) as i32;
    let title_height = if snapshot.title.is_empty() {
        0
    } else {
        (24.0 * scale).round().max(16.0) as i32
    };
    let show_record = snapshot.recording || snapshot.replay;
    let record_height = if show_record {
        (22.0 * scale).round().max(16.0) as i32
    } else {
        0
    };
    let content_x = padding + accent + (8.0 * scale).round() as i32;

    // SAFETY: GDI-объекты создаются и удаляются внутри функции.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return None;
        }
        let title_font = create_font(-((15.0 * scale).round().max(10.0) as i32), FW_SEMIBOLD.0);
        let body_font = create_font(-((13.0 * scale).round().max(9.0) as i32), FW_NORMAL.0);
        let record_font = create_font(-((12.0 * scale).round().max(9.0) as i32), FW_SEMIBOLD.0);
        let title_wide: Vec<u16> = snapshot.title.encode_utf16().collect();
        let record_text = record_label(snapshot);
        let record_wide: Vec<u16> = record_text.encode_utf16().collect();

        let mut title_size = SIZE::default();
        if !title_wide.is_empty() {
            let _ = SelectObject(dc, HGDIOBJ(title_font.0));
            let _ = GetTextExtentPoint32W(dc, &title_wide, &mut title_size);
        }

        let mut content_width = title_size.cx;
        let mut line_sizes = Vec::with_capacity(snapshot.lines.len());
        let _ = SelectObject(dc, HGDIOBJ(body_font.0));
        for (label, value) in &snapshot.lines {
            let label_wide: Vec<u16> = label.encode_utf16().collect();
            let value_wide: Vec<u16> = value.encode_utf16().collect();
            let mut label_size = SIZE::default();
            let mut value_size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &label_wide, &mut label_size);
            let _ = GetTextExtentPoint32W(dc, &value_wide, &mut value_size);
            content_width =
                content_width.max(label_size.cx + (16.0 * scale).round() as i32 + value_size.cx);
            line_sizes.push((label_wide, value_wide, value_size.cx));
        }

        let mut record_size = SIZE::default();
        if show_record {
            let _ = SelectObject(dc, HGDIOBJ(record_font.0));
            let _ = GetTextExtentPoint32W(dc, &record_wide, &mut record_size);
            content_width = content_width.max(record_size.cx + (20.0 * scale).round() as i32);
        }

        let minimum = (210.0 * scale).round() as i32;
        let mut width = (content_width + padding * 2 + accent).max(minimum);
        let mut height =
            padding * 2 + title_height + row_height * snapshot.lines.len() as i32 + record_height;
        width = width.min((screen_width as i32 - margin * 2).max(32));
        height = height.min((screen_height as i32 - margin * 2).max(32));
        if width < 16 || height < 16 {
            let _ = DeleteObject(HGDIOBJ(title_font.0));
            let _ = DeleteObject(HGDIOBJ(body_font.0));
            let _ = DeleteObject(HGDIOBJ(record_font.0));
            let _ = DeleteDC(dc);
            return None;
        }

        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) => bitmap,
            Err(_) => {
                let _ = DeleteObject(HGDIOBJ(title_font.0));
                let _ = DeleteObject(HGDIOBJ(body_font.0));
                let _ = DeleteObject(HGDIOBJ(record_font.0));
                let _ = DeleteDC(dc);
                return None;
            }
        };
        let _ = SelectObject(dc, HGDIOBJ(bitmap.0));

        let background = CreateSolidBrush(COLORREF(rgb(18, 20, 22)));
        let full = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        FillRect(dc, &full, background);
        let _ = DeleteObject(HGDIOBJ(background.0));
        let accent_brush = CreateSolidBrush(COLORREF(rgb(118, 185, 0)));
        let accent_rect = RECT {
            left: 0,
            top: 0,
            right: accent,
            bottom: height,
        };
        FillRect(dc, &accent_rect, accent_brush);
        let _ = DeleteObject(HGDIOBJ(accent_brush.0));

        let _ = SetBkMode(dc, TRANSPARENT);
        let mut y = padding;
        if !title_wide.is_empty() {
            let _ = SelectObject(dc, HGDIOBJ(title_font.0));
            let _ = SetTextColor(dc, COLORREF(rgb(118, 185, 0)));
            let _ = TextOutW(dc, content_x, y, &title_wide);
            y += title_height;
        }
        let _ = SelectObject(dc, HGDIOBJ(body_font.0));
        for (label, (label_wide, value_wide, value_width)) in
            snapshot.lines.iter().zip(line_sizes.iter())
        {
            let _ = SetTextColor(dc, COLORREF(rgb(139, 145, 155)));
            let _ = TextOutW(dc, content_x, y, label_wide);
            let _ = SetTextColor(dc, COLORREF(rgb(230, 232, 234)));
            let value_x = width - padding - *value_width;
            let _ = TextOutW(dc, value_x, y, value_wide);
            let _ = label;
            y += row_height;
        }
        if show_record {
            let _ = SelectObject(dc, HGDIOBJ(record_font.0));
            let dot = CreateSolidBrush(COLORREF(if snapshot.paused {
                rgb(224, 179, 90)
            } else if snapshot.recording {
                rgb(224, 87, 76)
            } else {
                rgb(118, 185, 0)
            }));
            let dot_rect = RECT {
                left: content_x,
                top: y + (6.0 * scale).round() as i32,
                right: content_x + (8.0 * scale).round().max(5.0) as i32,
                bottom: y + (6.0 * scale).round() as i32 + (8.0 * scale).round().max(5.0) as i32,
            };
            FillRect(dc, &dot_rect, dot);
            let _ = DeleteObject(HGDIOBJ(dot.0));
            let _ = SetTextColor(dc, COLORREF(rgb(230, 232, 234)));
            let _ = TextOutW(
                dc,
                content_x + (16.0 * scale).round() as i32,
                y,
                &record_wide,
            );
        }

        let bytes =
            std::slice::from_raw_parts(bits.cast::<u8>(), (width * height * 4) as usize).to_vec();

        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteObject(HGDIOBJ(title_font.0));
        let _ = DeleteObject(HGDIOBJ(body_font.0));
        let _ = DeleteObject(HGDIOBJ(record_font.0));
        let _ = DeleteDC(dc);

        let mut pixels = bytes;
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        Some(Panel {
            width: width as u32,
            height: height as u32,
            pixels,
        })
    }
}

fn record_label(snapshot: &Snapshot) -> String {
    let seconds = snapshot.seconds;
    let time = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds / 60) % 60,
        seconds % 60
    );
    if snapshot.recording && snapshot.paused {
        format!("PAUSED {time}")
    } else if snapshot.recording {
        format!("REC {time}")
    } else if snapshot.replay {
        "MOMENTS".to_string()
    } else {
        String::new()
    }
}

fn create_font(height: i32, weight: u32) -> HFONT {
    // SAFETY: имя шрифта — константа, объект удаляется вызывающим.
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            DEFAULT_PITCH.0 as u32,
            windows::core::w!("Segoe UI"),
        )
    }
}

fn rgb(red: u8, green: u8, blue: u8) -> u32 {
    u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16)
}

fn create_panel_texture(
    device: &ID3D11Device,
    panel: &Panel,
) -> windows::core::Result<PanelTexture> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: panel.width,
        Height: panel.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: panel.pixels.as_ptr().cast(),
        SysMemPitch: panel.width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture))? };
    let texture = texture
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    let mut view = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut view))? };
    let view =
        view.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    Ok(PanelTexture {
        width: panel.width,
        height: panel.height,
        _texture: texture,
        view,
    })
}

fn create_gpu(device: &ID3D11Device) -> windows::core::Result<Gpu> {
    if HUD_VERTEX.is_empty() || HUD_PIXEL.is_empty() {
        return Err(windows::core::Error::from(
            windows::Win32::Foundation::E_FAIL,
        ));
    }

    let elements = [
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: s!("POSITION"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D11_INPUT_ELEMENT_DESC {
            SemanticName: s!("TEXCOORD"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 8,
            InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
    ];
    let mut layout = None;
    let mut vertex = None;
    let mut pixel = None;
    unsafe {
        device.CreateInputLayout(&elements, HUD_VERTEX, Some(&mut layout))?;
        device.CreateVertexShader(HUD_VERTEX, None, Some(&mut vertex))?;
        device.CreatePixelShader(HUD_PIXEL, None, Some(&mut pixel))?;
    }
    let layout =
        layout.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    let vertex =
        vertex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    let pixel =
        pixel.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let vertex_desc = D3D11_BUFFER_DESC {
        ByteWidth: (std::mem::size_of::<Vertex>() * 6) as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut vertices = None;
    unsafe { device.CreateBuffer(&vertex_desc, None, Some(&mut vertices))? };
    let vertices =
        vertices.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let constant_desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<HudConstants>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let initial = HudConstants {
        opacity: 0.85,
        padding: [0.0; 3],
    };
    let initial_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: (&initial as *const HudConstants).cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut constants = None;
    unsafe { device.CreateBuffer(&constant_desc, Some(&initial_data), Some(&mut constants))? };
    let constants =
        constants.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let sampler_desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: 0.0,
    };
    let mut sampler = None;
    unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler))? };
    let sampler =
        sampler.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let blend_desc = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: false.into(),
        IndependentBlendEnable: false.into(),
        RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        }; 8],
    };
    let mut blend = None;
    unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend))? };
    let blend =
        blend.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let rasterizer_desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthClipEnable: false.into(),
        ScissorEnable: false.into(),
        MultisampleEnable: false.into(),
        AntialiasedLineEnable: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
    };
    let mut rasterizer = None;
    unsafe { device.CreateRasterizerState(&rasterizer_desc, Some(&mut rasterizer))? };
    let rasterizer =
        rasterizer.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let depth_desc = D3D11_DEPTH_STENCIL_DESC {
        DepthEnable: false.into(),
        DepthWriteMask: windows::Win32::Graphics::Direct3D11::D3D11_DEPTH_WRITE_MASK_ZERO,
        DepthFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_ALWAYS,
        StencilEnable: false.into(),
        StencilReadMask: 0,
        StencilWriteMask: 0,
        FrontFace: windows::Win32::Graphics::Direct3D11::D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D11_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
            StencilPassOp: D3D11_STENCIL_OP_KEEP,
            StencilFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_ALWAYS,
        },
        BackFace: windows::Win32::Graphics::Direct3D11::D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D11_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
            StencilPassOp: D3D11_STENCIL_OP_KEEP,
            StencilFunc: windows::Win32::Graphics::Direct3D11::D3D11_COMPARISON_ALWAYS,
        },
    };
    let mut depth = None;
    unsafe { device.CreateDepthStencilState(&depth_desc, Some(&mut depth))? };
    let depth =
        depth.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    Ok(Gpu {
        device: device.as_raw() as usize,
        vertex,
        pixel,
        layout,
        vertices,
        constants,
        sampler,
        blend,
        rasterizer,
        depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
        D3D11_USAGE_DEFAULT,
    };

    /// Устройство Direct3D 11: сначала настоящее, потом программное.
    fn device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            // SAFETY: указатели — на живые переменные, параметры заполнены.
            let created = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(0),
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device as *mut _),
                    None,
                    Some(&mut context as *mut _),
                )
            };
            if created.is_ok() {
                if let (Some(device), Some(context)) = (device, context) {
                    return Some((device, context));
                }
            }
        }
        None
    }

    /// Маленькая текстура как цель вывода.
    fn target(device: &ID3D11Device) -> Option<ID3D11RenderTargetView> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 4,
            Height: 4,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: описание заполнено, указатель — на живую переменную.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture as *mut _)) }.ok()?;
        let texture = texture?;
        let mut view: Option<ID3D11RenderTargetView> = None;
        // SAFETY: текстура создана как цель вывода, дескриптор не нужен.
        unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view as *mut _)) }.ok()?;
        view
    }

    #[test]
    fn состояние_конвейера_возвращается() {
        let Some((device, context)) = device() else {
            return;
        };
        let Some(first) = target(&device) else {
            return;
        };
        let Some(second) = target(&device) else {
            return;
        };

        // SAFETY: состояние меняется на живом контексте этого потока.
        unsafe {
            context.OMSetRenderTargets(
                Some(&[Some(first.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            let saved = SavedState::capture(&context);
            context.OMSetRenderTargets(
                Some(&[Some(second.clone())]),
                None::<&ID3D11DepthStencilView>,
            );
            saved.restore(&context);
        }

        let mut views = vec![None::<ID3D11RenderTargetView>; MAX_RENDER_TARGETS];
        let mut depth: Option<ID3D11DepthStencilView> = None;
        // SAFETY: контекст жив, буферы лежат на стеке.
        unsafe { context.OMGetRenderTargets(Some(&mut views[..]), Some(&mut depth as *mut _)) };

        assert_eq!(
            views[0].as_ref().map(|view| view.as_raw()),
            Some(first.as_raw()),
            "после восстановления должна вернуться исходная цель вывода"
        );
    }
}

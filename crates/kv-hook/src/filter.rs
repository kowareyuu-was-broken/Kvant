//! Живой цветовой фильтр игры.
//!
//! В отличие от оверлея, который рисует панель поверх кадра, фильтр правит
//! сам кадр: яркость, контраст, насыщенность, гамму и теплоту. Игрок видит
//! картинку уже исправленной, и в запись она попадает такой же — расчёт тот
//! же, что в шейдере записи (`kv-capture/shaders/quad.hlsl`).
//!
//! ## Как кадр правится на месте
//!
//! Читать и писать один и тот же задний буфер в одном проходе нельзя,
//! поэтому кадр сначала рисуется во временную текстуру через шейдер, а
//! потом копируется обратно. Копирование остаётся на видеокарте.
//!
//! ## Когда фильтр молчит
//!
//! Если задний буфер нельзя прочитать как текстуру (нет привязки
//! `SHADER_RESOURCE`) или шейдеры не собраны, фильтр просто не применяется:
//! игра продолжает рисовать как обычно. Повреждать кадр игры нельзя.

use std::sync::atomic::Ordering;
use std::sync::Mutex;

use kv_hook_proto::Control;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BLEND_DESC, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_STENCIL_OP_KEEP, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain;

use crate::hud::SavedState;

const FILTER_VERTEX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/filter_vertex.bin"));
const FILTER_PIXEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/filter_pixel.bin"));

/// Один фильтр на процесс: Present главной цепочки идёт из одного потока.
static STATE: Mutex<Option<Filter>> = Mutex::new(None);

/// Параметры, которые видит шейдер: совпадают с `cbuffer Params`.
#[repr(C)]
#[derive(Clone, Copy)]
struct FilterParams {
    /// Яркость, контраст, насыщенность, гамма.
    adjust: [f32; 4],
    /// Умножители красного, зелёного, синего.
    tint: [f32; 4],
}

impl FilterParams {
    /// Нейтральные значения: кадр не меняется.
    fn identity() -> Self {
        Self {
            adjust: [0.0, 1.0, 1.0, 1.0],
            tint: [1.0, 1.0, 1.0, 0.0],
        }
    }

    fn is_identity(&self) -> bool {
        self.adjust == [0.0, 1.0, 1.0, 1.0] && self.tint[0] == 1.0 && self.tint[2] == 1.0
    }
}

struct Gpu {
    device: usize,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    rasterizer: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
}

/// Временная текстура под текущий задний буфер.
struct Target {
    backbuffer: usize,
    width: u32,
    height: u32,
    format: u32,
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
}

struct Filter {
    gpu: Option<Gpu>,
    target: Option<Target>,
}

/// Применяет фильтр к заднему буферу цепочки, если агент его включил.
pub(crate) fn apply(control: *mut Control, swapchain: &IDXGISwapChain) {
    // SAFETY: блок управления отображён и живёт до выгрузки DLL.
    let active = unsafe { Control::filter_active_at(control).load(Ordering::Acquire) != 0 };
    if !active {
        return;
    }
    // SAFETY: блок управления отображён; параметры читаются атомарно.
    let params = unsafe {
        let brightness =
            f32::from_bits(Control::filter_brightness_bits_at(control).load(Ordering::Relaxed))
                .clamp(-1.0, 1.0);
        let contrast =
            f32::from_bits(Control::filter_contrast_bits_at(control).load(Ordering::Relaxed))
                .clamp(0.0, 3.0);
        let saturation =
            f32::from_bits(Control::filter_saturation_bits_at(control).load(Ordering::Relaxed))
                .clamp(0.0, 3.0);
        let gamma = f32::from_bits(Control::filter_gamma_bits_at(control).load(Ordering::Relaxed))
            .clamp(0.5, 2.5);
        let temperature =
            f32::from_bits(Control::filter_temperature_bits_at(control).load(Ordering::Relaxed))
                .clamp(-1.0, 1.0);
        // Теплота поднимает красный и опускает синий — как в шейдере записи.
        let warmth = 0.15 * temperature;
        FilterParams {
            adjust: [brightness, contrast, saturation, gamma],
            tint: [1.0 + warmth, 1.0, 1.0 - warmth, 0.0],
        }
    };
    if params.is_identity() {
        return;
    }

    // SAFETY: цепочка жива на момент вызова Present.
    let desc = match unsafe { swapchain.GetDesc() } {
        Ok(desc) => desc,
        Err(_) => return,
    };
    if desc.BufferDesc.Width == 0 || desc.BufferDesc.Height == 0 {
        return;
    }
    if desc.BufferDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
        && desc.BufferDesc.Format != DXGI_FORMAT_R8G8B8A8_UNORM
    {
        return;
    }
    if desc.SampleDesc.Count != 1 {
        return;
    }
    if !super::select_main(swapchain, &desc) {
        return;
    }

    // SAFETY: устройство и контекст принадлежат живой цепочке.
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

    apply_pass(
        &device,
        &context,
        &backbuffer,
        desc.BufferDesc.Width,
        desc.BufferDesc.Height,
        desc.BufferDesc.Format,
        params,
    );
}

/// Рисует кадр через фильтр во временную текстуру и копирует обратно.
///
/// Вынесено отдельно от цепочки, чтобы проход можно было проверить на
/// программном устройстве Direct3D без игры. Возвращает `false`, если
/// фильтр применить нельзя: кадр остаётся нетронутым.
fn apply_pass(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    backbuffer: &ID3D11Texture2D,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    params: FilterParams,
) -> bool {
    if FILTER_VERTEX.is_empty() || FILTER_PIXEL.is_empty() {
        return false;
    }

    let mut guard = STATE.lock().unwrap_or_else(|poison| poison.into_inner());
    let filter = guard.get_or_insert_with(|| Filter {
        gpu: None,
        target: None,
    });

    if filter
        .gpu
        .as_ref()
        .is_some_and(|gpu| gpu.device != device.as_raw() as usize)
    {
        filter.gpu = None;
        filter.target = None;
    }
    if filter.gpu.is_none() {
        match create_gpu(device) {
            Ok(gpu) => filter.gpu = Some(gpu),
            Err(error) => {
                super::log(&format!("фильтр: шейдеры не создались: {error}"));
                return false;
            }
        }
    }
    let Some(gpu) = filter.gpu.as_ref() else {
        return false;
    };

    let backbuffer_ptr = backbuffer.as_raw() as usize;
    let needs_target = filter.target.as_ref().is_none_or(|target| {
        target.backbuffer != backbuffer_ptr
            || target.width != width
            || target.height != height
            || target.format != format.0 as u32
    });
    if needs_target {
        match create_target(device, backbuffer_ptr, width, height, format) {
            Ok(target) => filter.target = Some(target),
            Err(error) => {
                super::log(&format!("фильтр: временная текстура не создалась: {error}"));
                return false;
            }
        }
    }
    let Some(target) = filter.target.as_ref() else {
        return false;
    };

    // Задний буфер должен читаться как текстура. У части игр такой
    // привязки нет — тогда фильтр молча пропускается.
    let mut source_view = None;
    if unsafe { device.CreateShaderResourceView(backbuffer, None, Some(&mut source_view)) }.is_err()
    {
        return false;
    }
    let Some(source_view) = source_view else {
        return false;
    };

    // SAFETY: состояние контекста снимается до первой правки и возвращается
    // после неё; все ресурсы созданы на этом устройстве и живы.
    unsafe {
        let saved = SavedState::capture(context);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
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
                (&params as *const FilterParams).cast::<u8>(),
                mapped.pData.cast::<u8>(),
                std::mem::size_of::<FilterParams>(),
            );
            context.Unmap(&gpu.constants, 0);
        }

        context.IASetInputLayout(None);
        context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context.VSSetShader(&gpu.vertex, None);
        context.PSSetShader(&gpu.pixel, None);
        context.PSSetConstantBuffers(0, Some(&[Some(gpu.constants.clone())]));
        context.PSSetShaderResources(0, Some(&[Some(source_view)]));
        context.PSSetSamplers(0, Some(&[Some(gpu.sampler.clone())]));
        context.OMSetRenderTargets(
            Some(&[Some(target.rtv.clone())]),
            None::<&ID3D11DepthStencilView>,
        );
        context.OMSetDepthStencilState(&gpu.depth, 0);
        context.RSSetState(&gpu.rasterizer);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        context.RSSetViewports(Some(&[viewport]));
        context.OMSetBlendState(&gpu.blend, None, u32::MAX);
        context.Draw(3, 0);

        // Снимаем привязки перед копированием: задний буфер не должен
        // одновременно читаться шейдером и писаться копированием.
        context.PSSetShaderResources(0, Some(&[None::<ID3D11ShaderResourceView>]));
        context.OMSetRenderTargets(Some(&[None]), None::<&ID3D11DepthStencilView>);
        context.CopyResource(backbuffer, &target.texture);

        saved.restore(context);
    }
    true
}

fn create_target(
    device: &ID3D11Device,
    backbuffer: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> windows::core::Result<Target> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: описание заполнено, указатель — на живую переменную.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    let texture = texture
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    let mut rtv = None;
    // SAFETY: текстура создана как цель вывода.
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv))? };
    let rtv =
        rtv.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    Ok(Target {
        backbuffer,
        width,
        height,
        format: format.0 as u32,
        texture,
        rtv,
    })
}

fn create_gpu(device: &ID3D11Device) -> windows::core::Result<Gpu> {
    let mut vertex = None;
    let mut pixel = None;
    // SAFETY: код шейдеров собран при сборке программы.
    unsafe {
        device.CreateVertexShader(FILTER_VERTEX, None, Some(&mut vertex))?;
        device.CreatePixelShader(FILTER_PIXEL, None, Some(&mut pixel))?;
    }
    let vertex =
        vertex.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    let pixel =
        pixel.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    let constant_desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<FilterParams>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let initial = FilterParams::identity();
    let initial_data = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
        pSysMem: (&initial as *const FilterParams).cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut constants = None;
    // SAFETY: описание и начальные данные заполнены.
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
    // SAFETY: описание заполнено.
    unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler))? };
    let sampler =
        sampler.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    // Фильтр пишет кадр целиком, без смешивания: прозрачность здесь ни к чему.
    let blend_desc = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: false.into(),
        IndependentBlendEnable: false.into(),
        RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: false.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_ZERO,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        }; 8],
    };
    let mut blend = None;
    // SAFETY: описание заполнено.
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
    // SAFETY: описание заполнено.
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
    // SAFETY: описание заполнено.
    unsafe { device.CreateDepthStencilState(&depth_desc, Some(&mut depth))? };
    let depth =
        depth.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

    Ok(Gpu {
        device: device.as_raw() as usize,
        vertex,
        pixel,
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
        D3D11CreateDevice, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_USAGE_STAGING,
    };

    fn device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            // SAFETY: указатели — на живые переменные.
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

    /// Задний буфер 4×4, залитый одним цветом.
    fn backbuffer(device: &ID3D11Device, color: [u8; 4]) -> Option<ID3D11Texture2D> {
        let mut pixels = [0u8; 4 * 4 * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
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
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: 4 * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: описание и начальные данные заполнены.
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture as *mut _)) }.ok()?;
        texture
    }

    /// Читает первый пиксель заднего буфера через staging-текстуру.
    fn read_pixel(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
    ) -> Option<[u8; 4]> {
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
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: описание заполнено.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging as *mut _)) }.ok()?;
        let staging = staging?;
        // SAFETY: текстуры одного устройства и формата.
        unsafe {
            context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .ok()?;
            let row = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), 4);
            let pixel = [row[0], row[1], row[2], row[3]];
            context.Unmap(&staging, 0);
            Some(pixel)
        }
    }

    #[test]
    fn яркость_осветляет_кадр() {
        let Some((device, context)) = device() else {
            return;
        };
        // Серый 100: после яркости +0.1 должно стать около 125.
        let Some(buffer) = backbuffer(&device, [100, 100, 100, 255]) else {
            return;
        };
        let params = FilterParams {
            adjust: [0.1, 1.0, 1.0, 1.0],
            tint: [1.0, 1.0, 1.0, 0.0],
        };
        if FILTER_VERTEX.is_empty() || FILTER_PIXEL.is_empty() {
            return;
        }
        assert!(apply_pass(
            &device,
            &context,
            &buffer,
            4,
            4,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            params
        ));
        let Some(pixel) = read_pixel(&device, &context, &buffer) else {
            return;
        };
        assert!(
            (pixel[0] as i32 - 125).abs() <= 2,
            "ожидалось ~125, получено {}",
            pixel[0]
        );
        assert_eq!(pixel[3], 255, "прозрачность не должна меняться");
    }

    #[test]
    fn нейтральный_фильтр_не_меняет_кадр() {
        let Some((device, context)) = device() else {
            return;
        };
        let Some(buffer) = backbuffer(&device, [40, 80, 160, 255]) else {
            return;
        };
        if FILTER_VERTEX.is_empty() || FILTER_PIXEL.is_empty() {
            return;
        }
        assert!(apply_pass(
            &device,
            &context,
            &buffer,
            4,
            4,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            FilterParams::identity()
        ));
        let Some(pixel) = read_pixel(&device, &context, &buffer) else {
            return;
        };
        assert_eq!(pixel, [40, 80, 160, 255]);
    }
}

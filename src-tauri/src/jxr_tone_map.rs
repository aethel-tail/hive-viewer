//! HDR half-float JPEG XR 的 Windows Direct2D 标准 HDR→SDR 预览链。
//! 仅由 `jxr` 在 WIC 源格式为 `64bppRGBAHalf` 时调用；调用方须已在当前线程初始化 COM。
//! 链路：WIC FP16（PRGBAHalf）→ ColorManagement（源 ICC / 默认 scRGB → scRGB）
//! → HdrToneMap（InputMaxLuminance=MaxCLL、OutputMaxLuminance=203、DisplayMode=HDR）
//! → WhiteLevelAdjustment（80 → 203 nits）→ FP16 staging 回读 → straight alpha + sRGB OETF RGBA8。

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::{LazyLock, Mutex};

use image::RgbaImage;
use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HMODULE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COMPOSITE_MODE_SOURCE_COPY, D2D1_PIXEL_FORMAT, D2D_RECT_U,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1ColorManagement, CLSID_D2D1HdrToneMap, CLSID_D2D1WhiteLevelAdjustment,
    D2D1CreateDevice, ID2D1Bitmap, ID2D1Bitmap1, ID2D1ColorContext, ID2D1Device,
    ID2D1DeviceContext, ID2D1Effect, ID2D1Image, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED,
    D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE, D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT,
    D2D1_COLORMANAGEMENT_PROP_QUALITY, D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT,
    D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT, D2D1_COLORMANAGEMENT_QUALITY_BEST,
    D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC, D2D1_COLOR_SPACE_SCRGB,
    D2D1_CREATION_PROPERTIES, D2D1_DEBUG_LEVEL_NONE, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_HDRTONEMAP_DISPLAY_MODE_HDR, D2D1_HDRTONEMAP_PROP_DISPLAY_MODE,
    D2D1_HDRTONEMAP_PROP_INPUT_MAX_LUMINANCE, D2D1_HDRTONEMAP_PROP_OUTPUT_MAX_LUMINANCE,
    D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_MAP_OPTIONS_READ, D2D1_PROPERTY_TYPE_FLOAT,
    D2D1_PROPERTY_TYPE_UNKNOWN, D2D1_THREADING_MODE_MULTI_THREADED,
    D2D1_WHITELEVELADJUSTMENT_PROP_INPUT_WHITE_LEVEL,
    D2D1_WHITELEVELADJUSTMENT_PROP_OUTPUT_WHITE_LEVEL,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};
use windows::Win32::Graphics::Imaging::{IWICBitmapFrameDecode, IWICImagingFactory};

use crate::jxr::{
    alloc_pixel_buffer, half_to_f32, half_to_srgb_u8, linear_to_srgb_u8, pixel_buffer_len,
};

const HIST_BINS: usize = 400;
const HIST_MAX_NITS: f64 = 1_000_000.0;
const HIST_GAMMA: f32 = 0.1;
const HIST_PERCENTILE: f64 = 0.9999;
const SDR_WHITE_NITS: f32 = 80.0;
const TONEMAP_OUTPUT_MAX_NITS: f32 = 203.0;
const FALLBACK_MAX_CLL_NITS: f32 = 80.0;

fn bin_to_nits(bin: usize) -> f32 {
    (bin.min(HIST_BINS - 1) as f32 / HIST_BINS as f32).powi(10) * HIST_MAX_NITS as f32
}

fn hist_bin_ref(t: f32) -> usize {
    ((t.powf(HIST_GAMMA) * HIST_BINS as f32).floor() as usize).min(HIST_BINS - 1)
}

static HIST_BIN_THRESHOLDS: LazyLock<[f32; HIST_BINS]> = LazyLock::new(|| {
    let mut thresholds = [0.0f32; HIST_BINS];
    for (bin, slot) in thresholds.iter_mut().enumerate().skip(1) {
        let mut bound = (bin as f32 / HIST_BINS as f32).powi(10);
        while bound > 0.0 && hist_bin_ref(bound.next_down()) >= bin {
            bound = bound.next_down();
        }
        while bound < 1.0 && hist_bin_ref(bound) < bin {
            bound = bound.next_up();
        }
        *slot = bound;
    }
    thresholds
});

fn hist_bin_lookup(thresholds: &[f32; HIST_BINS], t: f32) -> usize {
    thresholds
        .partition_point(|&bound| bound <= t)
        .saturating_sub(1)
}

#[cfg(test)]
fn hist_bin_for_t(t: f32) -> usize {
    hist_bin_lookup(&HIST_BIN_THRESHOLDS, t)
}

/// IEEE-754 binary32 → binary16（round-to-nearest-even；处理零、次正规数、溢出→inf、NaN）。
fn f32_to_half_bits(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;

    if exp == 0xff {
        return if mant != 0 {
            sign | 0x7e00
        } else {
            sign | 0x7c00
        };
    }

    let half_exp = exp - 127 + 15;
    if half_exp >= 31 {
        return sign | 0x7c00;
    }

    if half_exp <= 0 {
        if half_exp < -10 {
            return sign;
        }
        let full_mant = mant | 0x0080_0000;
        let shift = (14 - half_exp) as u32;
        let half_mant = full_mant >> shift;
        let rem = full_mant & ((1u32 << shift) - 1);
        let half = 1u32 << (shift - 1);
        let round_up = rem > half || (rem == half && (half_mant & 1) != 0);
        return sign | (half_mant as u16 + round_up as u16);
    }

    let half_mant = mant >> 13;
    let rem = mant & 0x1fff;
    let round_up = rem > 0x1000 || (rem == 0x1000 && (half_mant & 1) != 0);
    let rounded_mant = half_mant + round_up as u32;
    if rounded_mant == 0x400 {
        let next_exp = (half_exp + 1) as u16;
        if next_exp >= 31 {
            sign | 0x7c00
        } else {
            sign | (next_exp << 10)
        }
    } else {
        sign | ((half_exp as u16) << 10) | rounded_mant as u16
    }
}

fn premultiply_rgba_half_in_place(raw: &mut [u8]) {
    for px in raw.chunks_exact_mut(8) {
        let a_bits = u16::from_le_bytes([px[6], px[7]]);
        if a_bits == 0x3C00 {
            continue;
        }
        let a = half_to_f32(a_bits);
        if !a.is_finite() || a <= 0.0 {
            px[0..6].fill(0);
            if !a.is_finite() || a < 0.0 {
                px[6] = 0;
                px[7] = 0;
            }
        } else if a < 1.0 {
            for c in 0..3 {
                let off = c * 2;
                let v = half_to_f32(u16::from_le_bytes([px[off], px[off + 1]]));
                let out = f32_to_half_bits(v * a).to_le_bytes();
                px[off] = out[0];
                px[off + 1] = out[1];
            }
        }
    }
}

/// 对 straight scRGB FP16 像素（小端 RGBA half，每像素 8 字节）计算 99.99% 分位 MaxCLL。
/// 非有限像素忽略；无有效样本或结果异常时安全回退 80 nits。
pub(crate) fn compute_max_cll_nits(raw_rgba_half: &[u8]) -> f32 {
    let mut bins = [0u64; HIST_BINS];
    let mut total = 0u64;
    let thresholds = &*HIST_BIN_THRESHOLDS;
    for px in raw_rgba_half.chunks_exact(8) {
        let r = half_to_f32(u16::from_le_bytes([px[0], px[1]]));
        let g = half_to_f32(u16::from_le_bytes([px[2], px[3]]));
        let b = half_to_f32(u16::from_le_bytes([px[4], px[5]]));
        if !r.is_finite() || !g.is_finite() || !b.is_finite() {
            continue;
        }
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        if !y.is_finite() {
            continue;
        }
        // scRGB 1.0 = 80 nits；再按 1,000,000 nits 归一化并用精确阈值表二分定位 bin。
        let t = (y * SDR_WHITE_NITS / HIST_MAX_NITS as f32).clamp(0.0, 1.0);
        let bin = hist_bin_lookup(thresholds, t);
        bins[bin] += 1;
        total += 1;
    }
    if total == 0 {
        return FALLBACK_MAX_CLL_NITS;
    }

    // 从最高亮度 bin 向下累计，顶部 0.01% 像素所在 bin 即 99.99 分位。
    let tail_pixels = ((total as f64) * (1.0 - HIST_PERCENTILE)).ceil().max(1.0) as u64;
    let mut high_count = 0u64;
    let mut selected = None;
    for bin in (0..HIST_BINS).rev() {
        high_count = high_count.saturating_add(bins[bin]);
        if high_count >= tail_pixels {
            selected = Some(bin);
            break;
        }
    }
    let nits = selected.map(bin_to_nits).unwrap_or(0.0);
    if !nits.is_finite() || nits < SDR_WHITE_NITS {
        FALLBACK_MAX_CLL_NITS
    } else {
        nits
    }
}

#[derive(Clone)]
struct CachedD2dDevice {
    d3d_device: ID3D11Device,
    d2d_device: ID2D1Device,
}

// SAFETY: D3D11 devices without SINGLETHREADED are free-threaded (we never share an
// immediate context), and the D2D1 device is created with D2D1_THREADING_MODE_MULTI_THREADED.
// Each render creates its own ID2D1DeviceContext outside the global mutex.
unsafe impl Send for CachedD2dDevice {}

static CACHED_D2D: Mutex<Option<CachedD2dDevice>> = Mutex::new(None);

fn is_device_lost_hr(hr: HRESULT) -> bool {
    matches!(
        hr,
        D2DERR_RECREATE_TARGET | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET
    )
}

fn is_d3d_device_lost(d3d_device: &ID3D11Device) -> bool {
    unsafe { d3d_device.GetDeviceRemovedReason() }.is_err()
}

fn create_d3d11_device() -> Result<ID3D11Device, String> {
    let mut last_err = String::new();
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let result = unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        match (result, device) {
            (Ok(()), Some(dev)) => return Ok(dev),
            (Err(e), _) => last_err = format!("{driver:?}: {e}"),
            _ => last_err = format!("{driver:?}: D3D11CreateDevice 未返回设备"),
        }
    }
    Err(format!("创建 D3D11 设备失败（含 WARP 回退）: {last_err}"))
}

fn create_cached_d2d_device() -> Result<CachedD2dDevice, String> {
    let d3d_device = create_d3d11_device()?;
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| format!("获取 DXGI 设备失败: {e}"))?;
    let props = D2D1_CREATION_PROPERTIES {
        threadingMode: D2D1_THREADING_MODE_MULTI_THREADED,
        debugLevel: D2D1_DEBUG_LEVEL_NONE,
        options: D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    };
    let d2d_device = unsafe { D2D1CreateDevice(&dxgi_device, Some(&props)) }
        .map_err(|e| format!("创建 D2D 设备失败: {e}"))?;
    Ok(CachedD2dDevice {
        d3d_device,
        d2d_device,
    })
}

fn get_or_create_d2d_device() -> Result<CachedD2dDevice, String> {
    let mut slot = CACHED_D2D.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = slot.as_ref() {
        if !is_d3d_device_lost(&cached.d3d_device) {
            return Ok(cached.clone());
        }
        *slot = None;
    }
    let fresh = create_cached_d2d_device()?;
    *slot = Some(fresh.clone());
    Ok(fresh)
}

fn invalidate_cached_d2d_device(failed: &CachedD2dDevice) {
    let mut slot = CACHED_D2D.lock().unwrap_or_else(|e| e.into_inner());
    if slot
        .as_ref()
        .is_some_and(|cached| cached.d3d_device.as_raw() == failed.d3d_device.as_raw())
    {
        *slot = None;
    }
}

struct ToneMapErr {
    message: String,
    device_lost: bool,
}

impl ToneMapErr {
    fn from_msg(message: String) -> Self {
        Self {
            message,
            device_lost: false,
        }
    }

    fn from_win(label: &str, err: windows::core::Error) -> Self {
        Self {
            message: format!("{label}: {err}"),
            device_lost: is_device_lost_hr(err.code()),
        }
    }
}

fn set_float(effect: &ID2D1Effect, prop: u32, value: f32) -> Result<(), String> {
    unsafe { effect.SetValue(prop, D2D1_PROPERTY_TYPE_FLOAT, &value.to_ne_bytes()) }
        .map_err(|e| format!("设置 D2D 效果 float 属性 {prop} 失败: {e}"))
}

fn set_enum(effect: &ID2D1Effect, prop: u32, value: i32) -> Result<(), String> {
    unsafe { effect.SetValue(prop, D2D1_PROPERTY_TYPE_UNKNOWN, &value.to_ne_bytes()) }
        .map_err(|e| format!("设置 D2D 效果枚举属性 {prop} 失败: {e}"))
}

fn set_interface<T: Interface>(effect: &ID2D1Effect, prop: u32, value: &T) -> Result<(), String> {
    let raw: *mut c_void = value.as_raw();
    unsafe {
        effect.SetValue(
            prop,
            D2D1_PROPERTY_TYPE_UNKNOWN,
            std::slice::from_raw_parts(
                &raw as *const *mut c_void as *const u8,
                std::mem::size_of::<*mut c_void>(),
            ),
        )
    }
    .map_err(|e| format!("设置 D2D 效果接口属性 {prop} 失败: {e}"))
}

fn source_color_context(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    context: &ID2D1DeviceContext,
) -> windows::core::Result<ID2D1ColorContext> {
    if let Ok(wic_context) = unsafe { factory.CreateColorContext() } {
        let mut contexts = [Some(wic_context)];
        let mut count = 0u32;
        let read_ok =
            unsafe { frame.GetColorContexts(&mut contexts, &mut count) }.is_ok() && count >= 1;
        if read_ok {
            if let Some(Some(wic_context)) = contexts.into_iter().next() {
                if let Ok(color_context) =
                    unsafe { context.CreateColorContextFromWicColorContext(&wic_context) }
                {
                    return Ok(color_context);
                }
            }
        }
    }
    // 浮点源无内嵌 profile 时按 scRGB 解释（与 HDR Image Viewer 参考实现一致）。
    unsafe { context.CreateColorContext(D2D1_COLOR_SPACE_SCRGB, None) }
}

/// 对 half-float 帧执行 D2D HDR→SDR 效果链，返回 straight-alpha sRGB RGBA8 和计算得到的 MaxCLL。
pub(crate) fn tone_map_hdr_half_frame(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    width: u32,
    height: u32,
) -> Result<(RgbaImage, f32), String> {
    let (stride, raw_len) = pixel_buffer_len(width, height, 8)?;
    let mut straight = alloc_pixel_buffer(raw_len, "JPEG XR 半精度像素")?;
    unsafe { frame.CopyPixels(std::ptr::null(), stride, &mut straight) }
        .map_err(|e| format!("WIC 读取 HDR JPEG XR 半精度像素失败: {e}"))?;
    let max_cll_nits = compute_max_cll_nits(&straight);
    premultiply_rgba_half_in_place(&mut straight);

    let mut straight = Some(straight);
    for attempt in 0..2 {
        if straight.is_none() {
            let mut reloaded = alloc_pixel_buffer(raw_len, "JPEG XR 半精度像素")?;
            unsafe { frame.CopyPixels(std::ptr::null(), stride, &mut reloaded) }
                .map_err(|e| format!("WIC 读取 HDR JPEG XR 半精度像素失败: {e}"))?;
            premultiply_rgba_half_in_place(&mut reloaded);
            straight = Some(reloaded);
        }
        let cached = get_or_create_d2d_device()?;
        match run_d2d_tone_map(
            &cached.d2d_device,
            factory,
            frame,
            width,
            height,
            stride,
            &mut straight,
            max_cll_nits,
        ) {
            Ok(img) => return Ok((img, max_cll_nits)),
            Err(err) => {
                let lost = err.device_lost || is_d3d_device_lost(&cached.d3d_device);
                if lost {
                    invalidate_cached_d2d_device(&cached);
                }
                if lost && attempt == 0 {
                    continue;
                }
                return Err(err.message);
            }
        }
    }
    unreachable!()
}

#[allow(clippy::too_many_arguments)]
fn run_d2d_tone_map(
    d2d_device: &ID2D1Device,
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    width: u32,
    height: u32,
    stride: u32,
    straight: &mut Option<Vec<u8>>,
    max_cll_nits: f32,
) -> Result<RgbaImage, ToneMapErr> {
    let context = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
        .map_err(|e| ToneMapErr::from_win("创建 D2D DeviceContext 失败", e))?;
    unsafe { context.SetDpi(96.0, 96.0) };

    let src_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: ManuallyDrop::new(None),
    };
    let src_buf = straight
        .as_deref()
        .ok_or_else(|| ToneMapErr::from_msg("JPEG XR 半精度像素缓冲缺失".to_string()))?;
    let source_bitmap = unsafe {
        context.CreateBitmap(
            D2D_SIZE_U { width, height },
            Some(src_buf.as_ptr().cast()),
            stride,
            &src_props,
        )
    }
    .map_err(|e| ToneMapErr::from_win("D2D 创建 FP16 源位图失败", e))?;
    // CreateBitmap 已完成上传，立刻释放 CPU 缓冲再分配 GPU 目标/staging 位图。
    drop(straight.take());

    let scrgb_context = unsafe { context.CreateColorContext(D2D1_COLOR_SPACE_SCRGB, None) }
        .map_err(|e| ToneMapErr::from_win("D2D 创建 scRGB ColorContext 失败", e))?;
    let source_cc = source_color_context(factory, frame, &context)
        .map_err(|e| ToneMapErr::from_win("D2D 创建源 ColorContext 失败", e))?;

    let color_mgmt = unsafe { context.CreateEffect(&CLSID_D2D1ColorManagement) }
        .map_err(|e| ToneMapErr::from_win("创建 D2D ColorManagement 效果失败", e))?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_QUALITY.0 as u32,
        D2D1_COLORMANAGEMENT_QUALITY_BEST.0,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_interface(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT.0 as u32,
        &source_cc,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT.0 as u32,
        D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC.0,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_interface(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT.0 as u32,
        &scrgb_context,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE.0 as u32,
        D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED.0,
    )
    .map_err(ToneMapErr::from_msg)?;
    let source_img: ID2D1Image = source_bitmap
        .cast()
        .map_err(|e| ToneMapErr::from_win("源位图转 ID2D1Image 失败", e))?;
    unsafe { color_mgmt.SetInput(0, &source_img, true) };

    let tone_map = unsafe { context.CreateEffect(&CLSID_D2D1HdrToneMap) }
        .map_err(|e| ToneMapErr::from_win("创建 D2D HdrToneMap 效果失败", e))?;
    let color_output = unsafe { color_mgmt.GetOutput() }
        .map_err(|e| ToneMapErr::from_win("获取效果输出失败", e))?;
    set_float(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_INPUT_MAX_LUMINANCE.0 as u32,
        max_cll_nits.max(SDR_WHITE_NITS),
    )
    .map_err(ToneMapErr::from_msg)?;
    set_float(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_OUTPUT_MAX_LUMINANCE.0 as u32,
        TONEMAP_OUTPUT_MAX_NITS,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_enum(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_DISPLAY_MODE.0 as u32,
        D2D1_HDRTONEMAP_DISPLAY_MODE_HDR.0,
    )
    .map_err(ToneMapErr::from_msg)?;
    unsafe { tone_map.SetInput(0, &color_output, true) };

    let white_level = unsafe { context.CreateEffect(&CLSID_D2D1WhiteLevelAdjustment) }
        .map_err(|e| ToneMapErr::from_win("创建 D2D WhiteLevelAdjustment 效果失败", e))?;
    let tone_output = unsafe { tone_map.GetOutput() }
        .map_err(|e| ToneMapErr::from_win("获取效果输出失败", e))?;
    set_float(
        &white_level,
        D2D1_WHITELEVELADJUSTMENT_PROP_INPUT_WHITE_LEVEL.0 as u32,
        SDR_WHITE_NITS,
    )
    .map_err(ToneMapErr::from_msg)?;
    set_float(
        &white_level,
        D2D1_WHITELEVELADJUSTMENT_PROP_OUTPUT_WHITE_LEVEL.0 as u32,
        TONEMAP_OUTPUT_MAX_NITS,
    )
    .map_err(ToneMapErr::from_msg)?;
    unsafe { white_level.SetInput(0, &tone_output, true) };
    let final_output = unsafe { white_level.GetOutput() }
        .map_err(|e| ToneMapErr::from_win("获取效果输出失败", e))?;

    // D2D FP16 中间渲染位图 + CPU_READ staging 位图（参考 HDR Image Viewer 的 FP16 回读方式）。
    let target_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };
    let target_bitmap: ID2D1Bitmap1 =
        unsafe { context.CreateBitmap(D2D_SIZE_U { width, height }, None, 0, &target_props) }
            .map_err(|e| ToneMapErr::from_win("D2D 创建 FP16 中间目标位图失败", e))?;
    let target_image: ID2D1Image = target_bitmap
        .cast()
        .map_err(|e| ToneMapErr::from_win("目标位图转 ID2D1Image 失败", e))?;
    unsafe {
        context.SetTarget(Some(&target_image));
        context.BeginDraw();
        context.DrawImage(
            &final_output,
            None,
            None,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
            D2D1_COMPOSITE_MODE_SOURCE_COPY,
        );
    }
    let draw_result = unsafe { context.EndDraw(None, None) }
        .map_err(|e| ToneMapErr::from_win("D2D EndDraw 失败", e));
    unsafe { context.SetTarget(None::<&ID2D1Image>) };
    draw_result?;

    let staging_props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
        colorContext: ManuallyDrop::new(None),
    };
    let staging_bitmap: ID2D1Bitmap1 =
        unsafe { context.CreateBitmap(D2D_SIZE_U { width, height }, None, 0, &staging_props) }
            .map_err(|e| ToneMapErr::from_win("D2D 创建 FP16 CPU_READ staging 位图失败", e))?;
    let target_base: ID2D1Bitmap = target_bitmap
        .cast()
        .map_err(|e| ToneMapErr::from_win("中间位图转 ID2D1Bitmap 失败", e))?;
    let src_rect = D2D_RECT_U {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe { staging_bitmap.CopyFromBitmap(None, &target_base, Some(&src_rect)) }
        .map_err(|e| ToneMapErr::from_win("D2D staging CopyFromBitmap 失败", e))?;

    let mapped = unsafe { staging_bitmap.Map(D2D1_MAP_OPTIONS_READ) }
        .map_err(|e| ToneMapErr::from_win("D2D staging Map 失败", e))?;
    let read_result = build_rgba8_from_mapped(mapped.pitch, mapped.bits, width, height);
    unsafe {
        let _ = staging_bitmap.Unmap();
    }
    read_result.map_err(ToneMapErr::from_msg)
}

fn build_rgba8_from_mapped(
    pitch: u32,
    bits: *mut u8,
    width: u32,
    height: u32,
) -> Result<RgbaImage, String> {
    let (stride, _) = pixel_buffer_len(width, height, 8)?;
    let row_bytes = stride as usize;
    let (_, out_len) = pixel_buffer_len(width, height, 4)?;
    if bits.is_null() || (pitch as usize) < row_bytes {
        return Err(format!(
            "D2D staging 行距/指针异常: pitch={pitch}, need={row_bytes}, ptr={bits:p}"
        ));
    }
    let mut out = alloc_pixel_buffer(out_len, "JPEG XR tone-mapped RGBA 像素")?;
    for y in 0..height as usize {
        let row_ptr = unsafe { bits.add(y * pitch as usize) };
        let row = unsafe { std::slice::from_raw_parts(row_ptr, row_bytes) };
        let dst_row = &mut out[y * width as usize * 4..(y + 1) * width as usize * 4];
        for (src, dst) in row.chunks_exact(8).zip(dst_row.chunks_exact_mut(4)) {
            let r_bits = u16::from_le_bytes([src[0], src[1]]);
            let g_bits = u16::from_le_bytes([src[2], src[3]]);
            let b_bits = u16::from_le_bytes([src[4], src[5]]);
            let a_bits = u16::from_le_bytes([src[6], src[7]]);
            if a_bits == 0x3C00 {
                dst[0] = half_to_srgb_u8(r_bits);
                dst[1] = half_to_srgb_u8(g_bits);
                dst[2] = half_to_srgb_u8(b_bits);
                dst[3] = 255;
                continue;
            }
            let a_raw = half_to_f32(a_bits);
            if !a_raw.is_finite() || a_raw <= 0.0 {
                dst[0] = 0;
                dst[1] = 0;
                dst[2] = 0;
                dst[3] = 0;
                continue;
            }
            if a_raw >= 1.0 {
                dst[0] = half_to_srgb_u8(r_bits);
                dst[1] = half_to_srgb_u8(g_bits);
                dst[2] = half_to_srgb_u8(b_bits);
                dst[3] = 255;
                continue;
            }
            let unpremul = |v: f32| -> f32 {
                if v.is_finite() {
                    v / a_raw
                } else {
                    0.0
                }
            };
            dst[0] = linear_to_srgb_u8(unpremul(half_to_f32(r_bits)));
            dst[1] = linear_to_srgb_u8(unpremul(half_to_f32(g_bits)));
            dst[2] = linear_to_srgb_u8(unpremul(half_to_f32(b_bits)));
            dst[3] = (a_raw * 255.0).round() as u8;
        }
    }
    RgbaImage::from_raw(width, height, out)
        .ok_or_else(|| "JPEG XR tone-mapped RGBA 尺寸不符".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_pixel(buf: &mut Vec<u8>, r: f32, g: f32, b: f32, a: f32) {
        for v in [r, g, b, a] {
            buf.extend_from_slice(&f32_to_half_bits(v).to_le_bytes());
        }
    }

    #[test]
    fn hist_bin_thresholds_match_reference() {
        let edge_cases = [0.0f32, -0.0, f32::MIN_POSITIVE, 1.0_f32.next_down(), 1.0];
        for t in edge_cases {
            assert_eq!(hist_bin_for_t(t), hist_bin_ref(t), "edge t={t:e}");
        }
        for (bin, &bound) in HIST_BIN_THRESHOLDS.iter().enumerate().skip(1) {
            if bound > 0.0 {
                let below = bound.next_down();
                assert_eq!(
                    hist_bin_for_t(below),
                    hist_bin_ref(below),
                    "below bin={bin} t={below:e}"
                );
            }
            assert_eq!(
                hist_bin_for_t(bound),
                hist_bin_ref(bound),
                "at bin={bin} t={bound:e}"
            );
            if bound < 1.0 {
                let above = bound.next_up();
                assert_eq!(
                    hist_bin_for_t(above),
                    hist_bin_ref(above),
                    "above bin={bin} t={above:e}"
                );
            }
        }
        for i in 0..=1000 {
            let t_lin = i as f32 / 1000.0;
            assert_eq!(hist_bin_for_t(t_lin), hist_bin_ref(t_lin), "lin i={i}");
            let t_log = (10.0f32).powf(-12.0 * (i as f32 / 1000.0));
            assert_eq!(hist_bin_for_t(t_log), hist_bin_ref(t_log), "log i={i}");
        }
    }

    #[test]
    fn f32_to_half_bits_roundtrips_and_handles_special_values() {
        // 零、负零、无穷、NaN
        assert_eq!(f32_to_half_bits(0.0), 0x0000);
        assert_eq!(f32_to_half_bits(-0.0), 0x8000);
        assert_eq!(f32_to_half_bits(f32::INFINITY), 0x7c00);
        assert_eq!(f32_to_half_bits(f32::NEG_INFINITY), 0xfc00);
        assert!(half_to_f32(f32_to_half_bits(f32::NAN)).is_nan());
        // 溢出与下溢（ties-to-even）
        assert_eq!(f32_to_half_bits(65_504.0), 0x7bff);
        assert_eq!(f32_to_half_bits(65_520.0), 0x7c00);
        assert_eq!(f32_to_half_bits(100_000.0), 0x7c00);
        assert_eq!(f32_to_half_bits(-(2.0f32).powi(-25)), 0x8000);
        assert_eq!(f32_to_half_bits((2.0f32).powi(-25)), 0x0000);
        assert_eq!(f32_to_half_bits((2.0f32).powi(-24)), 0x0001);
        assert_eq!(f32_to_half_bits((2.0f32).powi(-24) * 1.5), 0x0002);
        // 所有有限 half 往返精确一致
        for bits in 0..=u16::MAX {
            let exp = (bits >> 10) & 0x1f;
            let frac = bits & 0x3ff;
            if exp == 31 && frac != 0 {
                continue;
            }
            assert_eq!(
                f32_to_half_bits(half_to_f32(bits)),
                bits,
                "roundtrip bits={bits:#06x}"
            );
        }
    }

    #[test]
    fn premultiply_rgba_half_in_place_handles_opaque_zero_and_half_alpha() {
        let mut buf = Vec::new();
        // Opaque (exact 1.0_f16) -> untouched
        push_pixel(&mut buf, 2.0, 0.5, 1.0, 1.0);
        // Zero alpha -> RGB zeroed
        push_pixel(&mut buf, 2.0, 3.0, 4.0, 0.0);
        // Negative alpha -> all zeroed
        push_pixel(&mut buf, 2.0, 3.0, 4.0, -0.5);
        // NaN alpha -> all zeroed
        for h in [0x3c00u16, 0x4000, 0x3800, 0x7e00] {
            buf.extend_from_slice(&h.to_le_bytes());
        }
        // Half alpha -> RGB scaled by 0.5
        push_pixel(&mut buf, 4.0, 1.0, 0.5, 0.5);

        premultiply_rgba_half_in_place(&mut buf);

        let read_px = |idx: usize| -> [u16; 4] {
            let base = idx * 8;
            [
                u16::from_le_bytes([buf[base], buf[base + 1]]),
                u16::from_le_bytes([buf[base + 2], buf[base + 3]]),
                u16::from_le_bytes([buf[base + 4], buf[base + 5]]),
                u16::from_le_bytes([buf[base + 6], buf[base + 7]]),
            ]
        };
        assert_eq!(
            read_px(0),
            [
                f32_to_half_bits(2.0),
                f32_to_half_bits(0.5),
                f32_to_half_bits(1.0),
                0x3c00
            ]
        );
        assert_eq!(read_px(1), [0, 0, 0, 0]);
        assert_eq!(read_px(2), [0, 0, 0, 0]);
        assert_eq!(read_px(3), [0, 0, 0, 0]);
        assert_eq!(
            read_px(4),
            [
                f32_to_half_bits(2.0),
                f32_to_half_bits(0.5),
                f32_to_half_bits(0.25),
                f32_to_half_bits(0.5)
            ]
        );
    }

    #[test]
    fn max_cll_histogram_uniform_known_luminance() {
        // Y = 12.5 → 12.5 * 80 = 1000 nits；t=0.001 → bin=floor(0.001^0.1 * 400)=200。
        let mut pixels = Vec::new();
        for _ in 0..64 {
            push_pixel(&mut pixels, 12.5, 12.5, 12.5, 1.0);
        }
        let expected = (200.0f32 / 400.0).powi(10) * 1_000_000.0;
        let got = compute_max_cll_nits(&pixels);
        assert!(
            (got - expected).abs() < 1e-3,
            "got {got}, expected {expected}"
        );
        assert!((got - 976.5625).abs() < 1e-3);
    }

    #[test]
    fn max_cll_histogram_percentile_and_safe_fallback() {
        // 10001 个像素中仅 1 个极亮离群点：顶部 0.01%（约 1.0001 个像素）应跳过该离群点。
        let mut pixels = Vec::new();
        for _ in 0..10_000 {
            push_pixel(&mut pixels, 2.0, 2.0, 2.0, 1.0); // Y=2 → 160 nits
        }
        push_pixel(&mut pixels, 100.0, 100.0, 100.0, 1.0);
        let got = compute_max_cll_nits(&pixels);
        let low_bin = (((2.0f32 * 80.0 / 1_000_000.0).powf(0.1) * 400.0).floor()) as usize;
        let expected_low = bin_to_nits(low_bin);
        assert!(
            (got - expected_low).abs() < 1e-4,
            "outlier not excluded: {got} vs {expected_low}"
        );

        // 空输入、全 0、非有限值均安全回退，不 panic。
        assert_eq!(compute_max_cll_nits(&[]), 80.0);
        let mut invalid = Vec::new();
        push_pixel(&mut invalid, 0.0, 0.0, 0.0, 1.0);
        assert_eq!(compute_max_cll_nits(&invalid), 80.0);
        let mut nonfinite = Vec::new();
        nonfinite.extend_from_slice(&0x7c00u16.to_le_bytes()); // +inf half
        nonfinite.extend_from_slice(&0x7c00u16.to_le_bytes());
        nonfinite.extend_from_slice(&0x7c00u16.to_le_bytes());
        nonfinite.extend_from_slice(&0x3c00u16.to_le_bytes());
        assert_eq!(compute_max_cll_nits(&nonfinite), 80.0);
    }
}

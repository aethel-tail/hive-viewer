//! HDR half-float JPEG XR 的 Windows Direct2D 标准 HDR→SDR 预览链。
//! 仅由 `jxr` 在 WIC 源格式为 `64bppRGBAHalf` 时调用；调用方须已在当前线程初始化 COM。
//! 链路：WIC FP16（PRGBAHalf）→ ColorManagement（源 ICC / 默认 scRGB → scRGB）
//! → HdrToneMap（InputMaxLuminance=MaxCLL、OutputMaxLuminance=203、DisplayMode=HDR）
//! → WhiteLevelAdjustment（80 → 203 nits）→ FP16 staging 回读 → straight alpha + sRGB OETF RGBA8。

use std::ffi::c_void;
use std::mem::ManuallyDrop;

use image::RgbaImage;
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COMPOSITE_MODE_SOURCE_COPY, D2D1_PIXEL_FORMAT, D2D_RECT_U,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1ColorManagement, CLSID_D2D1HdrToneMap, CLSID_D2D1WhiteLevelAdjustment,
    D2D1CreateDevice, ID2D1Bitmap, ID2D1Bitmap1, ID2D1ColorContext, ID2D1DeviceContext,
    ID2D1Effect, ID2D1Image, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ,
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED, D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE,
    D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT, D2D1_COLORMANAGEMENT_PROP_QUALITY,
    D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT,
    D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT, D2D1_COLORMANAGEMENT_QUALITY_BEST,
    D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC, D2D1_COLOR_SPACE_SCRGB,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_HDRTONEMAP_DISPLAY_MODE_HDR,
    D2D1_HDRTONEMAP_PROP_DISPLAY_MODE, D2D1_HDRTONEMAP_PROP_INPUT_MAX_LUMINANCE,
    D2D1_HDRTONEMAP_PROP_OUTPUT_MAX_LUMINANCE, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_MAP_OPTIONS_READ, D2D1_PROPERTY_TYPE_FLOAT, D2D1_PROPERTY_TYPE_UNKNOWN,
    D2D1_WHITELEVELADJUSTMENT_PROP_INPUT_WHITE_LEVEL,
    D2D1_WHITELEVELADJUSTMENT_PROP_OUTPUT_WHITE_LEVEL,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat64bppPRGBAHalf, IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
};

use crate::jxr::{alloc_pixel_buffer, half_to_f32, linear_to_srgb_u8, pixel_buffer_len};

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

/// 对 straight scRGB FP16 像素（小端 RGBA half，每像素 8 字节）计算 99.99% 分位 MaxCLL。
/// 非有限像素忽略；无有效样本或结果异常时安全回退 80 nits。
pub(crate) fn compute_max_cll_nits(raw_rgba_half: &[u8]) -> f32 {
    let mut bins = [0u64; HIST_BINS];
    let mut total = 0u64;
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
        // scRGB 1.0 = 80 nits；再按 1,000,000 nits 归一化并取 0.1 次幂。
        let t = (y * SDR_WHITE_NITS / HIST_MAX_NITS as f32).clamp(0.0, 1.0);
        let bin = ((t.powf(HIST_GAMMA) * HIST_BINS as f32).floor() as usize).min(HIST_BINS - 1);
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

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let mut last_err = String::new();
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut context = None;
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
                Some(&mut context),
            )
        };
        match (result, device, context) {
            (Ok(()), Some(dev), Some(ctx)) => return Ok((dev, ctx)),
            (Err(e), _, _) => last_err = format!("{driver:?}: {e}"),
            _ => last_err = format!("{driver:?}: D3D11CreateDevice 未返回设备/上下文"),
        }
    }
    Err(format!("创建 D3D11 设备失败（含 WARP 回退）: {last_err}"))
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

fn premultiplied_wic_source(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
) -> Result<IWICBitmapSource, String> {
    // WIC 64bppRGBAHalf 为 straight alpha；先转 64bppPRGBAHalf 供 D2D premultiplied 管线使用。
    let converter = unsafe { factory.CreateFormatConverter() }
        .map_err(|e| format!("WIC 创建 64bppPRGBAHalf 转换器失败: {e}"))?;
    unsafe {
        converter.Initialize(
            frame,
            &GUID_WICPixelFormat64bppPRGBAHalf,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .map_err(|e| format!("WIC 初始化 64bppPRGBAHalf 预乘转换失败: {e}"))?;
    converter
        .cast::<IWICBitmapSource>()
        .map_err(|e| format!("WIC 转换器接口转换失败: {e}"))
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
    drop(straight);

    let premul_source = premultiplied_wic_source(factory, frame)?;
    let (d3d_device, _d3d_context) = create_d3d11_device()?;
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| format!("获取 DXGI 设备失败: {e}"))?;
    let d2d_device = unsafe { D2D1CreateDevice(&dxgi_device, None) }
        .map_err(|e| format!("创建 D2D 设备失败: {e}"))?;
    let context = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
        .map_err(|e| format!("创建 D2D DeviceContext 失败: {e}"))?;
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
    let source_bitmap =
        unsafe { context.CreateBitmapFromWicBitmap(&premul_source, Some(&src_props)) }
            .map_err(|e| format!("D2D 创建 FP16 源位图失败: {e}"))?;

    let scrgb_context = unsafe { context.CreateColorContext(D2D1_COLOR_SPACE_SCRGB, None) }
        .map_err(|e| format!("D2D 创建 scRGB ColorContext 失败: {e}"))?;
    let source_cc = source_color_context(factory, frame, &context)
        .map_err(|e| format!("D2D 创建源 ColorContext 失败: {e}"))?;

    let color_mgmt = unsafe { context.CreateEffect(&CLSID_D2D1ColorManagement) }
        .map_err(|e| format!("创建 D2D ColorManagement 效果失败: {e}"))?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_QUALITY.0 as u32,
        D2D1_COLORMANAGEMENT_QUALITY_BEST.0,
    )?;
    set_interface(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_SOURCE_COLOR_CONTEXT.0 as u32,
        &source_cc,
    )?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_SOURCE_RENDERING_INTENT.0 as u32,
        D2D1_COLORMANAGEMENT_RENDERING_INTENT_RELATIVE_COLORIMETRIC.0,
    )?;
    set_interface(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_DESTINATION_COLOR_CONTEXT.0 as u32,
        &scrgb_context,
    )?;
    set_enum(
        &color_mgmt,
        D2D1_COLORMANAGEMENT_PROP_ALPHA_MODE.0 as u32,
        D2D1_COLORMANAGEMENT_ALPHA_MODE_PREMULTIPLIED.0,
    )?;
    let source_img: ID2D1Image = source_bitmap
        .cast()
        .map_err(|e| format!("源位图转 ID2D1Image 失败: {e}"))?;
    unsafe { color_mgmt.SetInput(0, &source_img, true) };

    let tone_map = unsafe { context.CreateEffect(&CLSID_D2D1HdrToneMap) }
        .map_err(|e| format!("创建 D2D HdrToneMap 效果失败: {e}"))?;
    let color_output = unsafe { color_mgmt.GetOutput() }.map_err(|e| format!("{e}"))?;
    set_float(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_INPUT_MAX_LUMINANCE.0 as u32,
        max_cll_nits.max(SDR_WHITE_NITS),
    )?;
    set_float(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_OUTPUT_MAX_LUMINANCE.0 as u32,
        TONEMAP_OUTPUT_MAX_NITS,
    )?;
    set_enum(
        &tone_map,
        D2D1_HDRTONEMAP_PROP_DISPLAY_MODE.0 as u32,
        D2D1_HDRTONEMAP_DISPLAY_MODE_HDR.0,
    )?;
    unsafe { tone_map.SetInput(0, &color_output, true) };

    let white_level = unsafe { context.CreateEffect(&CLSID_D2D1WhiteLevelAdjustment) }
        .map_err(|e| format!("创建 D2D WhiteLevelAdjustment 效果失败: {e}"))?;
    let tone_output = unsafe { tone_map.GetOutput() }.map_err(|e| format!("{e}"))?;
    set_float(
        &white_level,
        D2D1_WHITELEVELADJUSTMENT_PROP_INPUT_WHITE_LEVEL.0 as u32,
        SDR_WHITE_NITS,
    )?;
    set_float(
        &white_level,
        D2D1_WHITELEVELADJUSTMENT_PROP_OUTPUT_WHITE_LEVEL.0 as u32,
        TONEMAP_OUTPUT_MAX_NITS,
    )?;
    unsafe { white_level.SetInput(0, &tone_output, true) };
    let final_output = unsafe { white_level.GetOutput() }.map_err(|e| format!("{e}"))?;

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
            .map_err(|e| format!("D2D 创建 FP16 中间目标位图失败: {e}"))?;
    let target_image: ID2D1Image = target_bitmap
        .cast()
        .map_err(|e| format!("目标位图转 ID2D1Image 失败: {e}"))?;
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
    let draw_result =
        unsafe { context.EndDraw(None, None) }.map_err(|e| format!("D2D EndDraw 失败: {e}"));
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
            .map_err(|e| format!("D2D 创建 FP16 CPU_READ staging 位图失败: {e}"))?;
    let target_base: ID2D1Bitmap = target_bitmap
        .cast()
        .map_err(|e| format!("中间位图转 ID2D1Bitmap 失败: {e}"))?;
    let src_rect = D2D_RECT_U {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe { staging_bitmap.CopyFromBitmap(None, &target_base, Some(&src_rect)) }
        .map_err(|e| format!("D2D staging CopyFromBitmap 失败: {e}"))?;

    let mapped = unsafe { staging_bitmap.Map(D2D1_MAP_OPTIONS_READ) }
        .map_err(|e| format!("D2D staging Map 失败: {e}"))?;
    let read_result = build_rgba8_from_mapped(mapped.pitch, mapped.bits, width, height);
    unsafe {
        let _ = staging_bitmap.Unmap();
    }
    read_result.map(|img| (img, max_cll_nits))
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
            let r = half_to_f32(u16::from_le_bytes([src[0], src[1]]));
            let g = half_to_f32(u16::from_le_bytes([src[2], src[3]]));
            let b = half_to_f32(u16::from_le_bytes([src[4], src[5]]));
            let a_raw = half_to_f32(u16::from_le_bytes([src[6], src[7]]));
            let a = if a_raw.is_finite() {
                a_raw.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let unpremul = |v: f32| -> f32 {
                if !v.is_finite() {
                    0.0
                } else if a > 0.0 {
                    v / a
                } else {
                    0.0
                }
            };
            dst[0] = linear_to_srgb_u8(unpremul(r));
            dst[1] = linear_to_srgb_u8(unpremul(g));
            dst[2] = linear_to_srgb_u8(unpremul(b));
            dst[3] = (a * 255.0).round() as u8;
        }
    }
    RgbaImage::from_raw(width, height, out)
        .ok_or_else(|| "JPEG XR tone-mapped RGBA 尺寸不符".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_to_half_bits(v: f32) -> u16 {
        // 测试用精确可表示值构造 half：0 与测试范围内正常数。
        if v == 0.0 {
            return 0;
        }
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = (((bits >> 23) & 0xff) as i32 - 127 + 15) as u16;
        let frac = ((bits >> 13) & 0x3ff) as u16;
        sign | (exp << 10) | frac
    }

    fn push_pixel(buf: &mut Vec<u8>, r: f32, g: f32, b: f32, a: f32) {
        for v in [r, g, b, a] {
            buf.extend_from_slice(&f32_to_half_bits(v).to_le_bytes());
        }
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

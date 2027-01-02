//! JPEG XR（.jxr）支持：使用 Windows 自带 WMPhoto WIC 解码器（支持 HDR/高位深）。
//! 普通 SDR 源格式经 WIC `IWICFormatConverter` 转到 32bpp 直通 alpha RGBA/BGRA。
//! - 主查看器通过 `prepare_display` 生成缓存 PNG：SDR 为 RGBA8，64bppRGBAHalf HDR 保留 scRGB
//!   原始亮度编码为 BT.709 PQ（ST2084）16bit PNG（cICP 1/16），供 HDR 桌面合成输出。
//! - 转换与预览通过 `decode_jxr` 使用全分辨率解码：HDR 经 Direct2D 标准 HDR→SDR 效果链输出 8bit，
//!   WIC Orientation 元数据存在时只校正一次。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use image::{DynamicImage, RgbaImage};
use rayon::prelude::*;
use crate::hq::{Rgb16Image, Rgba16Image};
use serde::Serialize;
use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{GENERIC_READ, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppRGBA,
    GUID_WICPixelFormat64bppRGBAHalf, IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory,
    IWICPalette, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToUInt16, PROPVARIANT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VT_UI2;

const CACHE_LIMIT: usize = 12;
const PQ16_CACHE_MAX_ENTRIES: usize = 2;
const PQ16_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const DISK_CACHE_MAX_FILES: usize = 16;
const DISK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// 解码/色调映射算法版本：变更后旧磁盘缓存文件名不再命中，无需删除用户旧缓存。
const CACHE_VERSION: u32 = 3;

#[derive(Clone)]
pub(crate) enum Pq16Image {
    Rgb(Rgb16Image),
    Rgba(Rgba16Image),
}

impl Pq16Image {
    pub(crate) fn width(&self) -> u32 {
        match self {
            Self::Rgb(img) => img.width(),
            Self::Rgba(img) => img.width(),
        }
    }

    pub(crate) fn height(&self) -> u32 {
        match self {
            Self::Rgb(img) => img.height(),
            Self::Rgba(img) => img.height(),
        }
    }

    fn byte_len(&self) -> usize {
        let samples = match self {
            Self::Rgb(img) => img.as_raw().len(),
            Self::Rgba(img) => img.as_raw().len(),
        };
        samples.saturating_mul(std::mem::size_of::<u16>())
    }
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JxrDisplay {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_key: Option<String>,
    pub width: u32,
    pub height: u32,
    pub provisional: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SourceStamp {
    path: PathBuf,
    len: u64,
    mtime_nanos: u128,
}

#[derive(Clone)]
struct CacheEntry {
    stamp: SourceStamp,
    display: JxrDisplay,
    is_hdr: bool,
}

static DISPLAY_CACHE: Mutex<VecDeque<CacheEntry>> = Mutex::new(VecDeque::new());
static PQ16_CACHE: Mutex<VecDeque<(SourceStamp, Arc<Pq16Image>)>> = Mutex::new(VecDeque::new());
static INFLIGHT_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static HALF_TO_PQ16_LUT: LazyLock<Box<[u16; 65536]>> = LazyLock::new(|| {
    let mut lut = vec![0u16; 65536];
    for (bits, slot) in lut.iter_mut().enumerate() {
        *slot = linear_scrgb_to_pq_u16(half_to_f32(bits as u16));
    }
    lut.into_boxed_slice().try_into().expect("65536 elements")
});

static HALF_TO_SRGB8_LUT: LazyLock<Box<[u8; 65536]>> = LazyLock::new(|| {
    let mut lut = vec![0u8; 65536];
    for (bits, slot) in lut.iter_mut().enumerate() {
        *slot = linear_to_srgb_u8(half_to_f32(bits as u16));
    }
    lut.into_boxed_slice().try_into().expect("65536 elements")
});

fn acquire_path_lock(path: &Path) -> Arc<Mutex<()>> {
    let mut map = INFLIGHT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    if let Some(lock) = map.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

fn pq16_cache_get(stamp: &SourceStamp) -> Option<Arc<Pq16Image>> {
    let mut cache = PQ16_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let idx = cache.iter().position(|(s, _)| s == stamp)?;
    let entry = cache.remove(idx).expect("index checked");
    let img = Arc::clone(&entry.1);
    cache.push_front(entry);
    Some(img)
}

fn pq16_cache_put_with_limits(
    cache: &mut VecDeque<(SourceStamp, Arc<Pq16Image>)>,
    stamp: SourceStamp,
    img: Arc<Pq16Image>,
    max_entries: usize,
    max_bytes: usize,
) {
    if img.byte_len() > max_bytes {
        return;
    }
    cache.retain(|(s, _)| s != &stamp);
    cache.push_front((stamp, img));
    while cache.len() > max_entries
        || cache
            .iter()
            .map(|(_, entry)| entry.byte_len())
            .fold(0usize, usize::saturating_add)
            > max_bytes
    {
        cache.pop_back();
    }
}

fn pq16_cache_put(stamp: SourceStamp, img: Arc<Pq16Image>) {
    let mut cache = PQ16_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    pq16_cache_put_with_limits(
        &mut cache,
        stamp,
        img,
        PQ16_CACHE_MAX_ENTRIES,
        PQ16_CACHE_MAX_BYTES,
    );
}

/// 仅读 PNG 头元数据，不解码像素，用于跨重启复用磁盘缓存并判断 HDR。
fn read_cached_png_meta(path: &Path) -> Option<(u32, u32, bool)> {
    let file = fs::File::open(path).ok()?;
    let reader = png::Decoder::new(BufReader::new(file)).read_info().ok()?;
    let info = reader.info();
    if info.width == 0 || info.height == 0 {
        return None;
    }
    let is_hdr = info.bit_depth == png::BitDepth::Sixteen
        || info.coding_independent_code_points.is_some();
    Some((info.width, info.height, is_hdr))
}

fn lookup_display_cache_entry(stamp: &SourceStamp) -> Option<(JxrDisplay, bool)> {
    {
        let mut cache = DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = cache.iter().position(|e| e.stamp == *stamp) {
            let entry = cache.remove(idx).expect("index checked");
            let available = match entry.display.mem_key.as_deref() {
                Some(key) => crate::mem_cache::is_available(key, Path::new(&entry.display.path)),
                None => Path::new(&entry.display.path).is_file(),
            };
            if available {
                let result = (entry.display.clone(), entry.is_hdr);
                cache.push_front(entry);
                return Some(result);
            }
            if let Some(key) = entry.display.mem_key.as_deref() {
                crate::mem_cache::remove(key);
            }
        }
    }

    let file_name = cache_file_name(stamp, CACHE_VERSION);
    let disk_path = std::env::temp_dir().join("hive-jxr-cache").join(&file_name);
    if !disk_path.is_file() {
        return None;
    }
    let (width, height, is_hdr) = read_cached_png_meta(&disk_path)?;
    let display = JxrDisplay {
        path: disk_path.to_string_lossy().to_string(),
        mem_key: Some(file_name),
        width,
        height,
        provisional: false,
    };
    let mut cache = DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|e| e.stamp != *stamp);
    cache.push_front(CacheEntry {
        stamp: stamp.clone(),
        display: display.clone(),
        is_hdr,
    });
    cache.truncate(CACHE_LIMIT);
    Some((display, is_hdr))
}

fn lookup_display_cache(stamp: &SourceStamp) -> Option<JxrDisplay> {
    lookup_display_cache_entry(stamp).map(|(display, _)| display)
}

pub fn is_jxr(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jxr"))
}

/// 配对初始化/释放当前线程的 COM。若线程已被其它代码初始化（含 STA 的
/// RPC_E_CHANGED_MODE），直接复用且不在 Drop 中 CoUninitialize。
struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn init_com() -> Result<ComGuard, String> {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if hr.is_ok() {
        Ok(ComGuard(true))
    } else if hr.0 == RPC_E_CHANGED_MODE.0 {
        Ok(ComGuard(false))
    } else {
        Err(format!("初始化 COM 失败 (HRESULT 0x{:08X})", hr.0 as u32))
    }
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 仅在 WIC 元数据查询直接提供 System.Photo.Orientation（VT_UI2）时读取，
/// 否则回退 1；不为非常规文件手写 JXR bitstream parser。
fn wic_orientation(frame: &IWICBitmapFrameDecode) -> u32 {
    let mut value = PROPVARIANT::default();
    let read = unsafe {
        frame.GetMetadataQueryReader().and_then(|reader| {
            reader.GetMetadataByName(
                PCWSTR(wide_null("System.Photo.Orientation").as_ptr()),
                &mut value,
            )
        })
    };
    if read.is_err() {
        return 1;
    }
    let orientation = unsafe {
        if value.Anonymous.Anonymous.vt == VT_UI2 {
            PropVariantToUInt16(&value)
                .ok()
                .filter(|v| (1..=8).contains(v))
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut value);
    }
    orientation.map(u32::from).unwrap_or(1)
}

pub(crate) fn half_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let frac = (h & 0x3ff) as u32;
    if exp == 0 && frac != 0 {
        let v = (frac as f32) * (1.0 / 16_777_216.0); // subnormal = frac * 2^-24
        if sign != 0 {
            -v
        } else {
            v
        }
    } else {
        let bits = if exp == 0 {
            sign
        } else if exp == 31 {
            sign | 0x7f80_0000 | (frac << 13)
        } else {
            sign | ((exp + 112) << 23) | (frac << 13)
        };
        f32::from_bits(bits)
    }
}

/// IEC 61966-2-1 sRGB 传递函数（scRGB 线性值截断到 [0,1] 后编码）。
pub(crate) fn linear_to_srgb_u8(v: f32) -> u8 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    if v >= 1.0 {
        return 255;
    }
    let s = if v <= 0.003_130_8 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round() as u8
}

pub(crate) fn half_to_srgb_u8(bits: u16) -> u8 {
    HALF_TO_SRGB8_LUT[bits as usize]
}

/// scRGB（BT.709 线性，1.0 = 80 nits）经 ST2084 PQ 编码为 16bit 样本。
fn linear_scrgb_to_pq_u16(v: f32) -> u16 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    let l = ((v * 80.0) / 10_000.0).clamp(0.0, 1.0);
    // m1 = 1305/8192、c2 = 2413/128，精确二进制分数写法避免 f32 字面量舍入告警。
    let m1 = 1305.0_f32 / 8192.0_f32;
    let m2 = 78.843_75_f32;
    let c1 = 0.835_937_5_f32;
    let c2 = 2413.0_f32 / 128.0_f32;
    let c3 = 18.687_5_f32;
    let n = l.powf(m1);
    let pq = ((c1 + c2 * n) / (1.0 + c3 * n)).powf(m2);
    (pq.clamp(0.0, 1.0) * 65_535.0).round() as u16
}

fn alpha_to_u16(a: f32) -> u16 {
    if a.is_nan() || a <= 0.0 {
        0
    } else if a >= 1.0 {
        u16::MAX
    } else {
        (a * 65_535.0).round() as u16
    }
}

fn half_straight_rgba_to_pq16(raw: &[u8], width: u32, height: u32) -> Result<Rgba16Image, String> {
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "JPEG XR 像素数溢出".to_string())?;
    if raw.len() != pixel_count.saturating_mul(8) {
        return Err("JPEG XR 半精度像素缓冲长度不符".to_string());
    }
    let sample_count = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "JPEG XR 像素样本数溢出".to_string())?;
    let mut out = Vec::new();
    out.try_reserve_exact(sample_count)
        .map_err(|_| "分配 JXR PQ16 像素缓冲失败".to_string())?;
    out.resize(sample_count, 0);
    let pq_lut = &*HALF_TO_PQ16_LUT;
    raw.par_chunks_exact(8)
        .zip(out.par_chunks_exact_mut(4))
        .for_each(|(px, dst)| {
            let r = u16::from_le_bytes([px[0], px[1]]);
            let g = u16::from_le_bytes([px[2], px[3]]);
            let b = u16::from_le_bytes([px[4], px[5]]);
            let a_bits = u16::from_le_bytes([px[6], px[7]]);
            dst[0] = pq_lut[r as usize];
            dst[1] = pq_lut[g as usize];
            dst[2] = pq_lut[b as usize];
            dst[3] = if a_bits == 0x3C00 {
                u16::MAX
            } else {
                alpha_to_u16(half_to_f32(a_bits))
            };
        });
    Rgba16Image::from_raw(width, height, out).ok_or_else(|| "JXR PQ16 图像尺寸不符".to_string())
}

/// 全不透明 HDR 帧直出 3 通道 RGB16（省 25% 内存与 PNG/缩放开销），含透明像素时保留 RGBA16。
fn half_straight_rgba_to_pq16_auto(
    raw: &[u8],
    width: u32,
    height: u32,
) -> Result<Pq16Image, String> {
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "JPEG XR 像素数溢出".to_string())?;
    if raw.len() != pixel_count.saturating_mul(8) {
        return Err("JPEG XR 半精度像素缓冲长度不符".to_string());
    }
    let all_opaque = raw
        .par_chunks_exact(8)
        .all(|px| px[6] == 0x00 && px[7] == 0x3C);
    if !all_opaque {
        return half_straight_rgba_to_pq16(raw, width, height).map(Pq16Image::Rgba);
    }
    let sample_count = pixel_count
        .checked_mul(3)
        .ok_or_else(|| "JPEG XR 像素样本数溢出".to_string())?;
    let mut out = Vec::new();
    out.try_reserve_exact(sample_count)
        .map_err(|_| "分配 JXR PQ16 像素缓冲失败".to_string())?;
    out.resize(sample_count, 0);
    let pq_lut = &*HALF_TO_PQ16_LUT;
    raw.par_chunks_exact(8)
        .zip(out.par_chunks_exact_mut(3))
        .for_each(|(px, dst)| {
            let r = u16::from_le_bytes([px[0], px[1]]);
            let g = u16::from_le_bytes([px[2], px[3]]);
            let b = u16::from_le_bytes([px[4], px[5]]);
            dst[0] = pq_lut[r as usize];
            dst[1] = pq_lut[g as usize];
            dst[2] = pq_lut[b as usize];
        });
    Rgb16Image::from_raw(width, height, out)
        .map(Pq16Image::Rgb)
        .ok_or_else(|| "JXR PQ16 图像尺寸不符".to_string())
}

pub(crate) fn alloc_pixel_buffer(len: usize, label: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(len)
        .map_err(|_| format!("分配 {} 缓冲区失败（{} 字节）", label, len))?;
    buf.resize(len, 0);
    Ok(buf)
}

pub(crate) fn pixel_buffer_len(width: u32, height: u32, bpp: u32) -> Result<(u32, usize), String> {
    let stride = width
        .checked_mul(bpp)
        .ok_or_else(|| "JPEG XR 行字节数溢出".to_string())?;
    let len = (stride as u64)
        .checked_mul(height as u64)
        .filter(|len| *len <= u32::MAX as u64)
        .ok_or_else(|| "JPEG XR 像素缓冲区过大".to_string())? as usize;
    Ok((stride, len))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JxrPixelRoute {
    HdrHalfFloatToneMap,
    Standard32Bpp,
}

fn route_for_pixel_format(format: &GUID) -> JxrPixelRoute {
    if *format == GUID_WICPixelFormat64bppRGBAHalf {
        JxrPixelRoute::HdrHalfFloatToneMap
    } else {
        JxrPixelRoute::Standard32Bpp
    }
}

fn decode_32bpp_frame(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    width: u32,
    height: u32,
) -> Result<RgbaImage, String> {
    let (stride, buffer_len) = pixel_buffer_len(width, height, 4)?;
    let source_format = unsafe { source.GetPixelFormat() }
        .map_err(|e| format!("WIC 读取 JPEG XR 像素格式失败: {}", e))?;

    // 32bppRGBA / 32bppBGRA 都是非 premultiplied 直通 alpha；WIC 会把 PBGRA 等源解除预乘。
    let candidates = [
        (GUID_WICPixelFormat32bppRGBA, false),
        (GUID_WICPixelFormat32bppBGRA, true),
    ];
    let converter = unsafe { factory.CreateFormatConverter() }
        .map_err(|e| format!("WIC 创建格式转换器失败: {}", e))?;
    let mut chosen = None;
    for (format, bgra) in candidates {
        let can_convert = unsafe { converter.CanConvert(&source_format, &format) }
            .map(|ok| ok.as_bool())
            .unwrap_or(false);
        if can_convert {
            chosen = Some((format, bgra));
            break;
        }
    }
    let Some((target_format, bgra)) = chosen else {
        return Err(format!(
            "WIC 不支持将 JPEG XR 像素格式 {:?} 转换为 32bpp RGBA/BGRA",
            source_format
        ));
    };
    unsafe {
        converter.Initialize(
            source,
            &target_format,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .map_err(|e| format!("WIC 初始化 32bpp 格式转换失败: {}", e))?;

    let mut pixels = alloc_pixel_buffer(buffer_len, "JPEG XR 32bpp 像素")?;
    unsafe { converter.CopyPixels(std::ptr::null(), stride, &mut pixels) }
        .map_err(|e| format!("WIC 读取 JPEG XR 像素失败: {}", e))?;
    if bgra {
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
    }
    RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "WIC 像素缓冲区长度与尺寸不符".to_string())
}

fn with_wic_frame<T, F>(path: &Path, action: F) -> Result<T, String>
where
    F: FnOnce(&IWICImagingFactory, &IWICBitmapFrameDecode, u32, u32, &GUID) -> Result<T, String>,
{
    let _com = init_com()?;
    let factory: IWICImagingFactory = unsafe {
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("创建 WIC ImagingFactory 失败: {}", e))?
    };
    let wide_path = wide_null(&path.to_string_lossy());
    let decoder = unsafe {
        factory.CreateDecoderFromFilename(
            PCWSTR(wide_path.as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnLoad,
        )
    }
    .map_err(|e| format!("WIC 无法打开 JPEG XR（文件损坏或系统不支持该编码）: {}", e))?;
    let frame = unsafe { decoder.GetFrame(0) }
        .map_err(|e| format!("WIC 无法读取 JPEG XR 图像帧: {}", e))?;
    let (mut width, mut height) = (0u32, 0u32);
    unsafe { frame.GetSize(&mut width, &mut height) }
        .map_err(|e| format!("WIC 读取 JPEG XR 尺寸失败: {}", e))?;
    if width == 0 || height == 0 {
        return Err(format!("JPEG XR 尺寸无效: {}x{}", width, height));
    }
    let source_format = unsafe { frame.GetPixelFormat() }
        .map_err(|e| format!("WIC 读取 JPEG XR 像素格式失败: {}", e))?;
    action(&factory, &frame, width, height, &source_format)
}

/// 返回 (解码图像, 已应用的方向, HDR 路径的 MaxCLL nits)。
/// 转换/预览专用：HDR 仍走 Direct2D HDR→SDR 链。
fn decode_jxr_inner(path: &Path) -> Result<(DynamicImage, u32, Option<f32>), String> {
    with_wic_frame(path, |factory, frame, width, height, source_format| {
        let (rgba, max_cll) = match route_for_pixel_format(source_format) {
            JxrPixelRoute::HdrHalfFloatToneMap => {
                let (img, cll) =
                    crate::jxr_tone_map::tone_map_hdr_half_frame(factory, frame, width, height)?;
                (img, Some(cll))
            }
            JxrPixelRoute::Standard32Bpp => {
                let source: IWICBitmapSource = frame
                    .cast()
                    .map_err(|e| format!("WIC 获取位图数据源接口失败: {}", e))?;
                (decode_32bpp_frame(factory, &source, width, height)?, None)
            }
        };

        let orientation = wic_orientation(frame);
        let img = DynamicImage::ImageRgba8(rgba);
        let img = crate::orientation_transform(&img, orientation).unwrap_or(img);
        Ok((img, orientation, max_cll))
    })
}

/// 解码 JPEG XR 并应用一次 WIC Orientation（无方向元数据时为 1）。
pub fn decode_jxr(path: &str) -> Result<DynamicImage, String> {
    decode_jxr_inner(Path::new(path)).map(|(img, _, _)| img)
}

fn source_stamp(path: &Path) -> Result<SourceStamp, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取 JXR 文件信息: {}", e))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(SourceStamp {
        path: canonical,
        len: meta.len(),
        mtime_nanos,
    })
}

fn cache_hash(stamp: &SourceStamp, version: u32) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    version.hash(&mut hasher);
    stamp.hash(&mut hasher);
    hasher.finish()
}

fn cache_file_name(stamp: &SourceStamp, version: u32) -> String {
    format!("jxr_{:016x}.png", cache_hash(stamp, version))
}

fn encode_rgba8_png_to_vec(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let row_bytes = (img.width() as usize)
        .checked_mul(4)
        .ok_or_else(|| "JXR RGBA8 行字节数溢出".to_string())?;
    let mut bytes = Vec::new();
    if let Some(est_cap) = row_bytes
        .checked_add(1)
        .and_then(|stride| stride.checked_mul(img.height() as usize))
        .and_then(|pixels| pixels.checked_add(65_536))
    {
        bytes
            .try_reserve_exact(est_cap)
            .map_err(|_| format!("分配 JXR RGBA8 PNG 输出缓冲失败（{} 字节）", est_cap))?;
    }
    {
        let mut encoder = png::Encoder::new(&mut bytes, img.width(), img.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        // 仅用于 %TEMP% 显示缓存：禁用 deflate 与自适应滤波，减少纯 Rust 编码开销。
        encoder.set_compression(png::Compression::NoCompression);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("写 JXR RGBA8 PNG 头失败: {}", e))?;
        let mut stream = writer
            .stream_writer_with_size(1024 * 1024)
            .map_err(|e| format!("创建 JXR RGBA8 PNG 像素流失败: {}", e))?;
        stream
            .write_all(img.as_raw())
            .map_err(|e| format!("编码 JXR RGBA8 PNG 失败: {}", e))?;
        stream
            .finish()
            .map_err(|e| format!("结束 JXR RGBA8 PNG 像素流失败: {}", e))?;
        writer
            .finish()
            .map_err(|e| format!("收尾 JXR RGBA8 PNG 失败: {}", e))?;
    }
    Ok(bytes)
}

fn write_cached_png_bytes(
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    stamp: &SourceStamp,
    file_name: String,
    tmp_prefix: &'static str,
    provisional: bool,
) -> Result<JxrDisplay, String> {
    static WRITE_SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("hive-jxr-cache");
    let hash = cache_hash(stamp, CACHE_VERSION);
    let out = dir.join(&file_name);
    let tmp = dir.join(format!(
        "{}_{:016x}_{}_{}.tmp.png",
        tmp_prefix,
        hash,
        std::process::id(),
        WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));

    let bytes_arc = Arc::new(bytes);
    crate::mem_cache::mark_disk_pending(&file_name);
    crate::mem_cache::put(file_name.clone(), "image/png", Arc::clone(&bytes_arc));

    let display = JxrDisplay {
        path: out.to_string_lossy().to_string(),
        mem_key: Some(file_name.clone()),
        width,
        height,
        provisional,
    };

    // 后台单线程异步落盘与淘汰，避免 48~63 MiB PNG 同步写盘阻塞首帧出图。
    crate::mem_cache::spawn_bg(move || {
        let write_ok = fs::create_dir_all(&dir).is_ok()
            && (|| -> std::io::Result<()> {
                let file = fs::File::create(&tmp)?;
                let mut writer = BufWriter::new(file);
                writer.write_all(bytes_arc.as_slice())?;
                writer.flush()
            })()
            .is_ok();
        let persisted = if write_ok {
            let rename_ok = fs::rename(&tmp, &out).is_ok();
            if !rename_ok {
                let _ = fs::remove_file(&tmp);
            }
            rename_ok
                || (out.is_file()
                    && fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false))
        } else {
            let _ = fs::remove_file(&tmp);
            false
        };
        if persisted {
            crate::mem_cache::clear_disk_pending(&file_name);
        }
        prune_disk_cache(&dir, &out);
    });
    #[cfg(test)]
    crate::mem_cache::flush_bg();

    Ok(display)
}

fn write_display_png_bytes(
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    stamp: &SourceStamp,
) -> Result<JxrDisplay, String> {
    write_cached_png_bytes(
        bytes,
        width,
        height,
        stamp,
        cache_file_name(stamp, CACHE_VERSION),
        "jxr",
        false,
    )
}

fn prune_disk_cache(dir: &Path, keep: &Path) {
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("jxr_"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((e.path(), meta.len(), meta.modified().ok()?))
        })
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.2));
    let mut total = 0u64;
    for (idx, (path, len, _)) in entries.into_iter().enumerate() {
        total = total.saturating_add(len);
        if (idx >= DISK_CACHE_MAX_FILES || total > DISK_CACHE_MAX_BYTES) && path != keep {
            let _ = fs::remove_file(path);
        }
    }
}

fn prepare_display_cached<F>(path: &str, encode: F) -> Result<JxrDisplay, String>
where
    F: FnOnce(&str, &SourceStamp) -> Result<(u32, u32, bool, Vec<u8>), String>,
{
    let stamp = source_stamp(Path::new(path))?;
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok(display);
    }

    let path_lock = acquire_path_lock(&stamp.path);
    let _inflight = path_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok(display);
    }

    let (width, height, is_hdr, bytes) = encode(path, &stamp)?;
    if width == 0 || height == 0 {
        return Err("JXR 解码结果为空尺寸".to_string());
    }
    let display = write_display_png_bytes(bytes, width, height, &stamp)?;

    let mut cache = DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|e| e.stamp != stamp);
    cache.push_front(CacheEntry {
        stamp,
        display: display.clone(),
        is_hdr,
    });
    cache.truncate(CACHE_LIMIT);
    Ok(display)
}

/// 只读 WIC 帧头与方向元数据获取 JXR 显示尺寸，不解码像素、不写缓存文件。
pub fn read_dims(path: &str) -> Result<(u32, u32), String> {
    let p = Path::new(path);
    let stamp = source_stamp(p)?;
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok((display.width, display.height));
    }
    with_wic_frame(p, |_, frame, width, height, _| {
        let orientation = wic_orientation(frame);
        Ok(if matches!(orientation, 5..=8) {
            (height, width)
        } else {
            (width, height)
        })
    })
}

/// 仅供 HQ 分类探测：若为 HDR JXR 返回定向后的显示尺寸，SDR 返回 None。
pub(crate) fn probe_hdr_dims_for_hq(path: &str) -> Result<Option<(u32, u32)>, String> {
    let p = Path::new(path);
    let stamp = source_stamp(p)?;
    if let Some((display, is_hdr)) = lookup_display_cache_entry(&stamp) {
        return Ok(is_hdr.then_some((display.width, display.height)));
    }
    with_wic_frame(p, |_, frame, width, height, source_format| {
        if route_for_pixel_format(source_format) != JxrPixelRoute::HdrHalfFloatToneMap {
            return Ok(None);
        }
        let orientation = wic_orientation(frame);
        Ok(Some(if matches!(orientation, 5..=8) {
            (height, width)
        } else {
            (width, height)
        }))
    })
}

fn decode_hdr_frame_to_pq16(
    frame: &IWICBitmapFrameDecode,
    width: u32,
    height: u32,
    orientation: u32,
) -> Result<Arc<Pq16Image>, String> {
    let (stride, raw_len) = pixel_buffer_len(width, height, 8)?;
    let mut raw = alloc_pixel_buffer(raw_len, "JPEG XR 半精度像素")?;
    unsafe { frame.CopyPixels(std::ptr::null(), stride, &mut raw) }
        .map_err(|e| format!("WIC 读取 HDR JPEG XR 半精度像素失败: {e}"))?;
    let pq = half_straight_rgba_to_pq16_auto(&raw, width, height)?;
    let oriented = match pq {
        Pq16Image::Rgb(rgb) => {
            if orientation == 1 {
                Pq16Image::Rgb(rgb)
            } else {
                let dyn_img = DynamicImage::ImageRgb16(rgb);
                let rotated = crate::orientation_transform(&dyn_img, orientation).unwrap_or(dyn_img);
                Pq16Image::Rgb(rotated.into_rgb16())
            }
        }
        Pq16Image::Rgba(rgba) => {
            if orientation == 1 {
                Pq16Image::Rgba(rgba)
            } else {
                let dyn_img = DynamicImage::ImageRgba16(rgba);
                let rotated = crate::orientation_transform(&dyn_img, orientation).unwrap_or(dyn_img);
                Pq16Image::Rgba(rotated.into_rgba16())
            }
        }
    };
    Ok(Arc::new(oriented))
}

/// 仅供 HQ 缩放直接取用定向后的 PQ16 缓冲（优先命中内存缓存，避免磁盘 PNG 回读）。
pub(crate) fn decode_hdr_pq16_for_hq(path: &Path) -> Result<Option<Arc<Pq16Image>>, String> {
    let stamp = source_stamp(path)?;
    if let Some(img) = pq16_cache_get(&stamp) {
        return Ok(Some(img));
    }
    let decoded = with_wic_frame(path, |_, frame, width, height, source_format| {
        if route_for_pixel_format(source_format) != JxrPixelRoute::HdrHalfFloatToneMap {
            return Ok(None);
        }
        let orientation = wic_orientation(frame);
        decode_hdr_frame_to_pq16(frame, width, height, orientation).map(Some)
    })?;
    if let Some(img) = &decoded {
        pq16_cache_put(stamp, Arc::clone(img));
    }
    Ok(decoded)
}

#[cfg(test)]
fn prepare_display_with<F>(path: &str, decode: F) -> Result<JxrDisplay, String>
where
    F: FnOnce(&str) -> Result<DynamicImage, String>,
{
    prepare_display_cached(path, |path, _| {
        let rgba = decode(path)?.into_rgba8();
        let bytes = encode_rgba8_png_to_vec(&rgba)?;
        Ok((rgba.width(), rgba.height(), false, bytes))
    })
}

fn encode_jxr_display_png_from_pq16(
    oriented: &Pq16Image,
) -> Result<(u32, u32, bool, Vec<u8>), String> {
    let (out_w, out_h) = (oriented.width(), oriented.height());
    let mut meta = crate::hq::PngColorMeta::default();
    meta.cicp = Some(crate::hq::make_cicp(1, 16));
    let bytes = match oriented {
        Pq16Image::Rgb(rgb) => crate::hq::encode_rgb16_png_to_vec(rgb, &meta)?,
        Pq16Image::Rgba(rgba) => crate::hq::encode_png16_to_vec(rgba, &meta)?,
    };
    Ok((out_w, out_h, true, bytes))
}

fn encode_jxr_display_png(
    path: &str,
    stamp: &SourceStamp,
) -> Result<(u32, u32, bool, Vec<u8>), String> {
    // 优先复用 prepare_hq 等已解码的 PQ16 缓冲，跳过 wmphoto.dll 全分辨率重解码。
    if let Some(oriented) = pq16_cache_get(stamp) {
        return encode_jxr_display_png_from_pq16(&oriented);
    }
    with_wic_frame(
        Path::new(path),
        |factory, frame, width, height, source_format| {
            let orientation = wic_orientation(frame);
            if route_for_pixel_format(source_format) == JxrPixelRoute::HdrHalfFloatToneMap {
                let oriented = decode_hdr_frame_to_pq16(frame, width, height, orientation)?;
                pq16_cache_put(stamp.clone(), Arc::clone(&oriented));
                return encode_jxr_display_png_from_pq16(&oriented);
            }

            let source: IWICBitmapSource = frame
                .cast()
                .map_err(|e| format!("WIC 获取位图数据源接口失败: {}", e))?;
            let rgba = decode_32bpp_frame(factory, &source, width, height)?;
            let dyn_img = DynamicImage::ImageRgba8(rgba);
            let oriented = crate::orientation_transform(&dyn_img, orientation).unwrap_or(dyn_img);
            let out_w = oriented.width();
            let out_h = oriented.height();
            Ok((
                out_w,
                out_h,
                false,
                encode_rgba8_png_to_vec(&oriented.into_rgba8())?,
            ))
        },
    )
}

/// 主查看器的 JXR 显示准备：HDR 直出全分辨率 BT.709 PQ16 PNG（不透明图用 RGB16），SDR 输出 RGBA8 PNG。
pub fn prepare_display(path: &str) -> Result<JxrDisplay, String> {
    prepare_display_cached(path, encode_jxr_display_png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, Rgba};
    use std::sync::atomic::Ordering as AtomicOrdering;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    static TEST_SEQ: AtomicU32 = AtomicU32::new(0);

    struct TempFile(PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn temp_jxr(label: &str, bytes: &[u8]) -> TempFile {
        let seq = TEST_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hive-jxr-test-{}-{}-{}.jxr",
            label,
            std::process::id(),
            seq
        ));
        fs::write(&path, bytes).unwrap();
        TempFile(path)
    }

    #[test]
    fn jxr_extension_is_case_insensitive_and_rejects_jxl() {
        assert!(is_jxr(Path::new("a.jxr")));
        assert!(is_jxr(Path::new("b.JXR")));
        assert!(is_jxr(Path::new("c.JxR")));
        assert!(!is_jxr(Path::new("a.jxl")));
        assert!(!is_jxr(Path::new("a.jpg")));
    }

    #[test]
    fn com_initialization_supports_existing_sta_thread() {
        std::thread::spawn(|| {
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(hr.is_ok());
            let outer = ComGuard(true);
            {
                let inner = init_com().unwrap();
                assert!(!inner.0, "已初始化 STA 的线程不应重复持有释放计数");
            }
            let missing = std::env::temp_dir().join("definitely-missing-hive-sample.jxr");
            let err = decode_jxr(&missing.to_string_lossy()).unwrap_err();
            assert!(!err.contains("初始化 COM"), "COM 应可直接复用: {}", err);
            drop(outer);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn malformed_jxr_returns_err_without_panic() {
        let file = temp_jxr("bad", b"not a jpeg xr bitstream");
        let path = file.0.to_string_lossy().to_string();
        assert!(decode_jxr(&path).is_err());
        assert!(crate::decode_image(&path).is_err());
        assert!(crate::decode_for_processing(&path).is_err());
        assert!(tauri::async_runtime::block_on(crate::image_dims(path.clone())).is_err());
        assert_eq!(
            crate::read_exif(path).unwrap(),
            std::collections::HashMap::new()
        );
    }

    #[test]
    fn proxy_cache_hits_and_invalidates_by_source_stamp() {
        let file = temp_jxr("cache", b"version-1");
        let path = file.0.to_string_lossy().to_string();
        let first = prepare_display_with(&path, |_| {
            Ok(DynamicImage::ImageRgba8(RgbaImage::from_pixel(
                4,
                3,
                image::Rgba([200, 10, 20, 128]),
            )))
        })
        .unwrap();
        assert_eq!((first.width, first.height), (4, 3));
        assert!(!first.provisional);
        let cached_png = image::open(&first.path).unwrap().to_rgba8();
        assert_eq!(cached_png.get_pixel(0, 0).0, [200, 10, 20, 128]);

        let hit = prepare_display_with(&path, |_| -> Result<DynamicImage, String> {
            panic!("unchanged source should hit cache")
        })
        .unwrap();
        assert_eq!(hit, first);

        // 长度与 mtime 均变化，模拟源文件被替换。
        fs::write(&file.0, b"version-2-with-different-size").unwrap();
        let second = prepare_display_with(&path, |_| {
            Ok(DynamicImage::ImageRgba8(RgbaImage::from_pixel(
                5,
                2,
                image::Rgba([10, 200, 30, 64]),
            )))
        })
        .unwrap();
        assert_ne!(second.path, first.path);
        assert_eq!((second.width, second.height), (5, 2));
        assert_eq!(
            image::open(&second.path)
                .unwrap()
                .to_rgba8()
                .get_pixel(0, 0)
                .0,
            [10, 200, 30, 64]
        );
    }

    #[test]
    fn half_luts_match_scalar_functions_for_all_u16_values() {
        let pq_lut = &*HALF_TO_PQ16_LUT;
        for bits in 0..=u16::MAX {
            let v = half_to_f32(bits);
            assert_eq!(
                pq_lut[bits as usize],
                linear_scrgb_to_pq_u16(v),
                "pq bits={bits:#06x}"
            );
            assert_eq!(
                half_to_srgb_u8(bits),
                linear_to_srgb_u8(v),
                "srgb bits={bits:#06x}"
            );
        }
    }

    #[test]
    fn prepare_display_cached_singleflight_encodes_once() {
        use std::sync::Barrier;

        let file = temp_jxr("singleflight", b"same-content");
        let path = file.0.to_string_lossy().to_string();
        let calls = Arc::new(AtomicU32::new(0));
        let barrier = Arc::new(Barrier::new(4));
        let png_bytes = Arc::new(
            encode_rgba8_png_to_vec(&RgbaImage::from_pixel(2, 3, image::Rgba([1, 2, 3, 255])))
                .unwrap(),
        );

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                let calls = Arc::clone(&calls);
                let barrier = Arc::clone(&barrier);
                let png_bytes = Arc::clone(&png_bytes);
                std::thread::spawn(move || {
                    barrier.wait();
                    prepare_display_cached(&path, |_, _| {
                        calls.fetch_add(1, AtomicOrdering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        Ok((2, 3, false, (*png_bytes).clone()))
                    })
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        for res in &results[1..] {
            assert_eq!(res, &results[0]);
        }
        assert_eq!((results[0].width, results[0].height), (2, 3));
    }

    #[test]
    fn cache_version_changes_disk_cache_key() {
        assert_eq!(CACHE_VERSION, 3);
        let stamp = SourceStamp {
            path: PathBuf::from("C:\\sample.jxr"),
            len: 123,
            mtime_nanos: 456,
        };
        assert_ne!(cache_hash(&stamp, 2), cache_hash(&stamp, CACHE_VERSION));
        assert_ne!(
            cache_file_name(&stamp, 2),
            cache_file_name(&stamp, CACHE_VERSION)
        );
        assert_ne!(
            cache_hash(&stamp, CACHE_VERSION),
            cache_hash(&stamp, CACHE_VERSION + 1)
        );
    }

    #[test]
    fn jxr_display_serializes_mem_key_and_opaque_hdr_uses_rgb16() {
        let display = JxrDisplay {
            path: "C:\\full.png".to_string(),
            mem_key: Some("jxr_0123456789abcdef.png".to_string()),
            width: 3840,
            height: 2160,
            provisional: false,
        };
        let json = serde_json::to_value(&display).unwrap();
        assert_eq!(json["memKey"], serde_json::json!("jxr_0123456789abcdef.png"));
        assert_eq!(json["provisional"], serde_json::json!(false));

        // 全不透明 64bppRGBAHalf → 3 通道 RGB16；任一非 1.0 alpha → 保留 RGBA16。
        let mut opaque_raw = Vec::with_capacity(16);
        for half in [0x3800u16, 0x3C00, 0x4A40, 0x3C00, 0x3800, 0x3C00, 0x4A40, 0x3C00] {
            opaque_raw.extend_from_slice(&half.to_le_bytes());
        }
        assert!(matches!(
            half_straight_rgba_to_pq16_auto(&opaque_raw, 2, 1).unwrap(),
            Pq16Image::Rgb(_)
        ));
        let mut alpha_raw = opaque_raw.clone();
        alpha_raw[14..16].copy_from_slice(&0x3800u16.to_le_bytes()); // alpha=0.5
        assert!(matches!(
            half_straight_rgba_to_pq16_auto(&alpha_raw, 2, 1).unwrap(),
            Pq16Image::Rgba(_)
        ));
    }

    #[test]
    fn encode_jxr_display_png_reuses_pq16_cache() {
        // 使用无效文件内容，确保命中 PQ16_CACHE 时完全跳过 WIC 解码。
        let file = temp_jxr("pq16-reuse", b"not a valid jxr bitstream");
        let path = file.0.to_string_lossy().to_string();
        let stamp = source_stamp(&file.0).unwrap();
        let expected = Pq16Image::Rgb(Rgb16Image::from_pixel(3, 2, Rgb([41_000, 22_000, 11_000])));
        pq16_cache_put(stamp.clone(), Arc::new(expected));
        let result = encode_jxr_display_png(&path, &stamp);
        PQ16_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(s, _)| s != &stamp);
        let (w, h, is_hdr, bytes) = result.expect("命中 PQ16_CACHE 时应直接编码返回");
        assert_eq!((w, h, is_hdr), (3, 2, true));

        let mut reader = png::Decoder::new(std::io::Cursor::new(&bytes))
            .read_info()
            .unwrap();
        assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
        assert_eq!(reader.info().color_type, png::ColorType::Rgb);
        let cicp = reader
            .info()
            .coding_independent_code_points
            .expect("应写入 cICP");
        assert_eq!((cicp.color_primaries, cicp.transfer_function), (1, 16));
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let out = reader.next_frame(&mut buf).unwrap();
        buf.truncate(out.buffer_size());
        assert_eq!(
            [buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]],
            [
                41_000u16.to_be_bytes()[0],
                41_000u16.to_be_bytes()[1],
                22_000u16.to_be_bytes()[0],
                22_000u16.to_be_bytes()[1],
                11_000u16.to_be_bytes()[0],
                11_000u16.to_be_bytes()[1],
            ]
        );
    }

    fn pq_u16_to_nits(code: u16) -> f64 {
        let e = (code as f64 / 65_535.0).powf(1.0 / 78.843_75);
        let l = ((e - 0.835_937_5) / (18.851_562_5 - 18.687_5 * e))
            .max(0.0)
            .powf(1.0 / 0.159_301_757_812_5);
        l * 10_000.0
    }

    #[test]
    fn pq_encoding_roundtrips_nits_and_handles_non_finite_values() {
        for (scrgb, nits) in [(0.5, 40.0), (1.0, 80.0), (12.5, 1000.0)] {
            let decoded = pq_u16_to_nits(linear_scrgb_to_pq_u16(scrgb));
            assert!((decoded - nits).abs() < 0.1, "{scrgb} -> {decoded} nits");
        }
        assert_eq!(linear_scrgb_to_pq_u16(0.0), 0);
        assert_eq!(linear_scrgb_to_pq_u16(-1.0), 0);
        assert_eq!(linear_scrgb_to_pq_u16(f32::NAN), 0);
        assert_eq!(linear_scrgb_to_pq_u16(f32::INFINITY), 0);
        assert_eq!(alpha_to_u16(f32::NAN), 0);
        assert_eq!(alpha_to_u16(f32::INFINITY), u16::MAX);
        assert_eq!(alpha_to_u16(f32::NEG_INFINITY), 0);
        let max_nits = pq_u16_to_nits(linear_scrgb_to_pq_u16(1_000_000.0));
        assert!((max_nits - 10_000.0).abs() < 0.1);

        let mut raw = Vec::new();
        for half in [0x3800u16, 0x3C00, 0x4A40, 0x7E00] {
            raw.extend_from_slice(&half.to_le_bytes());
        }
        // [0.5, 1.0, 12.5, NaN alpha]
        let img = half_straight_rgba_to_pq16(&raw, 1, 1).unwrap();
        let p = img.get_pixel(0, 0).0;
        assert!((pq_u16_to_nits(p[0]) - 40.0).abs() < 0.1);
        assert!((pq_u16_to_nits(p[1]) - 80.0).abs() < 0.1);
        assert!((pq_u16_to_nits(p[2]) - 1000.0).abs() < 0.1);
        assert_eq!(p[3], 0);
    }

    #[test]
    fn only_half_float_routes_to_hdr_tone_map() {
        assert_eq!(
            route_for_pixel_format(&GUID_WICPixelFormat64bppRGBAHalf),
            JxrPixelRoute::HdrHalfFloatToneMap
        );
        assert_eq!(
            route_for_pixel_format(&GUID_WICPixelFormat32bppBGRA),
            JxrPixelRoute::Standard32Bpp
        );
        assert_eq!(
            route_for_pixel_format(&GUID_WICPixelFormat32bppRGBA),
            JxrPixelRoute::Standard32Bpp
        );
    }

    #[test]
    fn disk_cache_reused_after_memory_clear_and_corrupt_file_self_heals() {
        let sdr_file = temp_jxr("disk-reuse-sdr", b"sdr-source-bytes");
        let sdr_path = sdr_file.0.to_string_lossy().to_string();
        let sdr_stamp = source_stamp(&sdr_file.0).unwrap();
        let sdr_png = encode_rgba8_png_to_vec(&RgbaImage::from_pixel(
            5,
            4,
            image::Rgba([12, 34, 56, 255]),
        ))
        .unwrap();
        let first_sdr = prepare_display_cached(&sdr_path, |_, _| Ok((5, 4, false, sdr_png.clone())))
            .unwrap();
        let _cleanup_sdr = TempFile(PathBuf::from(&first_sdr.path));

        // 仅移除本测试条目，模拟应用重启后内存缓存清空。
        DISPLAY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| e.stamp != sdr_stamp);
        let reused_sdr = prepare_display_cached(&sdr_path, |_, _| {
            panic!("有效 SDR 磁盘缓存应直接复用，不应重新编码")
        })
        .unwrap();
        assert_eq!(reused_sdr, first_sdr);
        let (entry_sdr, is_hdr_sdr) = lookup_display_cache_entry(&sdr_stamp).unwrap();
        assert_eq!(entry_sdr, first_sdr);
        assert!(!is_hdr_sdr);

        let hdr_file = temp_jxr("disk-reuse-hdr", b"hdr-source-bytes");
        let hdr_path = hdr_file.0.to_string_lossy().to_string();
        let hdr_stamp = source_stamp(&hdr_file.0).unwrap();
        let hdr_img = Rgba16Image::from_pixel(3, 2, Rgba([40_000, 20_000, 10_000, u16::MAX]));
        let mut hdr_meta = crate::hq::PngColorMeta::default();
        hdr_meta.cicp = Some(crate::hq::make_cicp(1, 16));
        let hdr_png = crate::hq::encode_png16_to_vec(&hdr_img, &hdr_meta).unwrap();
        let first_hdr = prepare_display_cached(&hdr_path, |_, _| Ok((3, 2, true, hdr_png.clone())))
            .unwrap();
        let _cleanup_hdr = TempFile(PathBuf::from(&first_hdr.path));

        DISPLAY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| e.stamp != hdr_stamp);
        let reused_hdr = prepare_display_cached(&hdr_path, |_, _| {
            panic!("有效 HDR 磁盘缓存应直接复用，不应重新编码")
        })
        .unwrap();
        assert_eq!(reused_hdr, first_hdr);
        let (entry_hdr, is_hdr_hdr) = lookup_display_cache_entry(&hdr_stamp).unwrap();
        assert_eq!(entry_hdr, first_hdr);
        assert!(is_hdr_hdr);

        // 损坏/截断的磁盘缓存应自愈合触发重编码。
        fs::write(&first_sdr.path, b"corrupt-png").unwrap();
        DISPLAY_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| e.stamp != sdr_stamp);
        let rebuilt_png = encode_rgba8_png_to_vec(&RgbaImage::from_pixel(
            7,
            6,
            image::Rgba([90, 80, 70, 255]),
        ))
        .unwrap();
        let mut reencoded = false;
        let rebuilt = prepare_display_cached(&sdr_path, |_, _| {
            reencoded = true;
            Ok((7, 6, false, rebuilt_png.clone()))
        })
        .unwrap();
        assert!(reencoded, "损坏的磁盘缓存应触发重编码");
        assert_eq!((rebuilt.width, rebuilt.height), (7, 6));
        assert_eq!(read_cached_png_meta(Path::new(&rebuilt.path)), Some((7, 6, false)));
    }

    #[test]
    fn half_straight_rgba_to_pq16_handles_alpha_fast_path_and_edge_cases() {
        let cases: &[(u16, u16)] = &[
            (0x3C00, u16::MAX),             // 1.0 快速路径
            (0x0000, 0),                    // 0.0
            (0x3800, alpha_to_u16(0.5)),    // 0.5
            (0x7E00, 0),                    // NaN
            (0x7C00, u16::MAX),             // +Inf
            (0xFC00, 0),                    // -Inf
            (0x4000, u16::MAX),             // 2.0 (越界上界)
            (0xBC00, 0),                    // -1.0 (越界下界)
        ];
        let mut raw = Vec::with_capacity(cases.len() * 8);
        for &(a_bits, _) in cases {
            for half in [0x3800u16, 0x3C00, 0x4A40] {
                raw.extend_from_slice(&half.to_le_bytes());
            }
            raw.extend_from_slice(&a_bits.to_le_bytes());
        }
        let img = half_straight_rgba_to_pq16(&raw, cases.len() as u32, 1).unwrap();
        for (i, &(a_bits, expected_a)) in cases.iter().enumerate() {
            let px = img.get_pixel(i as u32, 0).0;
            assert_eq!(px[3], expected_a, "alpha bits={a_bits:#06x}");
            assert!((pq_u16_to_nits(px[0]) - 40.0).abs() < 0.1);
            assert!((pq_u16_to_nits(px[1]) - 80.0).abs() < 0.1);
            assert!((pq_u16_to_nits(px[2]) - 1000.0).abs() < 0.1);
        }
    }

    #[test]
    fn pq16_cache_hits_and_evicts_by_entry_and_byte_limits() {
        let make_stamp = |id: u64| SourceStamp {
            path: PathBuf::from(format!("__pq16_test_{}_{}", std::process::id(), id)),
            len: 1,
            mtime_nanos: id as u128,
        };
        let img_1x1 = Arc::new(Pq16Image::Rgba(Rgba16Image::from_pixel(
            1,
            1,
            Rgba([1, 2, 3, u16::MAX]),
        ))); // 8B
        let img_2x2 = Arc::new(Pq16Image::Rgba(Rgba16Image::from_pixel(
            2,
            2,
            Rgba([4, 5, 6, u16::MAX]),
        ))); // 32B
        let img_3x2 = Arc::new(Pq16Image::Rgba(Rgba16Image::from_pixel(
            3,
            2,
            Rgba([7, 8, 9, u16::MAX]),
        ))); // 48B

        // 全局缓存命中与 MRU 提升验证
        let s1 = make_stamp(1);
        pq16_cache_put(s1.clone(), Arc::clone(&img_1x1));
        let hit = pq16_cache_get(&s1).expect("刚写入的 PQ16 缓存应命中");
        assert!(Arc::ptr_eq(&hit, &img_1x1));
        PQ16_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(s, _)| s != &s1);

        // 条目上限淘汰（保留最新 2 项）
        let mut bounded = VecDeque::new();
        let (a, b, c) = (make_stamp(10), make_stamp(11), make_stamp(12));
        pq16_cache_put_with_limits(&mut bounded, a.clone(), Arc::clone(&img_1x1), 2, 1024);
        pq16_cache_put_with_limits(&mut bounded, b.clone(), Arc::clone(&img_1x1), 2, 1024);
        pq16_cache_put_with_limits(&mut bounded, c.clone(), Arc::clone(&img_1x1), 2, 1024);
        assert_eq!(bounded.len(), 2);
        assert!(!bounded.iter().any(|(s, _)| s == &a));
        assert!(bounded.iter().any(|(s, _)| s == &b));
        assert!(bounded.iter().any(|(s, _)| s == &c));

        // 字节上限淘汰（2 个 32B 共 64B 超出 40B，仅留最新项；单张 48B 超限则跳过插入）
        let mut byte_capped = VecDeque::new();
        pq16_cache_put_with_limits(&mut byte_capped, a.clone(), Arc::clone(&img_2x2), 4, 40);
        pq16_cache_put_with_limits(&mut byte_capped, b.clone(), Arc::clone(&img_2x2), 4, 40);
        assert_eq!(byte_capped.len(), 1);
        assert_eq!(byte_capped[0].0, b);
        pq16_cache_put_with_limits(&mut byte_capped, c.clone(), Arc::clone(&img_3x2), 4, 40);
        assert_eq!(byte_capped.len(), 1);
        assert_eq!(byte_capped[0].0, b);
    }

    /// 仅测试用：旧版"clamp [0,1] + sRGB OETF"直读逻辑，作为错误旧版的裁剪指标对照。
    fn legacy_clipped_decode(path: &Path) -> RgbaImage {
        let _com = init_com().unwrap();
        let factory: IWICImagingFactory = unsafe {
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap()
        };
        let wide_path = wide_null(&path.to_string_lossy());
        let decoder = unsafe {
            factory.CreateDecoderFromFilename(
                PCWSTR(wide_path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
        }
        .unwrap();
        let frame = unsafe { decoder.GetFrame(0) }.unwrap();
        let (w, h) = (3840u32, 2160u32);
        let (stride, len) = pixel_buffer_len(w, h, 8).unwrap();
        let mut raw = vec![0u8; len];
        unsafe { frame.CopyPixels(std::ptr::null(), stride, &mut raw) }.unwrap();
        let mut out = vec![0u8; w as usize * h as usize * 4];
        for (src, dst) in raw.chunks_exact(8).zip(out.chunks_exact_mut(4)) {
            for c in 0..3 {
                dst[c] = linear_to_srgb_u8(half_to_f32(u16::from_le_bytes([
                    src[c * 2],
                    src[c * 2 + 1],
                ])));
            }
            dst[3] = (half_to_f32(u16::from_le_bytes([src[6], src[7]])).clamp(0.0, 1.0) * 255.0)
                .round() as u8;
        }
        RgbaImage::from_raw(w, h, out).unwrap()
    }

    fn clipping_metrics(img: &RgbaImage) -> (f64, f64, f64) {
        let count = (img.width() as f64) * (img.height() as f64);
        let mut pure_white = 0u64;
        let mut any_channel_255 = 0u64;
        let mut near_white = 0u64;
        for p in img.pixels() {
            if p[0] == 255 && p[1] == 255 && p[2] == 255 {
                pure_white += 1;
            }
            if p[0] == 255 || p[1] == 255 || p[2] == 255 {
                any_channel_255 += 1;
            }
            if p[0] >= 250 && p[1] >= 250 && p[2] >= 250 {
                near_white += 1;
            }
        }
        (
            pure_white as f64 * 100.0 / count,
            any_channel_255 as f64 * 100.0 / count,
            near_white as f64 * 100.0 / count,
        )
    }

    fn mae(a: &RgbaImage, b: &RgbaImage) -> f64 {
        let sum: u64 = a
            .as_raw()
            .iter()
            .zip(b.as_raw().iter())
            .map(|(x, y)| x.abs_diff(*y) as u64)
            .sum();
        sum as f64 / a.as_raw().len() as f64
    }

    #[test]
    #[ignore]
    fn real_jxr_sample_uses_d2d_hdr_tone_mapping() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../Screenshot 2026-04-18 23-34-03 (2).jxr");
        assert!(path.is_file(), "缺少仓库根 JXR 样本: {}", path.display());
        let path_str = path.to_string_lossy().to_string();

        let (decoded, _, max_cll) =
            decode_jxr_inner(&path).expect("真实 JXR 样本应走 D2D HDR 解码");
        assert_eq!((decoded.width(), decoded.height()), (3840, 2160));
        let max_cll = max_cll.expect("64bppRGBAHalf 样本必须返回 HDR MaxCLL");
        assert!(
            max_cll.is_finite() && max_cll >= 80.0,
            "MaxCLL 异常: {max_cll}"
        );

        let rgba = decoded.to_rgba8();
        let first = rgba.get_pixel(0, 0).0;
        assert!(
            rgba.pixels().any(|p| p.0 != first),
            "解码结果不应为纯色/全黑"
        );
        assert!(rgba.pixels().any(|p| p[3] > 0), "输出不应全透明");

        let legacy = legacy_clipped_decode(&path);
        assert_ne!(
            rgba.as_raw(),
            legacy.as_raw(),
            "新版不应与旧裁剪结果逐像素一致"
        );
        let (old_white, old_sat, old_near) = clipping_metrics(&legacy);
        let (new_white, new_sat, new_near) = clipping_metrics(&rgba);
        eprintln!("JXR HDR sample MaxCLL: {:.2} nits", max_cll);
        eprintln!(
            "clipping legacy clamp: pure_white={:.4}%, any_ch=255={:.4}%, min_ch>=250={:.4}%",
            old_white, old_sat, old_near
        );
        eprintln!(
            "clipping D2D tone-mapped: pure_white={:.4}%, any_ch=255={:.4}%, min_ch>=250={:.4}%",
            new_white, new_sat, new_near
        );
        eprintln!("D2D vs legacy clamp MAE: {:.4}", mae(&rgba, &legacy));

        // 仅作错误旧版对照参考，不作为正确性断言基准。
        let old_baseline_path = std::env::temp_dir().join("hive-jxr-wic-test.png");
        if old_baseline_path.is_file() {
            if let Ok(old_baseline) = image::open(&old_baseline_path).map(|i| i.to_rgba8()) {
                if (old_baseline.width(), old_baseline.height()) == (3840, 2160) {
                    assert_ne!(rgba.as_raw(), old_baseline.as_raw());
                    eprintln!(
                        "D2D vs old %TEMP%/hive-jxr-wic-test.png (legacy reference only) MAE: {:.4}",
                        mae(&rgba, &old_baseline)
                    );
                }
            }
        }

        let preview_out = std::env::temp_dir().join("hive-jxr-tonemapped.png");
        decoded
            .save(&preview_out)
            .expect("写出 %TEMP%/hive-jxr-tonemapped.png");
        eprintln!("Saved tone-mapped preview: {}", preview_out.display());

        // 转换路径仍是 D2D SDR tone-map，不是主查看器的 PQ16 PNG。
        assert!(rgba.pixels().any(|p| p[0] > 0 && p[0] < 255));
        let exif = crate::read_exif(path_str.clone()).unwrap();
        assert!(exif.is_empty());

        let opts = crate::ConvertOptions {
            rotation: "exif".to_string(),
            resize_mode: "contain".to_string(),
            width: Some(64),
            height: Some(36),
            pad_color: None,
            format: "png".to_string(),
            lossless: false,
            quality: None,
            prefix: String::new(),
        };
        let converted = crate::process_image(&path_str, &opts).unwrap();
        assert_eq!((converted.width(), converted.height()), (64, 36));
        let preview =
            tauri::async_runtime::block_on(crate::preview_convert(path_str.clone(), opts)).unwrap();
        assert!(preview.width > 0 && preview.height > 0);
    }

    fn read_raw_hdr_half(path: &Path) -> (Vec<u8>, u32, u32, u32) {
        with_wic_frame(path, |_, frame, width, height, format| {
            assert_eq!(format, &GUID_WICPixelFormat64bppRGBAHalf);
            let (stride, len) = pixel_buffer_len(width, height, 8)?;
            let mut raw = vec![0u8; len];
            unsafe { frame.CopyPixels(std::ptr::null(), stride, &mut raw) }
                .map_err(|e| e.to_string())?;
            Ok((raw, width, height, wic_orientation(frame)))
        })
        .unwrap()
    }

    fn assert_pq_png(path: &Path, expected: (u32, u32)) -> (Vec<u8>, usize) {
        let file = fs::File::open(path).unwrap();
        let mut decoder = png::Decoder::new_with_limits(
            std::io::BufReader::new(file),
            png::Limits {
                bytes: 2 * 1024 * 1024 * 1024,
            },
        );
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height), expected);
        assert_eq!(info.bit_depth, png::BitDepth::Sixteen);
        let bpp = match info.color_type {
            png::ColorType::Rgb => 6,
            png::ColorType::Rgba => 8,
            other => panic!("意外的 PQ PNG 色彩类型: {other:?}"),
        };
        assert_eq!(info.srgb, None, "PQ PNG 不应带 sRGB 块");
        let cicp = info
            .coding_independent_code_points
            .expect("PQ PNG 应写 cICP");
        assert_eq!(cicp.color_primaries, 1);
        assert_eq!(cicp.transfer_function, 16);
        assert_eq!(cicp.matrix_coefficients, 0);
        assert!(cicp.is_video_full_range_image);
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let out = reader.next_frame(&mut buf).unwrap();
        buf.truncate(out.buffer_size());
        assert_eq!(buf.len(), expected.0 as usize * expected.1 as usize * bpp);
        (buf, bpp)
    }

    #[test]
    #[ignore]
    fn real_jxr_sample_prepare_display_outputs_pq16_and_hdr_hq() {
        let root_sample =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../Screenshot 2026-04-18 23-34-03 (2).jxr");
        let example_sample = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../example/Screenshot 2026-04-18 23-34-03 (2).jxr");
        let path = if root_sample.is_file() {
            root_sample
        } else {
            example_sample
        };
        assert!(path.is_file(), "缺少 JXR 样本: {}", path.display());
        let path_str = path.to_string_lossy().to_string();

        let t0 = std::time::Instant::now();
        let proxy = prepare_display(&path_str).expect("prepare_display 应生成 PQ16 PNG");
        let t_display = t0.elapsed();
        eprintln!("prepare_display elapsed: {:?} (mem_key={:?})", t_display, proxy.mem_key);
        assert_eq!((proxy.width, proxy.height), (3840, 2160));
        let dims = tauri::async_runtime::block_on(crate::image_dims(path_str.clone())).unwrap();
        assert_eq!(dims, (proxy.width, proxy.height));
        let (out_png, bpp) = assert_pq_png(Path::new(&proxy.path), (3840, 2160));
        let inspection_path = std::env::temp_dir().join("hive-jxr-hdr-pq.png");
        fs::write(&inspection_path, fs::read(&proxy.path).unwrap()).unwrap();

        let (raw, raw_w, raw_h, orientation) = read_raw_hdr_half(&path);
        assert_eq!((raw_w, raw_h), (3840, 2160));
        let max_cll = crate::jxr_tone_map::compute_max_cll_nits(&raw);
        eprintln!("HDR display source 99.99% MaxCLL: {max_cll:.2} nits");

        // 找一个原始 scRGB > 1 的像素；方向为 1 时直接核对同一位置的 PQ 回读亮度。
        let raw_bright = raw
            .chunks_exact(8)
            .enumerate()
            .find(|(_, px)| {
                (0..3).any(|c| half_to_f32(u16::from_le_bytes([px[c * 2], px[c * 2 + 1]])) > 1.0)
            })
            .map(|(i, _)| i)
            .expect("样本应存在 scRGB > 1 像素");
        if orientation == 1 {
            let raw_base = raw_bright * 8;
            let out_base = raw_bright * bpp;
            let mut checked_gt_80 = false;
            for c in 0..3 {
                let scrgb = half_to_f32(u16::from_le_bytes([
                    raw[raw_base + c * 2],
                    raw[raw_base + c * 2 + 1],
                ]));
                if scrgb > 1.0 {
                    let pq = u16::from_be_bytes([
                        out_png[out_base + c * 2],
                        out_png[out_base + c * 2 + 1],
                    ]);
                    let nits = pq_u16_to_nits(pq);
                    assert!(nits > 80.0, "PQ 回读亮度应保留 >80 nits: {nits}");
                    assert!((nits - scrgb as f64 * 80.0).abs() < 0.2);
                    checked_gt_80 = true;
                }
            }
            assert!(checked_gt_80);
        }

        let threshold_203 = linear_scrgb_to_pq_u16(203.0 / 80.0);
        let raw_has_gt_203 = raw.chunks_exact(8).any(|px| {
            (0..3)
                .any(|c| half_to_f32(u16::from_le_bytes([px[c * 2], px[c * 2 + 1]])) * 80.0 > 203.0)
        });
        assert!(raw_has_gt_203, "样本原始 scRGB 应存在 >203 nits 像素");
        let output_gt_203 = out_png
            .chunks_exact(bpp)
            .filter_map(|px| {
                let max_code = (0..3)
                    .map(|c| u16::from_be_bytes([px[c * 2], px[c * 2 + 1]]))
                    .max()
                    .unwrap();
                (max_code >= threshold_203).then(|| pq_u16_to_nits(max_code))
            })
            .fold(0.0_f64, f64::max);
        assert!(
            output_gt_203 > 202.9,
            "PQ PNG 最大高亮通道亮度异常: {output_gt_203}"
        );
        eprintln!(
            "Saved HDR PQ16 PNG: {}; max highlighted channel nits={output_gt_203:.1}; orientation={orientation}; bpp={bpp}",
            inspection_path.display()
        );

        let t_hq0 = std::time::Instant::now();
        let hq = crate::hq::prepare_hq_sync(&path_str, 1920, 1080, "lanczos")
            .unwrap()
            .expect("JXR PQ16 显示代理应走原生 PQ16 HQ");
        eprintln!("prepare_hq (1920x1080 lanczos) elapsed: {:?}", t_hq0.elapsed());
        assert_eq!((hq.width, hq.height), (1920, 1080));
        let (hq_png, hq_bpp) = assert_pq_png(Path::new(&hq.path), (1920, 1080));
        assert!(hq_png
            .chunks_exact(hq_bpp)
            .any(|px| px[..6].iter().any(|&b| b != 0)));
        let hq_inspection_path = std::env::temp_dir().join("hive-jxr-hdr-pq-hq.png");
        fs::write(&hq_inspection_path, fs::read(&hq.path).unwrap()).unwrap();
        eprintln!("Saved HQ PQ16 PNG: {}", hq_inspection_path.display());
    }

    #[test]
    #[ignore]
    fn example_jxr_sequence_protocol_returns_distinct_decodable_frames() {
        use std::collections::HashSet;
        use std::hash::{Hash, Hasher};
        use std::time::Instant;

        let example_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../example");
        let mut samples: Vec<PathBuf> = fs::read_dir(&example_dir)
            .unwrap_or_else(|e| panic!("读取 example 目录失败 {}: {e}", example_dir.display()))
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .map(|ext| ext.eq_ignore_ascii_case("jxr"))
                        .unwrap_or(false)
            })
            .collect();
        samples.sort();
        assert!(
            samples.len() >= 3,
            "example 目录 JXR 样本不足 3 个（仅 {} 个）: {}",
            samples.len(),
            example_dir.display()
        );
        samples.truncate(3);

        let mut prepared = Vec::new();
        for path in &samples {
            let path_str = path.to_string_lossy().to_string();
            let t0 = Instant::now();
            let display = prepare_display(&path_str)
                .unwrap_or_else(|e| panic!("prepare_display 失败 {}: {e}", path.display()));
            let elapsed = t0.elapsed();
            assert!(display.width > 0 && display.height > 0, "尺寸应非零");
            assert!(display.mem_key.is_some(), "mem_key 应存在: {}", path.display());
            prepared.push((path.clone(), display, elapsed));
        }

        fn ms(d: std::time::Duration) -> f64 {
            d.as_secs_f64() * 1000.0
        }

        fn avg_min_max(values: &[std::time::Duration]) -> (f64, f64, f64) {
            let sum: std::time::Duration = values.iter().sum();
            let avg = ms(sum) / values.len() as f64;
            let min = ms(*values.iter().min().unwrap());
            let max = ms(*values.iter().max().unwrap());
            (avg, min, max)
        }

        let mut summaries = Vec::new();
        let mut metrics: Vec<[std::time::Duration; 6]> = Vec::new();
        for (path, display, initial_elapsed) in &prepared {
            let path_str = path.to_string_lossy().to_string();

            // A) 第二次 prepare_display 应命中应用内显示缓存。
            let t0 = Instant::now();
            let warm_display = prepare_display(&path_str)
                .unwrap_or_else(|e| panic!("warm prepare_display 失败 {}: {e}", path.display()));
            let warm_prepare = t0.elapsed();
            assert_eq!(&warm_display, display, "warm prepare_display 结果应与首次一致");

            // B) hive-mem 协议响应耗时。
            let key = display.mem_key.as_ref().unwrap();
            let request = tauri::http::Request::builder()
                .uri(format!("hive-mem://localhost/{key}"))
                .body(Vec::new())
                .unwrap();
            let t0 = Instant::now();
            let response = crate::mem_cache::handle_protocol_request(request);
            let protocol = t0.elapsed();
            assert_eq!(response.status(), tauri::http::StatusCode::OK);
            assert_eq!(
                response.headers()[tauri::http::header::CONTENT_TYPE],
                "image/png"
            );

            let body = response.body();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            body.hash(&mut hasher);
            let hash = hasher.finish();

            // C) PNG read_info + next_frame 完整解码耗时。
            let t0 = Instant::now();
            let mut reader = png::Decoder::new_with_limits(
                std::io::Cursor::new(body),
                png::Limits {
                    bytes: 2 * 1024 * 1024 * 1024,
                },
            )
            .read_info()
            .expect("协议返回体应为合法 PNG");
            let info = reader.info();
            assert_eq!(
                (info.width, info.height),
                (display.width, display.height),
                "PNG 尺寸应等于 JxrDisplay 尺寸: {}",
                path.display()
            );
            let expected_size = reader
                .output_buffer_size()
                .expect("PNG output_buffer_size 应可计算");
            assert!(expected_size > 0);
            let mut buf = vec![0u8; expected_size];
            let out = reader
                .next_frame(&mut buf)
                .expect("next_frame 应完整解码首帧");
            assert!(out.buffer_size() > 0, "解码输出不应为空");
            assert!(out.buffer_size() <= buf.len());
            assert_eq!((out.width, out.height), (display.width, display.height));
            let png_decode = t0.elapsed();
            drop(buf);

            // E) app-cache-cold：仅清 PQ16_CACHE 对应 stamp，直接 encode（不写磁盘缓存）。
            let stamp = source_stamp(path).expect("source_stamp 应可获取");
            PQ16_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(s, _)| s != &stamp);
            let t0 = Instant::now();
            let encoded = encode_jxr_display_png(&path_str, &stamp)
                .unwrap_or_else(|e| panic!("cold encode_jxr_display_png 失败 {}: {e}", path.display()));
            let cold_prepare = t0.elapsed();
            assert_eq!((encoded.0, encoded.1), (display.width, display.height));
            drop(encoded);

            // D) 汇总估计。
            let warm_total = warm_prepare + protocol + png_decode;
            let cold_total_estimate = cold_prepare + protocol + png_decode;

            let file_name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            eprintln!(
                "{file_name}: {}x{} body={}B hash={hash:#018x} initial_prepare={:.3}ms",
                display.width,
                display.height,
                body.len(),
                ms(*initial_elapsed)
            );
            eprintln!(
                "  warm_prepare={:.3}ms protocol={:.3}ms png_decode={:.3}ms warm_total={:.3}ms cold_prepare(app-cache-cold)={:.3}ms cold_total_estimate(app-cache-cold)={:.3}ms",
                ms(warm_prepare),
                ms(protocol),
                ms(png_decode),
                ms(warm_total),
                ms(cold_prepare),
                ms(cold_total_estimate)
            );
            summaries.push((display.width, display.height, hash));
            metrics.push([
                warm_prepare,
                protocol,
                png_decode,
                warm_total,
                cold_prepare,
                cold_total_estimate,
            ]);
        }

        const LABELS: [&str; 6] = [
            "warm_prepare",
            "protocol",
            "png_decode",
            "warm_total",
            "cold_prepare(app-cache-cold)",
            "cold_total_estimate(app-cache-cold)",
        ];
        for (idx, label) in LABELS.iter().enumerate() {
            let col: Vec<std::time::Duration> = metrics.iter().map(|m| m[idx]).collect();
            let (avg, min, max) = avg_min_max(&col);
            eprintln!("summary {label}: avg={avg:.3}ms min={min:.3}ms max={max:.3}ms");
        }

        let unique: HashSet<(u32, u32, u64)> = summaries.iter().copied().collect();
        assert_eq!(
            unique.len(),
            3,
            "相邻三张帧的 (width,height,hash) 必须互不相同，避免串图: {summaries:?}"
        );
    }
}

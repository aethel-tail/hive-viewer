//! 原生 HDR / 广色域 HQ 缩放后端（`prepare_hq`）。
//! - 仅为需要保高位深/色彩的内容返回缓存 PNG/JPG；普通 SDR JPEG/WebP/8bit PNG 返回 None，
//!   由前端继续走旧 canvas `hqDownscale`。
//! - 重采样统一在源编码域做 RGBA16（不做 PQ/HLG EOTF 或 ICC 色彩转换），PNG 输出 16bit RGBA，
//!   保留 ICC / cICP / mDCV / cLLI / cHRM / gAMA；Ultra HDR 输出 .jpg 并保留 GainMapMetadata。
//! - 缓存位于 `%TEMP%/hive-hq-cache`，原子 tmp+rename，进程内 Mutex 串行重活；
//!   内存小 LRU + 磁盘 16 文件 / 512 MiB 上限，磁盘淘汰走回收站（`trash::delete`）。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageDecoder, ImageFormat};
use rawler::rawsource::RawSource;
use rayon::prelude::*;
use serde::Serialize;

use crate::dng;

pub(crate) type Rgb16Image = image::ImageBuffer<image::Rgb<u16>, Vec<u16>>;
pub(crate) type Rgba16Image = image::ImageBuffer<image::Rgba<u16>, Vec<u16>>;

/// 与前端 `HQ_MAX_PIXELS` 一致的目标位图面积上限。
const HQ_MAX_PIXELS: u64 = 12_000_000;
/// 与前端 `hqDownscale` 一致的分步减半阈值。
const STEP_LIMIT: f64 = 1.5;
const MEM_CACHE_LIMIT: usize = 16;
const DISK_CACHE_MAX_FILES: usize = 16;
const DISK_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024;
/// png crate 默认 Limits 仅 64 MiB，16bit 大图会超限；此处放宽到 2 GiB 并配合 checked 尺寸校验。
const PNG_LIMIT_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// 单张 PNG 原始 RGBA16 缓冲的字节上限（2 GiB），防止畸形尺寸导致巨额分配。
const MAX_RGBA16_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct HqImage {
    pub path: String,
    #[serde(rename = "memKey", skip_serializing_if = "Option::is_none")]
    pub mem_key: Option<String>,
    pub width: u32,
    pub height: u32,
}

static HQ_LOCK: Mutex<()> = Mutex::new(());
static MEM_CACHE: Mutex<VecDeque<(String, HqImage)>> = Mutex::new(VecDeque::new());
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algo {
    Nearest,
    Bilinear,
    Bicubic,
    Lanczos,
}

impl Algo {
    fn from_name(s: &str) -> Self {
        match s {
            "nearest" => Self::Nearest,
            "bilinear" => Self::Bilinear,
            "bicubic" => Self::Bicubic,
            _ => Self::Lanczos,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::Bilinear => "bilinear",
            Self::Bicubic => "bicubic",
            Self::Lanczos => "lanczos",
        }
    }

    fn final_alg(self) -> ResizeAlg {
        match self {
            Self::Nearest => ResizeAlg::Nearest,
            Self::Bilinear => ResizeAlg::Convolution(FilterType::Bilinear),
            Self::Bicubic => ResizeAlg::Convolution(FilterType::CatmullRom),
            Self::Lanczos => ResizeAlg::Convolution(FilterType::Lanczos3),
        }
    }
}

/// 统一 RGBA16（native u16）缩放。`Resizer` 通过 `IntoImageView` 将 `Rgba16Image`
/// 映射为 `TypedImageRef<U16x4>`/`TypedImage<U16x4>`（fast_image_resize 6.2 的容器桥接）。
/// nearest 不预滤波；其余算法先按 STEP_LIMIT=1.5 用 bilinear 逐级减半，再用目标核收尾。
/// ResizeOptions 保持默认 mul_div_alpha=true（预乘 alpha 语义）。
fn resize_rgba16(src: &Rgba16Image, tw: u32, th: u32, algo: Algo) -> Result<Rgba16Image, String> {
    if src.width() == 0 || src.height() == 0 || tw == 0 || th == 0 {
        return Err("HQ 缩放尺寸无效".to_string());
    }
    let mut resizer = Resizer::new();
    let mut stepped: Option<Rgba16Image> = None;
    let mut cw = src.width();
    let mut ch = src.height();

    if algo != Algo::Nearest {
        let pre_opts = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
            .use_alpha(true);
        while (cw as f64 / tw as f64).max(ch as f64 / th as f64) > STEP_LIMIT {
            let nw = ((cw as f64 / 2.0).round() as u32).max(tw);
            let nh = ((ch as f64 / 2.0).round() as u32).max(th);
            if nw >= cw && nh >= ch {
                break;
            }
            let cur_view: &Rgba16Image = match &stepped {
                Some(s) => s,
                None => src,
            };
            let mut next = Rgba16Image::new(nw, nh);
            resizer
                .resize(cur_view, &mut next, Some(&pre_opts))
                .map_err(|e| format!("HQ 预滤波失败: {}", e))?;
            cw = nw;
            ch = nh;
            stepped = Some(next);
        }
    }

    let cur_view: &Rgba16Image = match &stepped {
        Some(s) => s,
        None => src,
    };
    let mut dst = Rgba16Image::new(tw, th);
    let opts = ResizeOptions::new()
        .resize_alg(algo.final_alg())
        .use_alpha(true);
    resizer
        .resize(cur_view, &mut dst, Some(&opts))
        .map_err(|e| format!("HQ 重采样失败: {}", e))?;
    Ok(dst)
}

/// 统一 RGB16（不透明三通道，跳过 alpha 预乘/反预乘）缩放。
fn resize_rgb16(src: &Rgb16Image, tw: u32, th: u32, algo: Algo) -> Result<Rgb16Image, String> {
    if src.width() == 0 || src.height() == 0 || tw == 0 || th == 0 {
        return Err("HQ 缩放尺寸无效".to_string());
    }
    let mut resizer = Resizer::new();
    let mut stepped: Option<Rgb16Image> = None;
    let mut cw = src.width();
    let mut ch = src.height();

    if algo != Algo::Nearest {
        let pre_opts = ResizeOptions::new()
            .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
            .use_alpha(false);
        while (cw as f64 / tw as f64).max(ch as f64 / th as f64) > STEP_LIMIT {
            let nw = ((cw as f64 / 2.0).round() as u32).max(tw);
            let nh = ((ch as f64 / 2.0).round() as u32).max(th);
            if nw >= cw && nh >= ch {
                break;
            }
            let cur_view: &Rgb16Image = match &stepped {
                Some(s) => s,
                None => src,
            };
            let mut next = Rgb16Image::new(nw, nh);
            resizer
                .resize(cur_view, &mut next, Some(&pre_opts))
                .map_err(|e| format!("HQ 预滤波失败: {}", e))?;
            cw = nw;
            ch = nh;
            stepped = Some(next);
        }
    }

    let cur_view: &Rgb16Image = match &stepped {
        Some(s) => s,
        None => src,
    };
    let mut dst = Rgb16Image::new(tw, th);
    let opts = ResizeOptions::new()
        .resize_alg(algo.final_alg())
        .use_alpha(false);
    resizer
        .resize(cur_view, &mut dst, Some(&opts))
        .map_err(|e| format!("HQ 重采样失败: {}", e))?;
    Ok(dst)
}

fn check_rgba16_dims(w: u32, h: u32) -> Result<(), String> {
    let bytes = (w as u64)
        .checked_mul(h as u64)
        .and_then(|p| p.checked_mul(8))
        .ok_or_else(|| "图像尺寸溢出".to_string())?;
    if w == 0 || h == 0 || bytes > MAX_RGBA16_BYTES {
        return Err("图像尺寸过大或为零".to_string());
    }
    Ok(())
}

fn oriented_dims(w: u32, h: u32, orientation: u32) -> (u32, u32) {
    if matches!(orientation, 5..=8) {
        (h, w)
    } else {
        (w, h)
    }
}

fn apply_orientation(img: DynamicImage, orientation: u32) -> DynamicImage {
    match crate::orientation_transform(&img, orientation) {
        Some(rotated) => rotated,
        None => img,
    }
}

/// cICP（4 字节）：matrix 固定为 0（RGB identity），full range 为 true。
fn cicp_bytes(cicp: &png::CodingIndependentCodePoints) -> [u8; 4] {
    [
        cicp.color_primaries,
        cicp.transfer_function,
        0,
        if cicp.is_video_full_range_image { 1 } else { 0 },
    ]
}

pub(crate) fn make_cicp(color_primaries: u8, transfer_function: u8) -> png::CodingIndependentCodePoints {
    png::CodingIndependentCodePoints {
        color_primaries,
        transfer_function,
        matrix_coefficients: 0,
        is_video_full_range_image: true,
    }
}

/// mDCV（24 字节）：R, G, B, W 色度坐标各为 u16 BE（0.00002 单位，即 ScaledFloat/2），
/// 后跟 max/min luminance（各 u32 BE）。
fn mdcv_bytes(mdcv: &png::MasteringDisplayColorVolume) -> Vec<u8> {
    let c = mdcv.chromaticities;
    let mut out = Vec::with_capacity(24);
    for (x, y) in [c.red, c.green, c.blue, c.white] {
        for s in [x, y] {
            let v = (s.into_scaled() / 2).min(u16::MAX as u32) as u16;
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
    out.extend_from_slice(&mdcv.max_luminance.to_be_bytes());
    out.extend_from_slice(&mdcv.min_luminance.to_be_bytes());
    out
}

/// cLLI（PNG 3rd ed 为 8 字节：MaxCLL u32 BE + MaxFALL u32 BE）。
fn clli_bytes(clli: &png::ContentLightLevelInfo) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&clli.max_content_light_level.to_be_bytes());
    out[4..].copy_from_slice(&clli.max_frame_average_light_level.to_be_bytes());
    out
}

/// Adobe RGB（标准 D65 原色）色度坐标。
fn adobe_rgb_chrm() -> png::SourceChromaticities {
    png::SourceChromaticities::new((0.3127, 0.3290), (0.64, 0.33), (0.21, 0.71), (0.15, 0.06))
}

/// 编码 gamma 2.2 在 PNG gAMA 块中的值（图像 gamma = 1/2.2 ≈ 0.45455）。
fn adobe_rgb_gamma() -> png::ScaledFloat {
    png::ScaledFloat::from_scaled(45_455)
}

fn is_wide_gamut_chrm(c: &png::SourceChromaticities) -> bool {
    // sRGB / BT.709 参考色度；超过 0.002 容差视为广色域 cHRM。
    let ref_white = (0.3127f32, 0.3290f32);
    let ref_red = (0.64f32, 0.33f32);
    let ref_green = (0.30f32, 0.60f32);
    let ref_blue = (0.15f32, 0.06f32);
    let close = |a: png::ScaledFloat, target: f32| (a.into_value() - target).abs() <= 0.002;
    let pair_close = |pair: (png::ScaledFloat, png::ScaledFloat), target: (f32, f32)| {
        close(pair.0, target.0) && close(pair.1, target.1)
    };
    !(pair_close(c.white, ref_white)
        && pair_close(c.red, ref_red)
        && pair_close(c.green, ref_green)
        && pair_close(c.blue, ref_blue))
}

#[derive(Clone, Default)]
pub(crate) struct PngColorMeta {
    icc_profile: Option<Vec<u8>>,
    pub(crate) cicp: Option<png::CodingIndependentCodePoints>,
    mdcv: Option<png::MasteringDisplayColorVolume>,
    clli: Option<png::ContentLightLevelInfo>,
    gamma: Option<png::ScaledFloat>,
    chrm: Option<png::SourceChromaticities>,
}

fn png_meta_from_info(info: &png::Info<'_>) -> PngColorMeta {
    PngColorMeta {
        icc_profile: info.icc_profile.as_ref().map(|c| c.to_vec()),
        cicp: info.coding_independent_code_points,
        mdcv: info.mastering_display_color_volume,
        clli: info.content_light_level,
        gamma: info.gama_chunk,
        chrm: info.chrm_chunk,
    }
}

fn png_needs_native(info: &png::Info<'_>) -> bool {
    info.bit_depth == png::BitDepth::Sixteen
        || info
            .icc_profile
            .as_ref()
            .is_some_and(|icc| !icc_is_srgb(icc))
        || info.coding_independent_code_points.is_some()
        || info.mastering_display_color_volume.is_some()
        || info.content_light_level.is_some()
        || info.chrm_chunk.as_ref().is_some_and(is_wide_gamut_chrm)
}

fn open_png_reader(path: &Path) -> Result<png::Reader<BufReader<fs::File>>, String> {
    let file = fs::File::open(path).map_err(|e| format!("打开 PNG 失败: {}", e))?;
    let mut decoder = png::Decoder::new_with_limits(
        BufReader::new(file),
        png::Limits {
            bytes: PNG_LIMIT_BYTES,
        },
    );
    // 仅展开调色板 / tRNS / 低位深灰度，保留 16bit 样本（输出字节序为 big-endian）。
    decoder.set_transformations(png::Transformations::EXPAND);
    decoder
        .read_info()
        .map_err(|e| format!("读取 PNG 头失败: {}", e))
}

fn decode_png_rgba16(path: &Path) -> Result<(Rgba16Image, PngColorMeta), String> {
    let mut reader = open_png_reader(path)?;
    let meta = png_meta_from_info(reader.info());
    check_rgba16_dims(reader.info().width, reader.info().height)?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG 输出缓冲大小溢出".to_string())?;
    let mut raw = Vec::new();
    raw.try_reserve_exact(buf_size)
        .map_err(|_| "分配 PNG 解码缓冲失败".to_string())?;
    raw.resize(buf_size, 0);
    let out = reader
        .next_frame(&mut raw)
        .map_err(|e| format!("解码 PNG 像素失败: {}", e))?;
    let used = out.buffer_size().min(raw.len());
    let data = &raw[..used];
    check_rgba16_dims(out.width, out.height)?;
    let pixel_count = (out.width as usize) * (out.height as usize);
    let cap = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "PNG 像素数溢出".to_string())?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(cap)
        .map_err(|_| "分配 RGBA16 缓冲失败".to_string())?;

    let u16be = |b: &[u8]| u16::from_be_bytes([b[0], b[1]]);
    let u8_to_16 = |v: u8| u16::from(v) * 257;
    match (out.color_type, out.bit_depth) {
        (png::ColorType::Rgba, png::BitDepth::Sixteen) => {
            for c in data.chunks_exact(8) {
                rgba.extend_from_slice(&[
                    u16be(&c[0..2]),
                    u16be(&c[2..4]),
                    u16be(&c[4..6]),
                    u16be(&c[6..8]),
                ]);
            }
        }
        (png::ColorType::Rgb, png::BitDepth::Sixteen) => {
            for c in data.chunks_exact(6) {
                rgba.extend_from_slice(&[
                    u16be(&c[0..2]),
                    u16be(&c[2..4]),
                    u16be(&c[4..6]),
                    u16::MAX,
                ]);
            }
        }
        (png::ColorType::Grayscale, png::BitDepth::Sixteen) => {
            for c in data.chunks_exact(2) {
                let v = u16be(c);
                rgba.extend_from_slice(&[v, v, v, u16::MAX]);
            }
        }
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Sixteen) => {
            for c in data.chunks_exact(4) {
                let v = u16be(&c[0..2]);
                rgba.extend_from_slice(&[v, v, v, u16be(&c[2..4])]);
            }
        }
        (png::ColorType::Rgba, png::BitDepth::Eight) => {
            for c in data.chunks_exact(4) {
                rgba.extend_from_slice(&[
                    u8_to_16(c[0]),
                    u8_to_16(c[1]),
                    u8_to_16(c[2]),
                    u8_to_16(c[3]),
                ]);
            }
        }
        (png::ColorType::Rgb, png::BitDepth::Eight) => {
            for c in data.chunks_exact(3) {
                rgba.extend_from_slice(&[u8_to_16(c[0]), u8_to_16(c[1]), u8_to_16(c[2]), u16::MAX]);
            }
        }
        (png::ColorType::Grayscale, png::BitDepth::Eight) => {
            for &b in data {
                let v = u8_to_16(b);
                rgba.extend_from_slice(&[v, v, v, u16::MAX]);
            }
        }
        (png::ColorType::GrayscaleAlpha, png::BitDepth::Eight) => {
            for c in data.chunks_exact(2) {
                let v = u8_to_16(c[0]);
                rgba.extend_from_slice(&[v, v, v, u8_to_16(c[1])]);
            }
        }
        other => return Err(format!("不支持的 PNG 输出颜色格式: {:?}", other)),
    }

    let img = Rgba16Image::from_raw(out.width, out.height, rgba)
        .ok_or_else(|| "PNG 像素缓冲长度不匹配".to_string())?;
    Ok((img, meta))
}

/// 合并两段连续数据的 Adler-32 校验和（用于多核并行打包无压缩 zlib 块）。
fn adler32_combine(adler1: u32, adler2: u32, len2: usize) -> u32 {
    const MOD: u64 = 65521;
    let rem = (len2 as u64) % MOD;
    let s1_a = u64::from(adler1 & 0xFFFF);
    let s2_a = u64::from(adler1 >> 16);
    let s1_b = u64::from(adler2 & 0xFFFF);
    let s2_b = u64::from(adler2 >> 16);
    let s1 = (s1_a + s1_b + MOD - 1) % MOD;
    let s2 = (s2_a + s2_b + rem * ((s1_a + MOD - 1) % MOD)) % MOD;
    ((s2 as u32) << 16) | (s1 as u32)
}

/// 并行直写无压缩 16bit PNG（单 IDAT + 存储型 deflate 块 + 并行 CRC32/Adler32）。
/// 相比 png::StreamWriter 单线程逐行拷贝，4K 16bit 图编码耗时可从 ~100ms 压到 ~5ms。
fn encode_png16_raw_to_vec(
    width: u32,
    height: u32,
    channels: usize,
    color_type: png::ColorType,
    samples: &[u16],
    meta: &PngColorMeta,
) -> Result<Vec<u8>, String> {
    check_rgba16_dims(width, height)?;
    let row_samples = (width as usize)
        .checked_mul(channels)
        .ok_or_else(|| "图像行宽溢出".to_string())?;
    let row_bytes = row_samples
        .checked_mul(2)
        .ok_or_else(|| "图像行字节数溢出".to_string())?;
    let expected_samples = row_samples
        .checked_mul(height as usize)
        .ok_or_else(|| "图像像素样本数溢出".to_string())?;
    if samples.len() != expected_samples {
        return Err("PNG16 像素缓冲长度与尺寸不符".to_string());
    }
    let scanline_len = row_bytes
        .checked_add(1)
        .ok_or_else(|| "图像扫描行长度溢出".to_string())?;

    let mut info = png::Info::with_size(width, height);
    info.color_type = color_type;
    info.bit_depth = png::BitDepth::Sixteen;
    info.interlaced = false;
    // 不写 sRGB 块，避免覆盖/冲突 iCCP 与 cICP。
    info.srgb = None;
    info.icc_profile = meta.icc_profile.clone().map(Cow::Owned);
    info.source_gamma = meta.gamma;
    info.source_chromaticities = meta.chrm;

    const MAX_STORED_BLOCK: usize = 65_535;
    const PNG_IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];

    // 常规宽度（<= 65535 B/行）走多核并行存储块；极宽图（结果为 0）回退标准 StreamWriter。
    let rows_per_block = MAX_STORED_BLOCK / scanline_len;
    let total_rows = height as usize;
    if let Some(full_blocks) = total_rows.checked_div(rows_per_block) {
        let tail_rows = total_rows % rows_per_block;
        let block_count = full_blocks + usize::from(tail_rows > 0);
        let raw_stream_len = scanline_len
            .checked_mul(total_rows)
            .ok_or_else(|| "PNG16 像素流长度溢出".to_string())?;
        let zlib_len = 2usize
            .checked_add(block_count.saturating_mul(5))
            .and_then(|n| n.checked_add(raw_stream_len))
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| "PNG16 IDAT 长度溢出".to_string())?;

        if zlib_len <= i32::MAX as usize {
            let mut out = Vec::new();
            let est_cap = zlib_len
                .checked_add(65_536)
                .ok_or_else(|| "PNG16 输出缓冲溢出".to_string())?;
            out.try_reserve_exact(est_cap)
                .map_err(|_| format!("分配 PNG 输出缓冲失败（{} 字节）", est_cap))?;
            {
                let mut encoder = png::Encoder::with_info(&mut out, info)
                    .map_err(|e| format!("创建 PNG 编码器失败: {}", e))?;
                encoder.set_compression(png::Compression::NoCompression);
                let mut writer = encoder
                    .write_header()
                    .map_err(|e| format!("写 PNG 头失败: {}", e))?;
                if let Some(cicp) = &meta.cicp {
                    writer
                        .write_chunk(png::chunk::cICP, &cicp_bytes(cicp))
                        .map_err(|e| format!("写 PNG cICP 失败: {}", e))?;
                }
                if let Some(mdcv) = &meta.mdcv {
                    writer
                        .write_chunk(png::chunk::mDCV, &mdcv_bytes(mdcv))
                        .map_err(|e| format!("写 PNG mDCV 失败: {}", e))?;
                }
                if let Some(clli) = &meta.clli {
                    writer
                        .write_chunk(png::chunk::cLLI, &clli_bytes(clli))
                        .map_err(|e| format!("写 PNG cLLI 失败: {}", e))?;
                }
            }
            // Writer::drop 会在末尾自动补写 IEND，先剥离再写入 IDAT + IEND。
            if out.ends_with(&PNG_IEND) {
                out.truncate(out.len() - PNG_IEND.len());
            }

            // IDAT 块头：[len u32 BE]["IDAT"][zlib header 0x78 0x01] + stored blocks + [adler32] + [crc32]
            out.extend_from_slice(&(zlib_len as u32).to_be_bytes());
            out.extend_from_slice(b"IDAT");
            out.extend_from_slice(&[0x78, 0x01]);
            let blocks_start = out.len();
            let blocks_bytes = block_count * 5 + raw_stream_len;
            out.resize(blocks_start + blocks_bytes, 0);

            let block_stride = 5 + rows_per_block * scanline_len;
            let block_samples = rows_per_block * row_samples;
            let block_stats: Vec<(crc32fast::Hasher, u32, usize)> = out
                [blocks_start..blocks_start + blocks_bytes]
                .par_chunks_mut(block_stride)
                .enumerate()
                .map(|(block_idx, dst_block)| {
                    let is_last = block_idx + 1 == block_count;
                    let rows_in_block = if is_last && tail_rows > 0 {
                        tail_rows
                    } else {
                        rows_per_block
                    };
                    let payload_len = rows_in_block * scanline_len;
                    let len16 = payload_len as u16;
                    let nlen16 = !len16;
                    dst_block[0] = u8::from(is_last);
                    dst_block[1..3].copy_from_slice(&len16.to_le_bytes());
                    dst_block[3..5].copy_from_slice(&nlen16.to_le_bytes());

                    let src_start = block_idx * block_samples;
                    let src_end = src_start + rows_in_block * row_samples;
                    let src_slice = &samples[src_start..src_end];
                    let payload = &mut dst_block[5..5 + payload_len];
                    for (src_row, dst_row) in src_slice
                        .chunks_exact(row_samples)
                        .zip(payload.chunks_exact_mut(scanline_len))
                    {
                        dst_row[0] = 0; // Filter::NoFilter
                        for (&v, dst_px) in src_row.iter().zip(dst_row[1..].chunks_exact_mut(2)) {
                            let be = v.to_be_bytes();
                            dst_px[0] = be[0];
                            dst_px[1] = be[1];
                        }
                    }

                    let mut crc = crc32fast::Hasher::new();
                    crc.update(&dst_block[..5 + payload_len]);
                    let payload_ref = &dst_block[5..5 + payload_len];
                    let adler = simd_adler32::adler32(&payload_ref);
                    (crc, adler, payload_len)
                })
                .collect();

            let mut total_crc = crc32fast::Hasher::new();
            total_crc.update(b"IDAT");
            total_crc.update(&[0x78, 0x01]);
            let mut total_adler = 1u32;
            for (crc, adler, payload_len) in &block_stats {
                total_crc.combine(crc);
                total_adler = adler32_combine(total_adler, *adler, *payload_len);
            }
            let adler_be = total_adler.to_be_bytes();
            out.extend_from_slice(&adler_be);
            total_crc.update(&adler_be);
            out.extend_from_slice(&total_crc.finalize().to_be_bytes());
            out.extend_from_slice(&PNG_IEND);
            return Ok(out);
        }
    }

    // 极宽图像回退路径：沿用 png crate 1 MiB StreamWriter。
    let mut out = Vec::new();
    if let Some(est_cap) = scanline_len
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_add(65_536))
    {
        out.try_reserve_exact(est_cap)
            .map_err(|_| format!("分配 PNG 输出缓冲失败（{} 字节）", est_cap))?;
    }
    {
        let mut encoder = png::Encoder::with_info(&mut out, info)
            .map_err(|e| format!("创建 PNG 编码器失败: {}", e))?;
        encoder.set_compression(png::Compression::NoCompression);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("写 PNG 头失败: {}", e))?;
        if let Some(cicp) = &meta.cicp {
            writer
                .write_chunk(png::chunk::cICP, &cicp_bytes(cicp))
                .map_err(|e| format!("写 PNG cICP 失败: {}", e))?;
        }
        if let Some(mdcv) = &meta.mdcv {
            writer
                .write_chunk(png::chunk::mDCV, &mdcv_bytes(mdcv))
                .map_err(|e| format!("写 PNG mDCV 失败: {}", e))?;
        }
        if let Some(clli) = &meta.clli {
            writer
                .write_chunk(png::chunk::cLLI, &clli_bytes(clli))
                .map_err(|e| format!("写 PNG cLLI 失败: {}", e))?;
        }
        let mut row_be = Vec::new();
        row_be
            .try_reserve_exact(row_bytes)
            .map_err(|_| "分配 PNG 行缓冲失败".to_string())?;
        row_be.resize(row_bytes, 0);
        let mut stream = writer
            .stream_writer_with_size(1024 * 1024)
            .map_err(|e| format!("创建 PNG 像素流失败: {}", e))?;
        for row in samples.chunks_exact(row_samples) {
            for (&v, dst) in row.iter().zip(row_be.chunks_exact_mut(2)) {
                dst.copy_from_slice(&v.to_be_bytes());
            }
            stream
                .write_all(&row_be)
                .map_err(|e| format!("写 PNG 像素失败: {}", e))?;
        }
        stream
            .finish()
            .map_err(|e| format!("结束 PNG 像素流失败: {}", e))?;
        writer
            .finish()
            .map_err(|e| format!("收尾 PNG 失败: {}", e))?;
    }
    Ok(out)
}

/// 将 RGBA16 编码为 16bit PNG（保留 ICC/gAMA/cHRM；cICP/mDCV/cLLI 在 header 后、IDAT 前写）。
pub(crate) fn encode_png16_to_vec(img: &Rgba16Image, meta: &PngColorMeta) -> Result<Vec<u8>, String> {
    encode_png16_raw_to_vec(
        img.width(),
        img.height(),
        4,
        png::ColorType::Rgba,
        img.as_raw(),
        meta,
    )
}

/// 将不透明 RGB16 编码为 16bit RGB PNG（比 RGBA16 少 25% 字节量）。
pub(crate) fn encode_rgb16_png_to_vec(
    img: &Rgb16Image,
    meta: &PngColorMeta,
) -> Result<Vec<u8>, String> {
    encode_png16_raw_to_vec(
        img.width(),
        img.height(),
        3,
        png::ColorType::Rgb,
        img.as_raw(),
        meta,
    )
}

/// AVIF 的 NCLX → PNG cICP。mp4parse 字段私有，用同 #[repr(C)] 布局只读结构镜像。
fn avif_nclx_cicp(path: &Path) -> Option<png::CodingIndependentCodePoints> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NclxMirror {
        colour_primaries: u8,
        transfer_characteristics: u8,
        matrix_coefficients: u8,
        full_range_flag: bool,
    }

    let mut file = fs::File::open(path).ok()?;
    let ctx = mp4parse::read_avif(&mut file, mp4parse::ParseStrictness::Normal).ok()?;
    let ptr = ctx.nclx_colour_information_ptr()?.ok()?;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: mp4parse 的 nclx_colour_information_ptr 返回指向 ctx 内部 item_properties 中
    // NclxColourInformation 的裸指针（仅是非 null 的 Some(Ok(ptr)) 分支）；ctx 在本函数内保持存活且
    // 未被移动或可变借用。NclxMirror 与 NclxColourInformation 同为 #[repr(C)] 且字段类型/顺序一致
    // （u8, u8, u8, bool），NclxMirror 为 Copy POD、无 Drop，ptr::read 按值读取不破坏原对象。
    let nclx: NclxMirror = unsafe { std::ptr::read(ptr.cast::<NclxMirror>()) };
    let _ = (nclx.matrix_coefficients, nclx.full_range_flag);
    // PNG 为 RGB 全范围样本：matrix_coefficients=0、full_range=true。
    Some(make_cicp(
        nclx.colour_primaries,
        nclx.transfer_characteristics,
    ))
}

/// 读取 AVIF 主图像关联的 mDCV/cLLI，并转换为 PNG 对应结构（cLLI 在 AVIF 为 u16×2、PNG 为 u32×2）。
/// mp4parse 0.17 不暴露这两个属性，只递归遍历 meta/iprp/ipco，遇到畸形盒即停止而不影响像素解码。
// shortcut: 多 item 时取首个 mDCV/cLLI，未解析 ipma 主图关联；出现辅助图带独立亮度元数据的样本再按 property index 过滤。
fn avif_hdr_metadata(
    path: &Path,
) -> (
    Option<png::MasteringDisplayColorVolume>,
    Option<png::ContentLightLevelInfo>,
) {
    let Ok(file) = fs::File::open(path) else {
        return (None, None);
    };
    let Ok(meta) = file.metadata() else {
        return (None, None);
    };
    let mut reader = BufReader::new(file);
    let mut result = (None, None);
    walk_avif_metadata_boxes_reader(&mut reader, 0, meta.len(), 0, &mut result);
    result
}

fn walk_avif_metadata_boxes_reader<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    end: u64,
    depth: u8,
    result: &mut (
        Option<png::MasteringDisplayColorVolume>,
        Option<png::ContentLightLevelInfo>,
    ),
) {
    if depth > 4 || (result.0.is_some() && result.1.is_some()) {
        return;
    }
    let mut pos = start;
    while result.0.is_none() || result.1.is_none() {
        let Some(min_end) = pos.checked_add(8) else {
            return;
        };
        if min_end > end {
            return;
        }
        if reader.seek(SeekFrom::Start(pos)).is_err() {
            return;
        }
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).is_err() {
            return;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (header, size) = if size32 == 1 {
            if pos.checked_add(16).is_none_or(|h_end| h_end > end) {
                return;
            }
            let mut ext = [0u8; 8];
            if reader.read_exact(&mut ext).is_err() {
                return;
            }
            (16u64, u64::from_be_bytes(ext))
        } else if size32 == 0 {
            (8u64, end - pos)
        } else {
            (8u64, size32)
        };
        if size < header {
            return;
        }
        let Some(box_end) = pos.checked_add(size) else {
            return;
        };
        if box_end > end {
            return;
        }
        let payload_start = pos + header;
        let payload_len = box_end - payload_start;
        match &kind {
            b"meta" if payload_len >= 4 => {
                walk_avif_metadata_boxes_reader(
                    reader,
                    payload_start + 4,
                    box_end,
                    depth + 1,
                    result,
                );
            }
            b"iprp" | b"ipco" => {
                walk_avif_metadata_boxes_reader(reader, payload_start, box_end, depth + 1, result);
            }
            b"mdcv" if result.0.is_none() && payload_len == 24 => {
                let mut buf = [0u8; 24];
                if reader.read_exact(&mut buf).is_err() {
                    return;
                }
                result.0 = parse_mdcv(&buf);
            }
            b"clli" if result.1.is_none() && payload_len == 4 => {
                let mut buf = [0u8; 4];
                if reader.read_exact(&mut buf).is_err() {
                    return;
                }
                result.1 = parse_clli(&buf);
            }
            // 跳过其余盒（包括大 mdat）：下轮直接 seek 到 box_end，不读取载荷。
            _ => {}
        }
        pos = box_end;
    }
}

#[cfg(test)]
fn walk_avif_metadata_boxes(
    bytes: &[u8],
    depth: u8,
    result: &mut (
        Option<png::MasteringDisplayColorVolume>,
        Option<png::ContentLightLevelInfo>,
    ),
) {
    let mut cursor = std::io::Cursor::new(bytes);
    walk_avif_metadata_boxes_reader(&mut cursor, 0, bytes.len() as u64, depth, result);
}

fn parse_mdcv(data: &[u8]) -> Option<png::MasteringDisplayColorVolume> {
    if data.len() != 24 {
        return None;
    }
    let u16_at = |i: usize| u16::from_be_bytes(data[i..i + 2].try_into().unwrap());
    let u32_at = |i: usize| u32::from_be_bytes(data[i..i + 4].try_into().unwrap());
    let scaled = |i: usize| png::ScaledFloat::from_scaled(u32::from(u16_at(i)) * 2);
    Some(png::MasteringDisplayColorVolume {
        chromaticities: png::SourceChromaticities {
            red: (scaled(0), scaled(2)),
            green: (scaled(4), scaled(6)),
            blue: (scaled(8), scaled(10)),
            white: (scaled(12), scaled(14)),
        },
        max_luminance: u32_at(16),
        min_luminance: u32_at(20),
    })
}

fn parse_clli(data: &[u8]) -> Option<png::ContentLightLevelInfo> {
    if data.len() != 4 {
        return None;
    }
    // AVIF/HEIF clli 单位为 cd/m²（nit），PNG cLLI 单位为 0.0001 cd/m²，需乘 10_000。
    Some(png::ContentLightLevelInfo {
        max_content_light_level: u32::from(u16::from_be_bytes(data[..2].try_into().unwrap()))
            * 10_000,
        max_frame_average_light_level: u32::from(u16::from_be_bytes(data[2..].try_into().unwrap()))
            * 10_000,
    })
}

fn decode_avif(path: &Path) -> Result<(Rgba16Image, PngColorMeta), String> {
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("打开 AVIF 失败: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("识别 AVIF 失败: {}", e))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("创建 AVIF 解码器失败: {}", e))?;
    let icc_profile = decoder
        .icc_profile()
        .map_err(|e| format!("读取 AVIF ICC 失败: {}", e))?;
    let dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("解码 AVIF 失败（可能为不支持的 grid 或动画）: {}", e))?;
    let oriented = apply_orientation(dyn_img, crate::read_orientation(&path.to_string_lossy()));
    let cicp = avif_nclx_cicp(path);
    let (mdcv, clli) = avif_hdr_metadata(path);
    Ok((
        oriented.into_rgba16(),
        PngColorMeta {
            icc_profile,
            cicp,
            mdcv,
            clli,
            ..PngColorMeta::default()
        },
    ))
}

fn decode_dng_rec2020(path: &Path) -> Result<(Rgba16Image, PngColorMeta), String> {
    let source = RawSource::new(path).map_err(|e| format!("打开 DNG 失败: {}", e))?;
    let (img, orientation) = dng::develop_raw_rec2020(&source)?;
    let oriented = apply_orientation(img, orientation);
    // BT.2020 原色（primaries=9）+ sRGB 传递函数（transfer=13），RawDevelop 完成的是 sRGB gamma。
    let meta = PngColorMeta {
        cicp: Some(make_cicp(9, 13)),
        ..PngColorMeta::default()
    };
    Ok((oriented.into_rgba16(), meta))
}

fn decode_standard_rgba16(path: &Path) -> Result<Rgba16Image, String> {
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("打开图片失败: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败: {}", e))?;
    let img = reader
        .decode()
        .map_err(|e| format!("解码图片失败: {}", e))?;
    Ok(apply_orientation(img, crate::read_orientation(&path.to_string_lossy())).into_rgba16())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// 只扫描 JPEG 头中的 APP1/APP2，避免普通 JPEG 每次缩放都为 Ultra HDR 探测整文件读入。
/// 到达 SOS 即停止：标准 MPF/XMP/ISO 元数据都位于首帧扫描数据之前。
fn jpeg_might_be_ultrahdr(path: &Path) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut soi = [0u8; 2];
    if reader.read_exact(&mut soi).is_err() || soi != [0xFF, 0xD8] {
        return false;
    }
    loop {
        let mut saw_prefix = false;
        let marker = loop {
            let mut byte = [0u8; 1];
            if reader.read_exact(&mut byte).is_err() {
                return false;
            }
            match byte[0] {
                0xFF => saw_prefix = true,
                0x00 if saw_prefix => {}
                0x00 => return false,
                code if saw_prefix => break code,
                _ => return false,
            }
        };
        match marker {
            0x00 | 0xFF | 0x01 | 0xD8 | 0xD0..=0xD7 => continue,
            0xD9 | 0xDA => return false,
            _ => {}
        }
        let mut len_bytes = [0u8; 2];
        if reader.read_exact(&mut len_bytes).is_err() {
            return false;
        }
        let payload_len = match u16::from_be_bytes(len_bytes).checked_sub(2) {
            Some(len) => len as usize,
            None => return false,
        };
        if matches!(marker, 0xE1 | 0xE2) {
            let mut payload = vec![0u8; payload_len];
            if reader.read_exact(&mut payload).is_err() {
                return false;
            }
            if contains_bytes(&payload, b"hdrgm:")
                || contains_bytes(&payload, b"MPF\0")
                || contains_bytes(&payload, b"21496")
            {
                return true;
            }
        } else if reader.seek(SeekFrom::Current(payload_len as i64)).is_err() {
            return false;
        }
    }
}

fn exif_adobe_rgb(path: &Path) -> bool {
    fs::File::open(path)
        .ok()
        .and_then(|f| {
            exif::Reader::new()
                .read_from_container(&mut BufReader::new(f))
                .ok()
        })
        .and_then(|e| {
            e.get_field(exif::Tag::ColorSpace, exif::In::PRIMARY)
                .and_then(|f| f.value.get_uint(0))
        })
        == Some(2)
}

fn jpeg_icc(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = fs::File::open(path).map_err(|e| format!("打开 JPEG 失败: {}", e))?;
    let mut dec = image::codecs::jpeg::JpegDecoder::new(BufReader::new(file))
        .map_err(|e| format!("读取 JPEG 头失败: {}", e))?;
    dec.icc_profile()
        .map_err(|e| format!("读取 JPEG ICC 失败: {}", e))
}

fn webp_icc(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = fs::File::open(path).map_err(|e| format!("打开 WebP 失败: {}", e))?;
    let mut dec = image::codecs::webp::WebPDecoder::new(BufReader::new(file))
        .map_err(|e| format!("读取 WebP 头失败: {}", e))?;
    dec.icc_profile()
        .map_err(|e| format!("读取 WebP ICC 失败: {}", e))
}

fn header_dimensions(path: &Path) -> Result<(u32, u32), String> {
    image::ImageReader::open(path)
        .map_err(|e| format!("打开图片失败: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("识别格式失败: {}", e))?
        .into_dimensions()
        .map_err(|e| format!("读取图片尺寸失败: {}", e))
}

/// Ultra HDR 提取结果（owned，脱离容器字节借用以便在闭包/线程间持有）。
struct UhdrParts {
    primary: Vec<u8>,
    gainmap: Vec<u8>,
    metadata: ultrahdr_rs::GainMapMetadata,
    gamut: ultrahdr_rs::ColorGamut,
}

fn icc_primaries_d65(profile: &moxcms::ColorProfile) -> [(f64, f64); 3] {
    let source_white = moxcms::Xyz::new(
        profile.white_point.x as f32,
        profile.white_point.y as f32,
        profile.white_point.z as f32,
    );
    let adapt = moxcms::adaption_matrix_d(source_white, moxcms::Chromaticity::D65.to_xyz());
    [
        profile.red_colorant,
        profile.green_colorant,
        profile.blue_colorant,
    ]
    .map(|colorant| {
        let v = adapt
            .mul_vector(moxcms::Vector3d {
                v: [colorant.x, colorant.y, colorant.z],
            })
            .v;
        let sum = v[0] + v[1] + v[2];
        if sum.abs() < 1e-9 {
            (0.0, 0.0)
        } else {
            (v[0] / sum, v[1] / sum)
        }
    })
}

fn gamut_score(primaries: &[(f64, f64); 3], reference: [(f64, f64); 3]) -> f64 {
    primaries
        .iter()
        .zip(reference)
        .fold(0.0, |acc, (actual, expected)| {
            acc + (actual.0 - expected.0).powi(2) + (actual.1 - expected.1).powi(2)
        })
}

/// 标准 sRGB ICC 不需要原生重路径；解析失败、非 sRGB 原色或不同传递曲线都保守地保留原生处理。
fn icc_is_srgb(bytes: &[u8]) -> bool {
    let Ok(profile) = moxcms::ColorProfile::new_from_slice(bytes) else {
        return false;
    };
    let primaries = icc_primaries_d65(&profile);
    if gamut_score(&primaries, [(0.64, 0.33), (0.30, 0.60), (0.15, 0.06)]) > 0.001 {
        return false;
    }
    for curve in [&profile.red_trc, &profile.green_trc, &profile.blue_trc] {
        let Some(curve) = curve else {
            return false;
        };
        let Ok(evaluator) = curve.make_linear_evaluator() else {
            return false;
        };
        for x in [0.0f32, 0.01, 0.1, 0.5, 1.0] {
            let expected = moxcms::TransferCharacteristics::Srgb.linearize(x as f64) as f32;
            if (evaluator.evaluate_value(x) - expected).abs() > 0.002 {
                return false;
            }
        }
    }
    true
}

fn gamut_from_icc_profile(bytes: &[u8]) -> Result<ultrahdr_rs::ColorGamut, String> {
    let profile = moxcms::ColorProfile::new_from_slice(bytes)
        .map_err(|e| format!("Ultra HDR ICC 解析失败: {}", e))?;
    let primaries = icc_primaries_d65(&profile);
    let candidates = [
        (
            ultrahdr_rs::ColorGamut::Bt709,
            [(0.64, 0.33), (0.30, 0.60), (0.15, 0.06)],
        ),
        (
            ultrahdr_rs::ColorGamut::DisplayP3,
            [(0.68, 0.32), (0.265, 0.69), (0.15, 0.06)],
        ),
        (
            ultrahdr_rs::ColorGamut::Bt2020,
            [(0.708, 0.292), (0.170, 0.797), (0.131, 0.046)],
        ),
    ];
    let mut best = (f64::INFINITY, ultrahdr_rs::ColorGamut::Bt709);
    for (gamut, reference) in candidates {
        let score = gamut_score(&primaries, reference);
        if score < best.0 {
            best = (score, gamut);
        }
    }
    if best.0 > 0.001 {
        return Err(
            "Ultra HDR 主图 ICC 色域不是受支持的 BT.709 / Display-P3 / BT.2020".to_string(),
        );
    }
    Ok(best.1)
}

fn gamut_from_primary_jpeg(primary: &[u8]) -> Result<ultrahdr_rs::ColorGamut, String> {
    let mut decoder = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(primary))
        .map_err(|e| format!("读取 Ultra HDR 主图头失败: {}", e))?;
    let Some(icc) = decoder
        .icc_profile()
        .map_err(|e| format!("读取 Ultra HDR 主图 ICC 失败: {}", e))?
    else {
        return Ok(ultrahdr_rs::ColorGamut::Bt709);
    };
    gamut_from_icc_profile(&icc)
}

fn extract_uhdr_parts(bytes: &[u8]) -> Result<Option<UhdrParts>, String> {
    let Ok(dec) = ultrahdr_rs::Decoder::new(bytes) else {
        return Ok(None);
    };
    if !dec.is_ultrahdr() {
        return Ok(None);
    }
    let (Some(primary), Some(gainmap), Some(metadata)) =
        (dec.primary_jpeg(), dec.gainmap_jpeg(), dec.metadata())
    else {
        return Ok(None);
    };
    let gamut = gamut_from_primary_jpeg(primary)?;
    Ok(Some(UhdrParts {
        primary: primary.to_vec(),
        gainmap: gainmap.to_vec(),
        metadata: metadata.clone(),
        gamut,
    }))
}

fn encode_jpeg_q95(dyn_img: DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut bw = BufWriter::new(&mut out);
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bw, 95);
        dyn_img
            .write_with_encoder(encoder)
            .map_err(|e| format!("JPEG 编码失败: {}", e))?;
        bw.flush().map_err(|e| format!("JPEG 写入失败: {}", e))?;
    }
    Ok(out)
}

fn build_ultrahdr(
    parts: &UhdrParts,
    path: &Path,
    tw: u32,
    th: u32,
    algo: Algo,
) -> Result<Vec<u8>, String> {
    let orientation = crate::read_orientation(&path.to_string_lossy());
    let base_dyn = image::load_from_memory_with_format(&parts.primary, ImageFormat::Jpeg)
        .map_err(|e| format!("解码 Ultra HDR 主图失败: {}", e))?;
    let gm_dyn = image::load_from_memory_with_format(&parts.gainmap, ImageFormat::Jpeg)
        .map_err(|e| format!("解码 Ultra HDR gain map 失败: {}", e))?;
    let gm_gray = matches!(
        gm_dyn,
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_)
    );

    // 主图与 gain map 都先套原图 EXIF 方向，再按同一显示比例做 RGBA16 缩放。
    let base_oriented = apply_orientation(base_dyn, orientation).into_rgba16();
    let gm_oriented = apply_orientation(gm_dyn, orientation).into_rgba16();
    let (pw, ph) = (base_oriented.width(), base_oriented.height());
    if pw == 0 || ph == 0 {
        return Err("Ultra HDR 主图尺寸为零".to_string());
    }
    let base_resized = resize_rgba16(&base_oriented, tw, th, algo)?;

    let scale_x = tw as f64 / pw as f64;
    let scale_y = th as f64 / ph as f64;
    let gtw =
        ((gm_oriented.width() as f64 * scale_x).round() as u64).clamp(1, tw.max(1) as u64) as u32;
    let gth =
        ((gm_oriented.height() as f64 * scale_y).round() as u64).clamp(1, th.max(1) as u64) as u32;
    let gm_resized = resize_rgba16(&gm_oriented, gtw, gth, algo)?;

    let base_jpeg = encode_jpeg_q95(DynamicImage::ImageRgb8(
        DynamicImage::ImageRgba16(base_resized).into_rgb8(),
    ))?;
    let gm_jpeg = if gm_gray {
        encode_jpeg_q95(DynamicImage::ImageLuma8(
            DynamicImage::ImageRgba16(gm_resized).into_luma8(),
        ))?
    } else {
        encode_jpeg_q95(DynamicImage::ImageRgb8(
            DynamicImage::ImageRgba16(gm_resized).into_rgb8(),
        ))?
    };
    ultrahdr_rs::encode_ultrahdr(&base_jpeg, &gm_jpeg, &parts.metadata, parts.gamut)
        .map_err(|e| format!("Ultra HDR 封装失败: {}", e))
}

enum SourceKind {
    Png,
    Jpeg {
        icc: Option<Vec<u8>>,
        adobe_rgb: bool,
    },
    WebP {
        icc: Option<Vec<u8>>,
        adobe_rgb: bool,
    },
    Avif,
    Dng,
    Jxr,
    UltraHdr(UhdrParts),
}

struct Plan {
    kind: SourceKind,
    tw: u32,
    th: u32,
    algo: Algo,
    ext: &'static str,
}

/// 轻量探测（读文件头/元数据，不做整图解码），判断是否走原生 HQ 并检查目标尺寸。
fn classify(
    path: &Path,
    path_str: &str,
    tw: u32,
    th: u32,
    algo: Algo,
) -> Result<Option<Plan>, String> {
    if dng::is_dng(path) {
        // DNG 方向需显影时才准确，同尺寸判断放到解码后、编码前。
        return Ok(Some(Plan {
            kind: SourceKind::Dng,
            tw,
            th,
            algo,
            ext: "png",
        }));
    }

    if crate::jxr::is_jxr(path) {
        let Some((sw, sh)) = crate::jxr::probe_hdr_dims_for_hq(path_str)? else {
            return Ok(None);
        };
        if (tw, th) == (sw, sh) {
            return Ok(None);
        }
        return Ok(Some(Plan {
            kind: SourceKind::Jxr,
            tw,
            th,
            algo,
            ext: "png",
        }));
    }

    if crate::looks_like_avif(path_str) {
        if crate::is_animated_avif(path_str) {
            return Err("暂不支持动画 AVIF（avis），请先转换为静态图片".to_string());
        }
        let (w, h) = header_dimensions(path)?;
        let (sw, sh) = oriented_dims(w, h, crate::read_orientation(path_str));
        if (tw, th) == (sw, sh) {
            return Ok(None);
        }
        return Ok(Some(Plan {
            kind: SourceKind::Avif,
            tw,
            th,
            algo,
            ext: "png",
        }));
    }

    let guessed = image::ImageReader::open(path)
        .map_err(|e| format!("打开文件失败: {}", e))?
        .with_guessed_format()
        .map_err(|e| format!("识别图片格式失败: {}", e))?
        .format();

    match guessed {
        Some(ImageFormat::Png) => {
            let reader = open_png_reader(path)?;
            if !png_needs_native(reader.info()) {
                return Ok(None);
            }
            let (w, h) = (reader.info().width, reader.info().height);
            let (sw, sh) = oriented_dims(w, h, crate::read_orientation(path_str));
            if (tw, th) == (sw, sh) {
                return Ok(None);
            }
            Ok(Some(Plan {
                kind: SourceKind::Png,
                tw,
                th,
                algo,
                ext: "png",
            }))
        }
        Some(ImageFormat::Jpeg) => {
            // Ultra HDR 优先于普通 JPEG ICC/EXIF 分支；普通 JPEG 只读 APP 段，不整文件扫描。
            if jpeg_might_be_ultrahdr(path) {
                let meta = fs::metadata(path).map_err(|e| format!("读取文件信息失败: {}", e))?;
                if meta.len() > 512 * 1024 * 1024 {
                    return Err("Ultra HDR 文件超过 512 MiB，无法安全生成缓存".to_string());
                }
                let bytes = fs::read(path).map_err(|e| format!("读取 JPEG 失败: {}", e))?;
                if let Some(parts) = extract_uhdr_parts(&bytes)? {
                    let (w, h) = header_dimensions(path)?;
                    let (sw, sh) = oriented_dims(w, h, crate::read_orientation(path_str));
                    if (tw, th) == (sw, sh) {
                        return Ok(None);
                    }
                    return Ok(Some(Plan {
                        kind: SourceKind::UltraHdr(parts),
                        tw,
                        th,
                        algo,
                        ext: "jpg",
                    }));
                }
            }

            let icc = jpeg_icc(path)?.filter(|icc| !icc_is_srgb(icc));
            let adobe_rgb = if icc.is_none() {
                exif_adobe_rgb(path)
            } else {
                false
            };
            if icc.is_none() && !adobe_rgb {
                return Ok(None);
            }
            let (w, h) = header_dimensions(path)?;
            let (sw, sh) = oriented_dims(w, h, crate::read_orientation(path_str));
            if (tw, th) == (sw, sh) {
                return Ok(None);
            }
            Ok(Some(Plan {
                kind: SourceKind::Jpeg { icc, adobe_rgb },
                tw,
                th,
                algo,
                ext: "png",
            }))
        }
        Some(ImageFormat::WebP) => {
            let icc = webp_icc(path)?.filter(|icc| !icc_is_srgb(icc));
            let adobe_rgb = if icc.is_none() {
                exif_adobe_rgb(path)
            } else {
                false
            };
            if icc.is_none() && !adobe_rgb {
                return Ok(None);
            }
            let (w, h) = header_dimensions(path)?;
            let (sw, sh) = oriented_dims(w, h, crate::read_orientation(path_str));
            if (tw, th) == (sw, sh) {
                return Ok(None);
            }
            Ok(Some(Plan {
                kind: SourceKind::WebP { icc, adobe_rgb },
                tw,
                th,
                algo,
                ext: "png",
            }))
        }
        _ => Ok(None),
    }
}

/// 生成缓存产物字节（或写临时文件由调用方原子改名）。返回 Ok(None) 表示显影后才发现同尺寸。
fn build_artifact(path: &Path, plan: &Plan) -> Result<Option<(Vec<u8>, u32, u32)>, String> {
    match &plan.kind {
        SourceKind::Png => {
            let (decoded, meta) = decode_png_rgba16(path)?;
            let img = apply_orientation(
                DynamicImage::ImageRgba16(decoded),
                crate::read_orientation(&path.to_string_lossy()),
            )
            .into_rgba16();
            let resized = resize_rgba16(&img, plan.tw, plan.th, plan.algo)?;
            Ok(Some((
                encode_png16_to_vec(&resized, &meta)?,
                plan.tw,
                plan.th,
            )))
        }
        SourceKind::Jpeg { icc, adobe_rgb } | SourceKind::WebP { icc, adobe_rgb } => {
            let img = decode_standard_rgba16(path)?;
            let resized = resize_rgba16(&img, plan.tw, plan.th, plan.algo)?;
            let meta = PngColorMeta {
                icc_profile: icc.clone(),
                gamma: if *adobe_rgb && icc.is_none() {
                    Some(adobe_rgb_gamma())
                } else {
                    None
                },
                chrm: if *adobe_rgb && icc.is_none() {
                    Some(adobe_rgb_chrm())
                } else {
                    None
                },
                ..PngColorMeta::default()
            };
            Ok(Some((
                encode_png16_to_vec(&resized, &meta)?,
                plan.tw,
                plan.th,
            )))
        }
        SourceKind::Avif => {
            let (img, meta) = decode_avif(path)?;
            if img.width() == plan.tw && img.height() == plan.th {
                return Ok(None);
            }
            let resized = resize_rgba16(&img, plan.tw, plan.th, plan.algo)?;
            Ok(Some((
                encode_png16_to_vec(&resized, &meta)?,
                plan.tw,
                plan.th,
            )))
        }
        SourceKind::Dng => {
            let (img, meta) = decode_dng_rec2020(path)?;
            if img.width() == plan.tw && img.height() == plan.th {
                return Ok(None);
            }
            let resized = resize_rgba16(&img, plan.tw, plan.th, plan.algo)?;
            Ok(Some((
                encode_png16_to_vec(&resized, &meta)?,
                plan.tw,
                plan.th,
            )))
        }
        SourceKind::Jxr => {
            let Some(img) = crate::jxr::decode_hdr_pq16_for_hq(path)? else {
                return Ok(None);
            };
            if img.width() == plan.tw && img.height() == plan.th {
                return Ok(None);
            }
            let meta = PngColorMeta {
                cicp: Some(make_cicp(1, 16)),
                ..PngColorMeta::default()
            };
            let bytes = match img.as_ref() {
                crate::jxr::Pq16Image::Rgb(rgb) => {
                    let resized = resize_rgb16(rgb, plan.tw, plan.th, plan.algo)?;
                    encode_rgb16_png_to_vec(&resized, &meta)?
                }
                crate::jxr::Pq16Image::Rgba(rgba) => {
                    let resized = resize_rgba16(rgba, plan.tw, plan.th, plan.algo)?;
                    encode_png16_to_vec(&resized, &meta)?
                }
            };
            Ok(Some((bytes, plan.tw, plan.th)))
        }
        SourceKind::UltraHdr(parts) => {
            let bytes = build_ultrahdr(parts, path, plan.tw, plan.th, plan.algo)?;
            Ok(Some((bytes, plan.tw, plan.th)))
        }
    }
}

fn cache_is_valid(path: &Path) -> bool {
    path.is_file() && fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

fn touch_cache(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

fn mem_cache_get(key: &str) -> Option<HqImage> {
    let mut guard = lock_unpoisoned(&MEM_CACHE);
    let idx = guard.iter().position(|(k, _)| k == key)?;
    let (k, item) = guard.remove(idx)?;
    let available = match item.mem_key.as_deref() {
        Some(mem_key) => crate::mem_cache::is_available(mem_key, Path::new(&item.path)),
        None => cache_is_valid(Path::new(&item.path)),
    };
    if available {
        if Path::new(&item.path).is_file() {
            touch_cache(Path::new(&item.path));
        }
        let result = item.clone();
        guard.push_front((k, item));
        Some(result)
    } else {
        // 磁盘文件被外部清理：丢弃失效的内存索引，由调用方重建（自愈合）。
        if let Some(mem_key) = item.mem_key.as_deref() {
            crate::mem_cache::remove(mem_key);
        }
        None
    }
}

fn mem_cache_put(key: &str, item: &HqImage) {
    let mut guard = lock_unpoisoned(&MEM_CACHE);
    guard.retain(|(k, _)| k != key);
    guard.push_front((key.to_string(), item.clone()));
    guard.truncate(MEM_CACHE_LIMIT);
}

fn prune_disk_cache(dir: &Path, keep: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(PathBuf, u64, u128)> = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p == keep || !p.is_file() {
            continue;
        }
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let Ok(m) = entry.metadata() else {
            continue;
        };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        if name.starts_with("tmp-") {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            if now.saturating_sub(mtime) > 24 * 60 * 60 * 1_000_000_000u128 {
                let _ = trash::delete(&p);
            }
            continue;
        }
        if !name.starts_with("hq-") {
            continue;
        }
        entries.push((p, m.len(), mtime));
    }
    entries.sort_by_key(|(_, _, mtime)| std::cmp::Reverse(*mtime));
    // keep 本身也占一个名额和字节数； entries 只是其余候选文件。
    let mut kept = 1usize;
    let mut total = fs::metadata(keep).map(|m| m.len()).unwrap_or(0);
    for (p, len, _) in entries {
        let next_total = total.saturating_add(len);
        if kept >= DISK_CACHE_MAX_FILES || next_total > DISK_CACHE_MAX_BYTES {
            // 全局规则：文件淘汰必须进回收站，不永久删除。
            let _ = trash::delete(&p);
        } else {
            kept += 1;
            total = next_total;
        }
    }
}

// HQ 产物算法/元数据格式版本：修复 AVIF cLLI 单位后递增，使旧错误缓存不再命中（不删旧文件）。
const HQ_CACHE_VERSION: u32 = 2;

fn cache_key(path: &Path, tw: u32, th: u32, algo: Algo, ext: &str) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| format!("读取源文件信息失败: {}", e))?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (
        HQ_CACHE_VERSION,
        canonical.to_string_lossy().as_ref(),
        meta.len(),
        mtime_nanos,
        tw,
        th,
        algo.name(),
        ext,
    )
        .hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

pub(crate) fn prepare_hq_sync(
    path_str: &str,
    target_w: u32,
    target_h: u32,
    algorithm: &str,
) -> Result<Option<HqImage>, String> {
    if target_w == 0 || target_h == 0 {
        return Ok(None);
    }
    let (tw, th) = (target_w, target_h);
    if (tw as u64).saturating_mul(th as u64) > HQ_MAX_PIXELS {
        return Ok(None);
    }
    let path = Path::new(path_str);
    let algo = Algo::from_name(algorithm);
    let Some(plan) = classify(path, path_str, tw, th, algo)? else {
        return Ok(None);
    };

    let cache_dir = std::env::temp_dir().join("hive-hq-cache");
    let key = cache_key(path, tw, th, algo, plan.ext)?;
    let file_name = format!("hq-{}.{}", key, plan.ext);
    let out_path = cache_dir.join(&file_name);
    let mime = if plan.ext == "jpg" {
        "image/jpeg"
    } else {
        "image/png"
    };

    if let Some(item) = mem_cache_get(&key) {
        return Ok(Some(item));
    }
    if cache_is_valid(&out_path) {
        touch_cache(&out_path);
        let item = HqImage {
            path: out_path.to_string_lossy().into_owned(),
            mem_key: Some(file_name.clone()),
            width: plan.tw,
            height: plan.th,
        };
        mem_cache_put(&key, &item);
        return Ok(Some(item));
    }

    // CPU 重活串行：限制并发内存峰值，同时避免同一源重复解码编码。
    let guard = lock_unpoisoned(&HQ_LOCK);
    if let Some(item) = mem_cache_get(&key) {
        return Ok(Some(item));
    }
    if cache_is_valid(&out_path) {
        touch_cache(&out_path);
        let item = HqImage {
            path: out_path.to_string_lossy().into_owned(),
            mem_key: Some(file_name.clone()),
            width: plan.tw,
            height: plan.th,
        };
        mem_cache_put(&key, &item);
        return Ok(Some(item));
    }

    let built = catch_unwind(AssertUnwindSafe(|| build_artifact(path, &plan)))
        .map_err(|_| "HQ 原生处理发生内部错误".to_string())??;
    let Some((bytes, w, h)) = built else {
        return Ok(None);
    };
    let bytes_arc = Arc::new(bytes);
    crate::mem_cache::mark_disk_pending(&file_name);
    crate::mem_cache::put(file_name.clone(), mime, Arc::clone(&bytes_arc));

    let item = HqImage {
        path: out_path.to_string_lossy().into_owned(),
        mem_key: Some(file_name.clone()),
        width: w,
        height: h,
    };
    mem_cache_put(&key, &item);
    // 提前释放 HQ_LOCK，磁盘落盘与回收站淘汰全交后台单线程，避免阻塞本次出图。
    drop(guard);

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!("tmp-{}-{}.{}", std::process::id(), seq, plan.ext));
    crate::mem_cache::spawn_bg(move || {
        let write_ok = fs::create_dir_all(&cache_dir).is_ok()
            && fs::write(&tmp_path, bytes_arc.as_slice()).is_ok();
        let persisted = if write_ok {
            let rename_ok = fs::rename(&tmp_path, &out_path).is_ok();
            if !rename_ok && cache_is_valid(&out_path) {
                let _ = trash::delete(&tmp_path);
            }
            rename_ok || cache_is_valid(&out_path)
        } else {
            let _ = trash::delete(&tmp_path);
            false
        };
        if persisted {
            crate::mem_cache::clear_disk_pending(&file_name);
        }
        prune_disk_cache(&cache_dir, &out_path);
    });
    #[cfg(test)]
    crate::mem_cache::flush_bg();
    Ok(Some(item))
}

#[tauri::command(async)]
pub async fn prepare_hq(
    path: String,
    target_w: u32,
    target_h: u32,
    algorithm: String,
) -> Result<Option<HqImage>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        prepare_hq_sync(&path, target_w, target_h, &algorithm)
    })
    .await
    .map_err(|e| format!("HQ 任务失败: {}", e))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static UNIQUE: AtomicU32 = AtomicU32::new(0);

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(ext: &str, bytes: &[u8]) -> Self {
            let seq = UNIQUE.fetch_add(1, AtomicOrdering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "hive-hq-test-{}-{}-{}.{}",
                std::process::id(),
                seq,
                UNIQUE.fetch_add(1, AtomicOrdering::Relaxed),
                ext
            ));
            fs::write(&p, bytes).unwrap();
            Self(p)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = trash::delete(&self.0);
        }
    }

    fn path_str(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn rgba16_high_values_survive_downscale_all_algorithms() {
        let (w, h) = (256u32, 192u32);
        let mut raw = Vec::with_capacity((w * h * 4) as usize);
        for i in 0..(w * h) {
            let shift = (i % 16) as u16;
            raw.extend_from_slice(&[40_000 + shift, 33_000, 12_000, 65_535]);
        }
        let src = Rgba16Image::from_raw(w, h, raw).unwrap();
        for alg in [Algo::Nearest, Algo::Bilinear, Algo::Bicubic, Algo::Lanczos] {
            let dst = resize_rgba16(&src, 32, 24, alg).unwrap();
            assert_eq!((dst.width(), dst.height()), (32, 24));
            for p in dst.pixels() {
                // 若被截断成 8bit，高值会坍缩到 255 附近甚至溢出。
                assert!(p[0] > 38_000, "{:?} 丢失高值: {:?}", alg, p.0);
                assert!(
                    (p[0] as i32 - 40_000).abs() < 100,
                    "{:?} 高值偏差: {:?}",
                    alg,
                    p.0
                );
            }
        }
    }

    #[test]
    fn uniform_color_and_partial_alpha_stay_uniform() {
        let src = Rgba16Image::from_pixel(120, 90, image::Rgba([20_000, 30_000, 45_000, 15_000]));
        for alg in [Algo::Bilinear, Algo::Bicubic, Algo::Lanczos] {
            let dst = resize_rgba16(&src, 37, 29, alg).unwrap();
            for p in dst.pixels() {
                assert!((p[0] as i32 - 20_000).abs() <= 16, "{:?} r={}", alg, p[0]);
                assert!((p[1] as i32 - 30_000).abs() <= 16, "{:?} g={}", alg, p[1]);
                assert!((p[2] as i32 - 45_000).abs() <= 16, "{:?} b={}", alg, p[2]);
                assert!((p[3] as i32 - 15_000).abs() <= 4, "{:?} a={}", alg, p[3]);
            }
        }
    }

    fn sample_mdcv() -> png::MasteringDisplayColorVolume {
        // 使用偶数 scaled 值，保证 mDCV u16 (value/2) 编码→解码严格往返。
        png::MasteringDisplayColorVolume {
            chromaticities: png::SourceChromaticities {
                white: (
                    png::ScaledFloat::from_scaled(62_540),
                    png::ScaledFloat::from_scaled(65_800),
                ),
                red: (
                    png::ScaledFloat::from_scaled(70_800),
                    png::ScaledFloat::from_scaled(32_000),
                ),
                green: (
                    png::ScaledFloat::from_scaled(26_500),
                    png::ScaledFloat::from_scaled(69_000),
                ),
                blue: (
                    png::ScaledFloat::from_scaled(15_000),
                    png::ScaledFloat::from_scaled(6_000),
                ),
            },
            max_luminance: 100_000_000,
            min_luminance: 5_000,
        }
    }

    #[test]
    fn png16_hdr_metadata_roundtrip_and_cache_hit() {
        let (w, h) = (64u32, 48u32);
        let mut raw = Vec::new();
        for y in 0..h {
            for x in 0..w {
                raw.extend_from_slice(&[
                    (x * 500 + 1_000) as u16,
                    (y * 800 + 2_000) as u16,
                    50_000,
                    65_535,
                ]);
            }
        }
        let img = Rgba16Image::from_raw(w, h, raw).unwrap();
        let meta = PngColorMeta {
            icc_profile: Some((0..300u32).map(|i| (i % 251) as u8).collect()),
            cicp: Some(png::CodingIndependentCodePoints {
                color_primaries: 9,
                transfer_function: 16,
                matrix_coefficients: 0,
                is_video_full_range_image: true,
            }),
            mdcv: Some(sample_mdcv()),
            clli: Some(png::ContentLightLevelInfo {
                max_content_light_level: 100_000_000,
                max_frame_average_light_level: 12_000_000,
            }),
            gamma: None,
            chrm: None,
        };
        let png_bytes = encode_png16_to_vec(&img, &meta).unwrap();
        // 直接用 png crate 回读落盘源文件，验证 cICP/mDCV/cLLI chunk 写入格式合法。
        let file = TempFile::new("png", &png_bytes);

        let hq = prepare_hq_sync(&path_str(&file.0), 32, 24, "lanczos").unwrap();
        let hq = hq.expect("16bit HDR PNG 应走原生 HQ");
        assert_eq!((hq.width, hq.height), (32, 24));
        assert!(Path::new(&hq.path).is_file());
        assert!(hq.path.to_ascii_lowercase().ends_with(".png"));

        let f = fs::File::open(&hq.path).unwrap();
        let dec = png::Decoder::new(BufReader::new(f));
        let reader = dec.read_info().unwrap();
        let info = reader.info();
        assert_eq!(info.bit_depth, png::BitDepth::Sixteen);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(
            info.icc_profile.as_ref().map(|c| c.as_ref()),
            meta.icc_profile.as_deref()
        );
        assert_eq!(info.coding_independent_code_points, meta.cicp);
        assert_eq!(info.mastering_display_color_volume, meta.mdcv);
        assert_eq!(info.content_light_level, meta.clli);

        // 像素值校验：读回输出像素，确认 16bit 高值保留且未做 endian 错位。
        let mut reader = dec_reader_again(Path::new(&hq.path));
        let mut out_buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let out = reader.next_frame(&mut out_buf).unwrap();
        assert_eq!(out.bit_depth, png::BitDepth::Sixteen);
        let first_r = u16::from_be_bytes([out_buf[0], out_buf[1]]);
        assert!(first_r > 500);

        // 第二次命中缓存返回同一路径。
        let hq2 = prepare_hq_sync(&path_str(&file.0), 32, 24, "lanczos")
            .unwrap()
            .unwrap();
        assert_eq!(hq.path, hq2.path);

        // 同尺寸目标与 >12MP 目标返回 None。
        assert!(prepare_hq_sync(&path_str(&file.0), 64, 48, "lanczos")
            .unwrap()
            .is_none());
        assert!(prepare_hq_sync(&path_str(&file.0), 5000, 3000, "lanczos")
            .unwrap()
            .is_none());
    }

    fn dec_reader_again(path: &Path) -> png::Reader<BufReader<fs::File>> {
        let f = fs::File::open(path).unwrap();
        png::Decoder::new(BufReader::new(f)).read_info().unwrap()
    }

    #[test]
    fn sdr_png_returns_none_and_wide_gamut_chrm_returns_some() {
        // 普通 8bit RGB PNG（无 ICC / cICP / cHRM）→ None
        let rgb8 = image::RgbImage::from_pixel(80, 60, image::Rgb([120, 130, 140]));
        let mut p8 = Vec::new();
        DynamicImage::ImageRgb8(rgb8.clone())
            .write_to(&mut Cursor::new(&mut p8), ImageFormat::Png)
            .unwrap();
        let f_sdr = TempFile::new("png", &p8);
        assert!(prepare_hq_sync(&path_str(&f_sdr.0), 40, 30, "bicubic")
            .unwrap()
            .is_none());
        // 扩展名不能强制走错格式：普通 PNG 即使改名 .avif，也按内容返回 None。
        let misnamed = TempFile::new("avif", &p8);
        assert!(prepare_hq_sync(&path_str(&misnamed.0), 40, 30, "bicubic")
            .unwrap()
            .is_none());

        // 普通 sRGB ICC 不应误入原生重路径。
        let srgb_icc = ultrahdr_rs::jpeg::get_icc_profile_for_gamut(ultrahdr_rs::ColorGamut::Bt709);
        let mut srgb_png = Vec::new();
        {
            let mut info = png::Info::with_size(80, 60);
            info.color_type = png::ColorType::Rgb;
            info.bit_depth = png::BitDepth::Eight;
            info.icc_profile = Some(Cow::Owned(srgb_icc));
            let encoder = png::Encoder::with_info(&mut srgb_png, info).unwrap();
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(rgb8.as_raw()).unwrap();
            writer.finish().unwrap();
        }
        let f_srgb_icc = TempFile::new("png", &srgb_png);
        assert!(prepare_hq_sync(&path_str(&f_srgb_icc.0), 40, 30, "bicubic")
            .unwrap()
            .is_none());

        // 带广色域（Display P3）cHRM 的 8bit PNG → 原生 Some
        let mut wide = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut wide, 80, 60);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_source_chromaticities(png::SourceChromaticities::new(
                (0.3127, 0.3290),
                (0.68, 0.32),
                (0.265, 0.69),
                (0.15, 0.06),
            ));
            let mut w = enc.write_header().unwrap();
            w.write_image_data(rgb8.as_raw()).unwrap();
            w.finish().unwrap();
        }
        let f_wide = TempFile::new("png", &wide);
        let out = prepare_hq_sync(&path_str(&f_wide.0), 40, 30, "bicubic")
            .unwrap()
            .unwrap();
        assert_eq!((out.width, out.height), (40, 30));
        let reader = dec_reader_again(Path::new(&out.path));
        assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
        assert!(reader.info().chrm_chunk.is_some());
    }

    #[test]
    fn ordinary_jpeg_none_and_icc_jpeg_some() {
        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([200, 100, 50]));
        let mut jpeg_bytes = Vec::new();
        {
            let mut cur = BufWriter::new(&mut jpeg_bytes);
            DynamicImage::ImageRgb8(img)
                .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                    &mut cur, 90,
                ))
                .unwrap();
        }
        let f_plain = TempFile::new("jpg", &jpeg_bytes);
        assert!(!jpeg_might_be_ultrahdr(&f_plain.0));
        assert!(prepare_hq_sync(&path_str(&f_plain.0), 32, 24, "lanczos")
            .unwrap()
            .is_none());

        // 注入 ICC APP2 段到 JPEG SOI 之后
        let icc = vec![42u8; 512];
        let mut seg = Vec::new();
        seg.extend_from_slice(&[0xFF, 0xE2]);
        let seg_len = (2 + 12 + 2 + icc.len()) as u16;
        seg.extend_from_slice(&seg_len.to_be_bytes());
        seg.extend_from_slice(b"ICC_PROFILE\0");
        seg.push(1);
        seg.push(1);
        seg.extend_from_slice(&icc);
        let mut with_icc = vec![0xFF, 0xD8];
        with_icc.extend_from_slice(&seg);
        with_icc.extend_from_slice(&jpeg_bytes[2..]);
        let f_icc = TempFile::new("jpg", &with_icc);
        assert!(!jpeg_might_be_ultrahdr(&f_icc.0));
        let out = prepare_hq_sync(&path_str(&f_icc.0), 32, 24, "lanczos")
            .unwrap()
            .unwrap();
        let reader = dec_reader_again(Path::new(&out.path));
        assert_eq!(
            reader.info().icc_profile.as_ref().map(|c| c.as_ref()),
            Some(&icc[..])
        );
    }

    #[test]
    fn srgb_icc_jpeg_stays_on_the_legacy_fast_path() {
        let srgb = ultrahdr_rs::jpeg::get_icc_profile_for_gamut(ultrahdr_rs::ColorGamut::Bt709);
        let p3 = ultrahdr_rs::jpeg::get_icc_profile_for_gamut(ultrahdr_rs::ColorGamut::DisplayP3);
        assert!(icc_is_srgb(&srgb));
        assert!(!icc_is_srgb(&p3));

        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([80, 160, 220]));
        let mut jpeg = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut jpeg, 90,
            ))
            .unwrap();
        let mut seg = vec![0xFF, 0xE2];
        seg.extend_from_slice(&((2 + 12 + 2 + srgb.len()) as u16).to_be_bytes());
        seg.extend_from_slice(b"ICC_PROFILE\0");
        seg.extend_from_slice(&[1, 1]);
        seg.extend_from_slice(&srgb);
        let mut with_icc = vec![0xFF, 0xD8];
        with_icc.extend_from_slice(&seg);
        with_icc.extend_from_slice(&jpeg[2..]);
        let file = TempFile::new("jpg", &with_icc);
        assert!(prepare_hq_sync(&path_str(&file.0), 32, 24, "lanczos")
            .unwrap()
            .is_none());
    }

    #[test]
    fn ultrahdr_roundtrip_produces_valid_ultrahdr_jpeg() {
        let base = image::RgbImage::from_pixel(64, 48, image::Rgb([180, 120, 60]));
        let gm = image::GrayImage::from_pixel(16, 12, image::Luma([128]));
        let base_jpg = encode_jpeg_q95(DynamicImage::ImageRgb8(base)).unwrap();
        let gm_jpg = encode_jpeg_q95(DynamicImage::ImageLuma8(gm)).unwrap();
        let mut meta = ultrahdr_rs::GainMapMetadata::default();
        meta.gain_map_max = [2.0, 2.0, 2.0];
        meta.alternate_hdr_headroom = 2.0;
        let uhdr_bytes =
            ultrahdr_rs::encode_ultrahdr(&base_jpg, &gm_jpg, &meta, ultrahdr_rs::ColorGamut::Bt709)
                .unwrap();
        assert!(extract_uhdr_parts(&uhdr_bytes).unwrap().is_some());
        let file = TempFile::new("jpg", &uhdr_bytes);
        assert!(jpeg_might_be_ultrahdr(&file.0));
        let mut ff_filled = vec![0xFF, 0xD8, 0xFF, 0xFF];
        ff_filled.extend_from_slice(&uhdr_bytes[2..]);
        let ff_file = TempFile::new("jpg", &ff_filled);
        assert!(jpeg_might_be_ultrahdr(&ff_file.0));
        let out = prepare_hq_sync(&path_str(&file.0), 32, 24, "bicubic")
            .unwrap()
            .expect("Ultra HDR 应走原生路径");
        assert!(out.path.ends_with(".jpg"));
        assert_eq!((out.width, out.height), (32, 24));

        let out_bytes = fs::read(&out.path).unwrap();
        let dec = ultrahdr_rs::Decoder::new(&out_bytes).unwrap();
        assert!(dec.is_ultrahdr());
        assert!(dec.metadata().is_some());
        let base_dec =
            image::load_from_memory_with_format(dec.primary_jpeg().unwrap(), ImageFormat::Jpeg)
                .unwrap();
        assert_eq!((base_dec.width(), base_dec.height()), (32, 24));
        let gm_dec =
            image::load_from_memory_with_format(dec.gainmap_jpeg().unwrap(), ImageFormat::Jpeg)
                .unwrap();
        assert_eq!((gm_dec.width(), gm_dec.height()), (8, 6));

        // 普通 Ultra HDR 目标同尺寸返回 None
        assert!(prepare_hq_sync(&path_str(&file.0), 64, 48, "bicubic")
            .unwrap()
            .is_none());
    }

    #[test]
    fn ultrahdr_icc_gamuts_are_classified_after_d65_adaptation() {
        for gamut in [
            ultrahdr_rs::ColorGamut::Bt709,
            ultrahdr_rs::ColorGamut::DisplayP3,
            ultrahdr_rs::ColorGamut::Bt2020,
        ] {
            let icc = ultrahdr_rs::jpeg::get_icc_profile_for_gamut(gamut);
            assert_eq!(gamut_from_icc_profile(&icc).unwrap(), gamut);
        }
    }

    #[test]
    fn avif_metadata_boxes_parse_mdcv_clli_and_ignore_truncation() {
        fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        let mut boxes = make_box(b"mdcv", &mdcv_bytes(&sample_mdcv()));
        boxes.extend(make_box(b"clli", &[0x27, 0x10, 0x03, 0xE8]));
        let ipco = make_box(b"ipco", &boxes);
        let iprp = make_box(b"iprp", &ipco);
        let mut meta_payload = vec![0, 0, 0, 0];
        meta_payload.extend(iprp);
        let bytes = make_box(b"meta", &meta_payload);
        let mut parsed = (None, None);
        walk_avif_metadata_boxes(&bytes, 0, &mut parsed);
        assert_eq!(parsed.0, Some(sample_mdcv()));
        let clli = parsed.1.unwrap();
        assert_eq!(
            (clli.max_content_light_level, clli.max_frame_average_light_level),
            (100_000_000, 10_000_000)
        );
        assert!(parse_clli(&[0x27, 0x10]).is_none());

        // AVIF nit 值经 HQ PNG16 写出/回读后保持 PNG 0.0001 cd/m² 单位，mDCV/cICP 不受影响。
        let cicp = make_cicp(9, 16);
        let meta = PngColorMeta {
            cicp: Some(cicp),
            mdcv: Some(sample_mdcv()),
            clli: Some(clli),
            ..PngColorMeta::default()
        };
        let img = Rgba16Image::from_pixel(8, 8, image::Rgba([30_000, 10_000, 40_000, 65_535]));
        let png_bytes = encode_png16_to_vec(&img, &meta).unwrap();
        let reader = png::Decoder::new(Cursor::new(&png_bytes))
            .read_info()
            .unwrap();
        let info = reader.info();
        assert_eq!(info.content_light_level, Some(clli));
        assert_eq!(info.mastering_display_color_volume, meta.mdcv);
        assert_eq!(info.coding_independent_code_points, meta.cicp);

        let mut truncated = (None, None);
        walk_avif_metadata_boxes(&[0, 0, 0, 4], 0, &mut truncated);
        assert_eq!(truncated, (None, None));
    }

    #[test]
    fn png_exif_orientation_is_baked_into_cached_pixels() {
        let src = Rgba16Image::from_raw(
            2,
            2,
            vec![
                60_000, 0, 0, 65_535, 50_000, 0, 0, 65_535, 40_000, 0, 0, 65_535, 30_000, 0, 0,
                65_535,
            ],
        )
        .unwrap();
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let mut info = png::Info::with_size(2, 2);
        info.color_type = png::ColorType::Rgba;
        info.bit_depth = png::BitDepth::Sixteen;
        info.exif_metadata = Some(Cow::Owned(tiff));
        let mut bytes = Vec::new();
        {
            let encoder = png::Encoder::with_info(&mut bytes, info).unwrap();
            let mut writer = encoder.write_header().unwrap();
            let raw: Vec<u8> = src.as_raw().iter().flat_map(|v| v.to_be_bytes()).collect();
            writer.write_image_data(&raw).unwrap();
            writer.finish().unwrap();
        }
        let file = TempFile::new("png", &bytes);
        let out = prepare_hq_sync(&path_str(&file.0), 4, 4, "nearest")
            .unwrap()
            .expect("16bit PNG 应走原生路径");
        let cached = image::open(&out.path).unwrap().into_rgba16();
        // 顺时针 90° 后，原左下角(40000)应来到左上角；未旋转则这里是原左上角(60000)。
        assert_eq!(cached.get_pixel(0, 0)[0], 40_000);
    }

    #[test]
    fn corrupted_inputs_do_not_panic() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("png", b"\x89PNG\r\n\x1a\nbroken-broken-broken".to_vec()),
            ("png", vec![0u8; 64]),
            ("jpg", vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 1, 2, 3]),
            (
                "avif",
                b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00avifgarbage!".to_vec(),
            ),
            ("dng", b"II*\x00\xff\xff\xff\x7fnot-a-dng".to_vec()),
            ("webp", b"RIFF\xff\xff\xff\xffWEBPVP8Xbad".to_vec()),
        ];
        for (ext, bytes) in cases {
            let f = TempFile::new(ext, &bytes);
            let p = path_str(&f.0);
            let r = catch_unwind(AssertUnwindSafe(|| {
                let _ = prepare_hq_sync(&p, 32, 24, "lanczos");
            }));
            assert!(r.is_ok(), "损坏 {} 输入触发了 panic", ext);
        }
    }

    #[test]
    fn cache_self_heals_when_external_file_removed() {
        let (w, h) = (64u32, 48u32);
        let img = Rgba16Image::from_pixel(w, h, image::Rgba([30_000, 10_000, 40_000, 65_535]));
        let bytes = encode_png16_to_vec(&img, &PngColorMeta::default()).unwrap();
        let file = TempFile::new("png", &bytes);
        let p = path_str(&file.0);
        let first = prepare_hq_sync(&p, 32, 24, "nearest").unwrap().unwrap();
        assert!(Path::new(&first.path).is_file());
        // 模拟外部清理删掉缓存文件；再次请求应重建并返回有效文件。
        trash::delete(&first.path).unwrap();
        let second = prepare_hq_sync(&p, 32, 24, "nearest").unwrap().unwrap();
        assert_eq!(first.path, second.path);
        assert!(Path::new(&second.path).is_file());
    }

    #[test]
    fn avif_hdr_metadata_skips_large_and_largesize_mdat() {
        struct CountingReader<R> {
            inner: R,
            bytes_read: u64,
        }
        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.bytes_read += n as u64;
                Ok(n)
            }
        }
        impl<R: Seek> Seek for CountingReader<R> {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        fn make_large_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(16 + payload.len());
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(&((payload.len() + 16) as u64).to_be_bytes());
            out.extend_from_slice(payload);
            out
        }

        let expected_mdcv = sample_mdcv();
        let mut ipco_inner = make_box(b"mdcv", &mdcv_bytes(&expected_mdcv));
        ipco_inner.extend(make_box(b"clli", &[0x27, 0x10, 0x03, 0xE8]));
        let ipco = make_box(b"ipco", &ipco_inner);
        let iprp = make_box(b"iprp", &ipco);
        let mut meta_payload = vec![0, 0, 0, 0];
        meta_payload.extend(iprp);
        let meta_box = make_box(b"meta", &meta_payload);
        let ftyp = make_box(b"ftyp", b"avif\0\0\0\0avif");
        let mdat_payload = vec![0xABu8; 256 * 1024];

        let mut with_normal_mdat = ftyp.clone();
        with_normal_mdat.extend(make_box(b"mdat", &mdat_payload));
        with_normal_mdat.extend(&meta_box);
        let normal_file = TempFile::new("avif", &with_normal_mdat);
        let (mdcv, clli) = avif_hdr_metadata(&normal_file.0);
        assert_eq!(mdcv, Some(expected_mdcv));
        assert_eq!(
            clli,
            Some(png::ContentLightLevelInfo {
                max_content_light_level: 100_000_000,
                max_frame_average_light_level: 10_000_000,
            })
        );

        let mut with_large_mdat = ftyp;
        with_large_mdat.extend(make_large_box(b"mdat", &mdat_payload));
        with_large_mdat.extend(&meta_box);
        let large_file = TempFile::new("avif", &with_large_mdat);
        let (mdcv, clli) = avif_hdr_metadata(&large_file.0);
        assert_eq!(mdcv, Some(expected_mdcv));
        assert_eq!(
            clli,
            Some(png::ContentLightLevelInfo {
                max_content_light_level: 100_000_000,
                max_frame_average_light_level: 10_000_000,
            })
        );

        // 确认遍历时跳过 mdat 载荷，只读取盒头和目标元数据。
        let mut tracked = CountingReader {
            inner: Cursor::new(with_large_mdat.as_slice()),
            bytes_read: 0,
        };
        let mut parsed = (None, None);
        walk_avif_metadata_boxes_reader(
            &mut tracked,
            0,
            with_large_mdat.len() as u64,
            0,
            &mut parsed,
        );
        assert_eq!(parsed.0, Some(expected_mdcv));
        assert!(parsed.1.is_some());
        assert!(
            tracked.bytes_read < 1024,
            "应跳过 mdat 载荷，实际读取了 {} 字节",
            tracked.bytes_read
        );

        // 畸形/溢出 64 位扩展长度与截断头部应安全停止。
        for bad in [
            vec![0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0], // 截断的 16B 头
            vec![0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 8], // size < 16
            vec![
                0, 0, 0, 1, b'm', b'd', b'a', b't', 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ], // size 越界/溢出
        ] {
            let mut out = (None, None);
            walk_avif_metadata_boxes(&bad, 0, &mut out);
            assert_eq!(out, (None, None));
        }
    }

    #[test]
    fn encode_png16_streams_multi_row_pixels_with_iend() {
        let (w, h) = (17u32, 9u32);
        let mut raw = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 3_571 + y * 5_003) & 0xFFFF) as u16;
                let g = ((x * 4_111 + y * 2_903 + 17_000) & 0xFFFF) as u16;
                let b = 65_535u16.wrapping_sub(((x * 2_207 + y * 6_113) & 0xFFFF) as u16);
                let a = if (x + y) % 3 == 0 {
                    65_535
                } else {
                    32_768 + ((x * 997 + y * 1_511) & 0x7FFF) as u16
                };
                raw.extend_from_slice(&[r, g, b, a]);
            }
        }
        let img = Rgba16Image::from_raw(w, h, raw).unwrap();
        let meta = PngColorMeta {
            cicp: Some(make_cicp(9, 16)),
            mdcv: Some(sample_mdcv()),
            clli: Some(png::ContentLightLevelInfo {
                max_content_light_level: 100_000_000,
                max_frame_average_light_level: 10_000_000,
            }),
            ..PngColorMeta::default()
        };
        let png_bytes = encode_png16_to_vec(&img, &meta).unwrap();
        const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
        assert!(png_bytes.ends_with(&IEND), "PNG 结尾缺少有效 IEND 块");

        let mut reader = png::Decoder::new(Cursor::new(&png_bytes))
            .read_info()
            .unwrap();
        assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
        assert_eq!(reader.info().color_type, png::ColorType::Rgba);
        assert_eq!(reader.info().coding_independent_code_points, meta.cicp);
        assert_eq!(reader.info().mastering_display_color_volume, meta.mdcv);
        assert_eq!(reader.info().content_light_level, meta.clli);

        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let out = reader.next_frame(&mut buf).unwrap();
        assert_eq!((out.width, out.height), (w, h));
        let data = &buf[..out.buffer_size()];
        let expected = img.as_raw();
        assert_eq!(data.len(), expected.len() * 2);
        for (i, (&exp, chunk)) in expected.iter().zip(data.chunks_exact(2)).enumerate() {
            assert_eq!(
                u16::from_be_bytes([chunk[0], chunk[1]]),
                exp,
                "样本索引 {} 字节序或像素值不匹配",
                i
            );
        }
    }

    #[test]
    fn encode_png16_uses_large_idat_chunk_buffer() {
        let img = Rgba16Image::from_pixel(128, 128, image::Rgba([40_000, 20_000, 10_000, 65_535]));
        let meta = PngColorMeta {
            cicp: Some(make_cicp(1, 16)),
            ..PngColorMeta::default()
        };
        let png_bytes = encode_png16_to_vec(&img, &meta).unwrap();
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n");
        let mut pos = 8usize;
        let mut idat_lens = Vec::new();
        while pos + 12 <= png_bytes.len() {
            let len = u32::from_be_bytes(png_bytes[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = &png_bytes[pos + 4..pos + 8];
            if kind == b"IDAT" {
                idat_lens.push(len);
            }
            pos = pos + 12 + len;
            if kind == b"IEND" {
                break;
            }
        }
        assert_eq!(pos, png_bytes.len());
        eprintln!("128x128 RGBA16 IDAT chunk lengths: {:?}", idat_lens);
        // png 0.18.1 StreamWriter::finish 在 ZlibEncoder::finish 前先 flush 一次，
        // 因此除主数据块外可能附带一个极小的 zlib 收尾块；绝不应退化为数十个 4 KiB 碎片块。
        assert!(
            (1..=2).contains(&idat_lens.len()),
            "128x128 RGBA16 不应拆分成大量小 IDAT 块: {:?}",
            idat_lens
        );
        assert!(
            idat_lens[0] >= 128 * 128 * 8,
            "首个 IDAT 块应承载完整像素数据: {:?}",
            idat_lens
        );
        if let Some(&tail) = idat_lens.get(1) {
            assert!(tail <= 16, "收尾 IDAT 块应仅含 zlib footer: {:?}", idat_lens);
        }
    }

    #[test]
    fn encode_rgb16_multi_block_roundtrips_crc_and_adler32() {
        // 200x120 RGB16 原始扫描行共 (200*6+1)*120 = 144,120 B，跨越 3 个 65535B stored deflate 块，
        // 完整覆盖并行块切分、尾块、CRC32 combine 与 Adler32 combine。
        let (w, h) = (200u32, 120u32);
        let mut raw = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                raw.extend_from_slice(&[
                    ((x * 313 + y * 509) & 0xFFFF) as u16,
                    ((x * 719 + y * 131 + 9999) & 0xFFFF) as u16,
                    ((x * 97 + y * 997 + 30000) & 0xFFFF) as u16,
                ]);
            }
        }
        let img = Rgb16Image::from_raw(w, h, raw).unwrap();
        let meta = PngColorMeta {
            cicp: Some(make_cicp(1, 16)),
            ..PngColorMeta::default()
        };
        let png_bytes = encode_rgb16_png_to_vec(&img, &meta).unwrap();
        let mut reader = png::Decoder::new(Cursor::new(&png_bytes))
            .read_info()
            .unwrap();
        assert_eq!(reader.info().color_type, png::ColorType::Rgb);
        assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
        assert_eq!(reader.info().coding_independent_code_points, meta.cicp);
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let out = reader.next_frame(&mut buf).unwrap();
        let data = &buf[..out.buffer_size()];
        assert_eq!(data.len(), img.as_raw().len() * 2);
        for (i, (&exp, chunk)) in img.as_raw().iter().zip(data.chunks_exact(2)).enumerate() {
            assert_eq!(u16::from_be_bytes([chunk[0], chunk[1]]), exp, "idx={i}");
        }
    }
}

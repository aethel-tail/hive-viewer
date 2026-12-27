//! DNG（Adobe Digital Negative）支持：
//! - 主查看器优先提取内嵌 JPEG 预览（`prepare_display`），无可用预览时用 rawler 完整解码 + 显影。
//! - 转换管线（`decode_image`）走完整 RAW 解码 + PPG 去马赛克 + sRGB 显影，保留全分辨率。
//! - 生成的显示 JPEG 按「路径 + 文件大小 + mtime」做指纹缓存，源文件变更不会命中旧缓存；
//!   内存 LRU 与磁盘缓存目录均有小上限，产物通过 asset 协议供 `<img>` 直接加载。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use image::{DynamicImage, ImageFormat};
use rawler::decoders::{Orientation, RawDecodeParams};
use rawler::formats::tiff::reader::TiffReader;
use rawler::formats::tiff::{GenericTiffReader, IFD};
use rawler::imgop::chromatic_adaption::adapt_bradford;
use rawler::imgop::develop::RawDevelop;
use rawler::imgop::matrix::{IDENTITY_MATRIX_3, multiply, transform_1d};
use rawler::imgop::xyz::Illuminant;
use rawler::rawsource::RawSource;
use rawler::tags::{DngTag, ExifTag, TiffCommonTag};
use serde::Serialize;

/// 内嵌预览长边达到该阈值才直接作为主查看器显示位图，避免把 160×120 缩略图放大到全屏。
const MIN_VIEWER_PREVIEW_EDGE: u32 = 1200;
/// 显示 JPEG 质量（内嵌预览重编码 / 完整显影输出）
const DISPLAY_JPEG_QUALITY: u8 = 90;
/// 内存 LRU 条数与临时目录缓存上限（个数与总字节）
const CACHE_LIMIT: usize = 12;
const DISK_CACHE_MAX_FILES: usize = 16;
const DISK_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DngDisplay {
    pub path: String,
    pub width: u32,
    pub height: u32,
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
    display: DngDisplay,
}

static DISPLAY_CACHE: Mutex<VecDeque<CacheEntry>> = Mutex::new(VecDeque::new());
static INFLIGHT_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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

fn lookup_display_cache(stamp: &SourceStamp) -> Option<DngDisplay> {
    let mut cache = DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let idx = cache.iter().position(|e| e.stamp == *stamp)?;
    let entry = cache.remove(idx).expect("index checked");
    if Path::new(&entry.display.path).is_file() {
        let display = entry.display.clone();
        cache.push_front(entry);
        return Some(display);
    }
    // 磁盘配额回收或外部清理可能先删掉文件，不能继续返回失效的 asset URL。
    None
}

pub fn is_dng(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dng"))
    {
        return true;
    }
    // 扩展名被改过但内容仍是 DNG（TIFF 头 + DNGVersion 标签）。
    // 只先读 4 字节魔数：普通 JPEG/PNG/AVIF 在这里立即返回，绝不整文件读入。
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err()
        || !matches!(&magic, [b'I', b'I', 42, 0] | [b'M', b'M', 0, 42])
    {
        return false;
    }
    if file.seek(std::io::SeekFrom::Start(0)).is_err() {
        return false;
    }
    // sub_tags 传空：DNGVersion 不是 SubIFD 指针，避免把内联值当偏移解析
    GenericTiffReader::new(&mut file, 0, 0, Some(1), &[])
        .ok()
        .and_then(|tiff| tiff.root_ifd().get_entry(DngTag::DNGVersion).map(|_| ()))
        .is_some()
}

fn source_stamp(path: &Path) -> Result<SourceStamp, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取 DNG 文件信息: {}", e))?;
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

/// 读取 TIFF/DNG 的方向标签 → EXIF Orientation（1..=8，未知按 1）。
/// rawler 显影不做 EXIF 旋转，由调用方统一套用，避免与预览/前端重复旋转。
fn rawler_orientation_to_exif(orientation: Orientation) -> u32 {
    match orientation {
        Orientation::Normal | Orientation::Unknown => 1,
        Orientation::HorizontalFlip => 2,
        Orientation::Rotate180 => 3,
        Orientation::VerticalFlip => 4,
        Orientation::Transpose => 5,
        Orientation::Rotate90 => 6,
        Orientation::Transverse => 7,
        Orientation::Rotate270 => 8,
    }
}

/// 用 rawler 完整解码并显影为未旋转的 RGB 图像，同时返回其 EXIF 方向码。
/// PPG 去马赛克对损坏/极小 CFA 可能 panic，用 catch_unwind 兜底为普通错误。
pub fn develop_raw(source: &RawSource) -> Result<(DynamicImage, u32), String> {
    let raw = rawler::decode(source, &RawDecodeParams::default())
        .map_err(|e| format!("解码 DNG RAW 数据失败: {}", e))?;
    let orientation = rawler_orientation_to_exif(raw.orientation);
    let developed = catch_unwind(AssertUnwindSafe(|| {
        RawDevelop::default()
            .develop_intermediate(&raw)
            .and_then(|intermediate| {
                intermediate.to_dynamic_image().ok_or_else(|| {
                    rawler::RawlerError::DecoderFailed("无法构建显影图像缓冲区".to_string())
                })
            })
    }))
    .map_err(|_| "DNG 显影时发生内部错误（可能是不支持的传感器布局）".to_string())?
    .map_err(|e| format!("DNG 显影失败: {}", e))?;
    Ok((developed, orientation))
}

/// 默认 Calibrate 查找颜色矩阵的光源优先级（与 rawler `RawDevelop` 完全一致）。
const CALIBRATE_ILLUMINANTS: [Illuminant; 9] = [
    Illuminant::D65,
    Illuminant::A,
    Illuminant::B,
    Illuminant::C,
    Illuminant::D50,
    Illuminant::D55,
    Illuminant::D75,
    Illuminant::Daylight,
    Illuminant::Flash,
];

/// 线性 Rec.2020（D65）RGB → CIE XYZ（D65）。
#[allow(clippy::excessive_precision)]
pub(crate) const REC2020_TO_XYZ: [[f32; 3]; 3] = [
    [0.6369580, 0.1446169, 0.1688804],
    [0.2627002, 0.6779980, 0.0593017],
    [0.0000000, 0.0280726, 1.0609850],
];

/// `SRGB_TO_XYZ_D65` 的逆矩阵：CIE XYZ（D65）→ 线性 sRGB。
#[allow(clippy::excessive_precision)]
const XYZ_TO_SRGB: [[f32; 3]; 3] = [
    [3.2404542, -1.5371385, -0.4985314],
    [-0.9692660, 1.8760108, 0.0415560],
    [0.0556434, -0.2040259, 1.0572252],
];

/// 与 RawDevelop::Calibrate 相同：非 D65 光源先做 Bradford 白点适配到 D65。
fn d65_xyz_to_cam(illu: Illuminant, matrix: &[f32]) -> Option<[[f32; 3]; 3]> {
    let m = transform_1d::<3, 3>(matrix)?;
    if illu == Illuminant::D65 {
        Some(m)
    } else {
        Some(adapt_bradford(&illu, &Illuminant::D65, &m))
    }
}

/// 使 RawDevelop 内的 normalize(M' * SRGB_TO_XYZ) 等价于 normalize(M * REC2020_TO_XYZ)：
/// M' = M * REC2020_TO_XYZ * XYZ_TO_SRGB。
#[cfg(test)]
pub(crate) fn rewrite_xyz_to_cam_for_rec2020(m: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    multiply(&m, &multiply(&REC2020_TO_XYZ, &XYZ_TO_SRGB))
}

fn d65_xyz_to_cam_vec(illu: Illuminant, matrix: &[f32]) -> Option<Vec<f32>> {
    if illu == Illuminant::D65 {
        return matches!(matrix.len(), 9 | 12).then(|| matrix.to_vec());
    }
    d65_xyz_to_cam(illu, matrix).map(|m| m.into_iter().flatten().collect())
}

fn rewrite_xyz_to_cam_row_for_rec2020(row: [f32; 3]) -> [f32; 3] {
    multiply(&[row], &multiply(&REC2020_TO_XYZ, &XYZ_TO_SRGB))[0]
}

fn rewrite_xyz_to_cam_rows_for_rec2020(matrix: &[f32]) -> Option<Vec<f32>> {
    if !matches!(matrix.len(), 9 | 12) {
        return None;
    }
    Some(
        matrix
            .chunks_exact(3)
            .flat_map(|row| rewrite_xyz_to_cam_row_for_rec2020([row[0], row[1], row[2]]))
            .collect(),
    )
}

/// 与 `develop_raw` 相同的解码 + PPG 显影，但把 Calibrate 的 XYZ→cam 矩阵改写为
/// Rec.2020 目标色域；只保留处理后的 D65 矩阵，余下步骤（含 gamma）仍交给
/// `RawDevelop::default()`，不复制显影实现。返回未旋转图像与 EXIF 方向码。
pub(crate) fn develop_raw_rec2020(source: &RawSource) -> Result<(DynamicImage, u32), String> {
    let mut raw = rawler::decode(source, &RawDecodeParams::default())
        .map_err(|e| format!("解码 DNG RAW 数据失败: {}", e))?;
    let orientation = rawler_orientation_to_exif(raw.orientation);

    let developed = catch_unwind(AssertUnwindSafe(|| {
        let m_d65 = match raw.color_matrix_find_first(CALIBRATE_ILLUMINANTS) {
            Some((illu, matrix)) => d65_xyz_to_cam_vec(illu, &matrix).ok_or_else(|| {
                rawler::RawlerError::DecoderFailed("DNG 颜色矩阵尺寸无效".to_string())
            })?,
            None => IDENTITY_MATRIX_3.into_iter().flatten().collect(),
        };
        let m_prime = rewrite_xyz_to_cam_rows_for_rec2020(&m_d65).ok_or_else(|| {
            rawler::RawlerError::DecoderFailed("DNG 颜色矩阵尺寸无效".to_string())
        })?;
        raw.color_matrix.clear();
        raw.color_matrix.insert(Illuminant::D65, m_prime);

        RawDevelop::default()
            .develop_intermediate(&raw)
            .and_then(|intermediate| {
                intermediate.to_dynamic_image().ok_or_else(|| {
                    rawler::RawlerError::DecoderFailed("无法构建显影图像缓冲区".to_string())
                })
            })
    }))
    .map_err(|_| "DNG Rec.2020 显影时发生内部错误（可能是不支持的传感器布局）".to_string())?
    .map_err(|e| format!("DNG Rec.2020 显影失败: {}", e))?;
    Ok((developed, orientation))
}

/// 供 HQ 路径使用的只读矩阵辅助（测试与校验共用）。
#[cfg(test)]
pub(crate) fn normalized_cam_to_target(m_xyz_to_cam: [[f32; 3]; 3], target: [[f32; 3]; 3]) -> [[f32; 3]; 3] {
    rawler::imgop::matrix::normalize(multiply(&m_xyz_to_cam, &target))
}

/// 对文件的一段连续字节视图提供 Read + Seek，供 JPEG 尺寸/EXIF 只读头解析复用，避免整段读入内存。
struct SliceReader<'a, R> {
    inner: &'a mut R,
    base: u64,
    len: u64,
    pos: u64,
}

impl<'a, R: Read + Seek> SliceReader<'a, R> {
    fn new(inner: &'a mut R, base: u64, len: u64) -> std::io::Result<Self> {
        inner.seek(SeekFrom::Start(base))?;
        Ok(Self {
            inner,
            base,
            len,
            pos: 0,
        })
    }
}

impl<R: Read> Read for SliceReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remain = self.len.saturating_sub(self.pos) as usize;
        if remain == 0 {
            return Ok(0);
        }
        let max = buf.len().min(remain);
        let n = self.inner.read(&mut buf[..max])?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for SliceReader<'_, R> {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let next: i128 = match style {
            SeekFrom::Start(off) => off as i128,
            SeekFrom::End(off) => self.len as i128 + off as i128,
            SeekFrom::Current(off) => self.pos as i128 + off as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start of slice",
            ));
        }
        let next = next as u64;
        let target = self.base.checked_add(next).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "slice seek overflow")
        })?;
        self.inner.seek(SeekFrom::Start(target))?;
        self.pos = next;
        Ok(self.pos)
    }
}

fn jpeg_self_orientation_from_reader<R: std::io::BufRead + Seek>(reader: &mut R) -> Option<u32> {
    let exif = exif::Reader::new().read_from_container(reader).ok()?;
    exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
        .and_then(|f| f.value.get_uint(0))
        .filter(|o| matches!(o, 2..=8))
}

fn jpeg_dims_and_orientation(bytes: &[u8]) -> Option<(u32, u32, Option<u32>)> {
    let (w, h) = image::ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg)
        .into_dimensions()
        .ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let orientation = jpeg_self_orientation_from_reader(&mut Cursor::new(bytes));
    let (ow, oh) = if orientation.is_some_and(|o| matches!(o, 5..=8)) {
        (h, w)
    } else {
        (w, h)
    };
    Some((ow, oh, orientation))
}

fn jpeg_slice_dims(file: &mut fs::File, base: u64, len: u64) -> Option<(u32, u32)> {
    if len < 2 {
        return None;
    }
    file.seek(SeekFrom::Start(base)).ok()?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic).ok()?;
    if magic != [0xFF, 0xD8] {
        return None;
    }
    let mut buf = BufReader::new(SliceReader::new(file, base, len).ok()?);
    let (w, h) = image::ImageReader::with_format(&mut buf, ImageFormat::Jpeg)
        .into_dimensions()
        .ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    buf.seek(SeekFrom::Start(0)).ok()?;
    let orientation = jpeg_self_orientation_from_reader(&mut buf);
    Some(if orientation.is_some_and(|o| matches!(o, 5..=8)) { (h, w) } else { (w, h) })
}

/// 读取嵌入在 IFD 里的独立 JPEG（JPEGInterchangeFormat 0x0201 / 0x0202）。
/// 先仅读 JPEG 头部比较面积，再只解码最大的一张可用预览。
fn extract_jpeg_interchange(source: &RawSource) -> Option<DynamicImage> {
    let mut cursor = Cursor::new(source.buf());
    let tiff = GenericTiffReader::new(&mut cursor, 0, 0, None, &[]).ok()?;
    let mut candidates: Vec<(&[u8], u64, Option<u32>)> = Vec::new();
    for chain in tiff.chains() {
        for ifd in chain.find_ifds_with_tag(ExifTag::JPEGInterchangeFormat) {
            let Some(offset) = ifd
                .get_entry(ExifTag::JPEGInterchangeFormat)
                .map(|e| e.value.force_u64(0))
            else {
                continue;
            };
            let Some(len) = ifd
                .get_entry(ExifTag::JPEGInterchangeFormatLength)
                .map(|e| e.value.force_u64(0))
            else {
                continue;
            };
            let Ok(buf) = source.subview(offset.saturating_add(ifd.base as u64), len) else {
                continue;
            };
            if !buf.starts_with(&[0xFF, 0xD8]) {
                continue;
            }
            let Some((ow, oh, orientation)) = jpeg_dims_and_orientation(buf) else {
                continue;
            };
            candidates.push((buf, ow as u64 * oh as u64, orientation));
        }
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.1));
    for (buf, _, orientation) in candidates {
        let Ok(img) = image::load_from_memory_with_format(buf, ImageFormat::Jpeg) else {
            continue;
        };
        // 独立 JPEG 若自带 EXIF 方向则按自身方向校正；无 EXIF 的内嵌预览已是显示方向，
        // 绝不能再套 RAW IFD 的方向（否则双重旋转）。
        let oriented = orientation
            .and_then(|o| crate::orientation_transform(&img, o))
            .unwrap_or(img);
        return Some(oriented);
    }
    None
}

/// 优先提取内嵌预览：SubIFD 预览 → JPEGInterchangeFormat → 根 IFD 缩略图。
/// 任一阶段长边达到 MIN_VIEWER_PREVIEW_EDGE 即短路返回，避免多余解码。
pub fn extract_embedded_preview(source: &RawSource) -> Option<DynamicImage> {
    let area = |img: &DynamicImage| img.width() as u64 * img.height() as u64;
    let mut best: Option<DynamicImage> = None;
    let decoder = rawler::get_decoder(source).ok();
    let params = RawDecodeParams::default();

    if let Some(preview) = decoder
        .as_ref()
        .and_then(|d| d.preview_image(source, &params).ok().flatten())
        .filter(|img| img.width() > 0 && img.height() > 0)
    {
        if preview.width().max(preview.height()) >= MIN_VIEWER_PREVIEW_EDGE {
            return Some(preview);
        }
        best = Some(preview);
    }

    if let Some(jpeg) = extract_jpeg_interchange(source)
        .filter(|img| img.width() > 0 && img.height() > 0)
    {
        if best.as_ref().is_none_or(|prev| area(&jpeg) > area(prev)) {
            best = Some(jpeg);
        }
        if best
            .as_ref()
            .is_some_and(|img| img.width().max(img.height()) >= MIN_VIEWER_PREVIEW_EDGE)
        {
            return best;
        }
    }

    if let Some(thumb) = decoder
        .as_ref()
        .and_then(|d| d.thumbnail_image(source, &params).ok().flatten())
        .filter(|img| img.width() > 0 && img.height() > 0)
    {
        if best.as_ref().is_none_or(|prev| area(&thumb) > area(prev)) {
            best = Some(thumb);
        }
    }
    best
}

fn ifd_dims(ifd: &IFD) -> Option<(u32, u32)> {
    let w = ifd.get_entry(TiffCommonTag::ImageWidth)?.force_u32(0);
    let h = ifd.get_entry(TiffCommonTag::ImageLength)?.force_u32(0);
    (w > 0 && h > 0).then_some((w, h))
}

fn raw_ifd_developed_dims(raw: &IFD) -> Option<(u32, u32)> {
    if raw.has_entry(DngTag::DefaultCropOrigin) {
        if let Some(size) = raw.get_entry(DngTag::DefaultCropSize) {
            if size.count() >= 2 {
                let cw = size.force_u32(0);
                let ch = size.force_u32(1);
                if cw > 0 && ch > 0 {
                    return Some((cw, ch));
                }
            }
        }
    }
    if let Some(area) = raw.get_entry(DngTag::ActiveArea) {
        if area.count() >= 4 {
            let top = area.force_u32(0);
            let left = area.force_u32(1);
            let bottom = area.force_u32(2);
            let right = area.force_u32(3);
            if right > left && bottom > top {
                return Some((right - left, bottom - top));
            }
        }
    }
    ifd_dims(raw)
}

/// 只读 TIFF/IFD 与内嵌 JPEG 头探测 DNG 显示尺寸，不解码像素、不写缓存文件。
/// 预览优先级与方向语义与 `prepare_display` 保持一致。
pub fn read_dims(path: &str) -> Result<(u32, u32), String> {
    let p = Path::new(path);
    let stamp = source_stamp(p)?;
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok((display.width, display.height));
    }
    let file = fs::File::open(p).map_err(|e| format!("打开 DNG 失败: {}", e))?;
    let mut reader = BufReader::new(file);
    let tiff = GenericTiffReader::new(&mut reader, 0, 0, None, &[])
        .map_err(|e| format!("解析 DNG 头部失败: {}", e))?;
    let mut file = reader.into_inner();

    let mut best_preview: Option<(u32, u32)> = None;
    let consider_preview = |best: &mut Option<(u32, u32)>, dims: (u32, u32)| {
        if best.is_none_or(|prev| {
            dims.0 as u64 * dims.1 as u64 > prev.0 as u64 * prev.1 as u64
        }) {
            *best = Some(dims);
        }
    };

    // 1. SubIFD 预览（与 rawler DngDecoder::preview_image 一致）
    if let Some(sub_ifds) = tiff.root_ifd().get_sub_ifd_all(TiffCommonTag::SubIFDs) {
        if let Some(dims) = sub_ifds
            .iter()
            .find(|ifd| {
                ifd.get_entry(TiffCommonTag::NewSubFileType)
                    .map(|e| e.force_u32(0))
                    == Some(1)
            })
            .and_then(ifd_dims)
        {
            if dims.0.max(dims.1) >= MIN_VIEWER_PREVIEW_EDGE {
                return Ok(dims);
            }
            consider_preview(&mut best_preview, dims);
        }
    }

    // 2. JPEGInterchangeFormat 独立内嵌 JPEG（只读头 + 自身 EXIF 方向）
    for chain in tiff.chains() {
        for ifd in chain.find_ifds_with_tag(ExifTag::JPEGInterchangeFormat) {
            let Some(offset) = ifd
                .get_entry(ExifTag::JPEGInterchangeFormat)
                .map(|e| e.value.force_u64(0))
            else {
                continue;
            };
            let Some(len) = ifd
                .get_entry(ExifTag::JPEGInterchangeFormatLength)
                .map(|e| e.value.force_u64(0))
            else {
                continue;
            };
            if let Some(dims) = jpeg_slice_dims(&mut file, offset.saturating_add(ifd.base as u64), len) {
                consider_preview(&mut best_preview, dims);
            }
        }
    }
    if let Some(dims) = best_preview {
        if dims.0.max(dims.1) >= MIN_VIEWER_PREVIEW_EDGE {
            return Ok(dims);
        }
    }

    // 3. 根 IFD 缩略图（与 rawler DngDecoder::thumbnail_image 一致）
    if tiff
        .root_ifd()
        .get_entry(TiffCommonTag::NewSubFileType)
        .map(|e| e.force_u16(0))
        == Some(1)
    {
        if let Some(dims) = ifd_dims(tiff.root_ifd()) {
            consider_preview(&mut best_preview, dims);
            if let Some(best) = best_preview {
                if best.0.max(best.1) >= MIN_VIEWER_PREVIEW_EDGE {
                    return Ok(best);
                }
            }
        }
    }

    // 4. 完整 RAW 显影尺寸（与 rawler DngDecoder::get_raw_ifd + Orientation 一致）
    let raw_ifd = tiff
        .find_ifds_with_tag(TiffCommonTag::Compression)
        .into_iter()
        .find(|ifd| {
            let compression = ifd
                .get_entry(TiffCommonTag::Compression)
                .map(|e| e.force_u32(0))
                .unwrap_or(0);
            let subsampled = ifd
                .get_entry(TiffCommonTag::NewSubFileType)
                .is_some_and(|e| e.force_u32(0) & 1 != 0);
            !subsampled && matches!(compression, 1 | 7 | 8 | 0x884c | 52546)
        });
    if let Some(raw) = raw_ifd {
        if let Some((w, h)) = raw_ifd_developed_dims(raw) {
            let orientation = tiff
                .root_ifd()
                .get_entry(TiffCommonTag::Orientation)
                .map(|e| e.force_u32(0))
                .unwrap_or(1);
            return Ok(if matches!(orientation, 5..=8) { (h, w) } else { (w, h) });
        }
    }

    best_preview.ok_or_else(|| "无法读取 DNG 尺寸".to_string())
}

fn write_display_jpeg(img: &DynamicImage, stamp: &SourceStamp) -> Result<DngDisplay, String> {
    static WRITE_SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join("hive-dng-cache");
    fs::create_dir_all(&dir).map_err(|e| format!("创建 DNG 缓存目录失败: {}", e))?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    stamp.hash(&mut hasher);
    let out = dir.join(format!("dng_{:016x}.jpg", hasher.finish()));
    // 并发 warm + 翻页可能对同一 DNG 同时准备：先写唯一临时文件再改名，避免半截 JPEG。
    let tmp = dir.join(format!(
        "dng_{:016x}_{}_{}.tmp.jpg",
        hasher.finish(),
        std::process::id(),
        WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write_result = fs::File::create(&tmp).and_then(|file| {
        let mut writer = BufWriter::new(file);
        DynamicImage::ImageRgb8(img.to_rgb8())
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut writer,
                DISPLAY_JPEG_QUALITY,
            ))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        writer.flush()
    });
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("编码 DNG 显示缓存失败: {}", e));
    }
    if !out.exists() {
        fs::rename(&tmp, &out).map_err(|e| format!("保存 DNG 显示缓存失败: {}", e))?;
    } else {
        let _ = fs::remove_file(&tmp);
    }
    prune_disk_cache(&dir, &out);
    Ok(DngDisplay {
        path: out.to_string_lossy().to_string(),
        width: img.width(),
        height: img.height(),
    })
}

/// 临时目录缓存上限：按修改时间保留最新 DISK_CACHE_MAX_FILES 个文件，且总量不超过 128 MiB。
fn prune_disk_cache(dir: &Path, keep: &Path) {
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if !s.starts_with("dng_") || !s.ends_with(".jpg") || s.ends_with(".tmp.jpg") {
                return None;
            }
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

/// 主查看器用的 DNG 显示路径 + 实际位图尺寸（带源文件指纹缓存与按路径并发去重）。
pub fn prepare_display(path: &str) -> Result<DngDisplay, String> {
    let stamp = source_stamp(Path::new(path))?;
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok(display);
    }

    let path_lock = acquire_path_lock(&stamp.path);
    let _inflight = path_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(display) = lookup_display_cache(&stamp) {
        return Ok(display);
    }

    let source = RawSource::new(Path::new(path)).map_err(|e| format!("打开 DNG 失败: {}", e))?;
    let embedded = extract_embedded_preview(&source);
    let large_preview = embedded
        .as_ref()
        .filter(|img| img.width().max(img.height()) >= MIN_VIEWER_PREVIEW_EDGE);
    let img = match large_preview {
        Some(preview) => preview.clone(),
        None => match develop_raw(&source) {
            Ok((raw_img, orientation)) => {
                crate::orientation_transform(&raw_img, orientation).unwrap_or(raw_img)
            }
            // 完整显影失败时，至少还有小缩略图可看
            Err(err) => embedded.ok_or(err)?,
        },
    };
    let display = write_display_jpeg(&img, &stamp)?;

    if let Ok(mut cache) = DISPLAY_CACHE.lock() {
        cache.retain(|e| e.stamp != stamp);
        cache.push_front(CacheEntry {
            stamp,
            display: display.clone(),
        });
        // 只淘汰内存索引，磁盘文件由 prune_disk_cache 按上限回收，
        // 避免前端 uriCache 仍持有的 asset URL 立即 404。
        cache.truncate(CACHE_LIMIT);
    }
    Ok(display)
}

/// 转换管线入口：完整 RAW 显影（不旋转，交给 `process_image` 的 rotation 设置统一处理）。
/// 返回 `(图像, 是否仍需应用 EXIF 方向)`；若相机压缩格式不受支持而回退到内嵌预览，
/// 预览本身已是显示方向，调用方不应再做 EXIF 旋转。
pub fn decode_for_convert(path: &str) -> Result<(DynamicImage, bool), String> {
    let source = RawSource::new(Path::new(path)).map_err(|e| format!("打开 DNG 失败: {}", e))?;
    match develop_raw(&source) {
        Ok((img, _)) => Ok((img, true)),
        Err(err) => extract_embedded_preview(&source)
            .map(|img| (img, false))
            .ok_or_else(|| format!("{}，且无可用的内嵌预览", err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static UNIQUE: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn orientation_mapping_covers_all_eight_exif_codes() {
        assert_eq!(rawler_orientation_to_exif(Orientation::Normal), 1);
        assert_eq!(rawler_orientation_to_exif(Orientation::Unknown), 1);
        assert_eq!(rawler_orientation_to_exif(Orientation::HorizontalFlip), 2);
        assert_eq!(rawler_orientation_to_exif(Orientation::Rotate180), 3);
        assert_eq!(rawler_orientation_to_exif(Orientation::VerticalFlip), 4);
        assert_eq!(rawler_orientation_to_exif(Orientation::Transpose), 5);
        assert_eq!(rawler_orientation_to_exif(Orientation::Rotate90), 6);
        assert_eq!(rawler_orientation_to_exif(Orientation::Transverse), 7);
        assert_eq!(rawler_orientation_to_exif(Orientation::Rotate270), 8);
    }

    #[test]
    fn is_dng_accepts_case_insensitive_extension_and_rejects_others() {
        assert!(is_dng(Path::new("a.dng")));
        assert!(is_dng(Path::new("a.DNG")));
        assert!(!is_dng(Path::new("a.nef")));
        assert!(!is_dng(Path::new("a.cr2")));
        assert!(!is_dng(Path::new("a.jpg")));
    }

    struct TempDng(PathBuf);

    impl TempDng {
        fn new(label: &str, bytes: &[u8]) -> Self {
            let seq = UNIQUE.fetch_add(1, AtomicOrdering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hive-dng-test-{}-{}-{}.dng",
                std::process::id(),
                seq,
                label
            ));
            fs::write(&path, bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDng {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn srgb_test_image(w: u32, h: u32) -> image::RgbImage {
        let mut img = image::RgbImage::new(w, h);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([
                ((x * 200 / w.max(1)) % 256) as u8,
                ((y * 200 / h.max(1)) % 256) as u8,
                128,
            ]);
        }
        img
    }

    /// 构造最小合法未压缩 16-bit RGGB Bayer DNG（可选内嵌 JPEGInterchangeFormat 预览）。
    fn build_synthetic_dng(
        w: u16,
        h: u16,
        orientation: u16,
        preview_jpeg: Option<&[u8]>,
    ) -> Vec<u8> {
        let raw: Vec<u8> = (0..(w as u32 * h as u32))
            .flat_map(|i| (((i * 37) % 4000 + 50) as u16).to_le_bytes())
            .collect();
        // (tag, type, count, value_or_placeholder)
        let mut tags: Vec<(u16, u16, u32, u32)> = vec![
            (256, 4, 1, w as u32),
            (257, 4, 1, h as u32),
            (258, 3, 1, 16),
            (259, 3, 1, 1),
            (262, 3, 1, 32803),
            (273, 4, 1, 0), // StripOffsets -> patched
            (277, 3, 1, 1),
            (278, 4, 1, h as u32),
            (279, 4, 1, raw.len() as u32),
            (274, 3, 1, orientation as u32),
            (50706, 1, 4, 0x0001_0400),
            (50707, 1, 4, 0x0001_0400),
            (50710, 3, 2, 0x0002_0002),
            (33422, 1, 4, 0x0201_0100), // CFAPattern (0x828E) = [0, 1, 1, 2] (RGGB)
            (50714, 4, 1, 0),
            (50717, 4, 1, 4095),
            (50721, 10, 9, 0), // ColorMatrix1 -> patched
            (50728, 5, 3, 0),  // AsShotNeutral -> patched
            (50778, 3, 1, 21),
        ];
        if preview_jpeg.is_some() {
            tags.push((513, 4, 1, 0)); // JPEGInterchangeFormat -> patched
            tags.push((514, 4, 1, 0)); // JPEGInterchangeFormatLength -> patched
        }
        tags.sort_by_key(|t| t.0);
        let ifd_end = 8 + 2 + tags.len() * 12 + 4;
        let raw_off = ifd_end as u32;
        let matrix_off = raw_off + raw.len() as u32;
        let neutral_off = matrix_off + 72;
        let jpeg_off = neutral_off + 24;
        for t in &mut tags {
            match t.0 {
                273 => t.3 = raw_off,
                50721 => t.3 = matrix_off,
                50728 => t.3 = neutral_off,
                513 => {
                    t.3 = jpeg_off;
                    t.2 = 1;
                }
                514 => t.3 = preview_jpeg.map_or(0, |p| p.len() as u32),
                _ => {}
            }
        }
        let mut buf = Vec::with_capacity(jpeg_off as usize + preview_jpeg.map_or(0, |p| p.len()));
        buf.extend_from_slice(&[b'I', b'I', 42, 0, 8, 0, 0, 0]);
        buf.extend_from_slice(&(tags.len() as u16).to_le_bytes());
        for (tag, typ, cnt, val) in &tags {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&cnt.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        }
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&raw);
        for v in [1000i32, 0, 0, 0, 1000, 0, 0, 0, 1000] {
            buf.extend_from_slice(&v.to_le_bytes());
            buf.extend_from_slice(&1000i32.to_le_bytes());
        }
        for _ in 0..3 {
            buf.extend_from_slice(&1u32.to_le_bytes());
            buf.extend_from_slice(&1u32.to_le_bytes());
        }
        if let Some(jpeg) = preview_jpeg {
            buf.extend_from_slice(jpeg);
        }
        buf
    }

    #[test]
    fn embedded_jpeg_preview_is_not_double_rotated() {
        let mut jpeg = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(srgb_test_image(64, 40))
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .unwrap();
        let bytes = build_synthetic_dng(24, 16, 6, Some(jpeg.get_ref()));
        let file = TempDng::new("preview", &bytes);
        let source = RawSource::new(&file.0).unwrap();
        let preview = extract_embedded_preview(&source).unwrap();
        // 内嵌预览已是显示方向：RAW 的 Orientation=6 不能再旋转它
        assert_eq!((preview.width(), preview.height()), (64, 40));
    }

    #[test]
    fn embedded_preview_proxy_fallback_is_not_double_rotated() {
        let mut jpeg = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(srgb_test_image(64, 40))
            .write_to(&mut jpeg, ImageFormat::Jpeg)
            .unwrap();
        let mut bytes = build_synthetic_dng(24, 16, 6, Some(jpeg.get_ref()));
        // 保留 JPEG 预览标签，只破坏 RAW strip，强制转换代理走预览回退。
        let entries = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        let invalid_offset = bytes.len() as u32 + 1;
        for idx in 0..entries {
            let entry = 10 + idx * 12;
            if u16::from_le_bytes([bytes[entry], bytes[entry + 1]]) == 273 {
                bytes[entry + 8..entry + 12].copy_from_slice(&invalid_offset.to_le_bytes());
                break;
            }
        }
        let file = TempDng::new("preview-proxy-fallback", &bytes);
        let proxy = crate::get_proxy(file.0.to_str().unwrap()).unwrap();
        assert_eq!((proxy.0, proxy.1, proxy.2), (64, 40, 1));
        assert_eq!((proxy.3.width(), proxy.3.height()), (1200, 750));
    }

    #[test]
    fn synthetic_dng_full_develop_rotates_display_only() {
        let bytes = build_synthetic_dng(24, 16, 6, None);
        let file = TempDng::new("full", &bytes);
        let path = file.0.to_str().unwrap();

        // 转换解码：未旋转的 24×16，由 process_image 按 EXIF 方向旋转为 16×24
        let (decoded, needs_exif) = decode_for_convert(path).unwrap();
        assert!(needs_exif);
        assert_eq!((decoded.width(), decoded.height()), (24, 16));
        let mut opts = crate::ConvertOptions {
            rotation: "exif".to_string(),
            resize_mode: "none".to_string(),
            width: None,
            height: None,
            pad_color: None,
            format: "png".to_string(),
            lossless: false,
            quality: None,
            prefix: String::new(),
        };
        assert_eq!(crate::process_image(path, &opts).unwrap().width(), 16);
        assert_eq!(crate::process_image(path, &opts).unwrap().height(), 24);

        // 主查看器：小 RAW（无 ≥1200px 预览）走完整显影 + 方向校正
        let display = prepare_display(path).unwrap();
        assert_eq!((display.width, display.height), (16, 24));
        let cached = image::open(&display.path).unwrap();
        assert_eq!((cached.width(), cached.height()), (16, 24));
        // 命中内存缓存返回同一路径；磁盘文件被回收后则自动重建
        assert_eq!(prepare_display(path).unwrap().path, display.path);
        fs::remove_file(&display.path).unwrap();
        let rebuilt = prepare_display(path).unwrap();
        assert_eq!(rebuilt.path, display.path);
        assert!(Path::new(&rebuilt.path).is_file());

        // 显式 cw90 不应叠加 EXIF 自动旋转
        opts.rotation = "cw90".to_string();
        let explicit = crate::process_image(path, &opts).unwrap();
        assert_eq!((explicit.width(), explicit.height()), (16, 24));
    }

    #[test]
    fn display_cache_invalidates_when_source_changes() {
        let bytes_a = build_synthetic_dng(20, 12, 1, None);
        let bytes_b = build_synthetic_dng(28, 12, 1, None);
        let file = TempDng::new("mutate", &bytes_a);
        let path = file.0.to_str().unwrap();
        let first = prepare_display(path).unwrap();
        assert_eq!((first.width, first.height), (20, 12));

        fs::write(&file.0, &bytes_b).unwrap();
        // Windows 上某些文件系统 mtime 粒度较粗，显式推进 mtime 确保指纹变化
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        filetime_set(&file.0, future);
        let second = prepare_display(path).unwrap();
        assert_eq!((second.width, second.height), (28, 12));
        assert_ne!(first.path, second.path);
    }

    fn filetime_set(path: &Path, mtime: std::time::SystemTime) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        let times = fs::FileTimes::new().set_modified(mtime);
        file.set_times(times).unwrap();
    }

    #[test]
    fn dng_decode_and_image_dims_work_via_content_sniffing() {
        // 伪装成 .jpg 的 DNG：image_dims 与 decode_image 按内容识别，不依赖扩展名
        let bytes = build_synthetic_dng(24, 16, 6, None);
        let seq = UNIQUE.fetch_add(1, AtomicOrdering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hive-dng-misnamed-{}-{}.jpg",
            std::process::id(),
            seq
        ));
        fs::write(&path, &bytes).unwrap();
        let p = path.to_str().unwrap();
        let dims = tauri::async_runtime::block_on(crate::image_dims(p.to_string())).unwrap();
        assert_eq!(dims, (16, 24));
        let decoded = crate::decode_image(p).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (24, 16));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn read_dims_matches_display_without_populating_cache() {
        let bytes = build_synthetic_dng(24, 16, 6, None);
        let file = TempDng::new("dims-raw", &bytes);
        let path = file.0.to_str().unwrap();
        let stamp = source_stamp(&file.0).unwrap();
        assert_eq!(read_dims(path).unwrap(), (16, 24));
        assert!(lookup_display_cache(&stamp).is_none());

        let mut large_jpeg = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(srgb_test_image(1200, 800))
            .write_to(&mut large_jpeg, ImageFormat::Jpeg)
            .unwrap();
        let preview_bytes = build_synthetic_dng(24, 16, 6, Some(large_jpeg.get_ref()));
        let preview_file = TempDng::new("dims-preview", &preview_bytes);
        assert_eq!(
            read_dims(preview_file.0.to_str().unwrap()).unwrap(),
            (1200, 800)
        );
    }

    #[test]
    fn prepare_display_concurrent_same_path_returns_same_result() {
        let bytes = build_synthetic_dng(24, 16, 6, None);
        let file = TempDng::new("concurrent", &bytes);
        let path_a = file.0.to_str().unwrap().to_string();
        let path_b = path_a.clone();
        let t1 = std::thread::spawn(move || prepare_display(&path_a));
        let t2 = std::thread::spawn(move || prepare_display(&path_b));
        let r1 = t1.join().unwrap().unwrap();
        let r2 = t2.join().unwrap().unwrap();
        assert_eq!(r1, r2);
        assert_eq!((r1.width, r1.height), (16, 24));
    }

    #[test]
    fn malformed_dng_returns_err_without_panic() {
        for (label, bytes) in [
            ("empty", &[][..]),
            ("short", &b"II*\0\x08"[..]),
            ("garbage", &[0xA5; 128][..]),
        ] {
            let file = TempDng::new(label, bytes);
            assert!(decode_for_convert(file.0.to_str().unwrap()).is_err());
            assert!(prepare_display(file.0.to_str().unwrap()).is_err());
            assert!(read_dims(file.0.to_str().unwrap()).is_err());
        }
        let truncated = TempDng::new("truncated", &build_synthetic_dng(24, 16, 1, None)[..64]);
        assert!(decode_for_convert(truncated.0.to_str().unwrap()).is_err());
    }

    #[test]
    fn rec2020_rewrite_is_equivalent_after_normalize() {
        use rawler::imgop::xyz::SRGB_TO_XYZ_D65;
        // 典型非平凡相机 XYZ→cam 矩阵（非对角、行和不为 1）
        let m: [[f32; 3]; 3] = [
            [0.6490, -0.1760, -0.0600],
            [-0.0650, 0.6860, -0.0950],
            [0.0210, 0.1930, 0.4780],
        ];
        let m_prime = rewrite_xyz_to_cam_for_rec2020(m);
        let via_raw_develop = normalized_cam_to_target(m_prime, SRGB_TO_XYZ_D65);
        let direct_rec2020 = normalized_cam_to_target(m, REC2020_TO_XYZ);
        for i in 0..3 {
            for j in 0..3 {
                assert!(
                    (via_raw_develop[i][j] - direct_rec2020[i][j]).abs() < 1e-5,
                    "[{i}][{j}]: {} vs {}",
                    via_raw_develop[i][j],
                    direct_rec2020[i][j]
                );
            }
        }
        // 确认目标色域确实不同于 sRGB（矩阵不是恒等变换）
        let srgb_default = normalized_cam_to_target(m, SRGB_TO_XYZ_D65);
        assert!((via_raw_develop[0][0] - srgb_default[0][0]).abs() > 1e-3);

        // 非 D65 光源先走 Bradford，再改写，同样满足等价关系
        let raw_matrix: Vec<f32> = m.iter().flat_map(|r| r.to_vec()).collect();
        let d65 = d65_xyz_to_cam(Illuminant::A, &raw_matrix).unwrap();
        let d65_prime = rewrite_xyz_to_cam_for_rec2020(d65);
        let via_adapter = normalized_cam_to_target(d65_prime, SRGB_TO_XYZ_D65);
        let direct_a = normalized_cam_to_target(d65, REC2020_TO_XYZ);
        for i in 0..3 {
            for j in 0..3 {
                assert!((via_adapter[i][j] - direct_a[i][j]).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn rec2020_rewrite_keeps_four_component_matrix_rows() {
        let rows = [
            0.65, -0.17, -0.06, -0.06, 0.68, -0.09, 0.02, 0.19, 0.47, 0.03, 0.05, 0.12,
        ];
        let rewritten = rewrite_xyz_to_cam_rows_for_rec2020(&rows).unwrap();
        assert_eq!(rewritten.len(), rows.len());
        for (row, expected) in rows.chunks_exact(3).zip(rewritten.chunks_exact(3)) {
            let direct = rewrite_xyz_to_cam_row_for_rec2020([row[0], row[1], row[2]]);
            for i in 0..3 {
                assert!((expected[i] - direct[i]).abs() < 1e-6);
            }
        }
        assert!(rewrite_xyz_to_cam_rows_for_rec2020(&rows[..9]).is_some());
        assert!(rewrite_xyz_to_cam_rows_for_rec2020(&rows[..6]).is_none());
    }

    #[test]
    fn develop_raw_rec2020_on_synthetic_dng_succeeds() {
        let bytes = build_synthetic_dng(24, 16, 6, None);
        let file = TempDng::new("rec2020", &bytes);
        let source = RawSource::new(&file.0).unwrap();
        let (img, orientation) = develop_raw_rec2020(&source).unwrap();
        assert_eq!(orientation, 6);
        assert_eq!((img.width(), img.height()), (24, 16));
        assert!(matches!(
            img,
            DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgba16(_)
        ));
    }

    /// 本地样本测试：CI 无 frame_02.dng，默认忽略；本地用 `cargo test -- --ignored` 运行。
    #[test]
    #[ignore]
    fn sample_frame_02_dng_decodes() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../frame_02.dng");
        assert!(path.exists(), "sample missing: {}", path.display());
        let p = path.to_str().unwrap();
        let source = RawSource::new(&path).unwrap();
        let embedded = extract_embedded_preview(&source);
        println!(
            "sample embedded preview: {:?} (path taken: {})",
            embedded.as_ref().map(|i| (i.width(), i.height())),
            if embedded
                .as_ref()
                .is_some_and(|i| i.width().max(i.height()) >= MIN_VIEWER_PREVIEW_EDGE)
            {
                "embedded"
            } else {
                "full RAW develop"
            }
        );
        drop(source);

        let t0 = std::time::Instant::now();
        let display = prepare_display(p).unwrap();
        println!(
            "sample display: {}x{} in {:?} -> {}",
            display.width,
            display.height,
            t0.elapsed(),
            display.path
        );
        assert_eq!((display.width, display.height), (4080, 3056));
        assert_eq!(prepare_display(p).unwrap(), display);
        let dims = tauri::async_runtime::block_on(crate::image_dims(p.to_string())).unwrap();
        assert_eq!(dims, (4080, 3056));

        let t1 = std::time::Instant::now();
        let (img, needs_exif) = decode_for_convert(p).unwrap();
        assert!(needs_exif);
        println!(
            "sample convert decode: {}x{} in {:?}",
            img.width(),
            img.height(),
            t1.elapsed()
        );
        assert_eq!((img.width(), img.height()), (4080, 3056));
        let orientation = crate::read_orientation(p);
        let exif = crate::read_exif(p.to_string()).unwrap();
        println!(
            "sample exif orientation: {}, tags: {}",
            orientation,
            exif.len()
        );
        assert_eq!(orientation, 1);
        assert!(!exif.is_empty());
    }
}

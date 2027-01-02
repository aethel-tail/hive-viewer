//! 内存显示缓存 + `hive-mem://` 自定义协议 + 后台磁盘落盘/淘汰单线程。
//! - `prepare_jxr` / `prepare_hq` 编码完成后立即写入内存 LRU 并返回 `mem_key`，
//!   WebView2 通过 `hive-mem://` 直接从内存取回 PNG，绕过 `%TEMP%` 同步写盘、读盘与杀软扫描。
//! - 磁盘缓存落盘与淘汰异步投递到单一后台线程，避免阻塞首帧出图或并发堆积。

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, LazyLock, Mutex};

use tauri::http::{header, Request, Response, StatusCode};

const MEM_CACHE_MAX_ENTRIES: usize = 4;
const MEM_CACHE_MAX_BYTES: usize = 220 * 1024 * 1024;

struct MemEntry {
    key: String,
    mime: &'static str,
    bytes: Arc<Vec<u8>>,
}

static MEM_BLOBS: Mutex<VecDeque<MemEntry>> = Mutex::new(VecDeque::new());
static PENDING_DISK: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

static BG_TX: LazyLock<mpsc::Sender<Box<dyn FnOnce() + Send + 'static>>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send + 'static>>();
    let _ = std::thread::Builder::new()
        .name("hive-cache-bg".to_string())
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        });
    tx
});

pub(crate) fn spawn_bg<F>(job: F)
where
    F: FnOnce() + Send + 'static,
{
    let _ = BG_TX.send(Box::new(job));
}

#[cfg(test)]
pub(crate) fn flush_bg() {
    let (tx, rx) = mpsc::sync_channel::<()>(0);
    spawn_bg(move || {
        let _ = tx.send(());
    });
    let _ = rx.recv();
}

pub(crate) fn mark_disk_pending(key: &str) {
    PENDING_DISK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string());
}

pub(crate) fn clear_disk_pending(key: &str) {
    let mut pending = PENDING_DISK.lock().unwrap_or_else(|e| e.into_inner());
    pending.remove(key);
    let mut guard = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    evict_over_limits(
        &mut guard,
        MEM_CACHE_MAX_ENTRIES,
        MEM_CACHE_MAX_BYTES,
        &pending,
    );
}

pub(crate) fn is_disk_pending(key: &str) -> bool {
    PENDING_DISK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(key)
}

pub(crate) fn remove(key: &str) {
    let mut guard = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|e| e.key != key);
}

/// 缓存条目是否有效：后台落盘未完成且仍在内存 LRU 中，或磁盘文件存在且非空。
pub(crate) fn is_available(key: &str, disk_path: &Path) -> bool {
    if is_disk_pending(key) && contains(key) {
        return true;
    }
    disk_path.is_file()
        && fs::metadata(disk_path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
}

pub(crate) fn put(key: String, mime: &'static str, bytes: Arc<Vec<u8>>) {
    let pending = PENDING_DISK.lock().unwrap_or_else(|e| e.into_inner());
    if bytes.len() > MEM_CACHE_MAX_BYTES && !pending.contains(&key) {
        return;
    }
    let mut guard = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|e| e.key != key);
    guard.push_front(MemEntry { key, mime, bytes });
    evict_over_limits(
        &mut guard,
        MEM_CACHE_MAX_ENTRIES,
        MEM_CACHE_MAX_BYTES,
        &pending,
    );
}

fn evict_over_limits(
    blobs: &mut VecDeque<MemEntry>,
    max_entries: usize,
    max_bytes: usize,
    pending: &HashSet<String>,
) {
    loop {
        let total_bytes = blobs
            .iter()
            .map(|e| e.bytes.len())
            .fold(0usize, usize::saturating_add);
        if blobs.len() <= max_entries && total_bytes <= max_bytes {
            break;
        }
        let Some(idx) = blobs.iter().rposition(|e| !pending.contains(&e.key)) else {
            break;
        };
        blobs.remove(idx);
    }
}

pub(crate) fn contains(key: &str) -> bool {
    let guard = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    guard.iter().any(|e| e.key == key)
}

fn get(key: &str) -> Option<(&'static str, Arc<Vec<u8>>)> {
    let mut guard = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
    let idx = guard.iter().position(|e| e.key == key)?;
    let entry = guard.remove(idx).expect("index checked");
    let res = (entry.mime, Arc::clone(&entry.bytes));
    guard.push_front(entry);
    Some(res)
}

/// 仅允许合法的缓存文件名（无路径分隔符与 `..`），杜绝通过协议读取任意磁盘文件。
fn is_safe_cache_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.contains("..")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn disk_fallback_path(key: &str) -> Option<(PathBuf, &'static str)> {
    if !is_safe_cache_key(key) {
        return None;
    }
    let (dir_name, mime) = if key.starts_with("jxr_") && key.ends_with(".png") {
        ("hive-jxr-cache", "image/png")
    } else if key.starts_with("hq-") && key.ends_with(".png") {
        ("hive-hq-cache", "image/png")
    } else if key.starts_with("hq-") && key.ends_with(".jpg") {
        ("hive-hq-cache", "image/jpeg")
    } else {
        return None;
    };
    let path = std::env::temp_dir().join(dir_name).join(key);
    path.is_file().then_some((path, mime))
}

fn percent_decode_key(raw_path: &str) -> String {
    let trimmed = raw_path.strip_prefix('/').unwrap_or(raw_path);
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn handle_protocol_request(request: Request<Vec<u8>>) -> Response<Vec<u8>> {
    let key = percent_decode_key(request.uri().path());
    if let Some((mime, bytes)) = get(&key) {
        return ok_response(mime, bytes.as_ref().clone());
    }
    if let Some((path, mime)) = disk_fallback_path(&key) {
        if let Ok(bytes) = fs::read(&path) {
            let arc = Arc::new(bytes.clone());
            put(key, mime, arc);
            return ok_response(mime, bytes);
        }
    }
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Vec::new())
        .unwrap()
}

fn ok_response(mime: &'static str, body: Vec<u8>) -> Response<Vec<u8>> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .body(body)
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_LOCK: Mutex<()> = Mutex::new(());
    static KEY_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn unique_key(prefix: &str) -> String {
        format!(
            "{prefix}_{}_{}.png",
            std::process::id(),
            KEY_SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    #[test]
    fn safe_key_rejects_traversal_and_serves_from_ram() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(is_safe_cache_key("jxr_0123456789abcdef.png"));
        assert!(is_safe_cache_key("hq-0123456789abcdef.png"));
        assert!(!is_safe_cache_key("../secret.png"));
        assert!(!is_safe_cache_key("a/b.png"));
        assert!(!is_safe_cache_key("a\\b.png"));
        assert!(!is_safe_cache_key(""));

        let key = unique_key("jxr_mem_test");
        let payload = vec![137, 80, 78, 71, 1, 2, 3, 4];
        // 其它缓存测试并行写入时，pending 条目不会被 LRU 淘汰。
        mark_disk_pending(&key);
        put(key.clone(), "image/png", Arc::new(payload.clone()));
        assert!(contains(&key));

        let req = Request::builder()
            .uri(format!("hive-mem://localhost/{key}"))
            .body(Vec::new())
            .unwrap();
        let resp = handle_protocol_request(req);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(resp.body(), &payload);

        clear_disk_pending(&key);
        MEM_BLOBS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|e| e.key != key);
    }

    #[test]
    fn pending_entries_survive_lru_until_disk_pending_cleared() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pending_key = unique_key("jxr_pending_test");
        let payload = Arc::new(vec![137, 80, 78, 71, 9, 8, 7, 6]);
        mark_disk_pending(&pending_key);
        put(pending_key.clone(), "image/png", Arc::clone(&payload));

        let mut extra_keys = Vec::new();
        for i in 0..(MEM_CACHE_MAX_ENTRIES + 3) {
            let key = unique_key(&format!("jxr_lru_test_{i}"));
            put(key.clone(), "image/png", Arc::new(vec![i as u8; 16]));
            extra_keys.push(key);
        }

        assert!(contains(&pending_key));
        assert!(is_disk_pending(&pending_key));
        let request = Request::builder()
            .uri(format!("hive-mem://localhost/{pending_key}"))
            .body(Vec::new())
            .unwrap();
        let response = handle_protocol_request(request);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.body(), payload.as_slice());

        clear_disk_pending(&pending_key);
        assert!(!is_disk_pending(&pending_key));

        let mut blobs = MEM_BLOBS.lock().unwrap_or_else(|e| e.into_inner());
        let extra_keys = extra_keys.into_iter().collect::<HashSet<_>>();
        blobs.retain(|e| e.key != pending_key && !extra_keys.contains(&e.key));
    }

    #[test]
    fn eviction_skips_pending_and_stops_when_only_pending_remain() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut pending = HashSet::new();
        pending.insert("pending".to_string());
        let mut blobs = VecDeque::from([
            MemEntry {
                key: "pending".into(),
                mime: "image/png",
                bytes: Arc::new(vec![0; 100]),
            },
            MemEntry {
                key: "old".into(),
                mime: "image/png",
                bytes: Arc::new(vec![0; 60]),
            },
            MemEntry {
                key: "new".into(),
                mime: "image/png",
                bytes: Arc::new(vec![0; 60]),
            },
        ]);
        evict_over_limits(&mut blobs, 2, 120, &pending);
        assert_eq!(
            blobs.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
            vec!["pending"]
        );

        // 全为 pending 时即使超过字节限额也不淘汰。
        pending.insert("old".to_string());
        blobs.push_back(MemEntry {
            key: "old".into(),
            mime: "image/png",
            bytes: Arc::new(vec![0; 60]),
        });
        evict_over_limits(&mut blobs, 1, 120, &pending);
        assert_eq!(blobs.len(), 2);
        assert!(blobs.iter().any(|e| e.bytes.len() > 120 / 2));
    }
}

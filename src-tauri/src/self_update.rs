use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::select_ok;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};
use url::Url;

const DIRECT_MANIFEST_URL: &str =
    "https://github.com/aethel-tail/hive-viewer/releases/latest/download/latest.json";
const MIRROR_PREFIXES: [&str; 3] = [
    "https://gh-proxy.com/",
    "https://ghfast.top/",
    "https://ghproxy.net/",
];
const RELEASE_ARTIFACT_PREFIX: &str = "/aethel-tail/hive-viewer/releases/download/";
const PROGRESS_EVENT: &str = "self-update-progress";

#[derive(Default)]
pub struct SelfUpdateState {
    running: AtomicBool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SelfUpdateProgress {
    phase: &'static str,
    version: Option<String>,
    downloaded: u64,
    total: u64,
    error: Option<String>,
}

fn emit_progress(app: &AppHandle, progress: SelfUpdateProgress) {
    if let Err(e) = app.emit(PROGRESS_EVENT, progress) {
        eprintln!("emit {PROGRESS_EVENT} failed: {e}");
    }
}

fn direct_manifest_url() -> Url {
    Url::parse(DIRECT_MANIFEST_URL).expect("valid direct manifest URL")
}

fn mirror_manifest_url(prefix: &str) -> Url {
    Url::parse(&format!("{prefix}{DIRECT_MANIFEST_URL}")).expect("valid mirror manifest URL")
}

/// 只允许代理本仓库 GitHub Release 下的安装包，拒绝任意主机/仓库/端口/查询参数。
fn is_allowed_release_artifact(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(rest) = url.path().strip_prefix(RELEASE_ARTIFACT_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('/');
    let tag = parts.next().unwrap_or("");
    let file = parts.next().unwrap_or("");
    !tag.is_empty() && !file.is_empty() && parts.next().is_none()
}

fn mirror_artifact_url(prefix: &str, original: &Url) -> Result<Url, String> {
    if !is_allowed_release_artifact(original) {
        return Err(format!("更新清单包含非本项目的下载地址: {original}"));
    }
    Url::parse(&format!("{prefix}{original}")).map_err(|e| format!("无效的镜像下载地址: {e}"))
}

/// 只给「连接 / 单次读取停滞」设上限，不给整个请求设总时长：
/// Update::download 会继承 configure_client，大安装包只要持续有数据就不会被总超时打断。
async fn check_endpoint(app: &AppHandle, endpoint: Url) -> Result<Option<Update>, String> {
    let updater = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|e| e.to_string())?
        .configure_client(|client| {
            client
                .connect_timeout(Duration::from_secs(8))
                .read_timeout(Duration::from_secs(15))
        })
        .build()
        .map_err(|e| e.to_string())?;
    let mut update = match tokio::time::timeout(Duration::from_secs(12), updater.check()).await {
        Ok(Ok(update)) => update,
        Ok(Err(e)) => return Err(e.to_string()),
        Err(_) => return Err("检查更新超时".to_string()),
    };
    if let Some(ref mut update) = update {
        // UpdaterBuilder::timeout 会同时套到下载正文上；这里只保留 connect/read 超时。
        update.timeout = None;
    }
    Ok(update)
}

async fn probe_mirror(app: &AppHandle, prefix: &str) -> Result<Option<Update>, String> {
    let Some(mut update) = check_endpoint(app, mirror_manifest_url(prefix)).await? else {
        return Ok(None);
    };
    update.download_url = mirror_artifact_url(prefix, &update.download_url)?;
    Ok(Some(update))
}

fn mirror_prefix_for_url(url: &Url) -> Option<&'static str> {
    let raw = url.as_str();
    MIRROR_PREFIXES
        .iter()
        .copied()
        .find(|prefix| raw.starts_with(*prefix))
}

fn candidate_mirrors(skip: &[&str]) -> Vec<&'static str> {
    MIRROR_PREFIXES
        .iter()
        .copied()
        .filter(|prefix| !skip.contains(prefix))
        .collect()
}

async fn probe_first_mirror(app: &AppHandle, skip: &[&str]) -> Result<Option<Update>, String> {
    let candidates = candidate_mirrors(skip);
    if candidates.is_empty() {
        return Err("没有可用的 GitHub 镜像".to_string());
    }
    let probes = candidates
        .into_iter()
        .map(|prefix| Box::pin(probe_mirror(app, prefix)));
    match select_ok(probes).await {
        Ok((update, _)) => Ok(update),
        Err(err) => Err(format!("所有 GitHub 镜像均不可用: {err}")),
    }
}

/// 先查 GitHub 直连；直连清单不可达时并发探测镜像，第一个返回有效项目清单的镜像胜出。
async fn fetch_update(app: &AppHandle) -> Result<Option<Update>, String> {
    match check_endpoint(app, direct_manifest_url()).await {
        Ok(update) => Ok(update),
        Err(direct_err) => probe_first_mirror(app, &[])
            .await
            .map_err(|mirror_err| format!("GitHub 直连失败（{direct_err}）；{mirror_err}")),
    }
}

async fn download_with_progress(app: &AppHandle, update: &Update) -> Result<Vec<u8>, String> {
    let version = update.version.clone();
    let downloaded = AtomicU64::new(0);
    let total = AtomicU64::new(0);
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    let emit = |app: &AppHandle, downloaded: u64, total: u64| {
        emit_progress(
            app,
            SelfUpdateProgress {
                phase: "downloading",
                version: Some(version.clone()),
                downloaded,
                total,
                error: None,
            },
        );
    };
    emit(app, 0, 0);

    update
        .download(
            |len, content_length| {
                let done = downloaded.fetch_add(len as u64, Ordering::Relaxed) + len as u64;
                let total_bytes = content_length.unwrap_or(0);
                total.store(total_bytes, Ordering::Relaxed);
                if last_emit.elapsed() >= Duration::from_millis(100) {
                    last_emit = Instant::now();
                    emit(app, done, total_bytes);
                }
            },
            || {
                emit(
                    app,
                    downloaded.load(Ordering::Relaxed),
                    total.load(Ordering::Relaxed),
                )
            },
        )
        .await
        .map_err(|e| e.to_string())
}

/// 并发探测选出首个可用镜像（跳过已失败的镜像）；若下载中断或验签失败，再逐个尝试其余镜像。
async fn download_from_mirrors(
    app: &AppHandle,
    skip_prefix: Option<&str>,
) -> Result<(Update, Vec<u8>), String> {
    let mut tried: Vec<&str> = skip_prefix.into_iter().collect();
    let Some(first) = probe_first_mirror(app, &tried).await? else {
        return Err("镜像未提供可用新版本".to_string());
    };
    let first_prefix = mirror_prefix_for_url(&first.download_url)
        .expect("mirror URL retains its selected prefix");
    let mut last_error = match download_with_progress(app, &first).await {
        Ok(bytes) => return Ok((first, bytes)),
        Err(error) => format!("{first_prefix}: {error}"),
    };
    tried.push(first_prefix);

    for prefix in candidate_mirrors(&tried) {
        match probe_mirror(app, prefix).await {
            Ok(Some(update)) => match download_with_progress(app, &update).await {
                Ok(bytes) => return Ok((update, bytes)),
                Err(error) => last_error = format!("{prefix}: {error}"),
            },
            Ok(None) => last_error = format!("{prefix}: 未提供可用新版本"),
            Err(error) => last_error = format!("{prefix}: {error}"),
        }
    }
    Err(format!("所有镜像下载均失败: {last_error}"))
}

async fn run_update(app: &AppHandle) -> Result<(), String> {
    emit_progress(
        app,
        SelfUpdateProgress {
            phase: "checking",
            version: None,
            downloaded: 0,
            total: 0,
            error: None,
        },
    );

    let Some(update) = fetch_update(app).await? else {
        emit_progress(
            app,
            SelfUpdateProgress {
                phase: "idle",
                version: None,
                downloaded: 0,
                total: 0,
                error: None,
            },
        );
        return Ok(());
    };

    emit_progress(
        app,
        SelfUpdateProgress {
            phase: "available",
            version: Some(update.version.clone()),
            downloaded: 0,
            total: 0,
            error: None,
        },
    );

    // 下载与安装必须使用同一份元数据，确保验签版本和实际安装包一致。
    let failed_mirror = mirror_prefix_for_url(&update.download_url);
    let (update, bytes) = match download_with_progress(app, &update).await {
        Ok(bytes) => (update, bytes),
        Err(direct_err) => download_from_mirrors(app, failed_mirror)
            .await
            .map_err(|mirror_err| format!("安装包下载失败（{direct_err}）；{mirror_err}"))?,
    };

    emit_progress(
        app,
        SelfUpdateProgress {
            phase: "installing",
            version: Some(update.version.clone()),
            downloaded: bytes.len() as u64,
            total: bytes.len() as u64,
            error: None,
        },
    );
    update.install(bytes).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn check_self_update(app: AppHandle) -> Result<Option<String>, String> {
    let state = app.state::<SelfUpdateState>();
    if state.running.load(Ordering::Acquire) {
        return Ok(None);
    }
    emit_progress(
        &app,
        SelfUpdateProgress {
            phase: "checking",
            version: None,
            downloaded: 0,
            total: 0,
            error: None,
        },
    );
    match fetch_update(&app).await {
        Ok(Some(update)) => {
            let version = update.version.clone();
            emit_progress(
                &app,
                SelfUpdateProgress {
                    phase: "available",
                    version: Some(version.clone()),
                    downloaded: 0,
                    total: 0,
                    error: None,
                },
            );
            Ok(Some(version))
        }
        Ok(None) => {
            emit_progress(
                &app,
                SelfUpdateProgress {
                    phase: "idle",
                    version: None,
                    downloaded: 0,
                    total: 0,
                    error: None,
                },
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[tauri::command]
pub fn start_self_update(app: AppHandle) -> Result<(), String> {
    let state = app.state::<SelfUpdateState>();
    if state
        .running
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }

    // 下载/安装挂在 Tauri 运行时上，不随 Settings 面板关闭而取消。
    tauri::async_runtime::spawn(async move {
        let state = app.state::<SelfUpdateState>();
        if let Err(error) = run_update(&app).await {
            emit_progress(
                &app,
                SelfUpdateProgress {
                    phase: "error",
                    version: None,
                    downloaded: 0,
                    total: 0,
                    error: Some(error),
                },
            );
        }
        state.running.store(false, Ordering::Release);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        candidate_mirrors, is_allowed_release_artifact, mirror_artifact_url, mirror_manifest_url,
        mirror_prefix_for_url, DIRECT_MANIFEST_URL, MIRROR_PREFIXES,
    };
    use url::Url;

    #[test]
    fn mirror_urls_prepend_prefix_to_github_urls() {
        let original = Url::parse(
            "https://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/HiveViewer_1.5.0_x64-setup.exe",
        )
        .unwrap();
        assert_eq!(
            mirror_artifact_url("https://gh-proxy.com/", &original).unwrap().as_str(),
            "https://gh-proxy.com/https://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/HiveViewer_1.5.0_x64-setup.exe"
        );
        assert_eq!(
            mirror_manifest_url("https://ghfast.top/").as_str(),
            format!("https://ghfast.top/{DIRECT_MANIFEST_URL}")
        );
    }

    #[test]
    fn rejects_non_github_or_wrong_repo_artifacts() {
        for bad in [
            "https://example.com/aethel-tail/hive-viewer/releases/download/v1.5.0/setup.exe",
            "https://github.com/evil/hive-viewer/releases/download/v1.5.0/setup.exe",
            "https://github.com/aethel-tail/other/releases/download/v1.5.0/setup.exe",
            "https://github.com/aethel-tail/hive-viewer/releases/latest/download/setup.exe",
            "https://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/",
            "http://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/setup.exe",
            "https://github.com:8443/aethel-tail/hive-viewer/releases/download/v1.5.0/setup.exe",
            "https://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/setup.exe?x=1",
        ] {
            let url = Url::parse(bad).unwrap();
            assert!(
                !is_allowed_release_artifact(&url),
                "{bad} should be rejected"
            );
            assert!(mirror_artifact_url("https://gh-proxy.com/", &url).is_err());
        }
    }

    #[test]
    fn mirror_prefix_for_url_distinguishes_direct_and_mirrored() {
        let direct = Url::parse(
            "https://github.com/aethel-tail/hive-viewer/releases/download/v1.5.0/setup.exe",
        )
        .unwrap();
        assert_eq!(mirror_prefix_for_url(&direct), None);

        for prefix in MIRROR_PREFIXES {
            let mirrored = mirror_artifact_url(prefix, &direct).unwrap();
            assert_eq!(mirror_prefix_for_url(&mirrored), Some(prefix));
        }
    }

    #[test]
    fn candidate_mirrors_filters_skipped_prefixes() {
        assert_eq!(candidate_mirrors(&[]), MIRROR_PREFIXES.to_vec());
        assert_eq!(
            candidate_mirrors(&[MIRROR_PREFIXES[0]]),
            vec![MIRROR_PREFIXES[1], MIRROR_PREFIXES[2]]
        );
        assert_eq!(
            candidate_mirrors(&[MIRROR_PREFIXES[0], MIRROR_PREFIXES[2]]),
            vec![MIRROR_PREFIXES[1]]
        );
        assert!(candidate_mirrors(&MIRROR_PREFIXES).is_empty());
    }
}

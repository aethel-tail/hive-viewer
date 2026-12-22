import { reactive } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useViewerStore } from "@/stores/viewer";
import { t } from "@/i18n";

export type UpdatePhase =
  | "idle"
  | "checking"
  | "available"
  | "downloading"
  | "installing"
  | "error";

// 模块级响应式状态：App 与 SettingsPanel 共享，关闭/重开设置面板不会丢失下载进度
export const selfUpdate = reactive({
  phase: "idle" as UpdatePhase,
  version: "",
  downloaded: 0,
  total: 0,
  error: "",
});

interface SelfUpdateProgress {
  phase: UpdatePhase;
  version: string | null;
  downloaded: number;
  total: number;
  error: string | null;
}

let startInFlight = false;

export function openReleasePage(): void {
  invoke("open_release_page").catch((e) => console.error("Open release page failed:", e));
}

function showManualFallbackToast(message: string): void {
  const store = useViewerStore();
  store.showToast(message, { duration: 8000, action: openReleasePage });
}

// App 挂载时注册唯一进度订阅；Rust 后台任务持续推送，不依赖 Settings 是否打开
export function listenSelfUpdateProgress(): Promise<UnlistenFn> {
  return listen<SelfUpdateProgress>("self-update-progress", (event) => {
    const p = event.payload;
    selfUpdate.phase = p.phase;
    if (p.version) {
      selfUpdate.version = p.version.replace(/^v/i, "");
    } else if (p.phase === "idle" || p.phase === "checking") {
      selfUpdate.version = "";
    }
    selfUpdate.downloaded = p.downloaded;
    selfUpdate.total = p.total;
    selfUpdate.error = p.error ?? "";
    if (p.phase === "error" && p.error) {
      showManualFallbackToast(t("update.failed", { msg: p.error }));
    }
  });
}

// 检查更新：默认 silent=true（启动自动检查，失败完全静默）；手动检查时 toast 提示已是最新/失败原因
export async function checkForUpdates(opts?: { silent?: boolean }): Promise<void> {
  const silent = opts?.silent ?? true;
  if (selfUpdate.phase === "checking" || isUpdateBusy()) {
    return;
  }
  const store = useViewerStore();
  selfUpdate.phase = "checking";
  selfUpdate.error = "";
  try {
    const version = await invoke<string | null>("check_self_update");
    if (version) {
      selfUpdate.phase = "available";
      selfUpdate.version = version;
      // 点击轻提示直接在后台下载并安装，不再跳转 Release 页面
      store.showToast(t("update.available", { version }), {
        duration: 8000,
        action: () => void startSelfUpdate(),
      });
    } else {
      selfUpdate.phase = "idle";
      selfUpdate.version = "";
      if (!silent) {
        store.showToast(t("update.latest"));
      }
    }
  } catch (e) {
    const msg = String(e);
    if (silent) {
      selfUpdate.phase = "idle";
      console.debug("Update check skipped:", e);
    } else {
      selfUpdate.phase = "error";
      selfUpdate.version = "";
      selfUpdate.error = msg;
      showManualFallbackToast(t("update.failed", { msg }));
    }
  }
}

export function isUpdateBusy(): boolean {
  return startInFlight || selfUpdate.phase === "downloading" || selfUpdate.phase === "installing";
}

// 后台下载并安装（Rust 侧用 tauri-plugin-updater 验签，直连失败自动切镜像）；
// 安装会退出并重启应用，若正在批量转换先复用现有确认框，避免静默打断转换。
export async function startSelfUpdate(): Promise<void> {
  if (isUpdateBusy()) {
    return;
  }
  startInFlight = true;
  try {
    const store = useViewerStore();
    if (
      store.convertBusy &&
      !(await store.confirmConvertClose("convert.closeWhileBusyStandalone"))
    ) {
      return;
    }
    selfUpdate.error = "";
    selfUpdate.downloaded = 0;
    selfUpdate.total = 0;
    selfUpdate.phase = "checking";
    await invoke("start_self_update");
  } catch (e) {
    selfUpdate.phase = "error";
    selfUpdate.error = String(e);
    showManualFallbackToast(t("update.failed", { msg: String(e) }));
  } finally {
    startInFlight = false;
  }
}

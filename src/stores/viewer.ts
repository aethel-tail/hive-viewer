import { ref, shallowRef, reactive, computed, watch, nextTick } from "vue";
import { defineStore } from "pinia";
import { invoke, convertFileSrc } from "@tauri-apps/api/core";
import { LazyStore } from "@tauri-apps/plugin-store";
import { t, type Locale, type MessageKey } from "@/i18n";
import type { ResamplingAlgorithm } from "@/hqDownscale";
import { SerialWarmQueue } from "./serialWarmQueue";

export interface ImageFile {
  name: string;
  path: string;
}

export interface FolderContent {
  dir_path: string;
  files: ImageFile[];
}

type ZoomMode = "fit" | "width" | "custom" | "dual-ltr" | "dual-rtl";
type Size = { w: number; h: number };
type PreparedDisplayResult = { path: string; memKey?: string; width: number; height: number };
type SlideshowOrder = "loop" | "random";
type SlideshowEffect = "none" | "flip" | "fade" | "slide";
type EndReachAction = "loop" | "none" | "ask";
type Theme =
  | "system"
  | "dark"
  | "light"
  | "warm"
  | "night"
  | "forest"
  | "ocean"
  | "sakura"
  | "graphite";

// 设置面板「一般」页的默认值（重置时也以此为基准）
export const DEFAULT_GENERAL_SETTINGS = {
  allowMultipleInstances: false, // 允许多个实例
  confirmDelete: true, // 删除文件时确认
  alwaysOnTop: false, // 总在最前
  escToExit: true, // 按 Esc 退出
  shellContextMenu: true, // 右键菜单：在资源管理器中使用（仅安装版，需已注册 sparse 包）
  shellContextMenuOpen: true, // 右键菜单：打开图片
  shellContextMenuConvert: true, // 右键菜单：格式转换
  endReachAction: "loop" as EndReachAction, // 到达收尾图片时执行
  resampling: "lanczos" as ResamplingAlgorithm, // 缩放重采样算法：最近邻 / 双线性 / 双三次 / Lanczos3（默认）
  autoCheckUpdates: false, // 自动获取更新：每次启动后台静默检查 GitHub Release（默认关闭）
  theme: "system" as Theme, // 主题：跟随系统（默认）/ 黑 / 白 / 配色方案
  fontFamily: "", // 全局字体：'' = 默认链（思源 → 苹果 → 雅黑兜底，见 global.css --font-default）
  language: "zh-CN" as Locale, // 界面语言：简中 / 繁中 / EN / 日
};

// 转换对话框设置的默认值（转换设置持久化在独立的 convert-settings.json）
export type ConvertRotation = "exif" | "ccw90" | "cw90" | "rot180";
export type ConvertResizeMode = "none" | "contain" | "fit-width" | "pad" | "crop" | "stretch";
export type ConvertFormat = "avif" | "webp" | "jpg" | "png" | "bmp";
export type ConvertOutMode = "original" | "pictures" | "custom";

export const DEFAULT_CONVERT_SETTINGS = {
  rotation: "exif" as ConvertRotation,
  resizeMode: "none" as ConvertResizeMode,
  width: null as number | null,
  height: null as number | null,
  padColor: "#ffffff",
  format: "avif" as ConvertFormat,
  lossless: false,
  quality: 80,
  outMode: "original" as ConvertOutMode,
  customDir: "",
  prefix: "hive_",
};

// 转换设置的形状（持久化在 convert-settings.json，两窗口共享）
export type ConvertSettings = typeof DEFAULT_CONVERT_SETTINGS;

// 快捷键预设（小写 spec：修饰键 + 主键，如 'ctrl+r'、'arrowleft'；'digit' 表示 1~9 数字键）
export const DEFAULT_SHORTCUTS = {
  prev: "arrowleft", // 上一张图片
  next: "arrowright", // 下一张图片
  rotateCw: "ctrl+r", // 顺时针旋转
  rotateCcw: "ctrl+l", // 逆时针旋转
  fullscreen: "f11", // 全屏 / 退出全屏
  fullscreenEnter: "alt+enter", // 全屏（Alt+Enter）
  toggleExif: "tab", // 打开 / 关闭 EXIF 面板
  stopSlideshow: "ctrl+0", // 停止幻灯片播放
  slideshowSpeed: "ctrl+digit", // 幻灯片播放 1~9 秒
  sendToHiveFolder: "insert", // 发送当前图片到 图片文件夹\hive-viewer
};

// 启动快照：Rust 建窗时已从 settings.json 同步读出的主题/语言/字体（普通浏览器下不存在）。
// 在 reactive 初始化时合并、早于下方 generalSettings 的 deep watch 注册，因此不算用户编辑也不触发落盘；
// generalSettingsEdited 保持 false，后续 loadSettings 仍会以磁盘完整值覆盖（除非用户已先行修改）。
function readStartupGeneralSettings(): Partial<typeof DEFAULT_GENERAL_SETTINGS> {
  const raw = (window as { __HIVE_INITIAL_GENERAL_SETTINGS__?: unknown })
    .__HIVE_INITIAL_GENERAL_SETTINGS__;
  if (!raw || typeof raw !== "object") {
    return {};
  }
  const r = raw as Record<string, unknown>;
  const out: Partial<typeof DEFAULT_GENERAL_SETTINGS> = {};
  const themes: Theme[] = [
    "system",
    "dark",
    "light",
    "warm",
    "night",
    "forest",
    "ocean",
    "sakura",
    "graphite",
  ];
  if (typeof r.theme === "string" && (themes as string[]).includes(r.theme)) {
    out.theme = r.theme as Theme;
  }
  if (
    r.language === "zh-CN" ||
    r.language === "zh-TW" ||
    r.language === "en" ||
    r.language === "ja"
  ) {
    out.language = r.language as Locale;
  }
  if (typeof r.fontFamily === "string") {
    out.fontFamily = r.fontFamily;
  }
  return out;
}

// 只读模式：独立转换窗口只读设置，不回写 settings.json，
// 避免与主窗口的保存互相覆盖（两个 webview 各有一份模块状态，互不影响）。
let settingsReadOnly = false;
export function setSettingsReadOnly() {
  settingsReadOnly = true;
}

export const useViewerStore = defineStore("viewer", () => {
  const files = shallowRef<ImageFile[]>([]);
  const currentIndex = ref(0);
  const dataUri = ref("");
  const dataUri2 = ref(""); // 双页第二图；单页/封面/横图独占时为空
  const zoomMode = ref<ZoomMode>("fit");
  const customZoom = ref(100);

  // 当前显示组：双页时为 [head] 或 [head, head+1]（逻辑顺序，方向由组件决定）；单页为 [currentIndex]
  const groupIndices = ref<number[]>([]);

  // 缓存：图片 URL（O(1) Map LRU，按路径）与原始尺寸（reactive，不随 uriCache 淘汰，
  // 仅在切换目录/批次时整表清空，避免千图目录双页倒翻重复探测）。
  const URI_CACHE_LIMIT = 500;
  const uriCache = new Map<string, string>();
  const sizeCache = reactive<Record<string, Size>>({});

  function getUriCache(path: string): string | undefined {
    const uri = uriCache.get(path);
    if (uri !== undefined) {
      uriCache.delete(path);
      uriCache.set(path, uri);
    }
    return uri;
  }

  function setUriCache(path: string, uri: string) {
    if (uriCache.has(path)) {
      uriCache.delete(path);
    }
    uriCache.set(path, uri);
    while (uriCache.size > URI_CACHE_LIMIT) {
      const oldest = uriCache.keys().next().value;
      if (oldest !== undefined) {
        uriCache.delete(oldest);
      } else {
        break;
      }
    }
  }

  // 异步竞态守卫：连续翻页时只让最新一次 load 提交状态；
  // cacheGen 在 clearCaches 时递增，防止旧目录的预解码/探测任务回写新状态。
  let loadSeq = 0;
  const loadGeneration = ref(0);
  let cacheGen = 0;

  const JXR_WARM_AHEAD = 4;
  let jxrWarmTimer: number | undefined;

  // 后台像素预解码：限制并发与驻留数量，避免抢占当前帧解码与大图内存膨胀。
  const WARM_DECODE_CONCURRENCY = 2;
  const WARM_DECODE_MAX_KEEP = 2;
  const WARM_DECODE_DELAY_MS = 100;
  const warmDecoded = new Map<string, HTMLImageElement>();
  const warmInflight = new Set<string>();
  const warmQueue: { path: string; uri: string; seq: number; gen: number }[] = [];
  let warmActive = 0;
  // 本次调度允许进入 WebView 像素解码的 JXR 路径（紧邻前 2 张）；其余仅做后端 prepare。
  const jxrDecodePaths = new Set<string>();

  // JXR 预热串行执行，避免并发 prepare 抢占当前页资源；取消仅对未 invoke 的 pending 生效。
  const jxrWarmQueue = new SerialWarmQueue(async (path) => {
    const seq = loadSeq;
    const gen = cacheGen;
    const { uri } = await fetchAndMeasure(path);
    if (
      seq !== loadSeq ||
      gen !== cacheGen ||
      !jxrDecodePaths.has(path) ||
      warmDecoded.has(path) ||
      warmInflight.has(path) ||
      warmQueue.some((item) => item.path === path)
    ) {
      return;
    }
    warmQueue.push({ path, uri, seq, gen });
    drainWarmQueue();
  });

  // loadGeneration 在 prepare await 前递增，使已装入 back 的旧代次在新加载一开始就失去翻转资格。
  function beginLoad(): number {
    clearTimeout(jxrWarmTimer);
    jxrWarmTimer = undefined;
    jxrWarmQueue.clear();
    jxrDecodePaths.clear();
    loadGeneration.value++;
    return ++loadSeq;
  }

  // 幻灯片计时与随机顺序状态
  let timer: number | null = null;
  let shuffledBag: number[] = [];

  const store = new LazyStore("settings.json");

  const topToolbarLocked = ref(true);
  const bottomFloatingBarLocked = ref(true);
  const exifPanelVisible = ref(false);
  const topToolbarLockedEdited = ref(false);
  const bottomFloatingBarLockedEdited = ref(false);
  const exifPanelVisibleEdited = ref(false);

  // 幻灯片设置（active 不持久化）
  const slideshowActive = ref(false);
  const slideshowInterval = ref(3);
  const slideshowOrder = ref<SlideshowOrder>("loop");
  const slideshowEffect = ref<SlideshowEffect>("none");
  const slideshowIntervalEdited = ref(false);
  const slideshowOrderEdited = ref(false);
  const slideshowEffectEdited = ref(false);

  // 一般设置（设置面板「一般」页；行为均已接线：见 App.vue 与下方翻页/删除逻辑）
  const generalSettings = reactive({
    ...DEFAULT_GENERAL_SETTINGS,
    ...readStartupGeneralSettings(),
  });
  const generalSettingsEdited = ref(false);

  // 快捷键配置
  const shortcuts = reactive({ ...DEFAULT_SHORTCUTS });
  const shortcutsEdited = ref(false);

  // 转换设置存在独立的 convert-settings.json：独立转换窗口把 settings.json 设为只读
  //（setSettingsReadOnly）以避免与主窗口互相覆盖，但转换参数是它自己的数据，必须能
  // 保存并在两个窗口之间共享，所以单开一个文件；两窗口实时同步（见 applyRemoteConvertSettings）。
  const convertStore = new LazyStore("convert-settings.json");
  const convertSettings = reactive({ ...DEFAULT_CONVERT_SETTINGS });
  const convertSettingsEdited = ref(false);

  // 批量转换队列（右键菜单多选 / --convert 多路径）；空 = 主窗口里的单张转换
  const convertQueue = ref<ImageFile[]>([]);

  // 转换进行中的非持久化状态（不写任何 store 文件）：
  //  * convertBusy：有批次正在跑；主窗口对话框卸载再打开也据此阻止第二个并发批次
  //  * convertRunId：单调递增的批次序号；换批/关闭对话框时递增，让旧批的 UI 写入失效
  //  * convertNotice：被取代批次的常驻状态条（两阶段：进行中进度 → 最终汇总+失败明细）
  const convertBusy = ref(false);
  const convertRunId = ref(0);
  const convertNotice = ref<{ text: string; tone: "info" | "error" } | null>(null);

  // 转换进行中关闭对话框/窗口前弹一次原生确认；空闲时直接放行。
  // messageKey 由调用方区分：关闭对话框（后台继续）vs 关闭窗口（中止剩余转换）。
  async function confirmConvertClose(
    messageKey: MessageKey = "convert.closeWhileBusy",
  ): Promise<boolean> {
    if (!convertBusy.value) {
      return true;
    }
    return askNative(t(messageKey), t("common.yes"), t("common.cancel"), "warning");
  }

  // 轻提示（如缩放比例）；带 action 时提示可点击（用于更新提示 → 打开 Release 页面）
  const toast = reactive<{
    text: string;
    seq: number;
    action: (() => void) | null;
    duration: number;
  }>({ text: "", seq: 0, action: null, duration: 1200 });
  function showToast(text: string, opts?: { action?: () => void; duration?: number }) {
    toast.text = text;
    toast.action = opts?.action ?? null;
    toast.duration = opts?.duration ?? 1200;
    toast.seq++;
  }

  // 原生模态询问（标题为应用名）；kind: info/warning/error
  async function askNative(
    message: string,
    okLabel: string,
    cancelLabel: string,
    kind = "info",
  ): Promise<boolean> {
    try {
      return await invoke<boolean>("ask_confirm", { message, okLabel, cancelLabel, kind });
    } catch (e) {
      console.error("ask_confirm failed:", e);
      return false;
    }
  }

  // 注册/注销 Windows 11 右键菜单 sparse 包（仅安装版有效）；失败只提示，不阻断设置
  async function setShellContextMenu(enabled: boolean) {
    try {
      await invoke("set_shell_context_menu", { enabled });
    } catch (e) {
      console.error("set_shell_context_menu failed:", e);
      showToast(t("settings.context.error", { msg: String(e) }));
    }
  }

  // 手动翻页到达首/尾时的策略（endReachAction）：
  // loop → 允许回绕；none → toast 并停在原地；ask → 原生询问。
  // 返回 true 表示允许回绕（调用方执行跳转），false 表示不翻页。
  async function boundaryDecision(dir: "prev" | "next"): Promise<boolean> {
    const act = generalSettings.endReachAction;
    if (act === "loop") {
      return true;
    }
    if (act === "none") {
      showToast(dir === "next" ? t("message.atEnd") : t("message.atStart"));
      return false;
    }
    return askNative(
      dir === "next" ? t("message.loopEnd") : t("message.loopStart"),
      t("common.yes"),
      t("common.no"),
    );
  }

  const currentFile = computed(() => files.value[currentIndex.value]);
  const isDual = computed(() => zoomMode.value === "dual-ltr" || zoomMode.value === "dual-rtl");
  const isRtl = computed(() => zoomMode.value === "dual-rtl");

  function isLandscape(s: Size | undefined): boolean {
    return !!s && s.w >= s.h;
  }

  // 读取图片尺寸：优先让后端只读文件头（含 EXIF 方向校正），
  // 避免为了量尺寸把整图解码一遍；DNG 在 image_dims 内复用 prepare_dng 的显示位图尺寸；
  // 后端失败时回退到 <img> 探测。
  async function measure(uri: string, path: string): Promise<Size> {
    const cached = sizeCache[path];
    if (cached) {
      return cached;
    }
    try {
      const [w, h] = await invoke<[number, number]>("image_dims", { path });
      const s = { w, h };
      sizeCache[path] = s;
      return s;
    } catch (e) {
      console.error("image_dims failed, falling back to <img>:", e);
      return measureViaImg(uri, path);
    }
  }

  function measureViaImg(uri: string, path: string): Promise<Size> {
    return new Promise<Size>((resolve) => {
      const img = new Image();
      img.onload = () => {
        const s = { w: img.naturalWidth, h: img.naturalHeight };
        sizeCache[path] = s;
        resolve(s);
      };
      img.onerror = () => {
        const s = { w: 0, h: 0 };
        sizeCache[path] = s;
        resolve(s);
      };
      img.src = uri;
    });
  }

  function isDngPath(path: string): boolean {
    return /\.dng$/i.test(path);
  }

  function isJxrPath(path: string): boolean {
    return /\.jxr$/i.test(path);
  }

  // 取可加载 URL（普通格式走 asset 协议，JXR 优先走 hive-mem 内存直出，免落盘阻塞与 base64 IPC），并确保 sizeCache 有该图尺寸。
  // DNG 走 prepare_dng 生成缓存 JPEG；JXR 走 prepare_jxr 直出全分辨率 PQ16/RGBA8 PNG，
  // 两者都返回实际位图尺寸并写入同一组 uriCache/sizeCache，后续双页、缩放、幻灯片、hqDownscale 与普通格式一致。
  // 每次进入都询问后端（命中后端 LRU 仅一次轻量 IPC），以便磁盘缓存回收后自愈、源文件改动后自动失效。
  async function fetchAndMeasure(path: string): Promise<{ uri: string; size: Size }> {
    const prepareCommand = isDngPath(path) ? "prepare_dng" : isJxrPath(path) ? "prepare_jxr" : null;
    if (prepareCommand) {
      const res = await invoke<PreparedDisplayResult>(prepareCommand, { path });
      const uri = res.memKey ? convertFileSrc(res.memKey, "hive-mem") : convertFileSrc(res.path);
      const size = { w: res.width, h: res.height };
      setUriCache(path, uri);
      sizeCache[path] = size;
      return { uri, size };
    }
    let uri = getUriCache(path);
    if (!uri) {
      uri = convertFileSrc(path);
      setUriCache(path, uri);
    }
    const size = await measure(uri, path);
    return { uri, size };
  }

  // 单页加载（fit/width/custom 用）
  async function loadImage(path: string) {
    const seq = beginLoad();
    try {
      const { uri } = await fetchAndMeasure(path);
      if (seq !== loadSeq) {
        return;
      }
      dataUri.value = uri;
      dataUri2.value = "";
      groupIndices.value = [currentIndex.value];

      scheduleWarmIndices(
        Array.from({ length: JXR_WARM_AHEAD }, (_, i) => currentIndex.value + 1 + i),
      );
    } catch (e) {
      console.error("Load failed:", e);
    }
  }

  // 双页组加载：从 head 起按 D1=b 规则决定本组 1 或 2 张。
  // 规则：封面(0)单放；横图(w>=h)独占；竖图+下一竖图成双；竖图+横图/无下一张 → 当前单放。
  async function loadGroup(head: number) {
    const seq = beginLoad();
    const len = files.value.length;
    if (len === 0) {
      return;
    }
    head = Math.max(0, Math.min(head, len - 1));

    try {
      const a = files.value[head];
      const aRes = await fetchAndMeasure(a.path);
      if (seq !== loadSeq) {
        return;
      }

      let group: number[] = [head];
      let uri2 = "";

      if (!isLandscape(aRes.size) && head + 1 < len) {
        const b = files.value[head + 1];
        const bRes = await fetchAndMeasure(b.path);
        if (seq !== loadSeq) {
          return;
        }
        if (!isLandscape(bRes.size)) {
          group = [head, head + 1];
          uri2 = bRes.uri;
        }
        // 若 b 为横图：当前 a 单放，b 留给下一组独占
      }

      currentIndex.value = head;
      groupIndices.value = group;
      dataUri.value = aRes.uri;
      dataUri2.value = uri2;

      const nextHead = head + group.length;
      scheduleWarmIndices(Array.from({ length: JXR_WARM_AHEAD }, (_, i) => nextHead + i));
    } catch (e) {
      console.error("Load group failed:", e);
    }
  }

  function drainWarmQueue() {
    while (warmActive < WARM_DECODE_CONCURRENCY && warmQueue.length > 0) {
      const item = warmQueue.shift()!;
      if (
        item.gen !== cacheGen ||
        item.seq !== loadSeq ||
        warmDecoded.has(item.path) ||
        warmInflight.has(item.path)
      ) {
        continue;
      }
      warmActive++;
      warmInflight.add(item.path);
      const img = new Image();
      img.crossOrigin = "anonymous";
      img.decoding = "async";
      img.src = item.uri;
      img
        .decode()
        .then(() => {
          if (item.gen !== cacheGen || item.seq !== loadSeq) {
            return;
          }
          if (warmDecoded.has(item.path)) {
            warmDecoded.delete(item.path);
          }
          warmDecoded.set(item.path, img);
          while (warmDecoded.size > WARM_DECODE_MAX_KEEP) {
            const oldest = warmDecoded.keys().next().value;
            if (oldest !== undefined) {
              warmDecoded.delete(oldest);
            } else {
              break;
            }
          }
        })
        .catch(() => {})
        .finally(() => {
          warmInflight.delete(item.path);
          warmActive--;
          drainWarmQueue();
        });
    }
  }

  function scheduleWarmIndices(indices: number[]) {
    const seq = loadSeq;
    const gen = cacheGen;
    clearTimeout(jxrWarmTimer);
    jxrWarmTimer = undefined;
    jxrWarmQueue.clear();

    const paths = indices
      .map((i) => files.value[i]?.path)
      .filter((p): p is string => p !== undefined);
    const jxrPaths = paths
      .filter((p) => isJxrPath(p) && !warmDecoded.has(p))
      .slice(0, JXR_WARM_AHEAD);
    jxrDecodePaths.clear();
    for (const p of jxrPaths.slice(0, WARM_DECODE_MAX_KEEP)) {
      jxrDecodePaths.add(p);
    }
    if (jxrPaths.length > 0) {
      jxrWarmTimer = window.setTimeout(() => {
        jxrWarmTimer = undefined;
        if (seq !== loadSeq || gen !== cacheGen) {
          return;
        }
        jxrWarmQueue.replace(jxrPaths);
      }, 150);
    }

    for (const p of paths.filter((p) => !isDngPath(p) && !isJxrPath(p)).slice(0, 2)) {
      warm(p);
    }
  }

  function warm(path: string) {
    const seq = loadSeq;
    const gen = cacheGen;
    fetchAndMeasure(path)
      .then(({ uri }) => {
        if (isDngPath(path)) {
          return;
        }
        if (gen !== cacheGen || seq !== loadSeq) {
          return;
        }
        const cached = warmDecoded.get(path);
        if (cached) {
          warmDecoded.delete(path);
          warmDecoded.set(path, cached);
          return;
        }
        if (warmInflight.has(path)) {
          return;
        }
        window.setTimeout(() => {
          if (
            gen !== cacheGen ||
            seq !== loadSeq ||
            warmDecoded.has(path) ||
            warmInflight.has(path) ||
            warmQueue.some((item) => item.path === path)
          ) {
            return;
          }
          warmQueue.push({ path, uri, seq, gen });
          drainWarmQueue();
        }, WARM_DECODE_DELAY_MS);
      })
      .catch(() => {});
  }

  async function openFile() {
    try {
      const result = await invoke<FolderContent>("open_file");
      files.value = result.files;
      currentIndex.value = 0;
      groupIndices.value = [];
      clearCaches();
      zoomMode.value = "fit";
      if (result.files.length > 0) {
        await loadImage(result.files[0].path);
      }
    } catch (e) {
      console.error("Open file failed:", e);
    }
  }

  async function openImageByPath(path: string) {
    try {
      const result = await invoke<FolderContent>("open_path", { path });
      files.value = result.files;
      currentIndex.value = result.files.findIndex((f) => f.path === path);
      if (currentIndex.value === -1) {
        currentIndex.value = 0;
      }
      groupIndices.value = [];
      clearCaches();
      zoomMode.value = "fit";
      if (result.files.length > 0) {
        await loadImage(result.files[currentIndex.value].path);
      }
    } catch (e) {
      console.error("Open path failed:", e);
    }
  }

  async function openFolder() {
    try {
      const result = await invoke<FolderContent>("open_folder");
      files.value = result.files;
      currentIndex.value = 0;
      groupIndices.value = [];
      clearCaches();
      zoomMode.value = "fit";
      if (result.files.length > 0) {
        await loadImage(result.files[0].path);
      } else {
        // 空文件夹：清掉上一张图回到占位页，并提示
        dataUri.value = "";
        dataUri2.value = "";
        showToast(t("message.noImages"));
      }
    } catch (e) {
      console.error("Open folder failed:", e);
    }
  }

  // 右键菜单多选 / --convert 多路径：以这批路径作为队列和当前文件列表，
  // 转换对话框只显示第一张的预览，但会依次转换整批。
  async function openConvertBatch(paths: string[]) {
    const list = paths.map((p) => ({ name: p.split(/[\\/]/).pop() || p, path: p }));
    if (list.length === 0) {
      return;
    }
    convertQueue.value = list;
    files.value = list;
    currentIndex.value = 0;
    groupIndices.value = [];
    clearCaches();
    zoomMode.value = "fit";
    await loadImage(list[0].path);
  }

  // 空批次（--convert 无有效路径 / --convert-list 丢失或不可读）：清空队列回到无目标状态。
  // 复用转换窗口时必须先清，否则错误面板会顶着上一批的标题（如「转换格式 - 3 张」）。
  function clearConvertBatch() {
    convertQueue.value = [];
    files.value = [];
    currentIndex.value = 0;
    groupIndices.value = [];
    dataUri.value = "";
    dataUri2.value = "";
    clearCaches();
  }

  function clearCaches() {
    cacheGen++;
    clearTimeout(jxrWarmTimer);
    jxrWarmTimer = undefined;
    jxrWarmQueue.clear();
    jxrDecodePaths.clear();
    uriCache.clear();
    for (const k of Object.keys(sizeCache)) {
      delete sizeCache[k];
    }
    warmDecoded.clear();
    warmQueue.length = 0;
  }

  function evictCachePaths(paths: string[]) {
    const removed = new Set(paths);
    for (const path of removed) {
      uriCache.delete(path);
      delete sizeCache[path];
      warmDecoded.delete(path);
    }
    for (let i = warmQueue.length - 1; i >= 0; i--) {
      if (removed.has(warmQueue[i].path)) {
        warmQueue.splice(i, 1);
      }
    }
  }

  // 单页翻页：越界时按 endReachAction 决定回绕/停留/询问；返回 null = 不翻页
  async function boundaryIndex(dir: "prev" | "next"): Promise<number | null> {
    const len = files.value.length;
    if (len === 0) {
      return null;
    }
    const cur = currentIndex.value;
    if (dir === "next" && cur < len - 1) {
      return cur + 1;
    }
    if (dir === "prev" && cur > 0) {
      return cur - 1;
    }
    return (await boundaryDecision(dir)) ? (dir === "next" ? 0 : len - 1) : null;
  }

  async function goPrev() {
    if (files.value.length === 0) {
      return;
    }
    if (isDual.value) {
      if (await goPrevDual()) {
        resetSlideshowTimer();
      }
    } else {
      const nxt = await boundaryIndex("prev");
      if (nxt === null) {
        return;
      }
      currentIndex.value = nxt;
      await loadImage(files.value[nxt].path);
      resetSlideshowTimer();
    }
  }

  async function goNext() {
    if (files.value.length === 0) {
      return;
    }
    if (isDual.value) {
      if (await goNextDual()) {
        resetSlideshowTimer();
      }
    } else {
      const nxt = await boundaryIndex("next");
      if (nxt === null) {
        return;
      }
      currentIndex.value = nxt;
      await loadImage(files.value[nxt].path);
      resetSlideshowTimer();
    }
  }

  // 双页按「组」前进：下一组首 = 当前组首 + 当前组张数；到尾按 endReachAction 处理。
  // 返回是否发生了翻页（false = 策略拦截，停在原地）。
  async function goNextDual(): Promise<boolean> {
    const len = files.value.length;
    const head = currentIndex.value;
    const step = Math.max(1, groupIndices.value.length || 1);
    if (head + step >= len) {
      if (!(await boundaryDecision("next"))) {
        return false;
      }
      await loadGroup(0);
      return true;
    }
    await loadGroup(head + step);
    return true;
  }

  // 轻量读取尺寸：优先命中 sizeCache，否则只调 image_dims（避免为未访问页污染 uriCache，
  // 并为后续 DNG/JXR 轻量 read_dims 做准备）；失败时回退到 fetchAndMeasure。
  async function measureSize(path: string): Promise<Size> {
    const cached = sizeCache[path];
    if (cached) {
      return cached;
    }
    const gen = cacheGen;
    try {
      const [w, h] = await invoke<[number, number]>("image_dims", { path });
      const s = { w, h };
      if (gen === cacheGen) {
        sizeCache[path] = s;
      }
      return s;
    } catch {
      if (gen !== cacheGen) {
        return { w: 0, h: 0 };
      }
      return (await fetchAndMeasure(path)).size;
    }
  }

  const MEASURE_CONCURRENCY = 4;

  // 有界并发补齐 [0, endExclusive) 缺失的尺寸；无缺失直接返回 true，竞态过期返回 false。
  async function ensureSizes(
    endExclusive: number,
    seq: number,
    fileList: ImageFile[],
  ): Promise<boolean> {
    const missing: string[] = [];
    for (let i = 0; i < endExclusive; i++) {
      const p = fileList[i].path;
      if (!sizeCache[p]) {
        missing.push(p);
      }
    }
    if (missing.length === 0) {
      return true;
    }
    let next = 0;
    const workers = Math.min(MEASURE_CONCURRENCY, missing.length);
    await Promise.all(
      Array.from({ length: workers }, async () => {
        while (next < missing.length) {
          if (seq !== loadSeq || files.value !== fileList) {
            return;
          }
          const path = missing[next++];
          await measureSize(path);
        }
      }),
    );
    return seq === loadSeq && files.value === fileList;
  }

  // 双页按「组」后退：从 0 起贪心推算“包含目标前一张的组”的组首（到最前回绕时取末组）。
  // 缺失尺寸先经 ensureSizes 以有界并发补齐；返回是否发生了翻页（false = 策略拦截或已过期）。
  async function goPrevDual(): Promise<boolean> {
    if (files.value.length === 0) {
      return false;
    }
    const head = currentIndex.value;
    if (head === 0 && !(await boundaryDecision("prev"))) {
      return false;
    }
    const fileList = files.value;
    const len = fileList.length;
    if (len === 0) {
      return false;
    }
    const target = head === 0 ? len : Math.min(head, len);
    const seq = beginLoad();
    if (
      !(await ensureSizes(target, seq, fileList)) ||
      seq !== loadSeq ||
      files.value !== fileList
    ) {
      return false;
    }
    let h = 0;
    let prevHead = 0;
    while (h < target) {
      prevHead = h;
      const s = sizeCache[fileList[h].path];
      if (isLandscape(s) || h + 1 >= target) {
        h += 1;
      } else {
        const s2 = sizeCache[fileList[h + 1].path];
        h += isLandscape(s2) ? 1 : 2;
      }
    }
    await loadGroup(prevHead);
    return true;
  }

  function setZoomMode(mode: ZoomMode) {
    const wasDual = isDual.value;
    zoomMode.value = mode;
    const nowDual = mode === "dual-ltr" || mode === "dual-rtl";
    if (files.value.length === 0) {
      return;
    }
    if (nowDual && !wasDual) {
      // 进入双页：以当前页为组首成组
      loadGroup(currentIndex.value);
    } else if (!nowDual && wasDual) {
      // 退出双页：回到单页
      dataUri2.value = "";
      groupIndices.value = [currentIndex.value];
      loadImage(files.value[currentIndex.value].path);
    }
    // ltr<->rtl 互切无需重载，组件按 isRtl 重排
  }

  function setOriginalSize() {
    customZoom.value = 100;
    setZoomMode("custom");
  }

  // 幻灯片控制
  function clearSlideshowTimer() {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function reshuffleBag(excludeIndex: number) {
    const len = files.value.length;
    if (len <= 1) {
      shuffledBag = [];
      return;
    }
    const indices: number[] = [];
    for (let i = 0; i < len; i++) {
      if (i !== excludeIndex) {
        indices.push(i);
      }
    }
    // Fisher-Yates shuffle
    for (let i = indices.length - 1; i > 0; i--) {
      const j = Math.floor(Math.random() * (i + 1));
      [indices[i], indices[j]] = [indices[j], indices[i]];
    }
    shuffledBag = indices;
  }

  async function slideshowTick() {
    if (files.value.length <= 1) {
      return;
    }
    if (slideshowOrder.value === "loop") {
      await stepAuto();
      return;
    }
    // random
    if (shuffledBag.length === 0) {
      reshuffleBag(currentIndex.value);
    }
    let nextIdx = shuffledBag.shift();
    if (nextIdx === undefined) {
      return;
    }
    if (nextIdx === currentIndex.value) {
      // 刚重建的袋可能只剩自己，尝试再取一次
      nextIdx = shuffledBag.shift();
      if (nextIdx === undefined) {
        return;
      }
    }
    await jumpToIndex(nextIdx);
    // random 顺序的 look-ahead：预热袋首（loadImage/loadGroup 的顺序预热对 random 无效）
    scheduleWarmIndices(shuffledBag.slice(0, JXR_WARM_AHEAD));
  }

  async function jumpToIndex(index: number) {
    if (index < 0 || index >= files.value.length) {
      return;
    }
    if (isDual.value) {
      await loadGroup(index);
    } else {
      currentIndex.value = index;
      await loadImage(files.value[index].path);
    }
  }

  // 幻灯片自动步进（loop）：按组前进并回绕；与手动翻页不同，不受 endReachAction 限制。
  async function stepAuto() {
    const len = files.value.length;
    if (len === 0) {
      return;
    }
    if (isDual.value) {
      const step = Math.max(1, groupIndices.value.length || 1);
      const next = currentIndex.value + step >= len ? 0 : currentIndex.value + step;
      await loadGroup(next);
    } else {
      const nxt = (currentIndex.value + 1) % len;
      currentIndex.value = nxt;
      await loadImage(files.value[nxt].path);
    }
  }

  // 自排下一拍（而非 setInterval）：等上一张加载完再计时，
  // 避免大图加载超过间隔时叠加解码
  function scheduleNextTick() {
    clearSlideshowTimer();
    timer = window.setTimeout(async () => {
      timer = null;
      try {
        await slideshowTick();
      } finally {
        if (slideshowActive.value) {
          scheduleNextTick();
        }
      }
    }, slideshowInterval.value * 1000);
  }

  function startSlideshow() {
    if (files.value.length <= 1) {
      return;
    }
    slideshowActive.value = true;
    scheduleNextTick();
  }

  function stopSlideshow() {
    slideshowActive.value = false;
    clearSlideshowTimer();
    shuffledBag = [];
  }

  function resetSlideshowTimer() {
    if (!slideshowActive.value) {
      return;
    }
    startSlideshow();
  }
  function setSlideshowInterval(n: number) {
    slideshowInterval.value = n;
  }
  function setSlideshowOrder(order: SlideshowOrder) {
    slideshowOrder.value = order;
  }
  function setSlideshowEffect(effect: SlideshowEffect) {
    slideshowEffect.value = effect;
  }

  // 删除当前页（双页模式 = 整组）：确认（按 confirmDelete 设置）→ 回收站 → 更新列表并加载邻图。
  // 删除后 files 变化会自动停止放映（见 watch(files)）。deleteBusy 防连点弹多个确认框。
  let deleteBusy = false;
  async function deleteCurrent() {
    if (deleteBusy || files.value.length === 0) {
      return;
    }
    deleteBusy = true;
    try {
      const idxs = isDual.value ? [...groupIndices.value] : [currentIndex.value];
      const names: string[] = [];
      for (const i of idxs) {
        const f = files.value[i];
        if (f) {
          names.push(f.name);
        }
      }
      if (names.length === 0) {
        return;
      }
      if (generalSettings.confirmDelete) {
        const ok = await askNative(
          t("delete.confirm", { name: names.join("、") }),
          t("delete.ok"),
          t("common.cancel"),
          "warning",
        );
        if (!ok) {
          return;
        }
      }
      const paths = idxs.map((i) => files.value[i].path);
      try {
        await invoke("delete_files", { paths });
      } catch (e) {
        console.error("Delete failed:", e);
        showToast(String(e));
        return;
      }
      const head = Math.min(...idxs);
      files.value = files.value.filter((_, i) => !idxs.includes(i));
      evictCachePaths(paths);
      showToast(t("delete.done"));
      if (files.value.length === 0) {
        // 目录删空 → 回到占位页
        beginLoad();
        currentIndex.value = 0;
        groupIndices.value = [];
        dataUri.value = "";
        dataUri2.value = "";
        return;
      }
      if (isDual.value) {
        await loadGroup(Math.min(head, files.value.length - 1));
      } else {
        const nxt = Math.min(head, files.value.length - 1);
        currentIndex.value = nxt;
        await loadImage(files.value[nxt].path);
      }
    } finally {
      deleteBusy = false;
    }
  }

  // 发送当前页（双页 = 整组）到「图片文件夹\hive-viewer」：后端复制文件，同名自动追加 _1、_2。
  // sendBusy 防连点：快速连按不会并发写同一目标文件。
  let sendBusy = false;
  async function sendCurrentToHiveFolder() {
    if (sendBusy || files.value.length === 0) {
      return;
    }
    sendBusy = true;
    try {
      const idxs = isDual.value ? [...groupIndices.value] : [currentIndex.value];
      const paths = idxs.map((i) => files.value[i]?.path).filter((p): p is string => !!p);
      if (paths.length === 0) {
        return;
      }
      try {
        const copied = await invoke<string[]>("send_to_hive_folder", { paths });
        showToast(copied.length > 1 ? t("send.doneMany", { n: copied.length }) : t("send.done"));
      } catch (e) {
        console.error("Send to hive-viewer folder failed:", e);
        showToast(t("send.failed", { msg: String(e) }));
      }
    } finally {
      sendBusy = false;
    }
  }

  async function loadSettings() {
    try {
      // 一次 IPC 取全部，避免 9 次串行 store.get
      const entries = new Map<string, unknown>(await store.entries());
      const top = entries.get("topToolbarLocked");
      const bottom = entries.get("bottomFloatingBarLocked");
      const exifVisible = entries.get("exifPanelVisible");
      const ssInterval = entries.get("slideshowInterval");
      const ssOrder = entries.get("slideshowOrder");
      const ssEffect = entries.get("slideshowEffect");
      if (typeof top === "boolean" && !topToolbarLockedEdited.value) {
        topToolbarLocked.value = top;
      }
      if (typeof bottom === "boolean" && !bottomFloatingBarLockedEdited.value) {
        bottomFloatingBarLocked.value = bottom;
      }
      if (typeof exifVisible === "boolean" && !exifPanelVisibleEdited.value) {
        exifPanelVisible.value = exifVisible;
      }
      if (typeof ssInterval === "number" && !slideshowIntervalEdited.value) {
        slideshowInterval.value = ssInterval;
      }
      if ((ssOrder === "loop" || ssOrder === "random") && !slideshowOrderEdited.value) {
        slideshowOrder.value = ssOrder;
      }
      if (
        (ssEffect === "none" ||
          ssEffect === "flip" ||
          ssEffect === "fade" ||
          ssEffect === "slide") &&
        !slideshowEffectEdited.value
      ) {
        slideshowEffect.value = ssEffect;
      }
      const gs = entries.get("generalSettings");
      if (gs && typeof gs === "object" && !generalSettingsEdited.value) {
        Object.assign(generalSettings, gs);
        generalSettings.resampling = oneOf(
          (gs as Record<string, unknown>).resampling,
          ["nearest", "bilinear", "bicubic", "lanczos"],
          DEFAULT_GENERAL_SETTINGS.resampling,
        );
      }
      const sc = entries.get("shortcuts");
      if (sc && typeof sc === "object" && !shortcutsEdited.value) {
        Object.assign(shortcuts, sc);
      }
    } catch (e) {
      console.error("Failed to load settings:", e);
    }
  }

  // 反序列化时只接受已知枚举值与合法数值，非法项回退默认值（防手改文件/旧版本脏数据）。
  const CONVERT_ROTATIONS: ConvertRotation[] = ["exif", "ccw90", "cw90", "rot180"];
  const CONVERT_RESIZE_MODES: ConvertResizeMode[] = [
    "none",
    "contain",
    "fit-width",
    "pad",
    "crop",
    "stretch",
  ];
  const CONVERT_FORMATS: ConvertFormat[] = ["avif", "webp", "jpg", "png", "bmp"];
  const CONVERT_OUT_MODES: ConvertOutMode[] = ["original", "pictures", "custom"];

  function oneOf<T extends string>(value: unknown, allowed: readonly T[], fallback: T): T {
    return typeof value === "string" && (allowed as readonly string[]).includes(value)
      ? (value as T)
      : fallback;
  }

  function positiveOrNull(value: unknown): number | null {
    return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
  }

  // 只接受白名单字段，非法值回退默认值（防手改文件/旧版本脏数据），返回新对象
  function sanitizeConvertSettings(raw: unknown): ConvertSettings {
    const d = DEFAULT_CONVERT_SETTINGS;
    const s = raw && typeof raw === "object" ? (raw as Record<string, unknown>) : {};
    return {
      rotation: oneOf(s.rotation, CONVERT_ROTATIONS, d.rotation),
      resizeMode: oneOf(s.resizeMode, CONVERT_RESIZE_MODES, d.resizeMode),
      width: positiveOrNull(s.width),
      height: positiveOrNull(s.height),
      padColor:
        typeof s.padColor === "string" && /^#[0-9a-fA-F]{6}$/.test(s.padColor)
          ? s.padColor
          : d.padColor,
      format: oneOf(s.format, CONVERT_FORMATS, d.format),
      lossless: typeof s.lossless === "boolean" ? s.lossless : d.lossless,
      quality:
        typeof s.quality === "number" &&
        Number.isFinite(s.quality) &&
        s.quality >= 1 &&
        s.quality <= 100
          ? Math.round(s.quality)
          : d.quality,
      outMode: oneOf(s.outMode, CONVERT_OUT_MODES, d.outMode),
      customDir: typeof s.customDir === "string" ? s.customDir : d.customDir,
      prefix: typeof s.prefix === "string" ? s.prefix : d.prefix,
    };
  }

  const CONVERT_SETTING_KEYS = Object.keys(DEFAULT_CONVERT_SETTINGS) as (keyof ConvertSettings)[];

  // 「上次已落盘」的快照（纯内存）：saveConvertSettings 只把与之不同的白名单字段
  // 交给后端原子 patch 命令，避免两窗口同一 IPC 往返内整对象写入互相覆盖。
  let lastSavedConvertSettings: ConvertSettings = { ...DEFAULT_CONVERT_SETTINGS };

  async function loadConvertSettings() {
    try {
      const raw = await convertStore.get("convertSettings");
      // 快照始终代表磁盘现状（即使本地已先编辑、不回灌 UI，后续 diff 也以磁盘为基准）
      lastSavedConvertSettings = sanitizeConvertSettings(raw);
      if (!convertSettingsEdited.value) {
        Object.assign(convertSettings, lastSavedConvertSettings);
      }
    } catch (e) {
      console.error("Failed to load convert settings:", e);
    }
  }

  // ---- 跨窗口实时同步（convertSettings）----
  // tauri-plugin-store 对同一路径只维护一份 Rust Store 实例与缓存，任一 webview 的 set
  // 都会经 app.emit 向所有窗口广播 store://change，所以 onKeyChange 在两个窗口都会触发。
  // 回灌远端值会命中下面的 deep watch → saveConvertSettings → 再次广播，形成
  // set/save/change 死循环，因此用「跳过下一次保存」标记：
  //  * 收到远端值 → 置标记 → 写 reactive（watch 默认 pre 队列，本轮 flush 才回调）
  //  * watch 看到标记就只跳过落盘并清标记（本地编辑命中不到，标记只在回灌时置位）
  //  * 远端值与本地完全相同时 watch 根本不触发，所以 nextTick 再清一次标记，
  //    否则标记会一直挂着、吞掉紧随其后的一次真实本地编辑。
  // 本地编辑来自 DOM 事件、远端值来自 IPC 事件，各自是独立的宏任务，
  // 中间一定跑过一次 nextTick，所以两者不会互相误吞。
  let skipNextConvertSave = false;

  function applyRemoteConvertSettings(raw: unknown) {
    if (!raw || typeof raw !== "object") {
      return;
    }
    const clean = sanitizeConvertSettings(raw);
    // 本地尚未落盘的字段（相对 lastSaved 的 diff）不能被远端整对象回灌覆盖：
    // 否则「本地改了 A、另一窗口改了 B」时，A 的界面值会被远端旧值顶掉，
    // 下一次编辑再把旧值写回磁盘。只回灌非脏字段，脏字段继续由保存链推进。
    const dirty = new Set(
      CONVERT_SETTING_KEYS.filter((key) => convertSettings[key] !== lastSavedConvertSettings[key]),
    );
    // 远端值 = 磁盘现状：快照同步更新，随后的本地编辑只 diff 出真正改过的字段
    lastSavedConvertSettings = clean;
    skipNextConvertSave = true;
    const partial: Partial<ConvertSettings> = {};
    for (const key of CONVERT_SETTING_KEYS) {
      if (!dirty.has(key)) {
        (partial as Record<string, unknown>)[key] = clean[key];
      }
    }
    Object.assign(convertSettings, partial);
    // 远端值也算「已编辑」：晚到的初次 load 不许再把它覆盖回磁盘旧值
    convertSettingsEdited.value = true;
    void nextTick(() => {
      skipNextConvertSave = false;
    });
  }

  // 注册即弃：store 与 webview 同生命周期，不需要 unlisten；
  // 非 Tauri 环境（纯浏览器调试）里 onKeyChange 会 reject，忽略即可，不能让 store 初始化失败。
  void convertStore
    .onKeyChange<Partial<ConvertSettings>>("convertSettings", applyRemoteConvertSettings)
    .catch(() => {});

  // 只写变化的那一项（plugin-store 没有批量 set），再统一落盘
  async function saveSettings(keys: Record<string, unknown>) {
    if (settingsReadOnly) {
      return;
    }
    try {
      for (const [key, value] of Object.entries(keys)) {
        await store.set(key, value);
      }
      await store.save();
    } catch (e) {
      console.error("Failed to save settings:", e);
    }
  }

  // 不走 settingsReadOnly：独立转换窗口只读的是 settings.json，
  // 转换设置是它自己的文件，两窗口都能写、也都需要持久化。
  // 唯一写入口是后端原子 patch 命令 update_convert_settings（Rust 侧串行 merge + save），
  // 前端只发相对快照有变化的字段；禁止再出现整对象 set。
  // 保存链串行化：上一笔返回前不算下一笔 diff，快照与磁盘按顺序推进（快速连改不丢字段）。
  let convertSaveChain: Promise<void> = Promise.resolve();

  function saveConvertSettings(): Promise<void> {
    convertSaveChain = convertSaveChain.then(doSaveConvertSettings, doSaveConvertSettings);
    return convertSaveChain;
  }

  async function doSaveConvertSettings() {
    const patch: Record<string, unknown> = {};
    for (const key of CONVERT_SETTING_KEYS) {
      if (convertSettings[key] !== lastSavedConvertSettings[key]) {
        patch[key] = convertSettings[key];
      }
    }
    if (Object.keys(patch).length === 0) {
      return;
    }
    try {
      const merged = await invoke<ConvertSettings>("update_convert_settings", { patch });
      lastSavedConvertSettings = sanitizeConvertSettings(merged);
    } catch (e) {
      console.error("Failed to save convert settings:", e);
    }
  }

  watch(topToolbarLocked, () => {
    topToolbarLockedEdited.value = true;
    saveSettings({ topToolbarLocked: topToolbarLocked.value });
  });

  watch(bottomFloatingBarLocked, () => {
    bottomFloatingBarLockedEdited.value = true;
    saveSettings({ bottomFloatingBarLocked: bottomFloatingBarLocked.value });
  });

  watch(exifPanelVisible, () => {
    exifPanelVisibleEdited.value = true;
    saveSettings({ exifPanelVisible: exifPanelVisible.value });
  });

  watch(slideshowInterval, () => {
    slideshowIntervalEdited.value = true;
    saveSettings({ slideshowInterval: slideshowInterval.value });
    resetSlideshowTimer();
  });

  watch(slideshowOrder, () => {
    slideshowOrderEdited.value = true;
    saveSettings({ slideshowOrder: slideshowOrder.value });
  });

  watch(slideshowEffect, () => {
    slideshowEffectEdited.value = true;
    saveSettings({ slideshowEffect: slideshowEffect.value });
  });

  watch(
    generalSettings,
    () => {
      generalSettingsEdited.value = true;
      saveSettings({ generalSettings: { ...generalSettings } });
    },
    { deep: true },
  );

  watch(
    shortcuts,
    () => {
      shortcutsEdited.value = true;
      saveSettings({ shortcuts: { ...shortcuts } });
    },
    { deep: true },
  );

  watch(
    convertSettings,
    () => {
      convertSettingsEdited.value = true;
      if (skipNextConvertSave) {
        // 回灌远端值触发的回调：只更新 UI，不再落盘（否则两窗口互相广播）
        skipNextConvertSave = false;
        return;
      }
      saveConvertSettings();
    },
    { deep: true },
  );

  watch(files, () => {
    stopSlideshow();
  });

  // 异步读取磁盘设置；首屏不等它完成（主题/语言/字体已由启动快照预置），main.ts 挂载后即可继续回灌。
  const settingsReady = loadSettings();
  loadConvertSettings();

  return {
    settingsReady,
    files,
    currentIndex,
    dataUri,
    dataUri2,
    loadGeneration,
    zoomMode,
    customZoom,
    groupIndices,
    sizeCache,
    topToolbarLocked,
    bottomFloatingBarLocked,
    exifPanelVisible,
    convertSettings,
    convertQueue,
    convertBusy,
    convertRunId,
    convertNotice,
    confirmConvertClose,
    slideshowActive,
    slideshowInterval,
    slideshowOrder,
    slideshowEffect,
    generalSettings,
    shortcuts,
    toast,
    showToast,
    currentFile,
    isDual,
    isRtl,
    loadImage,
    loadGroup,
    openFile,
    openFolder,
    openImageByPath,
    openConvertBatch,
    clearConvertBatch,
    goPrev,
    goNext,
    jumpToIndex,
    setZoomMode,
    setOriginalSize,
    startSlideshow,
    stopSlideshow,
    setSlideshowInterval,
    setSlideshowOrder,
    setSlideshowEffect,
    setShellContextMenu,
    resetSlideshowTimer,
    deleteCurrent,
    sendCurrentToHiveFolder,
  };
});

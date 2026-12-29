<script setup lang="ts">
import { ref, reactive, computed, watch, onMounted, onUnmounted, nextTick } from "vue";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { useViewerStore } from "@/stores/viewer";
import { t } from "@/i18n";

const ZOOM_STEP = 25; // 固定档位步长（%）
const ZOOM_MIN = 25;
const ZOOM_MAX = 3200;
const WHEEL_COOLDOWN_MS = 33;
const HQ_DEBOUNCE_MS = 150; // 高画质位图重生成防抖（缩放/窗口停稳后执行）
const HQ_MAX_PIXELS = 12_000_000; // 与 @/hqDownscale 保持一致，避免超预算时静态引入该模块
const NATIVE_HQ_NULL_LIMIT = 500;
const TAURI_AVAILABLE = "__TAURI_INTERNALS__" in window;

type Size = { w: number; h: number };

// 高画质降采样位图：w/h 为 backing 像素尺寸；uri 存在时表示原生缓存图（直接用 <img> 显示）；
// full 为 true 表示已由低分 JXR 预览升级为全分辨率原生图。
type HqBitmap = { w: number; h: number; uri?: string; full?: boolean; alg?: string };

// 双层交叉缓冲：front 在显示，back 在加载；back 全部 img load 完成后才翻转，
// 翻转前旧图始终完整可见 → 任何加载耗时不黑屏。翻转后清空 back（释放解码内存）。
interface Layer {
  uri: string;
  uri2: string; // 双页第二图；单页/独占时为空
  group: number[]; // 提交时的 groupIndices 快照（back 层布局独立于 store 当前组）
  size: Size | null; // img A 的原始尺寸（单页缩放用）
  need: number; // 需等待的 img 数
  got: number;
  panX: number; // 屏幕坐标平移（拖动查看放大后的图片）
  panY: number;
  provisional: [boolean, boolean]; // 底图是否为低分 JXR 预览（size 仍保持全分辨率）
  hq: [HqBitmap | null, HqBitmap | null]; // 高画质位图（就绪后顶替 <img> 显示）
}

function emptyLayer(): Layer {
  return {
    uri: "",
    uri2: "",
    group: [],
    size: null,
    need: 0,
    got: 0,
    panX: 0,
    panY: 0,
    provisional: [false, false],
    hq: [null, null],
  };
}

const store = useViewerStore();

const layers = reactive<[Layer, Layer]>([emptyLayer(), emptyLayer()]);
const activeIdx = ref(0);
const effectLayer = ref(-1); // 正在播切换效果的层（新 front），-1 = 无

const containerSize = ref<Size | null>(null);
const viewerEl = ref<HTMLElement | null>(null);
const lastWheelTime = ref(0);
const rotation = ref(0);

const activeLayer = computed(() => layers[activeIdx.value]);

// store 提交新组 → 装入 back 层，等该层 img 全部 load 后翻转
watch(
  () => [store.dataUri, store.dataUri2, store.groupIndices] as const,
  ([uri, uri2, group]) => {
    if (!uri) {
      return;
    }
    const idx = 1 - activeIdx.value;
    releaseHq(idx);
    const L = layers[idx];
    L.uri = uri;
    L.uri2 = uri2;
    L.group = [...group];
    // 尺寸在 loadImage/loadGroup 提交前已由 fetchAndMeasure 测量并缓存，
    // 直接预填 → back 层首次渲染即为适配比例，切换图片无缩放跳变
    const headPath = group.length ? store.files[group[0]]?.path : undefined;
    const secondPath = group.length > 1 ? store.files[group[1]]?.path : undefined;
    L.size = (headPath ? store.sizeCache[headPath] : undefined) ?? null;
    L.provisional = [
      headPath ? store.isProvisional(headPath) : false,
      secondPath ? store.isProvisional(secondPath) : false,
    ];
    L.need = uri2 ? 2 : 1;
    L.got = 0;
    // 每层独立平移：新图从居中开始，旧图翻到 back 后保留原视角（随即被清空）
    L.panX = 0;
    L.panY = 0;
  },
);

// store 清空（目录删空等）→ 释放两层，回到占位页
watch(
  () => store.dataUri,
  (uri) => {
    if (!uri) {
      for (let i = 0; i < layers.length; i++) {
        releaseHq(i);
        Object.assign(layers[i], emptyLayer());
      }
      activeIdx.value = 0;
    }
  },
);

function onLayerImgDone(idx: number, which: 0 | 1, e: Event) {
  const L = layers[idx];
  const img = e.target as HTMLImageElement;
  const expect = which === 0 ? L.uri : L.uri2;
  if (!expect || img.src !== expect) {
    return;
  } // 过期事件（快速翻页时被替换的 src）
  if (e.type === "load") {
    hqSources[idx][which] = img;
    if (which === 0 && (!L.provisional[0] || !L.size)) {
      L.size = { w: img.naturalWidth, h: img.naturalHeight };
    }
  } else {
    hqSources[idx][which] = null;
  }
  L.got++;
  if (L.got >= L.need) {
    // 低分 JXR 预览等待防抖后再拉全分辨率/HQ，避免连按翻页触发多余全解码。
    scheduleHq(idx, !L.provisional[0] && !L.provisional[1]);
    if (idx !== activeIdx.value) {
      flipTo(idx);
    }
  }
}

function flipTo(idx: number) {
  stopPan(); // 拖拽中翻页：结束旧图拖拽，新图从居中开始
  activeIdx.value = idx;
  if (store.slideshowActive && store.slideshowEffect !== "none") {
    effectLayer.value = idx; // 动画结束后再清 back（见 onEffectEnd）
  } else {
    clearBack();
  }
}

function clearBack() {
  const idx = 1 - activeIdx.value;
  releaseHq(idx);
  Object.assign(layers[idx], emptyLayer());
}

function onEffectEnd() {
  effectLayer.value = -1;
  clearBack();
}

// ---- 高画质重采样位图（放大/缩小场景）----
// <img> 始终是解码源，也是任何失败时的回退显示；显示尺寸与原图不一致时，
// 后台按“显示分辨率”与所选算法生成一张位图（分步预滤波 + 所选核收尾，见 @/hqDownscale），
// 就绪后用它顶替 <img>。生成不阻塞翻页（先翻转、后热替换）。

const hqCanvasEls = new Map<string, HTMLCanvasElement>();
const hqSources: (HTMLImageElement | null)[][] = [
  [null, null],
  [null, null],
];
const hqTimers: (number | null)[] = [null, null];
const hqTokens = [0, 0];
const nativeHqNullPaths = new Set<string>();

function rememberNativeHqNull(path: string) {
  if (nativeHqNullPaths.size >= NATIVE_HQ_NULL_LIMIT) {
    const oldest = nativeHqNullPaths.values().next().value;
    if (oldest !== undefined) {
      nativeHqNullPaths.delete(oldest);
    }
  }
  nativeHqNullPaths.add(path);
}

watch(
  () => store.files,
  () => nativeHqNullPaths.clear(),
);

function hqRef(i: number, which: 0 | 1, el: unknown) {
  const key = `${i}:${which}`;
  if (el instanceof HTMLCanvasElement) {
    hqCanvasEls.set(key, el);
  } else {
    hqCanvasEls.delete(key);
  }
}

// 各页的目标 backing 尺寸（显示设备像素 = 显示尺寸 × devicePixelRatio）
function hqTargets(L: Layer): { which: 0 | 1; w: number; h: number }[] {
  if (!L.size || !containerSize.value) {
    return [];
  }
  const dpr = window.devicePixelRatio || 1;
  if (L.uri2) {
    const d = dualLayoutFor(L);
    if (!d) {
      return [];
    }
    return [
      { which: 0, w: Math.round(d.w0 * dpr), h: Math.round(d.H * dpr) },
      { which: 1, w: Math.round(d.w1 * dpr), h: Math.round(d.H * dpr) },
    ];
  }
  const s = layerSingleScale(L);
  return [{ which: 0, w: Math.round(L.size.w * s * dpr), h: Math.round(L.size.h * s * dpr) }];
}

function scheduleHq(i: number, immediate = false) {
  const L = layers[i];
  if (!L.uri || !L.size) {
    return;
  }
  const timer = hqTimers[i];
  if (timer !== null) {
    clearTimeout(timer);
  }
  hqTimers[i] = window.setTimeout(
    () => {
      hqTimers[i] = null;
      void runHq(i);
    },
    immediate ? 0 : HQ_DEBOUNCE_MS,
  );
}

async function upgradeProvisionalJxrFull(
  i: number,
  which: 0 | 1,
  src: string,
  uri: string,
  token: number,
) {
  const L = layers[i];
  if (L.hq[which]?.full || !TAURI_AVAILABLE || !src) {
    return;
  }
  let full: { path: string; width: number; height: number };
  try {
    full = await invoke<{ path: string; width: number; height: number }>("prepare_jxr", {
      path: src,
      full: true,
    });
  } catch {
    return;
  }
  if (token !== hqTokens[i] || L.uri !== uri) {
    return;
  }
  const fullUrl = convertFileSrc(full.path);
  try {
    const cacheImg = new Image();
    cacheImg.crossOrigin = "anonymous";
    cacheImg.src = fullUrl;
    await cacheImg.decode();
  } catch {
    return;
  }
  if (token !== hqTokens[i] || L.uri !== uri) {
    return;
  }
  store.markFullResolved(src, fullUrl);
  L.hq[which] = { w: full.width, h: full.height, uri: fullUrl, full: true };
}

async function runHq(i: number) {
  const L = layers[i];
  if (!L.uri || !L.size || !containerSize.value) {
    return;
  }
  const uri = L.uri;
  const alg = store.generalSettings.resampling;
  const token = ++hqTokens[i];
  for (const t of hqTargets(L)) {
    const img = hqSources[i][t.which];
    if (!img) {
      continue;
    }
    // ponytail: 只按扩展名跳过 GIF；动画 WebP 无法廉价探测，命中该路径会停在首帧
    const src = store.files[L.group[t.which]]?.path ?? "";
    const lowerSrc = src.toLowerCase();
    if (lowerSrc.endsWith(".gif")) {
      continue; // 动图交给 <img> 播放，静态位图会定格
    }
    const isDng = lowerSrc.endsWith(".dng");
    const isJxr = lowerSrc.endsWith(".jxr");
    if (t.w <= 0 || t.h <= 0) {
      releaseHqPage(i, t.which);
      continue;
    }
    if (t.w * t.h > HQ_MAX_PIXELS) {
      if (isJxr && L.provisional[t.which]) {
        await upgradeProvisionalJxrFull(i, t.which, src, uri, token);
        if (token !== hqTokens[i] || L.uri !== uri) {
          return;
        }
      } else {
        releaseHqPage(i, t.which);
      }
      continue;
    }
    if (
      L.hq[t.which]?.uri &&
      L.hq[t.which]?.w === t.w &&
      L.hq[t.which]?.h === t.h &&
      (L.hq[t.which]?.full || L.hq[t.which]?.alg === alg)
    ) {
      continue;
    }
    const sameAsImg = t.w === img.naturalWidth && t.h === img.naturalHeight;
    if (!isDng && !isJxr && sameAsImg) {
      releaseHqPage(i, t.which);
      continue;
    }
    // 优先走原生 prepare_hq：HDR/高位深源直接产出缓存文件，避免经过 8bit canvas 丢 HDR。
    // 注意：原生缓存返回后必须直接用 <img> 显示，禁止再 drawImage 进 8bit 2D canvas。
    let nativeHq: { path: string; width: number; height: number } | null = null;
    if (TAURI_AVAILABLE && !nativeHqNullPaths.has(src)) {
      try {
        nativeHq = await invoke<{ path: string; width: number; height: number } | null>(
          "prepare_hq",
          {
            path: src,
            targetW: t.w,
            targetH: t.h,
            algorithm: alg,
          },
        );
      } catch {
        // 原生命令抛错：保持原 <img>，不退回已知会丢 HDR 的旧 canvas 路径
        if (token !== hqTokens[i] || L.uri !== uri) {
          return;
        }
        if (!L.hq[t.which]) {
          releaseHqPage(i, t.which);
        }
        continue;
      }
      if (token !== hqTokens[i] || L.uri !== uri) {
        return; // 已过期（换图或重新调度）
      }
      if (!nativeHq && src && !isDng && !isJxr && !sameAsImg) {
        rememberNativeHqNull(src);
      }
    }
    if (nativeHq) {
      const assetUrl = convertFileSrc(nativeHq.path);
      try {
        const cacheImg = new Image();
        cacheImg.crossOrigin = "anonymous";
        cacheImg.src = assetUrl;
        await cacheImg.decode(); // 模板随后以相同 URL/CORS 模式命中已解码缓存
      } catch {
        if (token !== hqTokens[i] || L.uri !== uri) {
          return;
        }
        if (!L.hq[t.which]) {
          releaseHqPage(i, t.which);
        }
        continue;
      }
      if (token !== hqTokens[i] || L.uri !== uri) {
        return; // decode 期间已过期
      }
      L.hq[t.which] = { w: nativeHq.width, h: nativeHq.height, uri: assetUrl, alg };
      continue;
    }

    if (isJxr) {
      if (L.provisional[t.which]) {
        await upgradeProvisionalJxrFull(i, t.which, src, uri, token);
        if (token !== hqTokens[i] || L.uri !== uri) {
          return;
        }
      } else {
        // shortcut: SDR JXR 也跳过 canvas HQ 回退，需细分时再让 prepare_jxr 返回 HDR 标记。
        releaseHqPage(i, t.which);
      }
      continue;
    }

    // 原生返回 null（普通 SDR 等）：走旧 canvas 降采样路径
    const existingEl = hqCanvasEls.get(`${i}:${t.which}`);
    let result: HTMLCanvasElement | null = null;
    try {
      const { hqDownscale } = await import("@/hqDownscale");
      result = await hqDownscale(img, t.w, t.h, alg, {
        target: existingEl,
        isStale: () => token !== hqTokens[i] || L.uri !== uri,
      });
    } catch {
      result = null;
    }
    if (token !== hqTokens[i] || L.uri !== uri) {
      return; // 已过期（换图或重新调度）
    }
    if (!result) {
      // 不适用（同尺寸/超预算）或失败：退回 <img>
      releaseHqPage(i, t.which);
      continue;
    }
    if (existingEl && result === existingEl) {
      L.hq[t.which] = { w: existingEl.width, h: existingEl.height };
      continue;
    }
    if (!hqCanvasEls.get(`${i}:${t.which}`) && L.hq[t.which]?.uri) {
      // 之前显示的是原生缓存 <img>（canvas 被 v-else 卸载）：先切回 canvas 分支并等挂载
      L.hq[t.which] = { w: result.width, h: result.height };
      await nextTick();
      if (token !== hqTokens[i] || L.uri !== uri) {
        return;
      }
    }
    const el = hqCanvasEls.get(`${i}:${t.which}`);
    const ctx = el?.getContext("2d");
    if (!el || !ctx) {
      continue;
    }
    el.width = result.width;
    el.height = result.height;
    ctx.drawImage(result, 0, 0);
    result.width = 1; // 已拷入显示 canvas：立即释放临时位图
    result.height = 1;
    L.hq[t.which] = { w: el.width, h: el.height };
  }
}

// 释放单页位图（缩回 backing 内存释放）
function releaseHqPage(i: number, which: 0 | 1) {
  layers[i].hq[which] = null;
  const el = hqCanvasEls.get(`${i}:${which}`);
  if (el) {
    el.width = 1;
    el.height = 1;
  }
}

// 释放整层（换图 / 清空时调用）
function releaseHq(i: number) {
  hqTokens[i]++;
  hqSources[i][0] = null;
  hqSources[i][1] = null;
  releaseHqPage(i, 0);
  releaseHqPage(i, 1);
}

// 缩放模式/倍率/窗口尺寸变化 → 停稳后按新尺度重生成（旧位图继续显示到替换完成）
watch(
  () => [containerSize.value, store.zoomMode, store.customZoom] as const,
  () => {
    scheduleHq(0);
    scheduleHq(1);
  },
);

// 重采样算法变化 → 按新算法重生成
watch(
  () => store.generalSettings.resampling,
  () => {
    scheduleHq(0);
    scheduleHq(1);
  },
);

// 单页 canvas 的 CSS 尺寸/变换，与 <img> 完全一致（backing 是“显示设备像素”）
function hqSingleStyle(L: Layer) {
  if (!L.size) {
    return {};
  }
  return {
    width: `${L.size.w}px`,
    height: `${L.size.h}px`,
    transform: `scale(${layerSingleScale(L)})`,
  };
}

// 单页底图样式：低分 JXR 预览按全分辨率逻辑尺寸占位再缩放，升级替换时零跳变
function singleImgStyle(L: Layer) {
  if (L.provisional[0] && L.size) {
    return hqSingleStyle(L);
  }
  return { transform: `scale(${layerSingleScale(L)})` };
}

const effectClasses = computed(() => ({
  "effect-fade": store.slideshowEffect === "fade",
  "effect-flip": store.slideshowEffect === "flip",
  "effect-slide": store.slideshowEffect === "slide",
}));

// 双页（两张竖图）布局：把两图等比缩到同高 H，再整体 fit 进容器。
// 这里用「静态 width/height」排版而非 transform: scale——因为两图缩放比不同，
// 用 transform 不改变布局盒会导致 flex 行错位/裁剪。width/height 只在翻页时离散赋值，
// 不做 transition，不违反 CLAUDE.md「不得动画 width/height」的约束。
// 每层用自己的 group 快照计算，back 层布局不影响 front 显示。
function dualLayoutFor(L: Layer) {
  if (L.group.length !== 2 || !containerSize.value) {
    return null;
  }
  const { w: cw, h: ch } = containerSize.value;
  if (cw === 0 || ch === 0) {
    return null;
  }
  const f0 = store.files[L.group[0]];
  const f1 = store.files[L.group[1]];
  if (!f0 || !f1) {
    return null;
  }
  const s0 = store.sizeCache[f0.path];
  const s1 = store.sizeCache[f1.path];
  if (!s0 || !s1 || s0.h === 0 || s1.h === 0) {
    return null;
  }
  const a0 = s0.w / s0.h;
  const a1 = s1.w / s1.h;
  // 与单页 fit 同规则：等比缩放到整组恰好装进容器，小页也等比放大。
  const H = Math.min(cw / (a0 + a1), ch);
  return { H, w0: H * a0, w1: H * a1, h0: s0.h, h1: s1.h };
}

function dualStyleFor(L: Layer, which: 0 | 1) {
  const d = dualLayoutFor(L);
  if (!d) {
    return {};
  }
  return which === 0
    ? { width: d.w0 + "px", height: d.H + "px" }
    : { width: d.w1 + "px", height: d.H + "px" };
}

// 单页缩放（fit/width/custom；双页下的单张组按 fit）
function layerSingleScale(L: Layer): number {
  if (!L.size || !containerSize.value) {
    return 1;
  }
  const { w: iw, h: ih } = L.size;
  const { w: cw, h: ch } = containerSize.value;
  if (iw === 0 || ih === 0 || cw === 0 || ch === 0) {
    return 1;
  }
  if (store.zoomMode === "width") {
    return cw / iw;
  }
  if (store.zoomMode === "custom") {
    return store.customZoom / 100;
  }
  // fit（含双页模式下的封面/横图独占等单张组）：等比缩放到长宽都装得下，小图也等比放大。
  return Math.min(cw / iw, ch / ih);
}

// ---- 拖动平移 ----
// 平移作用在 .stage 的屏幕坐标上（transform: translate(...) rotate(...)），
// 拖动方向始终跟随鼠标、与显示旋转无关；边界按旋转后的可视包围盒计算：
// 放大后可以拖到任意边缘，缩到小于窗口时自动回中。
const isPanning = ref(false);
let panPointerId: number | null = null;
let lastPointerX = 0;
let lastPointerY = 0;
let panRafId: number | null = null;
let pendingPanDx = 0;
let pendingPanDy = 0;
let panLayer: Layer | null = null;

// 图片当前的实际可视尺寸（含缩放；双页为整组的排版尺寸）
function layerVisualSize(L: Layer): Size | null {
  if (L.uri2) {
    const d = dualLayoutFor(L);
    return d ? { w: d.w0 + d.w1, h: d.H } : null;
  }
  if (!L.size) {
    return null;
  }
  const s = layerSingleScale(L);
  return { w: L.size.w * s, h: L.size.h * s };
}

// 允许的平移范围：图片边缘最多贴到窗口边缘，不允许拖出黑边（图片比窗口小时锁死居中）
function panBounds(L: Layer): { x: number; y: number } {
  const vs = layerVisualSize(L);
  const cs = containerSize.value;
  if (!vs || !cs) {
    return { x: 0, y: 0 };
  }
  const oddTurn = Math.abs(Math.round(rotation.value / 90)) % 2 === 1;
  const bw = oddTurn ? vs.h : vs.w;
  const bh = oddTurn ? vs.w : vs.h;
  return {
    x: Math.max(0, (bw - cs.w) / 2),
    y: Math.max(0, (bh - cs.h) / 2),
  };
}

function clampPan(L: Layer) {
  const b = panBounds(L);
  L.panX = Math.min(b.x, Math.max(-b.x, L.panX));
  L.panY = Math.min(b.y, Math.max(-b.y, L.panY));
}

const canPan = computed(() => {
  const b = panBounds(activeLayer.value);
  return b.x > 0.5 || b.y > 0.5;
});

// 缩放/旋转/容器尺寸/换图变化后，旧平移量可能超出新边界 → 立即回夹
watch(
  () =>
    [
      containerSize.value,
      rotation.value,
      store.zoomMode,
      store.customZoom,
      layers[0].size,
      layers[1].size,
      layers[0].group,
      layers[1].group,
    ] as const,
  () => {
    for (const L of layers) {
      clampPan(L);
    }
  },
);

function stageTransform(L: Layer) {
  return { transform: `translate(${L.panX}px, ${L.panY}px) rotate(${rotation.value}deg)` };
}

function flushPan() {
  if (panRafId !== null) {
    cancelAnimationFrame(panRafId);
    panRafId = null;
  }
  const dx = pendingPanDx;
  const dy = pendingPanDy;
  pendingPanDx = 0;
  pendingPanDy = 0;
  if ((dx === 0 && dy === 0) || !panLayer || panLayer !== activeLayer.value) {
    return;
  }
  panLayer.panX += dx;
  panLayer.panY += dy;
  clampPan(panLayer);
}

function onPointerDown(e: PointerEvent) {
  if (!e.isPrimary || e.button !== 0 || !canPan.value) {
    return;
  }
  e.preventDefault();
  panPointerId = e.pointerId;
  lastPointerX = e.clientX;
  lastPointerY = e.clientY;
  panLayer = activeLayer.value;
  pendingPanDx = 0;
  pendingPanDy = 0;
  isPanning.value = true;
  viewerEl.value?.setPointerCapture(e.pointerId);
}

function onPointerMove(e: PointerEvent) {
  if (!isPanning.value || e.pointerId !== panPointerId) {
    return;
  }
  pendingPanDx += e.clientX - lastPointerX;
  pendingPanDy += e.clientY - lastPointerY;
  lastPointerX = e.clientX;
  lastPointerY = e.clientY;
  if (panRafId === null) {
    panRafId = requestAnimationFrame(flushPan);
  }
}

function stopPan() {
  flushPan();
  const id = panPointerId;
  panLayer = null;
  panPointerId = null;
  isPanning.value = false;
  if (id !== null && viewerEl.value?.hasPointerCapture(id)) {
    viewerEl.value.releasePointerCapture(id);
  }
}

function endPan(e: PointerEvent) {
  if (e.pointerId !== panPointerId) {
    return;
  }
  stopPan();
}

// 旋转时把平移向量一起旋转，保持当前观察的图片区域仍在视野中央
function rotatePan(deg: 90 | -90) {
  flushPan();
  const L = activeLayer.value;
  if (!L.uri) {
    return;
  }
  const { panX, panY } = L;
  if (deg === 90) {
    L.panX = -panY;
    L.panY = panX;
  } else {
    L.panX = panY;
    L.panY = -panX;
  }
  clampPan(L);
}

// 当前有效缩放（displayZoom 与缩放按钮用）：双页对取整体缩放，单页取自身缩放
const effectiveScale = computed(() => {
  const L = activeLayer.value;
  const d = L.uri2 ? dualLayoutFor(L) : null;
  if (d) {
    return d.H / Math.max(d.h0, d.h1);
  }
  return layerSingleScale(L);
});

const displayZoom = computed(() => Math.round(effectiveScale.value * 100));

const emit = defineEmits<{
  "update:displayZoom": [value: number];
}>();

watch(displayZoom, (value) => emit("update:displayZoom", value), { immediate: true });

function setContainerSize(w: number, h: number) {
  if (containerSize.value?.w === w && containerSize.value?.h === h) {
    return;
  }
  containerSize.value = { w, h };
}

let resizeObs: ResizeObserver | null = null;

onMounted(() => {
  if (viewerEl.value) {
    const r = viewerEl.value.getBoundingClientRect();
    setContainerSize(r.width, r.height);
  }
  resizeObs = new ResizeObserver((entries) => {
    const r = entries[0]?.contentRect;
    if (r) {
      setContainerSize(r.width, r.height);
    }
  });
  if (viewerEl.value) {
    resizeObs.observe(viewerEl.value);
  }
  window.addEventListener("blur", stopPan);
});

onUnmounted(() => {
  resizeObs?.disconnect();
  window.removeEventListener("blur", stopPan);
  if (panRafId !== null) {
    cancelAnimationFrame(panRafId);
    panRafId = null;
  }
  pendingPanDx = 0;
  pendingPanDy = 0;
  panLayer = null;
  for (const t of hqTimers) {
    if (t !== null) {
      clearTimeout(t);
    }
  }
});

function zoomIn() {
  if (!activeLayer.value.uri) {
    return;
  }
  const cur = Math.round(effectiveScale.value * 100);
  const next = Math.min(ZOOM_MAX, Math.floor(cur / ZOOM_STEP) * ZOOM_STEP + ZOOM_STEP);
  if (next === cur) {
    return;
  }
  store.customZoom = next;
  store.zoomMode = "custom";
  store.showToast(next + "%");
}

function zoomOut() {
  if (!activeLayer.value.uri) {
    return;
  }
  const cur = Math.round(effectiveScale.value * 100);
  const next = Math.max(ZOOM_MIN, Math.ceil(cur / ZOOM_STEP) * ZOOM_STEP - ZOOM_STEP);
  if (next >= cur) {
    return;
  }
  store.customZoom = next;
  store.zoomMode = "custom";
  store.showToast(next + "%");
}

function rotateClockwise() {
  rotation.value += 90;
  rotatePan(90);
}

function rotateCounterClockwise() {
  rotation.value -= 90;
  rotatePan(-90);
}

function onWheel(e: WheelEvent) {
  // Ctrl + 滚轮：缩放（不受翻页冷却影响）
  if (e.ctrlKey) {
    if (e.deltaY === 0) {
      return;
    }
    if (e.deltaY < 0) {
      zoomIn();
    } else {
      zoomOut();
    }
    return;
  }
  if (store.files.length === 0) {
    return;
  }
  if (e.deltaY === 0) {
    return;
  }

  const now = Date.now();
  if (now - lastWheelTime.value < WHEEL_COOLDOWN_MS) {
    return;
  }
  lastWheelTime.value = now;

  if (e.deltaY < 0) {
    store.goPrev();
  } else {
    store.goNext();
  }
}

defineExpose({
  zoomIn,
  zoomOut,
  rotateClockwise,
  rotateCounterClockwise,
});
</script>

<template>
  <div
    ref="viewerEl"
    class="viewer-layer"
    :class="{ 'can-pan': canPan, panning: isPanning, 'below-titlebar': store.topToolbarLocked }"
    :style="{
      '--rot': rotation + 'deg',
      imageRendering: store.generalSettings.resampling === 'nearest' ? 'pixelated' : 'auto',
    }"
    @wheel.prevent="onWheel"
    @pointerdown="onPointerDown"
    @pointermove="onPointerMove"
    @pointerup="endPan"
    @pointercancel="endPan"
    @lostpointercapture="endPan"
  >
    <!-- 双层交叉缓冲：front 覆盖 back；back 加载完成即翻转为 front -->
    <div
      v-for="(L, i) in layers"
      :key="i"
      v-show="L.uri"
      class="stage"
      :class="[
        L.uri2 ? 'dual' : 'single',
        { rtl: store.isRtl, front: i === activeIdx, back: i !== activeIdx },
        i === effectLayer ? effectClasses : {},
      ]"
      :style="stageTransform(L)"
      @animationend="i === effectLayer && onEffectEnd()"
    >
      <!-- 双页：两张竖图并排；RTL 时第一张在右 -->
      <template v-if="L.uri2">
        <img
          class="page page-a"
          crossorigin="anonymous"
          :class="{ 'hq-source': L.hq[0] }"
          :src="L.uri"
          :style="dualStyleFor(L, 0)"
          @load="onLayerImgDone(i, 0, $event)"
          @error="onLayerImgDone(i, 0, $event)"
        />
        <!-- 原生缓存必须直接 <img> 显示，禁止画进 8bit 2D canvas 丢 HDR；v-if/v-else + key 防止元素复用 -->
        <img
          v-if="L.hq[0]?.uri"
          key="hq-cache-0"
          class="page hq-cv"
          crossorigin="anonymous"
          :src="L.hq[0]?.uri"
          :style="dualStyleFor(L, 0)"
        />
        <canvas
          v-else
          key="hq-canvas-0"
          v-show="L.hq[0]"
          :ref="(el) => hqRef(i, 0, el)"
          class="page hq-cv"
          :style="dualStyleFor(L, 0)"
        />
        <img
          class="page page-b"
          crossorigin="anonymous"
          :class="{ 'hq-source': L.hq[1] }"
          :src="L.uri2"
          :style="dualStyleFor(L, 1)"
          @load="onLayerImgDone(i, 1, $event)"
          @error="onLayerImgDone(i, 1, $event)"
        />
        <img
          v-if="L.hq[1]?.uri"
          key="hq-cache-1"
          class="page hq-cv"
          crossorigin="anonymous"
          :src="L.hq[1]?.uri"
          :style="dualStyleFor(L, 1)"
        />
        <canvas
          v-else
          key="hq-canvas-1"
          v-show="L.hq[1]"
          :ref="(el) => hqRef(i, 1, el)"
          class="page hq-cv"
          :style="dualStyleFor(L, 1)"
        />
      </template>
      <!-- 单页：含 fit/width/custom，以及双页下的封面/横图独占/尾页 -->
      <template v-else>
        <img
          crossorigin="anonymous"
          :class="{ 'no-anim': i !== activeIdx, 'hq-source': L.hq[0] }"
          :src="L.uri"
          :style="singleImgStyle(L)"
          @load="onLayerImgDone(i, 0, $event)"
          @error="onLayerImgDone(i, 0, $event)"
        />
        <img
          v-if="L.hq[0]?.uri"
          key="hq-cache-0"
          class="hq-cv"
          crossorigin="anonymous"
          :src="L.hq[0]?.uri"
          :class="{ 'no-anim': i !== activeIdx }"
          :style="hqSingleStyle(L)"
        />
        <canvas
          v-else
          key="hq-canvas-0"
          v-show="L.hq[0]"
          :ref="(el) => hqRef(i, 0, el)"
          class="hq-cv"
          :class="{ 'no-anim': i !== activeIdx }"
          :style="hqSingleStyle(L)"
        />
      </template>
    </div>
    <div v-if="!store.dataUri" class="placeholder">
      <div class="placeholder-actions">
        <button class="placeholder-btn" @click="store.openFile">
          <svg
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
          >
            <rect x="3" y="3" width="18" height="18" rx="2" />
            <circle cx="8.5" cy="8.5" r="1.5" />
            <path d="m21 15-5-5L5 21" />
          </svg>
          {{ t("app.openImage") }}
        </button>
        <button class="placeholder-btn secondary" @click="store.openFolder">
          <svg
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="2"
            stroke-linecap="round"
            stroke-linejoin="round"
          >
            <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
          </svg>
          {{ t("app.openFolder") }}
        </button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.viewer-layer {
  position: fixed;
  inset: 0;
  z-index: 0;
  overflow: hidden;
  touch-action: none;
  background: var(--bg);
  perspective: 1200px;
}

.viewer-layer.below-titlebar {
  top: var(--titlebar-h);
}

/* 可拖动时给出抓手光标；拖动中禁用 stage 的 transform 过渡，保证跟手 */

.viewer-layer.can-pan {
  cursor: grab;
}

.viewer-layer.panning {
  cursor: grabbing;
}

.viewer-layer.panning .stage {
  transition: none;
}

.viewer-layer img,
.viewer-layer canvas {
  max-width: none;
  max-height: none;
  user-select: none;
  transform-origin: center center;
  transition: transform 300ms ease-out;
  -webkit-user-drag: none;
}

/* 高画质位图就绪后 <img> 退出布局（继续作为解码源保留） */

.hq-source {
  position: absolute;
  visibility: hidden;
  pointer-events: none;
}

/* will-change 只留在 .stage（它已是常驻合成层，且保证 back 层翻转前已光栅化）；
   img 再单独提升一层是冗余的，缩放过渡开始时浏览器会自动提升 */

/* back 层：新图先以 scale(1) 渲染，load 后才知道适配比例，
   若保留过渡会看到“缩放动画”→ 未显示的层禁用过渡，翻转时已是最终比例 */

.viewer-layer img.no-anim,
.viewer-layer canvas.no-anim {
  transition: none;
}

.stage {
  position: absolute;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  /* transform 由 stageTransform(L) 内联提供：translate(pan) rotate(rot) */
  transform-origin: center center;
  transition: transform 300ms ease-out;
  will-change: transform;
}

/* front 覆盖 back：back 始终完整渲染但被遮住，翻转瞬间无重解码 */

.stage.front {
  z-index: 2;
}

.stage.back {
  z-index: 1;
}

.stage.dual {
  flex-direction: row;
  gap: 0;
}

.stage.dual.rtl {
  flex-direction: row-reverse;
}

.stage.dual .page {
  display: block;
  flex: 0 0 auto;
  /* width/height 由内联样式按 dualLayoutFor 静态赋值（非动画） */
}

/* 幻灯片切换效果：仅 transform / opacity，GPU 友好；
   作用于新 front 层，旧图垫在底下 → fade 即真正的交叉淡入淡出 */

.effect-fade {
  animation: fx-fade 300ms ease-out;
}

.effect-flip {
  backface-visibility: hidden;
  animation: fx-flip 400ms ease-out;
}

.effect-slide {
  animation: fx-slide 300ms ease-out;
}

@keyframes fx-fade {
  from {
    opacity: 0;
  }

  to {
    opacity: 1;
  }
}

@keyframes fx-flip {
  from {
    transform: rotate(var(--rot, 0deg)) rotateY(90deg);
  }

  to {
    transform: rotate(var(--rot, 0deg)) rotateY(0deg);
  }
}

@keyframes fx-slide {
  from {
    opacity: 0;
    transform: rotate(var(--rot, 0deg)) translateX(30px);
  }

  to {
    opacity: 1;
    transform: rotate(var(--rot, 0deg)) translateX(0);
  }
}

.placeholder {
  position: absolute;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}

.placeholder-btn {
  display: inline-flex;
  gap: 10px;
  align-items: center;
  padding: 14px 32px;
  font-family: var(--font);
  font-size: 1rem;
  font-weight: 600;
  color: var(--fg);
  cursor: pointer;
  background: var(--surface-soft);
  border: 1px solid var(--border);
  border-radius: var(--radius-lg);
  isolation: isolate;
  backdrop-filter: blur(12px);
}

/* hover 底色用覆盖层 opacity 过渡（只走合成器），不动 background */

.placeholder-btn::before {
  position: absolute;
  inset: 0;
  z-index: -1;
  pointer-events: none;
  content: "";
  background: var(--muted);
  opacity: 0;
  transition: opacity 150ms;
}

.placeholder-btn:hover::before {
  opacity: 1;
}

.placeholder-actions {
  display: flex;
  gap: 12px;
}

.placeholder-btn.secondary {
  color: var(--fg-muted);
  background: transparent;
}

.placeholder-btn.secondary:hover {
  color: var(--fg);
}

.placeholder-btn svg {
  width: 20px;
  height: 20px;
  color: var(--accent);
}
</style>

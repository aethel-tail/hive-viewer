/**
 * 高画质显示位图重采样（放大/缩小均按所选算法输出，替代浏览器合成器的默认缩放）。
 *
 * 浏览器把 <img> 的缩放交给合成器，滤波只有双线性/mipmap 级别；这里自绘一张
 * “显示分辨率”的位图：非最近邻算法在强缩小时先做分步减半预滤波（原生 drawImage），
 * 最后一道统一用 WebGL 按所选核（最近邻 / 双线性 / 双三次 / Lanczos3）采样收尾。
 * 需要 WebGL 时先把 <img> 经 2D canvas 物化，避免直接上传 HTMLImageElement 的
 * EXIF 方向语义风险。任何一步失败都返回 null，调用方保持 <img> 作为回退。
 *
 * 开销：目标位图 ≈ 视口物理像素，一次生成、后台分帧执行，串行复用 GL 画布。
 */

export type ResamplingAlgorithm = "nearest" | "bilinear" | "bicubic" | "lanczos";

export const HQ_MAX_PIXELS = 12_000_000; // 目标位图面积上限（约 4K 屏级）
const STEP_LIMIT = 1.5; // 分步减半到这个倍率后交给最后一道

const ALG_INDEX: Record<ResamplingAlgorithm, number> = {
  nearest: 0,
  bilinear: 1,
  bicubic: 2,
  lanczos: 3,
};

/** 一维最近邻核（支撑半径 0.5，端点取零以免同时命中相邻像素）。 */
export function nearestKernel(x: number): number {
  return Math.abs(x) < 0.5 ? 1 : 0;
}

/** 一维双线性三角形核（支撑 1）。 */
export function bilinearKernel(x: number): number {
  const ax = Math.abs(x);
  return ax < 1 ? 1 - ax : 0;
}

/** 一维双三次核（Keys / Catmull-Rom，a = -0.5，支撑 2）。 */
export function bicubicKernel(x: number): number {
  const ax = Math.abs(x);
  if (ax < 1) {
    return 1.5 * ax * ax * ax - 2.5 * ax * ax + 1;
  }
  if (ax < 2) {
    return -0.5 * ax * ax * ax + 2.5 * ax * ax - 4 * ax + 2;
  }
  return 0;
}

function sinc(x: number): number {
  if (x === 0) {
    return 1;
  }
  const px = Math.PI * x;
  return Math.sin(px) / px;
}

/** 一维 Lanczos3 核（支撑 3）。 */
export function lanczos3Kernel(x: number): number {
  const ax = Math.abs(x);
  if (ax >= 3) {
    return 0;
  }
  return sinc(x) * sinc(x / 3);
}

/** 串行化：GL 画布/纹理是复用的，生成任务不并发。 */
let chain: Promise<unknown> = Promise.resolve();

function serialize<T>(task: () => Promise<T>): Promise<T> {
  const run = chain.then(task, task);
  chain = run.catch(() => undefined);
  return run;
}

function yieldToPaint(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve));
}

/** 按所选算法缩放到目标尺寸的高画质位图；同尺寸/超预算或失败时返回 null。 */
export function hqDownscale(
  img: HTMLImageElement,
  targetW: number,
  targetH: number,
  algorithm: ResamplingAlgorithm = "lanczos",
  opts?: { target?: HTMLCanvasElement; isStale?: () => boolean },
): Promise<HTMLCanvasElement | null> {
  const sw = img.naturalWidth;
  const sh = img.naturalHeight;
  if (!img.complete || sw === 0 || sh === 0) {
    return Promise.resolve(null);
  }
  const tw = Math.max(1, Math.round(targetW));
  const th = Math.max(1, Math.round(targetH));
  if ((tw === sw && th === sh) || tw * th > HQ_MAX_PIXELS) {
    return Promise.resolve(null);
  }
  return serialize(() => build(img, sw, sh, tw, th, algorithm, opts));
}

function stepCanvas(src: CanvasImageSource, dw: number, dh: number): HTMLCanvasElement | null {
  const canvas = document.createElement("canvas");
  canvas.width = dw;
  canvas.height = dh;
  const ctx = canvas.getContext("2d");
  if (!ctx) {
    return null;
  }
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = "high";
  ctx.drawImage(src, 0, 0, dw, dh);
  return canvas;
}

function releaseCanvas(canvas: HTMLCanvasElement): void {
  canvas.width = 1;
  canvas.height = 1;
}

async function build(
  img: HTMLImageElement,
  sw: number,
  sh: number,
  tw: number,
  th: number,
  algorithm: ResamplingAlgorithm,
  opts?: { target?: HTMLCanvasElement; isStale?: () => boolean },
): Promise<HTMLCanvasElement | null> {
  if (opts?.isStale?.()) {
    return null;
  }
  let src: CanvasImageSource = img;
  let cw = sw;
  let ch = sh;
  let stepped: HTMLCanvasElement | null = null;
  // 最近邻跳过预滤波，避免平均混合破坏单像素采样；放大与轻微缩小直接进入最终核。
  if (algorithm !== "nearest") {
    while (Math.max(cw / tw, ch / th) > STEP_LIMIT) {
      const nw = Math.max(tw, Math.round(cw / 2));
      const nh = Math.max(th, Math.round(ch / 2));
      if (nw >= cw && nh >= ch) {
        break;
      }
      const next = stepCanvas(src, nw, nh);
      if (!next) {
        if (stepped) {
          releaseCanvas(stepped);
        }
        return null;
      }
      if (src instanceof HTMLCanvasElement) {
        releaseCanvas(src); // 已画出下一步：立即释放上一张中间画布
      }
      src = next;
      cw = nw;
      ch = nh;
      stepped = next;
      await yieldToPaint();
      if (opts?.isStale?.()) {
        releaseCanvas(stepped);
        return null;
      }
    }
  }

  if (opts?.isStale?.()) {
    if (stepped) {
      releaseCanvas(stepped);
    }
    return null;
  }

  const gl = getGlPipe();
  // 未分步时先把 <img> 物化成 1:1 2D canvas（烘焙 EXIF 方向）再进 WebGL；
  // 无 GL 或失败时退回原生 drawImage（同样支持放大/缩小，画质由浏览器兜底）。
  const glSrc = gl && !stepped ? stepCanvas(img, sw, sh) : null;
  const texSrc = stepped ?? glSrc;
  const glOk = !!(gl && texSrc && resampleInto(gl, texSrc, tw, th, algorithm));

  const out = opts?.target ?? document.createElement("canvas");
  const ctx = out.getContext("2d");
  if (!ctx) {
    if (glOk && gl) {
      releaseCanvas(gl.canvas);
    }
    if (glSrc) {
      releaseCanvas(glSrc);
    }
    if (stepped) {
      releaseCanvas(stepped);
    }
    return null;
  }
  out.width = tw;
  out.height = th;
  ctx.imageSmoothingEnabled = algorithm !== "nearest";
  ctx.imageSmoothingQuality = "high";
  if (glOk && gl) {
    ctx.drawImage(gl.canvas, 0, 0, tw, th);
    releaseCanvas(gl.canvas); // 结果已拷出：释放共享 GL 画布的尺寸占用（下次用前重设）
  } else {
    ctx.drawImage(src, 0, 0, tw, th);
  }
  if (glSrc) {
    releaseCanvas(glSrc);
  }
  if (stepped) {
    releaseCanvas(stepped);
  }
  return out;
}

interface GlPipe {
  canvas: HTMLCanvasElement;
  gl: WebGLRenderingContext;
  program: WebGLProgram;
  texture: WebGLTexture;
  buffer: WebGLBuffer;
  aPos: number;
  uSrc: WebGLUniformLocation | null;
  uSrcSize: WebGLUniformLocation | null;
  uRatio: WebGLUniformLocation | null;
  uOutSize: WebGLUniformLocation | null;
  uAlg: WebGLUniformLocation | null;
}

let glPipe: GlPipe | null | undefined;

function getGlPipe(): GlPipe | null {
  if (glPipe !== undefined) {
    return glPipe;
  }
  glPipe = null;
  const canvas = document.createElement("canvas");
  const gl = canvas.getContext("webgl", {
    alpha: true,
    premultipliedAlpha: true,
    antialias: false,
    depth: false,
    stencil: false,
    preserveDrawingBuffer: true,
  });
  if (!gl) {
    return null;
  }
  const vs = compileShader(gl, gl.VERTEX_SHADER, VERTEX_SRC);
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, FRAGMENT_SRC);
  const program = gl.createProgram();
  if (!vs || !fs || !program) {
    return null;
  }
  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  gl.bindAttribLocation(program, 0, "a_pos");
  gl.linkProgram(program);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    return null;
  }
  const texture = gl.createTexture();
  const buffer = gl.createBuffer();
  if (!texture || !buffer) {
    return null;
  }
  gl.bindTexture(gl.TEXTURE_2D, texture);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
  gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
  gl.bufferData(
    gl.ARRAY_BUFFER,
    new Float32Array([-1, -1, 1, -1, -1, 1, -1, 1, 1, -1, 1, 1]),
    gl.STATIC_DRAW,
  );
  canvas.addEventListener("webglcontextlost", (e) => {
    e.preventDefault();
    glPipe = null; // 之后一律退回原生路径
  });
  glPipe = {
    canvas,
    gl,
    program,
    texture,
    buffer,
    aPos: 0,
    uSrc: gl.getUniformLocation(program, "u_src"),
    uSrcSize: gl.getUniformLocation(program, "u_src_size"),
    uRatio: gl.getUniformLocation(program, "u_ratio"),
    uOutSize: gl.getUniformLocation(program, "u_out_size"),
    uAlg: gl.getUniformLocation(program, "u_alg"),
  };
  return glPipe;
}

function compileShader(
  gl: WebGLRenderingContext,
  type: number,
  source: string,
): WebGLShader | null {
  const shader = gl.createShader(type);
  if (!shader) {
    return null;
  }
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    gl.deleteShader(shader);
    return null;
  }
  return shader;
}

/** 把 canvas 按所选核采样到 tw×th，画进共享 GL 画布。 */
function resampleInto(
  p: GlPipe,
  src: HTMLCanvasElement,
  tw: number,
  th: number,
  algorithm: ResamplingAlgorithm,
): boolean {
  try {
    const { gl } = p;
    const sw = src.width;
    const sh = src.height;
    p.canvas.width = tw;
    p.canvas.height = th;
    gl.getError(); // 清掉历史错误，下面只看本次
    gl.viewport(0, 0, tw, th);
    gl.useProgram(p.program);
    gl.bindTexture(gl.TEXTURE_2D, p.texture);
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
    gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, false);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src);
    gl.uniform1i(p.uSrc, 0);
    gl.uniform2f(p.uSrcSize, sw, sh);
    gl.uniform2f(p.uRatio, sw / tw, sh / th);
    gl.uniform2f(p.uOutSize, tw, th);
    gl.uniform1i(p.uAlg, ALG_INDEX[algorithm]);
    gl.bindBuffer(gl.ARRAY_BUFFER, p.buffer);
    gl.enableVertexAttribArray(p.aPos);
    gl.vertexAttribPointer(p.aPos, 2, gl.FLOAT, false, 0, 0);
    gl.disable(gl.BLEND);
    gl.drawArrays(gl.TRIANGLES, 0, 6);
    return gl.getError() === gl.NO_ERROR;
  } catch {
    glPipe = null; // 例如画布被跨源污染（SecurityError）：之后一律走原生路径
    return false;
  }
}

const VERTEX_SRC = `
attribute vec2 a_pos;
uniform vec2 u_out_size;
varying vec2 v_px;
void main() {
  gl_Position = vec4(a_pos, 0.0, 1.0);
  v_px = vec2((a_pos.x * 0.5 + 0.5) * u_out_size.x, (0.5 - a_pos.y * 0.5) * u_out_size.y);
}
`;

// 目标像素（左上原点）→ 源图连续坐标 → 按 u_alg 分支采样：
// 0 最近邻（1 次）、1 双线性（4 次）、2 双三次 Catmull-Rom a=-0.5（16 次）、3 Lanczos3（36 次）。
// 各核公式与上方导出的 TS kernel 保持一致；透明像素按预乘累加避免黑边，边缘抽头按夹取复制。
const FRAGMENT_SRC = `
precision highp float;
uniform sampler2D u_src;
uniform vec2 u_src_size;
uniform vec2 u_ratio;
uniform int u_alg;
varying vec2 v_px;
const float PI = 3.141592653589793;
float sinc_(float x) {
  float ax = abs(x);
  if (ax < 1e-4) return 1.0;
  return sin(PI * x) / (PI * x);
}
float bicubic_(float x) {
  float ax = abs(x);
  if (ax < 1.0) return 1.5 * ax * ax * ax - 2.5 * ax * ax + 1.0;
  if (ax < 2.0) return -0.5 * ax * ax * ax + 2.5 * ax * ax - 4.0 * ax + 2.0;
  return 0.0;
}
float lanczos3_(float x) {
  float ax = abs(x);
  if (ax >= 3.0) return 0.0;
  return sinc_(x) * sinc_(x / 3.0);
}
vec4 premul_(vec4 c) {
  return vec4(c.rgb * c.a, c.a);
}
vec4 tap_(vec2 tc) {
  vec2 tp = clamp(tc, vec2(0.0), u_src_size - 1.0);
  return texture2D(u_src, (tp + 0.5) / u_src_size);
}
void main() {
  vec2 src = (v_px + 0.5) * u_ratio - 0.5; // src texel-center space (top-left origin)
  if (u_alg == 0) {
    gl_FragColor = premul_(tap_(floor(src + 0.5)));
    return;
  }
  vec2 base = floor(src);
  if (u_alg == 1) {
    vec2 f = src - base;
    gl_FragColor =
      premul_(tap_(base)) * ((1.0 - f.x) * (1.0 - f.y)) +
      premul_(tap_(base + vec2(1.0, 0.0))) * (f.x * (1.0 - f.y)) +
      premul_(tap_(base + vec2(0.0, 1.0))) * ((1.0 - f.x) * f.y) +
      premul_(tap_(base + vec2(1.0, 1.0))) * (f.x * f.y);
    return;
  }
  vec4 acc = vec4(0.0);
  float wsum = 0.0;
  if (u_alg == 2) {
    for (int j = -1; j <= 2; j++) {
      float wy = bicubic_(src.y - (base.y + float(j)));
      for (int i = -1; i <= 2; i++) {
        float w = bicubic_(src.x - (base.x + float(i))) * wy;
        acc += premul_(tap_(base + vec2(float(i), float(j)))) * w;
        wsum += w;
      }
    }
  } else {
    for (int j = -2; j <= 3; j++) {
      float wy = lanczos3_(src.y - (base.y + float(j)));
      for (int i = -2; i <= 3; i++) {
        float w = lanczos3_(src.x - (base.x + float(i))) * wy;
        acc += premul_(tap_(base + vec2(float(i), float(j)))) * w;
        wsum += w;
      }
    }
  }
  if (wsum <= 0.0) discard;
  gl_FragColor = acc / wsum;
}
`;

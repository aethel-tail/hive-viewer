import { defineConfig } from "vite";
import vue from "@vitejs/plugin-vue";
import { resolve } from "path";

export default defineConfig({
  plugins: [
    vue(),
    {
      name: "dev-startup-modulepreload",
      transformIndexHtml: {
        order: "pre",
        handler(_html, ctx) {
          // dev 的 SFC 模块图有多层请求瀑布；生产构建由 Vite 自己处理 chunk 预加载。
          if (!ctx.server) {
            return [];
          }
          return [
            {
              tag: "link",
              attrs: { rel: "modulepreload", href: "/src/App.vue" },
              injectTo: "head-prepend" as const,
            },
          ];
        },
      },
    },
  ],
  resolve: {
    alias: {
      "@": resolve(import.meta.dirname, "src"),
    },
  },
  clearScreen: false,
  server: {
    host: "127.0.0.1",
    port: 5174,
    strictPort: true,
    // Tauri 建 WebView 前预热 HTML 与首屏静态模块图，避免 dev 首次导航集中支付 SFC 转换成本。
    warmup: {
      clientFiles: ["./index.html", "./src/main.ts"],
    },
    // Rust 产物不需要 HMR；不忽略会在 Windows 上撞 cargo 文件锁（EBUSY）
    watch: {
      ignored: ["**/src-tauri/**"],
    },
  },
  envPrefix: ["VITE_", "TAURI_ENV_"],
});

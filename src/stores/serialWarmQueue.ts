// 串行预热队列：后台同时最多 1 个 prepare，避免并发预热抢占当前页解码资源。
// replace/clear 只能取消尚未开始的项；已 invoke 的 active 任务在 WIC 完成后自然结束。
export class SerialWarmQueue {
  private pending: string[] = [];
  private running = false;
  private activePath: string | undefined;
  private readonly run: (path: string) => Promise<void>;

  constructor(run: (path: string) => Promise<void>) {
    this.run = run;
  }

  replace(paths: string[]): void {
    this.pending = [...new Set(paths)].filter((p) => p !== this.activePath);
    void this.pump();
  }

  clear(): void {
    this.pending = [];
  }

  private async pump(): Promise<void> {
    if (this.running) {
      return;
    }
    this.running = true;
    try {
      while (this.pending.length > 0) {
        const path = this.pending.shift()!;
        this.activePath = path;
        try {
          await this.run(path);
        } catch {
          // 单项预热失败静默跳过，继续后续队列
        }
      }
    } finally {
      this.activePath = undefined;
      this.running = false;
    }
  }
}

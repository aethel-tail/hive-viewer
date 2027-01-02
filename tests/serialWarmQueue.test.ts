import test from "node:test";
import assert from "node:assert/strict";
import { SerialWarmQueue } from "../src/stores/serialWarmQueue.ts";

function deferred() {
  let resolve!: () => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = () => res();
    reject = rej;
  });
  return { promise, resolve, reject };
}

// 用宏任务排空微任务链，不使用真实 sleep
function tick(): Promise<void> {
  return new Promise((r) => setImmediate(r));
}

test("SerialWarmQueue: 串行执行且 replace 只替换未开始的 pending", async () => {
  const gates = new Map<string, ReturnType<typeof deferred>>();
  const started: string[] = [];
  let active = 0;
  let maxConcurrent = 0;

  const queue = new SerialWarmQueue(async (path) => {
    started.push(path);
    active++;
    maxConcurrent = Math.max(maxConcurrent, active);
    const gate = deferred();
    gates.set(path, gate);
    try {
      await gate.promise;
    } finally {
      active--;
    }
  });

  queue.replace(["a", "b"]);
  await tick();
  assert.deepEqual(started, ["a"]);

  queue.replace(["c", "d"]);
  gates.get("a")!.resolve();
  await tick();
  assert.deepEqual(started, ["a", "c"]);

  gates.get("c")!.resolve();
  await tick();
  assert.deepEqual(started, ["a", "c", "d"]);

  gates.get("d")!.resolve();
  await tick();
  assert.deepEqual(started, ["a", "c", "d"]);
  assert.equal(maxConcurrent, 1);
  assert.equal(active, 0);
});

test("SerialWarmQueue: 单项 reject 后后续项仍执行，结束后可再次 replace", async () => {
  const gates = new Map<string, ReturnType<typeof deferred>>();
  const started: string[] = [];

  const queue = new SerialWarmQueue(async (path) => {
    started.push(path);
    if (path === "bad") {
      throw new Error("boom");
    }
    const gate = deferred();
    gates.set(path, gate);
    await gate.promise;
  });

  queue.replace(["bad", "ok"]);
  await tick();
  assert.deepEqual(started, ["bad", "ok"]);

  gates.get("ok")!.resolve();
  await tick();

  queue.replace(["next"]);
  await tick();
  assert.deepEqual(started, ["bad", "ok", "next"]);

  gates.get("next")!.resolve();
  await tick();
  assert.equal(gates.size, 2);
});

test("SerialWarmQueue: clear 取消未开始的 pending，active 完成后可再次 replace", async () => {
  const gates = new Map<string, ReturnType<typeof deferred>>();
  const started: string[] = [];

  const queue = new SerialWarmQueue(async (path) => {
    started.push(path);
    const gate = deferred();
    gates.set(path, gate);
    await gate.promise;
  });

  queue.replace(["oldActive", "oldPending"]);
  await tick();
  assert.deepEqual(started, ["oldActive"]);

  queue.clear();
  gates.get("oldActive")!.resolve();
  await tick();
  assert.deepEqual(started, ["oldActive"]);

  queue.replace(["fresh"]);
  await tick();
  assert.deepEqual(started, ["oldActive", "fresh"]);

  gates.get("fresh")!.resolve();
  await tick();
  assert.equal(gates.size, 2);
});

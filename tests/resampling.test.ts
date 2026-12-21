import test from "node:test";
import assert from "node:assert/strict";
import {
  nearestKernel,
  bilinearKernel,
  bicubicKernel,
  lanczos3Kernel,
} from "../src/hqDownscale.ts";

const EPS = 1e-12;

test("nearestKernel: 单点峰值与支撑半径 0.5", () => {
  assert.equal(nearestKernel(0), 1);
  assert.equal(nearestKernel(0.49), 1);
  assert.equal(nearestKernel(-0.49), 1);
  assert.equal(nearestKernel(0.5), 0);
  assert.equal(nearestKernel(-0.5), 0);
  assert.equal(nearestKernel(1), 0);
  assert.equal(nearestKernel(-1), 0);
});

test("bilinearKernel: 三角形峰值、半值与支撑区间 [-1, 1]", () => {
  assert.equal(bilinearKernel(0), 1);
  assert.equal(bilinearKernel(0.5), 0.5);
  assert.equal(bilinearKernel(-0.5), 0.5);
  assert.equal(bilinearKernel(1), 0);
  assert.equal(bilinearKernel(-1), 0);
  assert.equal(bilinearKernel(1.5), 0);
});

test("bicubicKernel (Keys/Catmull-Rom a=-0.5): 节点值、负瓣与支撑区间 [-2, 2]", () => {
  assert.equal(bicubicKernel(0), 1);
  assert.equal(bicubicKernel(1), 0);
  assert.equal(bicubicKernel(-1), 0);
  assert.equal(bicubicKernel(2), 0);
  assert.equal(bicubicKernel(-2), 0);
  assert.equal(bicubicKernel(2.5), 0);
  assert.ok(Math.abs(bicubicKernel(0.5) - 0.5625) < EPS); // 9/16
  assert.ok(Math.abs(bicubicKernel(1.5) - -0.0625) < EPS); // -1/16
  assert.equal(bicubicKernel(-0.75), bicubicKernel(0.75));
});

test("lanczos3Kernel: 峰值、整数零点与支撑区间 [-3, 3]", () => {
  assert.equal(lanczos3Kernel(0), 1);
  assert.ok(Math.abs(lanczos3Kernel(1)) < EPS);
  assert.ok(Math.abs(lanczos3Kernel(2)) < EPS);
  assert.equal(lanczos3Kernel(3), 0);
  assert.equal(lanczos3Kernel(-3), 0);
  assert.equal(lanczos3Kernel(4), 0);
  assert.ok(Math.abs(lanczos3Kernel(0.5) - 6 / Math.PI ** 2) < EPS);
  assert.ok(Math.abs(lanczos3Kernel(1.5) - -4 / (3 * Math.PI ** 2)) < EPS);
  assert.ok(Math.abs(lanczos3Kernel(2.5) - 6 / (25 * Math.PI ** 2)) < EPS);
  assert.ok(Math.abs(lanczos3Kernel(-0.75) - lanczos3Kernel(0.75)) < EPS);
});

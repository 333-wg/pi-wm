#!/usr/bin/env node
// Focused correctness checks. Passing these is not a performance benchmark.
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { join } from "node:path";
import assert from "node:assert/strict";

const root = fileURLToPath(new URL("..", import.meta.url));
const json = (path) => JSON.parse(readFileSync(join(root, path), "utf8"));
const run = (label, args) => {
	console.log(`\n${label}`);
	const result = spawnSync(process.execPath, args, { cwd: root, stdio: "inherit" });
	if (result.error) throw result.error;
	if (result.status !== 0) process.exit(result.status ?? 1);
};

console.log("检查内部包依赖和锁文件");
const lock = json("package-lock.json");
for (const workspace of ["apps/gateway", "apps/web"]) {
	assert.equal(json(`${workspace}/package.json`).dependencies["@wuming/observability"], "0.1.0");
	assert.equal(lock.packages[workspace].dependencies["@wuming/observability"], "0.1.0");
}
assert.equal(lock.packages["packages/observability"].version, "0.1.0");
assert.equal(lock.packages["node_modules/@wuming/observability"].resolved, "packages/observability");
// Backend imports must not eagerly load React hooks.
assert(!readFileSync(join(root, "packages/observability/src/index.ts"), "utf8").includes("react-hooks"));

run("构建后端及公共类型", ["node_modules/typescript/bin/tsc", "-b", "--pretty", "false"]);
run("检查前端类型", [
	"node_modules/typescript/bin/tsc",
	"-p",
	"apps/web/tsconfig.json",
	"--noEmit",
	"--pretty",
	"false",
]);
run("检查受影响工作区的测试类型", ["scripts/check-tests.mjs", "--only", "web,gateway,orchestrator,observability"]);
run("运行性能优化回归测试", [
	"node_modules/vitest/vitest.mjs",
	"run",
	"packages/observability/test/performance-monitor.test.ts",
	"packages/orchestrator/test/snapshot-batch.test.ts",
	"apps/gateway/test/team-change-notification.test.ts",
	"apps/gateway/test/agent-teams.test.ts",
	"apps/web/test/network-cache.test.ts",
	"apps/web/test/refresh-loop.test.ts",
	"apps/web/test/performance-utils.test.ts",
	"apps/web/test/visible-polling.test.ts",
]);
console.log("\n依赖、类型及定向回归检查通过。延迟、帧率和渲染次数的改善幅度需要单独测量；本脚本不作百分比承诺。");

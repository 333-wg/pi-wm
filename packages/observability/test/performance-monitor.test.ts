import { describe, expect, it, vi } from "vitest";
import { createElement } from "react";
import { renderToString } from "react-dom/server";
import { PerformanceMonitor } from "../src/performance-monitor.js";
import { useTrackedAsync } from "../src/react-hooks.js";

describe("bounded performance monitoring", () => {
	it("bounds both samples and metric names to the retained window", () => {
		const monitor = new PerformanceMonitor({ maxHistorySize: 3 });
		monitor.trackCustom("evicted", 50);
		for (let i = 0; i < 1000; i++) monitor.trackCustom("refresh", i);
		expect(monitor.export().metrics).toHaveLength(3);
		expect(monitor.getStats("refresh")).toMatchObject({
			count: 3,
			minDuration: 997,
			maxDuration: 999,
			avgDuration: 998,
		});
		expect(monitor.getStats("evicted")).toBeUndefined();
		for (let i = 0; i < 1000; i++) monitor.trackCustom(`unique-${i}`, 1);
		expect(monitor.getAllStats()).toHaveLength(3);
		monitor.clear();
		expect(monitor.getAllStats()).toEqual([]);
	});
	it("never lets diagnostic callbacks break operations", async () => {
		const fail = () => {
			throw new Error("diagnostic sink offline");
		};
		const monitor = new PerformanceMonitor({ onMetric: fail, onSlowOperation: fail, slowApiThreshold: -1 });
		expect(monitor.trackApiCallSync("sync", () => 42)).toBe(42);
		await expect(monitor.trackApiCall("async", async () => 43)).resolves.toBe(43);
		const original = new Error("business failure");
		await expect(
			monitor.trackApiCall("failure", async () => {
				throw original;
			})
		).rejects.toBe(original);
	});
	it("does no tracking when disabled and still executes the operation", async () => {
		const onMetric = vi.fn();
		const monitor = new PerformanceMonitor({ enabled: false, onMetric });
		await expect(monitor.trackApiCall("api", async () => false)).resolves.toBe(false);
		monitor.trackCustom("custom", 100);
		expect(onMetric).not.toHaveBeenCalled();
		expect(monitor.getAllStats()).toEqual([]);
	});
	it("renders the async hook's initial loading state without destructuring a ref", () => {
		function Probe() {
			const [data, loading] = useTrackedAsync("probe", async () => "done", []);
			return createElement("span", null, loading ? "loading" : data);
		}
		expect(renderToString(createElement(Probe))).toBe("<span>loading</span>");
	});
});

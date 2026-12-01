import { afterEach, expect, it, vi } from "vitest";
import { startRefreshLoop } from "../src/lib/refresh-loop.js";
class Visibility extends EventTarget {
	hidden = false;
	set(hidden: boolean) {
		this.hidden = hidden;
		this.dispatchEvent(new Event("visibilitychange"));
	}
}
afterEach(() => vi.useRealTimers());

it("waits five seconds after a successful refresh and coalesces bursts of pushes", async () => {
	vi.useFakeTimers();
	const task = vi.fn(async () => {});
	const loop = startRefreshLoop(task, 5000, new Visibility());
	await vi.advanceTimersByTimeAsync(4999);
	expect(task).toHaveBeenCalledTimes(1);
	await vi.advanceTimersByTimeAsync(1);
	expect(task).toHaveBeenCalledTimes(2);
	for (let i = 0; i < 100; i++) loop.request();
	await vi.advanceTimersByTimeAsync(50);
	expect(task).toHaveBeenCalledTimes(3);
	loop.stop();
});

it("never overlaps requests and preserves an invalidation received in flight", async () => {
	vi.useFakeTimers();
	let done!: () => void;
	const task = vi
		.fn()
		.mockImplementationOnce(
			() =>
				new Promise<void>((resolve) => {
					done = resolve;
				})
		)
		.mockResolvedValue(undefined);
	const loop = startRefreshLoop(task, 5000, new Visibility());
	for (let i = 0; i < 100; i++) loop.request();
	await vi.advanceTimersByTimeAsync(10_000);
	expect(task).toHaveBeenCalledTimes(1);
	done();
	await vi.advanceTimersByTimeAsync(50);
	expect(task).toHaveBeenCalledTimes(2);
	await vi.advanceTimersByTimeAsync(4999);
	expect(task).toHaveBeenCalledTimes(2);
	loop.stop();
});

it("pauses while hidden, refreshes on return, retries failures and stops cleanly", async () => {
	vi.useFakeTimers();
	const visibility = new Visibility();
	visibility.hidden = true;
	const task = vi.fn().mockRejectedValueOnce(new Error("offline")).mockResolvedValue(undefined);
	const loop = startRefreshLoop(task, 5000, visibility);
	loop.request();
	await vi.advanceTimersByTimeAsync(20_000);
	expect(task).not.toHaveBeenCalled();
	visibility.set(false);
	await vi.advanceTimersByTimeAsync(5000);
	expect(task).toHaveBeenCalledTimes(2);
	visibility.set(true);
	loop.request();
	await vi.advanceTimersByTimeAsync(20_000);
	expect(task).toHaveBeenCalledTimes(2);
	loop.stop();
	visibility.set(false);
	loop.request();
	await vi.advanceTimersByTimeAsync(20_000);
	expect(task).toHaveBeenCalledTimes(2);
});

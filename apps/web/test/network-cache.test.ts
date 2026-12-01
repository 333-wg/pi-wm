import { afterEach, expect, it, vi } from "vitest";
import { RequestCache } from "../src/lib/network-cache.js";

function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (error: Error) => void;
	const promise = new Promise<T>((yes, no) => {
		resolve = yes;
		reject = no;
	});
	return { promise, resolve, reject };
}
afterEach(() => vi.useRealTimers());

it("deduplicates cold loads and notifies subscribers after background revalidation", async () => {
	vi.useFakeTimers();
	const cache = new RequestCache();
	const first = deferred<string>();
	const fetcher = vi.fn(() => first.promise);
	const a = cache.fetch("team", fetcher);
	const b = cache.fetch("team", fetcher);
	first.resolve("old");
	expect(await Promise.all([a, b])).toEqual(["old", "old"]);
	expect(fetcher).toHaveBeenCalledOnce();
	await vi.advanceTimersByTimeAsync(5001);
	const next = deferred<string>();
	const listener = vi.fn(() => cache.peek("team"));
	const unsubscribe = cache.subscribe("team", listener);
	expect(await cache.fetch("team", () => next.promise)).toBe("old");
	expect(listener).not.toHaveBeenCalled();
	next.resolve("new");
	await vi.advanceTimersByTimeAsync(0);
	expect(listener).toHaveReturnedWith("new");
	unsubscribe();
	cache.invalidate("team");
	expect(listener).toHaveBeenCalledOnce();
});

it("supports falsy stale data and handles failed background fetches", async () => {
	const cache = new RequestCache();
	await cache.fetch("flag", async () => false, 0);
	const failure = deferred<boolean>();
	expect(await cache.fetch("flag", () => failure.promise, 0)).toBe(false);
	failure.reject(new Error("offline"));
	await new Promise((resolve) => setImmediate(resolve));
	expect(cache.peek("flag")).toBe(false);
	await expect(
		cache.fetch("cold-failure", async () => {
			throw new Error("offline");
		})
	).rejects.toThrow("offline");
	cache.prefetch("prefetch-failure", async () => {
		throw new Error("offline");
	});
	await new Promise((resolve) => setImmediate(resolve));
});

it("does not resurrect invalidated data when an older request finishes", async () => {
	const cache = new RequestCache();
	const old = deferred<string>();
	const pending = cache.fetch("team", () => old.promise);
	cache.invalidate("team");
	await cache.fetch("team", async () => "new");
	old.resolve("old");
	await pending;
	expect(cache.peek("team")).toBe("new");
});

it("bounds the cache with LRU eviction and supports global invalidation patterns", async () => {
	const cache = new RequestCache(2);
	await cache.fetch("team:a", async () => 1);
	await cache.fetch("team:b", async () => 2);
	await cache.fetch("team:a", async () => 10);
	await cache.fetch("team:c", async () => 3);
	expect(cache.getStats().keys).toEqual(["team:a", "team:c"]);
	cache.invalidatePattern(/^team:/g);
	expect(cache.getStats().size).toBe(0);
});

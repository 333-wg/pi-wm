import { useCallback, useEffect, useRef, useState, type DependencyList } from "react";

interface CacheEntry {
	data: unknown;
	hasData: boolean;
	timestamp: number;
	promise?: Promise<unknown>;
}

/** SWR cache with subscriptions and identity guards for invalidated in-flight requests. */
export class RequestCache {
	private readonly cache = new Map<string, CacheEntry>();
	private readonly listeners = new Map<string, Set<() => void>>();
	constructor(private readonly maxEntries = 200) {
		if (!Number.isInteger(maxEntries) || maxEntries < 1) throw new Error("maxEntries must be a positive integer");
	}

	peek<T>(key: string): T | undefined {
		return this.cache.get(key)?.data as T | undefined;
	}

	subscribe(key: string, listener: () => void): () => void {
		const listeners = this.listeners.get(key) ?? new Set();
		listeners.add(listener);
		this.listeners.set(key, listeners);
		return () => {
			listeners.delete(listener);
			if (!listeners.size) this.listeners.delete(key);
		};
	}

	private notify(key: string): void {
		for (const listener of this.listeners.get(key) ?? []) listener();
	}

	async fetch<T>(key: string, fetcher: () => Promise<T>, ttl = 5000): Promise<T> {
		let entry = this.cache.get(key);
		if (entry) {
			// Refresh LRU order without changing request identity.
			this.cache.delete(key);
			this.cache.set(key, entry);
			if (entry.hasData && Date.now() - entry.timestamp < ttl) return entry.data as T;
			if (entry.promise) return entry.hasData ? (entry.data as T) : (entry.promise as Promise<T>);
		} else {
			entry = { data: undefined, hasData: false, timestamp: 0 };
			this.cache.set(key, entry);
			while (this.cache.size > this.maxEntries) this.cache.delete(this.cache.keys().next().value!);
		}
		const current = entry;
		const promise = Promise.resolve()
			.then(fetcher)
			.then((data) => {
				// An invalidation, eviction or newer request wins over this response.
				if (this.cache.get(key) === current) {
					current.data = data;
					current.hasData = true;
					current.timestamp = Date.now();
					delete current.promise;
					this.notify(key);
				}
				return data;
			})
			.catch((error) => {
				if (this.cache.get(key) === current) delete current.promise;
				throw error;
			});
		current.promise = promise;
		if (current.hasData) {
			// Background failure keeps stale data; the next fetch retries.
			void promise.catch(() => {});
			return current.data as T;
		}
		return promise;
	}

	prefetch<T>(key: string, fetcher: () => Promise<T>): void {
		void this.fetch(key, fetcher).catch(() => {});
	}
	invalidate(key: string): void {
		this.cache.delete(key);
		this.notify(key);
	}
	invalidatePattern(pattern: RegExp): void {
		for (const key of this.cache.keys()) {
			pattern.lastIndex = 0;
			if (pattern.test(key)) this.invalidate(key);
		}
	}
	clear(): void {
		const keys = [...this.cache.keys()];
		this.cache.clear();
		for (const key of keys) this.notify(key);
	}
	getStats() {
		return { size: this.cache.size, keys: [...this.cache.keys()] };
	}
}

export const requestCache = new RequestCache();
interface UseCachedDataOptions<T> {
	key: string;
	fetcher: () => Promise<T>;
	ttl?: number;
	enabled?: boolean;
}
interface UseCachedDataResult<T> {
	data: T | undefined;
	loading: boolean;
	error: Error | undefined;
	refetch: () => void;
}

export function useCachedData<T>({
	key,
	fetcher,
	ttl,
	enabled = true,
}: UseCachedDataOptions<T>): UseCachedDataResult<T> {
	const fetcherRef = useRef(fetcher);
	useEffect(() => {
		fetcherRef.current = fetcher;
	}, [fetcher]);
	const [version, setVersion] = useState(0);
	const [state, setState] = useState<{ key: string; data: T | undefined; loading: boolean; error: Error | undefined }>({
		key,
		data: requestCache.peek<T>(key),
		loading: enabled,
		error: undefined,
	});
	useEffect(() => {
		let active = true;
		setState({ key, data: requestCache.peek<T>(key), loading: enabled, error: undefined });
		if (!enabled) return;
		const update = () => {
			if (active) setState({ key, data: requestCache.peek<T>(key), loading: false, error: undefined });
		};
		const unsubscribe = requestCache.subscribe(key, update);
		void requestCache
			.fetch(key, () => fetcherRef.current(), ttl)
			.then(update)
			.catch((error) => {
				if (active)
					setState((current) => ({
						...current,
						loading: false,
						error: error instanceof Error ? error : new Error(String(error)),
					}));
			});
		return () => {
			active = false;
			unsubscribe();
		};
	}, [key, ttl, enabled, version]);
	const refetch = useCallback(() => {
		requestCache.invalidate(key);
		setVersion((value) => value + 1);
	}, [key]);
	return {
		data: state.key === key ? state.data : requestCache.peek<T>(key),
		loading: enabled && (state.key !== key || state.loading),
		error: state.key === key ? state.error : undefined,
		refetch,
	};
}

export function usePrefetch() {
	return useCallback(<T>(key: string, fetcher: () => Promise<T>) => requestCache.prefetch(key, fetcher), []);
}

export function useAbortableFetch<T>(
	fetcher: (signal: AbortSignal) => Promise<T>,
	deps: DependencyList
): UseCachedDataResult<T> {
	const [data, setData] = useState<T>();
	const [loading, setLoading] = useState(true);
	const [error, setError] = useState<Error>();
	const [version, setVersion] = useState(0);
	useEffect(() => {
		const controller = new AbortController();
		setData(undefined);
		setLoading(true);
		setError(undefined);
		void Promise.resolve()
			.then(() => fetcher(controller.signal))
			.then((result) => {
				if (!controller.signal.aborted) {
					setData(result);
					setLoading(false);
				}
			})
			.catch((cause) => {
				if (!controller.signal.aborted) {
					setError(cause instanceof Error ? cause : new Error(String(cause)));
					setLoading(false);
				}
			});
		return () => controller.abort();
	}, [...deps, version]);
	const refetch = useCallback(() => setVersion((value) => value + 1), []);
	return { data, loading, error, refetch };
}

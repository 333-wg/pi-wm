import {
	useCallback,
	useEffect,
	useMemo,
	useRef,
	useState,
	type DependencyList,
	type ProfilerOnRenderCallback,
} from "react";
import { PerformanceMonitor, globalMonitor } from "./performance-monitor.js";

/** Profiler callback: React supplies actual render duration, not time between updates. */
export function useRenderPerformance(
	componentName: string,
	monitor: PerformanceMonitor = globalMonitor
): ProfilerOnRenderCallback {
	return useCallback(
		(_id, phase, actualDuration) => {
			monitor.trackRender(componentName, actualDuration, { phase });
		},
		[componentName, monitor]
	);
}

/** Track lifecycle and committed renders. Use React.Profiler for render durations. */
export function usePerformanceTracking(
	componentName: string,
	monitor: PerformanceMonitor = globalMonitor,
	metadata?: Record<string, unknown>
): void {
	const renderCount = useRef(0);
	const metadataRef = useRef(metadata);
	useEffect(() => {
		metadataRef.current = metadata;
	});
	useEffect(() => {
		renderCount.current = 0;
		const mountedAt = performance.now();
		monitor.trackCustom(`${componentName}:mount`, 0, metadataRef.current);
		return () =>
			monitor.trackCustom(`${componentName}:lifetime`, performance.now() - mountedAt, {
				...metadataRef.current,
				renderCount: renderCount.current,
			});
	}, [componentName, monitor]);
	useEffect(() => {
		renderCount.current++;
	});
}

export function useTrackedMemo<T>(
	name: string,
	factory: () => T,
	deps: DependencyList,
	monitor: PerformanceMonitor = globalMonitor
): T {
	return useMemo(() => {
		const start = performance.now();
		try {
			return factory();
		} finally {
			monitor.trackCustom(`memo:${name}`, performance.now() - start);
		}
	}, [name, monitor, ...deps]);
}

export function useTrackedAsync<T>(
	name: string,
	factory: () => Promise<T>,
	deps: DependencyList,
	monitor: PerformanceMonitor = globalMonitor
): [T | undefined, boolean, Error | undefined] {
	const [state, setState] = useState<{ data?: T; loading: boolean; error?: Error }>({ loading: true });
	useEffect(() => {
		let cancelled = false;
		setState({ loading: true });
		void monitor
			.trackApiCall(`async:${name}`, () => Promise.resolve().then(factory))
			.then((data) => {
				if (!cancelled) setState({ data, loading: false });
			})
			.catch((error) => {
				if (!cancelled) setState({ error: error instanceof Error ? error : new Error(String(error)), loading: false });
			});
		return () => {
			cancelled = true;
		};
	}, [name, monitor, ...deps]);
	return [state.data, state.loading, state.error];
}

export function usePerformanceTimer(name: string, monitor: PerformanceMonitor = globalMonitor): () => () => void {
	return useCallback(() => {
		const start = performance.now();
		return () => monitor.trackCustom(name, performance.now() - start);
	}, [name, monitor]);
}

/**
 * Performance monitoring utilities for tracking render times, API calls, and slow operations.
 *
 * Usage:
 * ```typescript
 * import { PerformanceMonitor } from '@wuming/observability';
 *
 * const monitor = new PerformanceMonitor({
 *   slowRenderThreshold: 100,
 *   slowApiThreshold: 1000,
 *   onSlowOperation: (metric) => console.warn('Slow operation detected', metric),
 * });
 *
 * // In React: useRenderPerformance from '@wuming/observability/react'
 * // supplies React.Profiler's onRender callback (actualDuration).
 *
 * // For API calls
 * const result = await monitor.trackApiCall('team.get', () => fetch(...));
 * ```
 */

export interface PerformanceMetric {
	type: "render" | "api" | "query" | "custom";
	name: string;
	duration: number;
	timestamp: number;
	metadata?: Record<string, unknown>;
}

export interface PerformanceStats {
	name: string;
	count: number;
	totalDuration: number;
	avgDuration: number;
	minDuration: number;
	maxDuration: number;
	p50Duration: number;
	p95Duration: number;
	p99Duration: number;
}

export interface PerformanceMonitorConfig {
	slowRenderThreshold?: number; // ms, default 100
	slowApiThreshold?: number; // ms, default 1000
	slowQueryThreshold?: number; // ms, default 500
	enabled?: boolean;
	maxHistorySize?: number; // default 1000
	onSlowOperation?: (metric: PerformanceMetric) => void;
	onMetric?: (metric: PerformanceMetric) => void;
}

export class PerformanceMonitor {
	private readonly config: Required<PerformanceMonitorConfig>;
	private readonly metrics: PerformanceMetric[] = [];

	constructor(config: PerformanceMonitorConfig = {}) {
		this.config = {
			slowRenderThreshold: config.slowRenderThreshold ?? 100,
			slowApiThreshold: config.slowApiThreshold ?? 1000,
			slowQueryThreshold: config.slowQueryThreshold ?? 500,
			enabled: config.enabled ?? true,
			maxHistorySize: Number.isFinite(config.maxHistorySize) ? Math.max(1, Math.floor(config.maxHistorySize!)) : 1000,
			onSlowOperation: config.onSlowOperation ?? (() => {}),
			onMetric: config.onMetric ?? (() => {}),
		};
	}

	/**
	 * Track a component render time
	 */
	trackRender(component: string, duration: number, metadata?: Record<string, unknown>): void {
		if (!this.config.enabled) return;

		const metric: PerformanceMetric = {
			type: "render",
			name: component,
			duration,
			timestamp: Date.now(),
			...(metadata === undefined ? {} : { metadata }),
		};

		this.recordMetric(metric);

		if (duration > this.config.slowRenderThreshold) {
			this.notifySlow(metric);
		}
	}

	/**
	 * Track an API call duration
	 */
	async trackApiCall<T>(endpoint: string, fn: () => Promise<T>, metadata?: Record<string, unknown>): Promise<T> {
		if (!this.config.enabled) return fn();

		const start = performance.now();
		try {
			const result = await fn();
			const duration = performance.now() - start;

			const metric: PerformanceMetric = {
				type: "api",
				name: endpoint,
				duration,
				timestamp: Date.now(),
				metadata: { ...metadata, success: true },
			};

			this.recordMetric(metric);

			if (duration > this.config.slowApiThreshold) {
				this.notifySlow(metric);
			}

			return result;
		} catch (error) {
			const duration = performance.now() - start;

			const metric: PerformanceMetric = {
				type: "api",
				name: endpoint,
				duration,
				timestamp: Date.now(),
				metadata: { ...metadata, success: false, error: String(error) },
			};

			this.recordMetric(metric);
			throw error;
		}
	}

	/**
	 * Track a synchronous API call
	 */
	trackApiCallSync<T>(endpoint: string, fn: () => T, metadata?: Record<string, unknown>): T {
		if (!this.config.enabled) return fn();

		const start = performance.now();
		try {
			const result = fn();
			const duration = performance.now() - start;

			const metric: PerformanceMetric = {
				type: "api",
				name: endpoint,
				duration,
				timestamp: Date.now(),
				metadata: { ...metadata, success: true },
			};

			this.recordMetric(metric);

			if (duration > this.config.slowApiThreshold) {
				this.notifySlow(metric);
			}

			return result;
		} catch (error) {
			const duration = performance.now() - start;

			const metric: PerformanceMetric = {
				type: "api",
				name: endpoint,
				duration,
				timestamp: Date.now(),
				metadata: { ...metadata, success: false, error: String(error) },
			};

			this.recordMetric(metric);
			throw error;
		}
	}

	/**
	 * Track a database query duration
	 */
	trackQuery(query: string, duration: number, metadata?: Record<string, unknown>): void {
		if (!this.config.enabled) return;

		const metric: PerformanceMetric = {
			type: "query",
			name: query,
			duration,
			timestamp: Date.now(),
			...(metadata === undefined ? {} : { metadata }),
		};

		this.recordMetric(metric);

		if (duration > this.config.slowQueryThreshold) {
			this.notifySlow(metric);
		}
	}

	/**
	 * Track a custom operation
	 */
	trackCustom(name: string, duration: number, metadata?: Record<string, unknown>): void {
		if (!this.config.enabled) return;

		const metric: PerformanceMetric = {
			type: "custom",
			name,
			duration,
			timestamp: Date.now(),
			...(metadata === undefined ? {} : { metadata }),
		};

		this.recordMetric(metric);
	}

	/**
	 * Start a timer for manual tracking
	 */
	startTimer(): () => number {
		const start = performance.now();
		return () => performance.now() - start;
	}

	/**
	 * Get statistics for a specific metric
	 */
	getStats(name: string): PerformanceStats | undefined {
		const durations = this.metrics.filter((metric) => metric.name === name).map((metric) => metric.duration);
		if (!durations || durations.length === 0) return undefined;

		const sorted = [...durations].sort((a, b) => a - b);
		const sum = sorted.reduce((acc, val) => acc + val, 0);

		return {
			name,
			count: sorted.length,
			totalDuration: sum,
			avgDuration: sum / sorted.length,
			minDuration: sorted[0]!,
			maxDuration: sorted[sorted.length - 1]!,
			p50Duration: this.percentile(sorted, 0.5),
			p95Duration: this.percentile(sorted, 0.95),
			p99Duration: this.percentile(sorted, 0.99),
		};
	}

	/**
	 * Get all statistics grouped by type
	 */
	getAllStats(type?: PerformanceMetric["type"]): PerformanceStats[] {
		const names = Array.from(new Set(this.metrics.map((metric) => metric.name)));
		const filtered = type
			? names.filter((name) => this.metrics.some((m) => m.name === name && m.type === type))
			: names;

		return filtered
			.map((name) => this.getStats(name))
			.filter((stats): stats is PerformanceStats => stats !== undefined)
			.sort((a, b) => b.avgDuration - a.avgDuration);
	}

	/**
	 * Get recent slow operations
	 */
	getSlowOperations(limit = 20): PerformanceMetric[] {
		return [...this.metrics]
			.filter((m) => {
				if (m.type === "render") return m.duration > this.config.slowRenderThreshold;
				if (m.type === "api") return m.duration > this.config.slowApiThreshold;
				if (m.type === "query") return m.duration > this.config.slowQueryThreshold;
				return false;
			})
			.sort((a, b) => b.timestamp - a.timestamp)
			.slice(0, limit);
	}

	/**
	 * Clear all metrics
	 */
	clear(): void {
		this.metrics.length = 0;
	}

	/**
	 * Export metrics as JSON
	 */
	export(): {
		config: Omit<Required<PerformanceMonitorConfig>, "onSlowOperation" | "onMetric">;
		metrics: PerformanceMetric[];
		stats: PerformanceStats[];
	} {
		const { onSlowOperation, onMetric, ...config } = this.config;
		return {
			config,
			metrics: [...this.metrics],
			stats: this.getAllStats(),
		};
	}

	private recordMetric(metric: PerformanceMetric): void {
		// Add to history
		this.metrics.push(metric);
		if (this.metrics.length > this.config.maxHistorySize) {
			this.metrics.shift();
		}

		// Diagnostics must never change the result of a business operation.
		try {
			this.config.onMetric(metric);
		} catch {
			/* Ignore diagnostic sink failures. */
		}
	}

	private notifySlow(metric: PerformanceMetric): void {
		try {
			this.config.onSlowOperation(metric);
		} catch {
			/* Ignore diagnostic sink failures. */
		}
	}

	private percentile(sorted: number[], p: number): number {
		const index = Math.ceil(sorted.length * p) - 1;
		return sorted[Math.max(0, index)]!;
	}
}

/**
 * Global singleton instance for easy access
 */
export const globalMonitor = new PerformanceMonitor({
	enabled: (() => {
		try {
			return typeof window !== "undefined" && localStorage.getItem("wuming.perfMonitor") === "true";
		} catch {
			return false;
		}
	})(),
	onSlowOperation: (metric) => {
		console.warn(
			`[Performance] Slow ${metric.type}: ${metric.name} took ${metric.duration.toFixed(2)}ms`,
			metric.metadata
		);
	},
});

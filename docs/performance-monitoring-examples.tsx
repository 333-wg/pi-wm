/**
 * Example: Applying Performance Monitoring to PersistentAgentTeams
 *
 * This file demonstrates how to integrate performance monitoring into the
 * PersistentAgentTeams component to track slow renders and API calls.
 */

import { useEffect, useCallback, useState } from 'react';
import { usePerformanceTracking, usePerformanceTimer } from '@wuming/observability/react';
import { globalMonitor } from '@wuming/observability';

/**
 * Example 1: Track component render performance
 */
export function PersistentAgentTeamsWithMonitoring(props: Props) {
	// Add performance tracking
	usePerformanceTracking('PersistentAgentTeams', globalMonitor, {
		workspaceId: props.workspaceId,
		connected: props.connected,
	});

	// ... rest of component
}

/**
 * Example 2: Track API calls
 */
export function useTeamData(workspaceId: string) {
	const [teams, setTeams] = useState<AgentTeamSummary[]>([]);

	const refresh = useCallback(async () => {
		// Wrap API call with monitoring
		const result = await globalMonitor.trackApiCall(
			'team.list',
			async () => {
				const teams = await listTeams(workspaceId);
				return teams;
			},
			{ workspaceId }
		);

		setTeams(result);
	}, [workspaceId]);

	return { teams, refresh };
}

/**
 * Example 3: Track expensive computations
 */
export function useTaskLayout(tasks: AgentTeamTask[]) {
	const getTimer = usePerformanceTimer('layoutStudioTasks');

	const layout = useMemo(() => {
		const stop = getTimer();
		const result = layoutStudioTasks(tasks);
		stop(); // Automatically tracks duration
		return result;
	}, [tasks, getTimer]);

	return layout;
}

/**
 * Example 4: Monitor slow operations in real-time
 */
export function PerformanceDebugPanel() {
	const [slowOps, setSlowOps] = useState<PerformanceMetric[]>([]);

	useEffect(() => {
		// Update every 5 seconds
		const interval = setInterval(() => {
			setSlowOps(globalMonitor.getSlowOperations(10));
		}, 5000);

		return () => clearInterval(interval);
	}, []);

	if (slowOps.length === 0) return null;

	return (
		<div className="performance-debug">
			<h3>⚠️ Slow Operations Detected</h3>
			<ul>
				{slowOps.map((op, i) => (
					<li key={i}>
						<strong>{op.name}</strong> ({op.type}): {op.duration.toFixed(2)}ms
						{op.metadata && <pre>{JSON.stringify(op.metadata, null, 2)}</pre>}
					</li>
				))}
			</ul>
		</div>
	);
}

/**
 * Example 5: Export performance report
 */
export function exportPerformanceReport() {
	const report = globalMonitor.export();

	// Show statistics in console
	console.table(report.stats);

	// Download as JSON
	const blob = new Blob([JSON.stringify(report, null, 2)], { type: 'application/json' });
	const url = URL.createObjectURL(blob);
	const a = document.createElement('a');
	a.href = url;
	a.download = `performance-report-${Date.now()}.json`;
	a.click();
	URL.revokeObjectURL(url);
}

/**
 * Example 6: Enable monitoring in development
 */
if (process.env.NODE_ENV === 'development') {
	// Enable performance monitoring
	localStorage.setItem('wuming.perfMonitor', 'true');

	// Log slow operations to console
	const monitor = new PerformanceMonitor({
		slowRenderThreshold: 50, // Lower threshold in dev
		slowApiThreshold: 500,
		onSlowOperation: (metric) => {
			console.warn(
				`🐢 Slow ${metric.type}: ${metric.name} took ${metric.duration.toFixed(2)}ms`,
				metric.metadata
			);
		},
	});

	// Expose to window for debugging
	(window as any).__perfMonitor = monitor;
}

/**
 * Example 7: Automated performance testing
 */
export async function runPerformanceTest() {
	const monitor = new PerformanceMonitor();

	// Simulate team operations
	for (let i = 0; i < 10; i++) {
		await monitor.trackApiCall('team.get', async () => {
			await new Promise(resolve => setTimeout(resolve, Math.random() * 100));
		});
	}

	// Get statistics
	const stats = monitor.getStats('team.get');

	// Assert performance requirements
	if (stats && stats.p95Duration > 200) {
		throw new Error(`team.get P95 latency too high: ${stats.p95Duration}ms`);
	}

	return stats;
}

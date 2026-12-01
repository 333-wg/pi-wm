/**
 * Code splitting utilities and lazy loading components
 *
 * Reduces initial bundle size and improves loading performance
 */

import { lazy, Suspense, ComponentType } from "react";
import { TeamListSkeleton, MessageListSkeleton, TaskListSkeleton } from "../components/Skeleton";

/**
 * Lazy load a component with custom loading fallback
 */
export function lazyWithFallback<T extends ComponentType<any>>(
	importFunc: () => Promise<{ default: T }>,
	fallback: React.ReactNode = <div>Loading...</div>
) {
	const LazyComponent = lazy(importFunc);

	return (props: React.ComponentProps<T>) => (
		<Suspense fallback={fallback}>
			<LazyComponent {...props} />
		</Suspense>
	);
}

/**
 * Lazy load with retry logic
 */
export function lazyWithRetry<T extends ComponentType<any>>(importFunc: () => Promise<{ default: T }>, retries = 3) {
	return lazy(() => {
		return new Promise<{ default: T }>((resolve, reject) => {
			const attemptImport = (attemptNumber: number) => {
				importFunc()
					.then(resolve)
					.catch((error) => {
						if (attemptNumber < retries) {
							// Exponential backoff
							setTimeout(
								() => {
									console.log(`Retrying import... (${attemptNumber + 1}/${retries})`);
									attemptImport(attemptNumber + 1);
								},
								1000 * Math.pow(2, attemptNumber)
							);
						} else {
							reject(error);
						}
					});
			};

			attemptImport(0);
		});
	});
}

/**
 * Preload a lazy component
 */
export function preloadComponent<T extends ComponentType<any>>(importFunc: () => Promise<{ default: T }>) {
	// Start loading immediately but don't wait
	void importFunc().catch(() => {
		/* Rendering can retry and surface the load error. */
	});
}

// ============================================
// Pre-configured lazy loaded components
// ============================================

/**
 * Heavy components that should be lazy loaded
 */

// Agent Teams components (already prepared)
export const LazyTeamMessagePanel = lazyWithFallback(
	() => import("../components/TeamMessagePanel").then((m) => ({ default: m.TeamMessagePanel })),
	<MessageListSkeleton />
);

export const LazyTeamHistoryViewer = lazyWithFallback(
	() => import("../components/TeamHistoryViewer").then((m) => ({ default: m.TeamHistoryViewer })),
	<div className="loading-history">Loading history...</div>
);

// Virtual message list (for long lists)
export const LazyVirtualMessageList = lazyWithFallback(
	() => import("../components/VirtualMessageList").then((m) => ({ default: m.VirtualMessageList })),
	<MessageListSkeleton />
);

// Settings components (rarely used, good candidates for splitting)
export const LazyMediaModelSettings = lazyWithRetry(() =>
	import("../components/MediaModelSettings").then((m) => ({ default: m.MediaModelSettings }))
);

export const LazyComputerUseSettings = lazyWithRetry(() =>
	import("../components/ComputerUseSettings").then((m) => ({ default: m.ComputerUseSettings }))
);

export const LazyAgentTemplateSettings = lazyWithRetry(() =>
	import("../components/AgentTemplateSettings").then((m) => ({ default: m.AgentTemplateSettings }))
);

// Large dialogs and modals
export const LazyEvaluationDialog = lazyWithRetry(() =>
	import("../components/EvaluationDialog").then((m) => ({ default: m.EvaluationDialog }))
);

export const LazySkillManagerDialog = lazyWithRetry(() =>
	import("../components/SkillManagerDialog").then((m) => ({ default: m.SkillManagerDialog }))
);

export const LazyMcpConfigDialog = lazyWithRetry(() =>
	import("../components/McpConfigDialog").then((m) => ({ default: m.McpConfigDialog }))
);

// Tool card (large component)
export const LazyToolCard = lazyWithFallback(
	() => import("../components/ToolCard").then((m) => ({ default: m.ToolCard })),
	<div className="loading-tool-card">Loading tool details...</div>
);

/**
 * Preload strategy
 */

/**
 * Preload components on user interaction (hover, focus)
 */
export function usePreloadOnHover() {
	return {
		onMouseEnter: () => {
			// Preload commonly accessed components
			preloadComponent(() => import("../components/TeamMessagePanel").then((m) => ({ default: m.TeamMessagePanel })));
			preloadComponent(() => import("../components/TeamHistoryViewer").then((m) => ({ default: m.TeamHistoryViewer })));
		},
	};
}

/**
 * Preload components on idle
 */
export function preloadOnIdle() {
	if ("requestIdleCallback" in window) {
		requestIdleCallback(() => {
			// Preload settings components during idle time
			preloadComponent(() =>
				import("../components/MediaModelSettings").then((m) => ({ default: m.MediaModelSettings }))
			);
			preloadComponent(() =>
				import("../components/ComputerUseSettings").then((m) => ({ default: m.ComputerUseSettings }))
			);
		});
	} else {
		// Fallback for browsers without requestIdleCallback
		setTimeout(() => {
			preloadComponent(() =>
				import("../components/MediaModelSettings").then((m) => ({ default: m.MediaModelSettings }))
			);
		}, 2000);
	}
}

/**
 * Route-based code splitting
 */

// Main routes that can be split
export const LazyPersistentAgentTeams = lazyWithFallback(
	() => import("../components/PersistentAgentTeams").then((m) => ({ default: m.PersistentAgentTeams })),
	<TeamListSkeleton />
);

export const LazyAgentTeamsWorkbench = lazyWithFallback(
	() => import("../components/AgentTeamsWorkbench").then((m) => ({ default: m.AgentTeamsWorkbench })),
	<div className="loading-workbench">Loading workbench...</div>
);

export const LazyScheduledTasks = lazyWithFallback(
	() => import("../components/ScheduledTasks").then((m) => ({ default: m.ScheduledTasks })),
	<TaskListSkeleton />
);

export const LazyGoalPlan = lazyWithFallback(() =>
	import("../components/GoalPlan").then((m) => ({ default: m.GoalPlanView }))
);

/**
 * Dynamic import with error boundary
 */
export async function dynamicImportWithErrorHandling<T>(
	importFunc: () => Promise<T>,
	componentName: string
): Promise<T> {
	try {
		return await importFunc();
	} catch (error) {
		console.error(`Failed to load ${componentName}:`, error);

		// Show user-friendly error
		throw new Error(`Failed to load ${componentName}. Please refresh the page or check your connection.`);
	}
}

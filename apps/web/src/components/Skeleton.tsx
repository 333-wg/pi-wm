/**
 * Skeleton loading components
 *
 * Provides visual feedback during loading states
 * Reduces perceived loading time and improves UX
 */

import "./skeleton.css";

interface SkeletonProps {
	width?: string | number;
	height?: string | number;
	borderRadius?: string | number;
	className?: string;
}

/**
 * Basic skeleton element
 */
export function Skeleton({ width, height, borderRadius = 4, className = "" }: SkeletonProps) {
	return (
		<div
			aria-hidden="true"
			className={`skeleton ${className}`}
			style={{
				width: typeof width === "number" ? `${width}px` : width,
				height: typeof height === "number" ? `${height}px` : height,
				borderRadius: typeof borderRadius === "number" ? `${borderRadius}px` : borderRadius,
			}}
		/>
	);
}

/**
 * Skeleton for team list
 */
export function TeamListSkeleton({ count = 5 }: { count?: number }) {
	return (
		<div className="team-list-skeleton">
			{[...Array(count)].map((_, i) => (
				<div key={i} className="skeleton-team-item">
					<Skeleton width={40} height={40} borderRadius="50%" />
					<div className="skeleton-team-content">
						<Skeleton width="60%" height={16} />
						<Skeleton width="40%" height={14} />
					</div>
				</div>
			))}
		</div>
	);
}

/**
 * Skeleton for message list
 */
export function MessageListSkeleton({ count = 8 }: { count?: number }) {
	return (
		<div className="message-list-skeleton">
			{[...Array(count)].map((_, i) => (
				<div key={i} className="skeleton-message-item">
					<div className="skeleton-message-header">
						<Skeleton width={80} height={14} />
						<Skeleton width={16} height={14} />
						<Skeleton width={80} height={14} />
						<Skeleton width={60} height={12} />
					</div>
					<div className="skeleton-message-content">
						<Skeleton width="100%" height={14} />
						<Skeleton width="90%" height={14} />
						<Skeleton width="80%" height={14} />
					</div>
				</div>
			))}
		</div>
	);
}

/**
 * Skeleton for task list
 */
export function TaskListSkeleton({ count = 6 }: { count?: number }) {
	return (
		<div className="task-list-skeleton">
			{[...Array(count)].map((_, i) => (
				<div key={i} className="skeleton-task-item">
					<Skeleton width="70%" height={18} />
					<div className="skeleton-task-meta">
						<Skeleton width={60} height={14} />
						<Skeleton width={80} height={14} />
					</div>
				</div>
			))}
		</div>
	);
}

/**
 * Skeleton for team details
 */
export function TeamDetailsSkeleton() {
	return (
		<div className="team-details-skeleton">
			{/* Header */}
			<div className="skeleton-team-header">
				<Skeleton width={200} height={24} />
				<div className="skeleton-team-actions">
					<Skeleton width={100} height={36} />
					<Skeleton width={100} height={36} />
				</div>
			</div>

			{/* Members */}
			<div className="skeleton-team-members">
				<Skeleton width={120} height={18} />
				<div className="skeleton-members-grid">
					{[...Array(3)].map((_, i) => (
						<div key={i} className="skeleton-member-card">
							<Skeleton width={48} height={48} borderRadius="50%" />
							<Skeleton width="80%" height={16} />
							<Skeleton width="60%" height={14} />
						</div>
					))}
				</div>
			</div>

			{/* Content area */}
			<div className="skeleton-team-content">
				<Skeleton width="100%" height="100%" />
			</div>
		</div>
	);
}

/**
 * Skeleton for canvas/flow diagram
 */
export function CanvasSkeleton() {
	return (
		<div className="canvas-skeleton">
			{[...Array(5)].map((_, i) => (
				<div
					key={i}
					className="skeleton-canvas-node"
					style={{
						left: `${20 + i * 18}%`,
						top: `${30 + (i % 2) * 20}%`,
					}}
				>
					<Skeleton width={120} height={80} borderRadius={8} />
				</div>
			))}
		</div>
	);
}

/**
 * Pulse skeleton (for inline loading indicators)
 */
export function PulseSkeleton({ children, loading }: { children: React.ReactNode; loading: boolean }) {
	if (!loading) return <>{children}</>;

	return <div className="skeleton-pulse">{children}</div>;
}

/**
 * Lazy-loaded components for PersistentAgentTeams
 *
 * 使用 React.lazy() 实现代码分割，减少首屏加载时间
 */

import { lazy } from "react";

// 懒加载消息面板
export const TeamMessagePanel = lazy(() =>
	import("./TeamMessagePanel").then((module) => ({ default: module.TeamMessagePanel }))
);

// 懒加载历史回放
export const TeamHistoryViewer = lazy(() =>
	import("./TeamHistoryViewer").then((module) => ({ default: module.TeamHistoryViewer }))
);

// TeamStudioCanvas 和 TeamModelControls 已经存在，保持原样导出
export { TeamStudioCanvas } from "./TeamStudioCanvas";
export { TeamModelDialog, TeamModelPicker } from "./TeamModelControls";

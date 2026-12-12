/**
 * Claude 模型预设
 * 数据来源: https://www.anthropic.com/docs/models
 */

export interface ModelPreset {
	name: string;
	provider: string;
	id: string;
	contextWindow: number; // 上下文窗口（tokens）
	maxOutputTokens: number; // 最大输出 tokens
	costInput: number; // 输入成本（美元/百万 tokens）
	costOutput: number; // 输出成本（美元/百万 tokens）
}

// Claude 系列模型预设
export const claudePresets: ModelPreset[] = [
	{
		name: "Claude Opus 5.5",
		provider: "anthropic",
		id: "claude-opus-5-5",
		contextWindow: 1_000_000,
		maxOutputTokens: 16_386,
		costInput: 3.0, // $3.00 / M input
		costOutput: 15.0, // $15.00 / M output
	},
	{
		name: "Claude Opus 4",
		provider: "anthropic",
		id: "claude-opus-4-0",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 15.0,
		costOutput: 75.0,
	},
	{
		name: "Claude Sonnet 4",
		provider: "anthropic",
		id: "claude-sonnet-4-0",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 3.0,
		costOutput: 15.0,
	},
	{
		name: "Claude Sonnet 3.5",
		provider: "anthropic",
		id: "claude-sonnet-3-5",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 0.3,
		costOutput: 1.5,
	},
	{
		name: "Claude Haiku 3.5",
		provider: "anthropic",
		id: "claude-haiku-3-5",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 0.25,
		costOutput: 1.25,
	},
	{
		name: "Claude 3.7 Sonnet",
		provider: "anthropic",
		id: "claude-3-7-sonnet",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 3.0,
		costOutput: 15.0,
	},
	{
		name: "Claude 3.5 Haiku",
		provider: "anthropic",
		id: "claude-3-5-haiku",
		contextWindow: 200_000,
		maxOutputTokens: 8_192,
		costInput: 1.0,
		costOutput: 5.0,
	},
];

// 导出所有预设
export default claudePresets;

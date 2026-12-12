/**
 * Google Gemini 模型预设
 * 数据来源: https://ai.google.dev/pricing
 */

export interface ModelPreset {
	name: string;
	provider: string;
	id: string;
	contextWindow: number;
	maxOutputTokens: number;
	costInput: number;
	costOutput: number;
}

// Gemini 系列模型预设
export const geminiPresets: ModelPreset[] = [
	{
		name: "Gemini 2.5 Pro",
		provider: "google",
		id: "gemini-2.5-pro",
		contextWindow: 1_000_000,
		maxOutputTokens: 8_192,
		costInput: 0.0,
		costOutput: 0.0,
	},
	{
		name: "Gemini 2.5 Flash",
		provider: "google",
		id: "gemini-2.5-flash",
		contextWindow: 1_000_000,
		maxOutputTokens: 8_192,
		costInput: 0.0,
		costOutput: 0.0,
	},
	{
		name: "Gemini Pro 1.5",
		provider: "google",
		id: "gemini-pro-1.5",
		contextWindow: 1_000_000,
		maxOutputTokens: 8_192,
		costInput: 0.0,
		costOutput: 0.0,
	},
];

// 导出所有预设
export default geminiPresets;

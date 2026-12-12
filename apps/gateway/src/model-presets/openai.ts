/**
 * OpenAI GPT 模型预设
 * 数据来源: https://openai.com/api/pricing/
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

// OpenAI GPT 系列模型预设
export const openaiPresets: ModelPreset[] = [
	{
		name: "GPT-4o",
		provider: "openai",
		id: "gpt-4o",
		contextWindow: 128_000,
		maxOutputTokens: 16_384,
		costInput: 2.5, // $2.50 / M input
		costOutput: 10.0, // $10.00 / M output
	},
	{
		name: "GPT-4o Mini",
		provider: "openai",
		id: "gpt-4o-mini",
		contextWindow: 128_000,
		maxOutputTokens: 16_384,
		costInput: 0.15,
		costOutput: 0.6,
	},
	{
		name: "GPT-4 Turbo",
		provider: "openai",
		id: "gpt-4-turbo",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		costInput: 10.0,
		costOutput: 30.0,
	},
	{
		name: "GPT-4",
		provider: "openai",
		id: "gpt-4",
		contextWindow: 8_192,
		maxOutputTokens: 8_192,
		costInput: 30.0,
		costOutput: 60.0,
	},
	{
		name: "GPT-3.5 Turbo",
		provider: "openai",
		id: "gpt-3.5-turbo",
		contextWindow: 16_385,
		maxOutputTokens: 4_096,
		costInput: 0.5,
		costOutput: 1.5,
	},
];

// 导出所有预设
export default openaiPresets;

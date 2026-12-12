/**
 * 国产大模型预设
 * 包含: DeepSeek, Qwen, Baichuan, Zhipu, Moonshot 等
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

// 国产模型预设
export const domesticPresets: ModelPreset[] = [
	// DeepSeek 系列
	{
		name: "DeepSeek V3",
		provider: "deepseek",
		id: "deepseek-chat",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.14,
		costOutput: 0.28,
	},
	{
		name: "DeepSeek R1",
		provider: "deepseek",
		id: "deepseek-reasoner",
		contextWindow: 16_000,
		maxOutputTokens: 8_192,
		costInput: 0.55,
		costOutput: 2.19,
	},

	// 阿里通义千问系列
	{
		name: "Qwen2.5 72B",
		provider: "qwen",
		id: "qwen2.5-72b-instruct",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.2,
		costOutput: 0.2,
	},
	{
		name: "Qwen2.5 32B",
		provider: "qwen",
		id: "qwen2.5-32b-instruct",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.15,
		costOutput: 0.15,
	},
	{
		name: "Qwen2 7B",
		provider: "qwen",
		id: "qwen2-7b-instruct",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.05,
		costOutput: 0.05,
	},

	// 百川智能系列
	{
		name: "Baichuan4",
		provider: "baichuan",
		id: "baichuan4",
		contextWindow: 32_768,
		maxOutputTokens: 8_192,
		costInput: 0.3,
		costOutput: 0.3,
	},
	{
		name: "Baichuan3 Turbo",
		provider: "baichuan",
		id: "baichuan3-turbo",
		contextWindow: 32_768,
		maxOutputTokens: 8_192,
		costInput: 0.15,
		costOutput: 0.15,
	},

	// 智谱AI系列
	{
		name: "GLM-4 Air",
		provider: "zhipu",
		id: "glm-4-air",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.001,
		costOutput: 0.001,
	},
	{
		name: "GLM-4 Flash",
		provider: "zhipu",
		id: "glm-4-flash",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.001,
		costOutput: 0.001,
	},

	// 月之暗面系列
	{
		name: "Moonshot V1 8K",
		provider: "moonshot",
		id: "moonshot-v1-8k",
		contextWindow: 8_192,
		maxOutputTokens: 8_192,
		costInput: 0.012,
		costOutput: 0.012,
	},
	{
		name: "Moonshot V1 32K",
		provider: "moonshot",
		id: "moonshot-v1-32k",
		contextWindow: 32_768,
		maxOutputTokens: 8_192,
		costInput: 0.06,
		costOutput: 0.06,
	},
	{
		name: "Moonshot V1 128K",
		provider: "moonshot",
		id: "moonshot-v1-128k",
		contextWindow: 128_000,
		maxOutputTokens: 8_192,
		costInput: 0.24,
		costOutput: 0.24,
	},
];

// 导出所有预设
export default domesticPresets;

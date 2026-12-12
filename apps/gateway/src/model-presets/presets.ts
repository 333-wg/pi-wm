/**
 * Official model parameter presets for quick configuration.
 * Includes context window, max output tokens, and estimated costs.
 * Last updated: 2026-12-11
 */

import type { ModelPreset } from "@wuming/pi-adapter";

const CLAUDE_PRESETS: ModelPreset[] = [
	{
		id: "claude-opus-5-5",
		name: "Claude Opus 5.5",
		provider: "anthropic",
		contextWindow: 1_000_000,
		maxOutputTokens: 16_386,
		inputCostPer1M: 15,
		outputCostPer1M: 60,
	},
	{
		id: "claude-opus-4",
		name: "Claude Opus 4",
		provider: "anthropic",
		contextWindow: 1_000_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 15,
		outputCostPer1M: 60,
	},
	{
		id: "claude-sonnet-4",
		name: "Claude Sonnet 4",
		provider: "anthropic",
		contextWindow: 1_000_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 3,
		outputCostPer1M: 15,
	},
	{
		id: "claude-haiku-3",
		name: "Claude Haiku 3",
		provider: "anthropic",
		contextWindow: 200_000,
		maxOutputTokens: 1_024,
		inputCostPer1M: 0.8,
		outputCostPer1M: 4,
	},
];

const OPENAI_PRESETS: ModelPreset[] = [
	{
		id: "gpt-4o",
		name: "GPT-4o",
		provider: "openai",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 5,
		outputCostPer1M: 15,
	},
	{
		id: "gpt-4-turbo",
		name: "GPT-4 Turbo",
		provider: "openai",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 10,
		outputCostPer1M: 30,
	},
	{
		id: "gpt-4",
		name: "GPT-4",
		provider: "openai",
		contextWindow: 8_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 30,
		outputCostPer1M: 60,
	},
	{
		id: "gpt-4-32k",
		name: "GPT-4 32K",
		provider: "openai",
		contextWindow: 32_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 60,
		outputCostPer1M: 120,
	},
	{
		id: "gpt-3.5-turbo",
		name: "GPT-3.5 Turbo",
		provider: "openai",
		contextWindow: 16_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 0.5,
		outputCostPer1M: 1.5,
	},
];

const GEMINI_PRESETS: ModelPreset[] = [
	{
		id: "gemini-2.0-flash",
		name: "Gemini 2.0 Flash",
		provider: "google",
		contextWindow: 1_000_000,
		maxOutputTokens: 8_192,
		inputCostPer1M: 0.075,
		outputCostPer1M: 0.3,
	},
	{
		id: "gemini-1.5-pro",
		name: "Gemini 1.5 Pro",
		provider: "google",
		contextWindow: 2_000_000,
		maxOutputTokens: 8_192,
		inputCostPer1M: 1.25,
		outputCostPer1M: 5,
	},
	{
		id: "gemini-1.5-flash",
		name: "Gemini 1.5 Flash",
		provider: "google",
		contextWindow: 1_000_000,
		maxOutputTokens: 8_192,
		inputCostPer1M: 0.075,
		outputCostPer1M: 0.3,
	},
];

const DEEPSEEK_PRESETS: ModelPreset[] = [
	{
		id: "deepseek-chat",
		name: "DeepSeek Chat",
		provider: "deepseek",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 0.14,
		outputCostPer1M: 0.28,
	},
	{
		id: "deepseek-coder",
		name: "DeepSeek Coder",
		provider: "deepseek",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 0.28,
		outputCostPer1M: 0.56,
	},
];

const DOMESTIC_PRESETS: ModelPreset[] = [
	{
		id: "qwen-max",
		name: "Qwen Max（阿里云）",
		provider: "aliyun",
		contextWindow: 32_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 0.02,
		outputCostPer1M: 0.06,
	},
	{
		id: "qwen-turbo",
		name: "Qwen Turbo（阿里云）",
		provider: "aliyun",
		contextWindow: 128_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 0.008,
		outputCostPer1M: 0.024,
	},
	{
		id: "baichuan-4",
		name: "Baichuan 4（百川）",
		provider: "baichuan",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 0.0001,
		outputCostPer1M: 0.0003,
	},
	{
		id: "ernie-4.0",
		name: "ERNIE 4.0（文心一言）",
		provider: "baidu",
		contextWindow: 100_000,
		maxOutputTokens: 2_048,
		inputCostPer1M: 0.0004,
		outputCostPer1M: 0.0012,
	},
	{
		id: "chatglm-pro",
		name: "ChatGLM Pro（智谱）",
		provider: "zhipu",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 0.0001,
		outputCostPer1M: 0.0003,
	},
	{
		id: "moonshot-v1-128k",
		name: "Moonshot v1 128K（月之暗面）",
		provider: "kimi",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 0.002,
		outputCostPer1M: 0.006,
	},
];

const GROK_PRESETS: ModelPreset[] = [
	{
		id: "grok-2",
		name: "Grok 2",
		provider: "xai",
		contextWindow: 128_000,
		maxOutputTokens: 4_096,
		inputCostPer1M: 2,
		outputCostPer1M: 10,
	},
];

export const ALL_PRESETS: ModelPreset[] = [
	...CLAUDE_PRESETS,
	...OPENAI_PRESETS,
	...GEMINI_PRESETS,
	...DEEPSEEK_PRESETS,
	...DOMESTIC_PRESETS,
	...GROK_PRESETS,
];

export const PRESETS_BY_PROVIDER: Record<string, ModelPreset[]> = {
	anthropic: CLAUDE_PRESETS,
	openai: OPENAI_PRESETS,
	google: GEMINI_PRESETS,
	deepseek: DEEPSEEK_PRESETS,
	aliyun: DOMESTIC_PRESETS.filter((p) => p.provider === "aliyun"),
	baichuan: DOMESTIC_PRESETS.filter((p) => p.provider === "baichuan"),
	baidu: DOMESTIC_PRESETS.filter((p) => p.provider === "baidu"),
	zhipu: DOMESTIC_PRESETS.filter((p) => p.provider === "zhipu"),
	kimi: DOMESTIC_PRESETS.filter((p) => p.provider === "kimi"),
	xai: GROK_PRESETS,
};

/** Find a preset by provider and model ID */
export function findPreset(provider: string, id: string): ModelPreset | undefined {
	return ALL_PRESETS.find(
		(p) => p.provider.toLowerCase() === provider.toLowerCase() && p.id.toLowerCase() === id.toLowerCase()
	);
}

/** Find presets matching a provider */
export function getModelsByProvider(provider: string): ModelPreset[] {
	return ALL_PRESETS.filter((p) => p.provider.toLowerCase() === provider.toLowerCase());
}

/** Get all provider names */
export function getProviders(): string[] {
	const providers = new Set<string>();
	for (const preset of ALL_PRESETS) {
		providers.add(preset.provider);
	}
	return Array.from(providers).sort();
}

export { ModelPresetLoader, modelPresetLoader } from "./preset-loader.js";

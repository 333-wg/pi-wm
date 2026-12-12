/**
 * 模型预设单元测试
 */

import { describe, it, expect } from "vitest";
import { ALL_PRESETS, findPreset, getProviders, getModelsByProvider, modelPresetLoader } from "./index.js";

describe("Model Presets", () => {
	describe("All Presets", () => {
		it("should contain presets from all providers", () => {
			expect(ALL_PRESETS.length).toBeGreaterThan(0);
		});

		it("should be able to get providers", () => {
			const providers = getProviders();
			expect(providers.length).toBeGreaterThan(0);
		});
	});

	describe("Claude Presets", () => {
		it("should have correct parameters for Opus 5.5", () => {
			const opus = findPreset("anthropic", "claude-opus-5-5");
			expect(opus).toBeDefined();
			expect(opus?.contextWindow).toBe(1_000_000);
			expect(opus?.maxOutputTokens).toBe(16_386);
		});
	});

	describe("OpenAI Presets", () => {
		it("should have correct parameters for GPT-4o", () => {
			const gpt4o = findPreset("openai", "gpt-4o");
			expect(gpt4o).toBeDefined();
			expect(gpt4o?.contextWindow).toBe(128_000);
		});
	});

	describe("Domestic Presets", () => {
		it("should have correct parameters for DeepSeek Chat", () => {
			const deepseek = findPreset("deepseek", "deepseek-chat");
			expect(deepseek).toBeDefined();
			expect(deepseek?.contextWindow).toBe(128_000);
		});
	});

	describe("Preset Loader", () => {
		it("should find preset by provider and id", () => {
			const preset = modelPresetLoader.getPreset("anthropic", "claude-opus-5-5");
			expect(preset).toBeDefined();
		});

		it("should create config from preset", () => {
			const config = modelPresetLoader.createConfigFromPreset("anthropic", "claude-opus-5-5");
			expect(config).toBeDefined();
			expect(config?.contextWindow).toBe(1_000_000);
		});
	});
});

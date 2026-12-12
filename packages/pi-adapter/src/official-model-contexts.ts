import { anthropicProvider } from "@earendil-works/pi-ai/providers/anthropic";
import { openaiProvider } from "@earendil-works/pi-ai/providers/openai";
import { googleProvider } from "@earendil-works/pi-ai/providers/google";
import { xaiProvider } from "@earendil-works/pi-ai/providers/xai";
import { deepseekProvider } from "@earendil-works/pi-ai/providers/deepseek";
import { moonshotaiCnProvider } from "@earendil-works/pi-ai/providers/moonshotai-cn";
import { moonshotaiProvider } from "@earendil-works/pi-ai/providers/moonshotai";
import { qwenTokenPlanCnProvider } from "@earendil-works/pi-ai/providers/qwen-token-plan-cn";
import { zaiProvider } from "@earendil-works/pi-ai/providers/zai";
import { zaiCodingCnProvider } from "@earendil-works/pi-ai/providers/zai-coding-cn";
import { minimaxCnProvider } from "@earendil-works/pi-ai/providers/minimax-cn";
import { minimaxProvider } from "@earendil-works/pi-ai/providers/minimax";
import { xiaomiProvider } from "@earendil-works/pi-ai/providers/xiaomi";
import { antLingProvider } from "@earendil-works/pi-ai/providers/ant-ling";
import type { OfficialModelContext } from "@wuming/protocol";

/** Use the exact endpoint and model metadata bundled with the pinned Pi SDK. */
const providers = [
	["Claude", anthropicProvider],
	["GPT", openaiProvider],
	["Gemini", googleProvider],
	["Grok", xaiProvider],
	["DeepSeek", deepseekProvider],
	["Kimi", moonshotaiCnProvider],
	["Kimi", moonshotaiProvider],
	["Qwen", qwenTokenPlanCnProvider],
	["GLM", zaiProvider],
	["GLM", zaiCodingCnProvider],
	["MiniMax", minimaxCnProvider],
	["MiniMax", minimaxProvider],
	["MiMo", xiaomiProvider],
	["Ling", antLingProvider],
] as const;

export const officialModelContexts: readonly OfficialModelContext[] = providers.flatMap(([family, create]) => {
	const provider = create();
	return provider.getModels().flatMap((model) => {
		const baseUrls = family === "Gemini" ? [`${model.baseUrl}/openai`] : [model.baseUrl];
		if (family === "Claude" || family === "DeepSeek") baseUrls.push(`${model.baseUrl}/v1`);
		const apis: OfficialModelContext["apis"] =
			model.api === "anthropic-messages"
				? ["anthropic-messages"]
				: model.api === "openai-responses"
					? ["openai-responses", "openai-completions"]
					: ["openai-completions"];
		return baseUrls.map((baseUrl) => ({
			provider: provider.id,
			family,
			id: model.id,
			name: model.name,
			baseUrl,
			apis,
			contextWindow: model.contextWindow,
			maxOutputTokens: model.maxTokens,
		}));
	});
});

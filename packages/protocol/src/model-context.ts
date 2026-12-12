import type { ModelContextMode, OfficialModelContext } from "./index.js";

type Limits = Pick<OfficialModelContext, "contextWindow" | "maxOutputTokens">;

export const recommendedModelContexts = {
	"recommended-32k": { contextWindow: 32_768, maxOutputTokens: 4_096 },
	"recommended-64k": { contextWindow: 65_536, maxOutputTokens: 8_192 },
	"recommended-128k": { contextWindow: 131_072, maxOutputTokens: 16_384 },
	"recommended-258k": { contextWindow: 258_000, maxOutputTokens: 16_384 },
	"recommended-475k": { contextWindow: 475_000, maxOutputTokens: 16_384 },
	"recommended-1m": { contextWindow: 1_000_000, maxOutputTokens: 16_384 },
} as const satisfies Partial<Record<ModelContextMode, Limits>>;

function endpointKey(baseUrl: string): string | undefined {
	try {
		const url = new URL(baseUrl);
		if (url.protocol !== "https:" || url.username || url.password || url.search || url.hash) return undefined;
		return `${url.origin}${url.pathname.replace(/\/+$/, "")}`;
	} catch {
		return undefined;
	}
}

export function findOfficialModelContext(
	catalog: readonly OfficialModelContext[],
	baseUrl: string,
	id: string,
	api: OfficialModelContext["apis"][number]
): OfficialModelContext | undefined {
	const endpoint = endpointKey(baseUrl);
	if (!endpoint) return undefined;
	return catalog.find(
		(entry) => entry.id === id && entry.apis.includes(api) && endpointKey(entry.baseUrl) === endpoint
	);
}

export function resolveModelContextLimits(
	fallback: Limits,
	mode: ModelContextMode | undefined,
	official: Limits | undefined
): Limits {
	const saved = { contextWindow: fallback.contextWindow, maxOutputTokens: fallback.maxOutputTokens };
	if (mode === "official") {
		return official ? { contextWindow: official.contextWindow, maxOutputTokens: official.maxOutputTokens } : saved;
	}
	if (!mode || mode === "manual") return saved;
	const profile = recommendedModelContexts[mode];
	if (!profile) return saved;
	return {
		contextWindow: Math.min(profile.contextWindow, official?.contextWindow ?? profile.contextWindow),
		maxOutputTokens: Math.min(profile.maxOutputTokens, official?.maxOutputTokens ?? profile.maxOutputTokens),
	};
}

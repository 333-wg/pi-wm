import Type, { type Static } from "typebox";
import { ArtifactRefSchema, type ArtifactRef } from "./artifact-ref.js";
export { ArtifactRefSchema, type ArtifactRef } from "./artifact-ref.js";
import { AgentTeamCommandSchemas, AgentTeamResultSchema, AgentTeamListResultSchema } from "./agent-teams.js";
import { AgentTemplateCommandSchemas, AgentTemplateResultSchema } from "./agent-templates.js";
export * from "./agent-templates.js";
export * from "./agent-teams.js";
export * from "./automation-schedule.js";

export const PROTOCOL_VERSION = 1 as const;

export const BackgroundTaskSchema = Type.Object(
	{
		id: Type.String(),
		sessionId: Type.String(),
		operationId: Type.String(),
		toolCallId: Type.String(),
		toolName: Type.String(),
		label: Type.String(),
		status: Type.Union([
			Type.Literal("running"),
			Type.Literal("completed"),
			Type.Literal("failed"),
			Type.Literal("cancelled"),
			Type.Literal("interrupted"),
		]),
		startedAt: Type.Number(),
		finishedAt: Type.Optional(Type.Number()),
		preview: Type.String(),
		consumed: Type.Boolean(),
	},
	{ additionalProperties: false }
);
export type BackgroundTask = Static<typeof BackgroundTaskSchema>;

const Id = Type.String({ minLength: 1, maxLength: 200 });
const Timestamp = Type.Integer({ minimum: 0 });
const Revision = Type.Integer({ minimum: 0 });
const StrictObject = <const T extends Parameters<typeof Type.Object>[0]>(properties: T) =>
	Type.Object(properties, { additionalProperties: false });

export type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };
const JsonValueRecursiveSchema = Type.Cyclic(
	{
		JsonValue: Type.Union([
			Type.Null(),
			Type.Boolean(),
			Type.Number(),
			Type.String(),
			Type.Array(Type.Ref("JsonValue")),
			Type.Record(Type.String(), Type.Ref("JsonValue")),
		]),
	},
	"JsonValue"
);
export const JsonValueSchema = Type.Unsafe<JsonValue>(JsonValueRecursiveSchema);

export const CapabilitySchema = Type.Union([
	Type.Literal("session.resume"),
	Type.Literal("session.fork"),
	Type.Literal("session.compaction"),
	Type.Literal("turn.steer"),
	Type.Literal("turn.follow_up"),
	Type.Literal("approval"),
	Type.Literal("artifact"),
	Type.Literal("image_input"),
	Type.Literal("terminal"),
	Type.Literal("git"),
	Type.Literal("skills"),
	Type.Literal("mcp"),
	Type.Literal("tools"),
	Type.Literal("subagents"),
	Type.Literal("agent.teams"),
	Type.Literal("goals"),
	Type.Literal("automations"),
	Type.Literal("model.custom"),
	Type.Literal("model.official"),
	Type.Literal("model.media"),
	Type.Literal("run.trajectory"),
	Type.Literal("session.memory"),
	Type.Literal("evaluation"),
	Type.Literal("session.search"),
	Type.Literal("task.notifications"),
]);
export type Capability = Static<typeof CapabilitySchema>;

export const ModelRefSchema = StrictObject({ provider: Id, id: Id });
export type ModelRef = Static<typeof ModelRefSchema>;

export const ThinkingLevelSchema = Type.Union([
	Type.Literal("off"),
	Type.Literal("minimal"),
	Type.Literal("low"),
	Type.Literal("medium"),
	Type.Literal("high"),
	Type.Literal("xhigh"),
	Type.Literal("max"),
]);
export type ThinkingLevel = Static<typeof ThinkingLevelSchema>;

/** A draft-only request: never starts a conversation turn or executes tools. */
export const PromptOptimizeRequestSchema = StrictObject({
	workspaceId: Id,
	text: Type.String({ minLength: 1, maxLength: 16000 }),
	model: ModelRefSchema,
	thinkingLevel: ThinkingLevelSchema,
});
export type PromptOptimizeRequest = Static<typeof PromptOptimizeRequestSchema>;
export interface PromptOptimizeResult {
	text: string;
}
export type PromptOptimizeErrorCode =
	| "invalid_request"
	| "model_unavailable"
	| "unavailable"
	| "busy"
	| "timeout"
	| "invalid_output"
	| "incomplete_output"
	| "provider_auth"
	| "rate_limited"
	| "provider_failed";

export const ModelMetadataSchema = StrictObject({
	model: ModelRefSchema,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	reasoning: Type.Boolean(),
	thinkingLevels: Type.Optional(Type.Array(ThinkingLevelSchema, { minItems: 1, uniqueItems: true })),
	thinking: Type.Optional(
		StrictObject({
			mode: Type.Union([
				Type.Literal("effort"),
				Type.Literal("budget"),
				Type.Literal("adaptive"),
				Type.Literal("toggle"),
				Type.Literal("none"),
				Type.Literal("unknown"),
			]),
			source: Type.Union([
				Type.Literal("endpoint"),
				Type.Literal("catalog"),
				Type.Literal("family"),
				Type.Literal("manual"),
				Type.Literal("unknown"),
			]),
		})
	),
	input: Type.Array(Type.Union([Type.Literal("text"), Type.Literal("image")])),
	contextWindow: Type.Integer({ minimum: 1 }),
	maxOutputTokens: Type.Integer({ minimum: 1 }),
	authenticated: Type.Boolean(),
	custom: Type.Optional(Type.Boolean()),
	serviceUrl: Type.Optional(Type.String({ maxLength: 4096 })),
});
export type ModelMetadata = Static<typeof ModelMetadataSchema>;

export const OfficialProviderSchema = Type.Union([
	Type.Literal("official-claude"),
	Type.Literal("official-chatgpt"),
	Type.Literal("official-grok"),
	Type.Literal("official-deepseek"),
]);
export type OfficialProvider = Static<typeof OfficialProviderSchema>;
export const OfficialAccountSchema = StrictObject({
	provider: OfficialProviderSchema,
	name: Type.String(),
	loggedIn: Type.Boolean(),
	expiresAt: Type.Optional(Timestamp),
	modelCount: Type.Integer({ minimum: 0 }),
	login: Type.Optional(
		StrictObject({
			id: Id,
			status: Type.Union([
				Type.Literal("pending"),
				Type.Literal("complete"),
				Type.Literal("cancelled"),
				Type.Literal("error"),
			]),
			expiresAt: Timestamp,
			authorizeUrl: Type.Optional(Type.String({ maxLength: 8000 })),
			userCode: Type.Optional(Type.String()),
			manualCode: Type.Optional(Type.Boolean()),
			error: Type.Optional(Type.String()),
		})
	),
});
export type OfficialAccount = Static<typeof OfficialAccountSchema>;

/** Matches Pi: prefer the next supported higher level, then fall back downward. */
export function clampModelThinkingLevel(
	model: { reasoning: boolean; thinkingLevels?: readonly ThinkingLevel[] } | undefined,
	requested: ThinkingLevel
): ThinkingLevel {
	if (!model?.reasoning) return "off";
	const levels: readonly ThinkingLevel[] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
	const supported = model.thinkingLevels ?? levels;
	if (supported.includes(requested)) return requested;
	const index = levels.indexOf(requested);
	return (
		levels.slice(index + 1).find((level) => supported.includes(level)) ??
		levels
			.slice(0, index)
			.reverse()
			.find((level) => supported.includes(level)) ??
		supported[0] ??
		"off"
	);
}

export const CustomModelApiSchema = Type.Union([
	Type.Literal("openai-completions"),
	Type.Literal("openai-responses"),
	Type.Literal("anthropic-messages"),
]);
export type CustomModelApi = Static<typeof CustomModelApiSchema>;

export const CustomModelConnectionSchema = StrictObject({
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	apiKey: Type.String({ minLength: 1, maxLength: 1000 }),
});
export type CustomModelConnection = Static<typeof CustomModelConnectionSchema>;

export const CustomModelServiceSchema = StrictObject({
	provider: Id,
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	api: CustomModelApiSchema,
	authenticated: Type.Boolean(),
	modelCount: Type.Integer({ minimum: 0 }),
});
export type CustomModelService = Static<typeof CustomModelServiceSchema>;

export const CustomModelKindSchema = Type.Union([Type.Literal("chat"), Type.Literal("image"), Type.Literal("video")]);
export type CustomModelKind = Static<typeof CustomModelKindSchema>;

export const CustomModelCandidateSchema = StrictObject({
	id: Id,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	kind: Type.Optional(CustomModelKindSchema),
});
export type CustomModelCandidate = Static<typeof CustomModelCandidateSchema>;

export const CustomModelThinkingOverrideSchema = Type.Union([
	Type.Literal("auto"),
	Type.Literal("disabled"),
	StrictObject({ levels: Type.Array(ThinkingLevelSchema, { minItems: 1, maxItems: 7, uniqueItems: true }) }),
]);
export type CustomModelThinkingOverride = Static<typeof CustomModelThinkingOverrideSchema>;

export const ModelContextModeSchema = Type.Union([
	Type.Literal("official"),
	Type.Literal("manual"),
	Type.Literal("recommended-32k"),
	Type.Literal("recommended-64k"),
	Type.Literal("recommended-128k"),
	Type.Literal("recommended-258k"),
	Type.Literal("recommended-475k"),
	Type.Literal("recommended-1m"),
]);
export type ModelContextMode = Static<typeof ModelContextModeSchema>;
export type OfficialModelContext = {
	provider: string;
	family: string;
	id: string;
	name: string;
	baseUrl: string;
	apis: readonly CustomModelApi[];
	contextWindow: number;
	maxOutputTokens: number;
};
export { findOfficialModelContext, recommendedModelContexts, resolveModelContextLimits } from "./model-context.js";

export const CustomModelConfigSchema = StrictObject({
	contextMode: Type.Optional(ModelContextModeSchema),
	kind: Type.Optional(CustomModelKindSchema),
	provider: Id,
	id: Id,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	api: CustomModelApiSchema,
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	apiKey: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	// Kept optional for protocol compatibility; custom model capabilities are
	// inferred from the discovered model instead of a per-model checkbox.
	reasoning: Type.Optional(Type.Boolean()),
	thinkingOverride: Type.Optional(CustomModelThinkingOverrideSchema),
	input: Type.Array(Type.Union([Type.Literal("text"), Type.Literal("image")]), {
		minItems: 1,
		uniqueItems: true,
	}),
	contextWindow: Type.Integer({ minimum: 1 }),
	maxOutputTokens: Type.Integer({ minimum: 1 }),
	// Optional preset reference for quick configuration
	fromPreset: Type.Optional(
		StrictObject({
			provider: Type.Union([
				Type.Literal("anthropic"),
				Type.Literal("openai"),
				Type.Literal("google"),
				Type.Literal("deepseek"),
				Type.Literal("qwen"),
				Type.Literal("baichuan"),
				Type.Literal("zhipu"),
				Type.Literal("moonshot"),
			]),
			id: Type.String(),
			presetName: Type.String(),
		})
	),
});
export type CustomModelConfig = Static<typeof CustomModelConfigSchema>;

export const CustomModelSettingsSchema = StrictObject({
	contextMode: Type.Optional(ModelContextModeSchema),
	kind: Type.Optional(CustomModelKindSchema),
	model: ModelRefSchema,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	api: CustomModelApiSchema,
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	reasoning: Type.Boolean(),
	thinkingOverride: Type.Optional(CustomModelThinkingOverrideSchema),
	thinkingLevels: Type.Optional(Type.Array(ThinkingLevelSchema, { minItems: 1, uniqueItems: true })),
	input: Type.Array(Type.Union([Type.Literal("text"), Type.Literal("image")]), {
		minItems: 1,
		uniqueItems: true,
	}),
	contextWindow: Type.Integer({ minimum: 1 }),
	maxOutputTokens: Type.Integer({ minimum: 1 }),
});
export type CustomModelSettings = Static<typeof CustomModelSettingsSchema>;

export const MediaKindSchema = Type.Union([Type.Literal("image"), Type.Literal("video")]);
export type MediaKind = Static<typeof MediaKindSchema>;
export const ImageProtocolPreferenceSchema = Type.Union([
	Type.Literal("auto"),
	Type.Literal("openai"),
	Type.Literal("grok"),
]);
export type ImageProtocolPreference = Static<typeof ImageProtocolPreferenceSchema>;
export const VideoProtocolPreferenceSchema = Type.Union([
	Type.Literal("auto"),
	Type.Literal("openai"),
	Type.Literal("openai-json"),
	Type.Literal("agnes"),
	Type.Literal("agnes-v2.5"),
	Type.Literal("seedance"),
	Type.Literal("jimeng"),
	Type.Literal("kling"),
	Type.Literal("wan"),
	Type.Literal("minimax"),
	Type.Literal("vidu"),
	Type.Literal("google-veo"),
	Type.Literal("google-omni"),
	Type.Literal("grok"),
]);
export type VideoProtocolPreference = Static<typeof VideoProtocolPreferenceSchema>;
export const VideoReferenceFormatSchema = Type.Union([Type.Literal("auto"), Type.Literal("data-url")]);
export type VideoReferenceFormat = Static<typeof VideoReferenceFormatSchema>;
export const MediaModelDiscoveryConnectionSchema = StrictObject({
	provider: Type.Optional(Id),
	kind: MediaKindSchema,
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	apiKey: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
});
export type MediaModelDiscoveryConnection = Static<typeof MediaModelDiscoveryConnectionSchema>;
export const MediaModelConfigSchema = StrictObject({
	imageProtocol: Type.Optional(ImageProtocolPreferenceSchema),
	provider: Type.Optional(Id),
	kind: MediaKindSchema,
	videoProtocol: Type.Optional(VideoProtocolPreferenceSchema),
	videoReferenceFormat: Type.Optional(VideoReferenceFormatSchema),
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	model: Type.String({ minLength: 1, maxLength: 200 }),
	models: Type.Optional(
		Type.Array(Type.String({ minLength: 1, maxLength: 200 }), { minItems: 1, maxItems: 50, uniqueItems: true })
	),
	apiKey: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	apiSecret: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
});
export type MediaModelConfig = Static<typeof MediaModelConfigSchema>;
export const ImageModelOptionSchema = StrictObject({
	imageProtocol: Type.Optional(ImageProtocolPreferenceSchema),
	videoProtocol: Type.Optional(VideoProtocolPreferenceSchema),
	videoReferenceFormat: Type.Optional(VideoReferenceFormatSchema),
	provider: Id,
	id: Id,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	custom: Type.Boolean(),
});
export type ImageModelOption = Static<typeof ImageModelOptionSchema>;
export type MediaModelOption = ImageModelOption;
export const MediaModelSettingsSchema = StrictObject({
	imageProtocol: Type.Optional(ImageProtocolPreferenceSchema),
	provider: Type.Optional(Id),
	availableModels: Type.Optional(Type.Array(ImageModelOptionSchema)),
	kind: MediaKindSchema,
	videoProtocol: Type.Optional(VideoProtocolPreferenceSchema),
	videoReferenceFormat: Type.Optional(VideoReferenceFormatSchema),
	baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
	model: Type.String({ minLength: 1, maxLength: 200 }),
	models: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 200 }), { minItems: 1, uniqueItems: true })),
	authenticated: Type.Boolean(),
});
export type MediaModelSettings = Static<typeof MediaModelSettingsSchema>;

export const SandboxModeSchema = Type.Union([
	Type.Literal("read_only"),
	Type.Literal("workspace_write"),
	Type.Literal("unrestricted"),
]);
export const ApprovalPolicySchema = Type.Union([
	Type.Literal("always"),
	Type.Literal("on_risk"),
	Type.Literal("on_failure"),
	Type.Literal("never"),
]);
export type SandboxMode = Static<typeof SandboxModeSchema>;
export type ApprovalPolicy = Static<typeof ApprovalPolicySchema>;

export const UserContentPartSchema = Type.Union([
	StrictObject({ type: Type.Literal("text"), text: Type.String() }),
	StrictObject({ type: Type.Literal("artifact"), artifact: ArtifactRefSchema }),
]);
export const ContentPartSchema = Type.Union([
	UserContentPartSchema,
	StrictObject({
		type: Type.Literal("thinking"),
		text: Type.String(),
		redacted: Type.Optional(Type.Boolean()),
	}),
	StrictObject({
		type: Type.Literal("tool_call"),
		toolCallId: Id,
		toolName: Id,
		input: JsonValueSchema,
	}),
]);
export type UserContentPart = Static<typeof UserContentPartSchema>;
export type ContentPart = Static<typeof ContentPartSchema>;

export const UsageSchema = StrictObject({
	inputTokens: Type.Integer({ minimum: 0 }),
	outputTokens: Type.Integer({ minimum: 0 }),
	cacheReadTokens: Type.Integer({ minimum: 0 }),
	cacheWriteTokens: Type.Integer({ minimum: 0 }),
	totalTokens: Type.Integer({ minimum: 0 }),
	costUsd: Type.Number({ minimum: 0 }),
});
export type Usage = Static<typeof UsageSchema>;

export const DailyUsageSchema = StrictObject({
	date: Type.String({ pattern: "^\\d{4}-\\d{2}-\\d{2}$" }),
	usage: UsageSchema,
	turnCount: Type.Integer({ minimum: 0 }),
	requestCount: Type.Integer({ minimum: 0 }),
});
export type DailyUsage = Static<typeof DailyUsageSchema>;

export const UsageOverviewSchema = StrictObject({
	workspaceId: Type.Optional(Id),
	generatedAt: Timestamp,
	total: UsageSchema,
	totalTurnCount: Type.Integer({ minimum: 0 }),
	totalRequestCount: Type.Integer({ minimum: 0 }),
	/** Included in totals, but never counted as conversation turns. */
	auxiliary: Type.Optional(StrictObject({ usage: UsageSchema, requestCount: Type.Integer({ minimum: 0 }) })),
	today: UsageSchema,
	month: UsageSchema,
	daily: Type.Array(DailyUsageSchema, { minItems: 7, maxItems: 31 }),
});
export type UsageOverview = Static<typeof UsageOverviewSchema>;

export const UsageToolSummarySchema = StrictObject({
	toolName: Id,
	callCount: Type.Integer({ minimum: 1 }),
	usage: UsageSchema,
	durationMs: Type.Optional(Type.Integer({ minimum: 0 })),
	succeededCount: Type.Optional(Type.Integer({ minimum: 0 })),
	failedCount: Type.Optional(Type.Integer({ minimum: 0 })),
	abortedCount: Type.Optional(Type.Integer({ minimum: 0 })),
	mcpServerId: Type.Optional(Id),
	mcpToolName: Type.Optional(Id),
});
export type UsageToolSummary = Static<typeof UsageToolSummarySchema>;

export const PromptCacheDiagnosticSchema = StrictObject({
	basis: Type.Literal("provider_payload"),
	/** Independent estimate of serialized text input, including system instructions and tools. */
	estimatedInputTokens: Type.Optional(Type.Integer({ minimum: 0 })),
	change: Type.Union([
		Type.Literal("first_observation"),
		Type.Literal("unchanged"),
		Type.Literal("append_only"),
		Type.Literal("model_changed"),
		Type.Literal("tools_changed"),
		Type.Literal("system_changed"),
		Type.Literal("parameters_changed"),
		Type.Literal("history_changed"),
	]),
	systemDigest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	toolsDigest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	historyDigest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	parametersDigest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	messageCount: Type.Integer({ minimum: 0 }),
	sharedPrefixMessages: Type.Integer({ minimum: 0 }),
	previousMessageCount: Type.Optional(Type.Integer({ minimum: 0 })),
	intervalMs: Type.Optional(Type.Integer({ minimum: 0 })),
});
export type PromptCacheDiagnostic = Static<typeof PromptCacheDiagnosticSchema>;

export const CacheUsageEvidenceSchema = StrictObject({
	source: Type.Union([Type.Literal("provider_response"), Type.Literal("unavailable")]),
	read: Type.Union([Type.Literal("reported"), Type.Literal("unknown")]),
	write: Type.Union([Type.Literal("reported"), Type.Literal("unknown")]),
});
export type CacheUsageEvidence = Static<typeof CacheUsageEvidenceSchema>;

export const UsageRequestSummarySchema = StrictObject({
	requestId: Id,
	model: ModelRefSchema,
	usage: UsageSchema,
	startedAt: Type.Optional(Timestamp),
	finishedAt: Type.Optional(Timestamp),
	firstContentAt: Type.Optional(Timestamp),
	cacheDiagnostic: Type.Optional(PromptCacheDiagnosticSchema),
	cacheUsageEvidence: Type.Optional(CacheUsageEvidenceSchema),
	purpose: Type.Optional(Type.Union([Type.Literal("inference"), Type.Literal("compaction")])),
	dataSource: Type.Optional(Type.Union([Type.Literal("provider"), Type.Literal("demo")])),
	status: Type.Optional(
		Type.Union([Type.Literal("pending"), Type.Literal("complete"), Type.Literal("error"), Type.Literal("aborted")])
	),
});
export type UsageRequestSummary = Static<typeof UsageRequestSummarySchema>;

/** Preserve completion order while replacing repeated observations of the same request. */
export function mergeUsageRequests(
	current: readonly UsageRequestSummary[],
	incoming: readonly UsageRequestSummary[]
): UsageRequestSummary[] {
	const requests = new Map(current.map((request) => [request.requestId, request]));
	for (const request of incoming) requests.set(request.requestId, request);
	return [...requests.values()];
}

// Occupancy is independent of billable usage, especially after compaction.
export const ContextUsageStateSchema = StrictObject({
	model: ModelRefSchema,
	tokens: Type.Union([Type.Integer({ minimum: 0 }), Type.Null()]),
	basis: Type.Union([
		Type.Literal("request"),
		Type.Literal("estimate"),
		Type.Literal("compaction"),
		Type.Literal("unknown"),
	]),
	reportedTokens: Type.Optional(Type.Integer({ minimum: 0 })),
});
export type ContextUsageState = Static<typeof ContextUsageStateSchema>;

/** Keep provider accounting intact while detecting grossly inconsistent text-context reports. */
export function requestContextUsage(
	model: ModelRef,
	usage: Usage,
	diagnostic?: PromptCacheDiagnostic
): ContextUsageState {
	const reportedInput = usage.inputTokens + usage.cacheReadTokens + usage.cacheWriteTokens;
	const reportedTokens = reportedInput + usage.outputTokens;
	const estimate = diagnostic?.estimatedInputTokens;
	// Character-based estimates vary by tokenizer. Require both a large ratio and
	// a large absolute difference before falling back; media payloads have no estimate.
	if (estimate !== undefined && reportedInput > Math.max(estimate * 4, estimate + 32_768)) {
		return { model, tokens: estimate + usage.outputTokens, basis: "estimate", reportedTokens };
	}
	return {
		model,
		tokens: reportedTokens > 0 ? reportedTokens : null,
		basis: reportedTokens > 0 ? "request" : "unknown",
	};
}

export const UsageTurnSummarySchema = StrictObject({
	turnId: Id,
	mode: Type.Union([Type.Literal("prompt"), Type.Literal("steer"), Type.Literal("follow_up")]),
	model: ModelRefSchema,
	attempts: Type.Integer({ minimum: 1 }),
	usage: UsageSchema,
	tools: Type.Array(UsageToolSummarySchema),
	requests: Type.Array(UsageRequestSummarySchema),
	skills: Type.Optional(Type.Array(Id, { maxItems: 128 })),
});
export type UsageTurnSummary = Static<typeof UsageTurnSummarySchema>;

export const UsageModelSummarySchema = StrictObject({
	model: ModelRefSchema,
	turnCount: Type.Integer({ minimum: 1 }),
	usage: UsageSchema,
});
export type UsageModelSummary = Static<typeof UsageModelSummarySchema>;

export const BudgetWarningSchema = StrictObject({
	id: Id,
	kind: Type.Union([Type.Literal("cost"), Type.Literal("tokens")]),
	threshold: Type.Number({ exclusiveMinimum: 0, maximum: 1 }),
	usage: UsageSchema,
	budget: Type.Number({ exclusiveMinimum: 0 }),
	createdAt: Timestamp,
});
export type BudgetWarning = Static<typeof BudgetWarningSchema>;

export const RunStatusSchema = Type.Union([
	Type.Literal("queued"),
	Type.Literal("running"),
	Type.Literal("completed"),
	Type.Literal("failed"),
	Type.Literal("interrupted"),
]);
export const RunFailureKindSchema = Type.Union([
	Type.Literal("provider"),
	Type.Literal("provider_auth"),
	Type.Literal("provider_rate_limit"),
	Type.Literal("provider_timeout"),
	Type.Literal("provider_network"),
	Type.Literal("tool"),
	Type.Literal("user_abort"),
	Type.Literal("runtime_restart"),
	Type.Literal("budget"),
	Type.Literal("unknown"),
]);
export type RunFailureKind = Static<typeof RunFailureKindSchema>;
export const CapabilityPlanSummarySchema = StrictObject({
	digest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	capabilityCount: Type.Integer({ minimum: 0, maximum: 1000 }),
	tools: Type.Array(Id, { maxItems: 500, uniqueItems: true }),
	promptFragments: Type.Array(Type.String({ minLength: 1, maxLength: 500 }), {
		maxItems: 100,
		uniqueItems: true,
	}),
});
export type CapabilityPlanSummary = Static<typeof CapabilityPlanSummarySchema>;
export const ContextPlanFragmentSummarySchema = StrictObject({
	id: Id,
	kind: Type.Union([
		Type.Literal("system"),
		Type.Literal("policy"),
		Type.Literal("skill"),
		Type.Literal("workspace"),
		Type.Literal("memory"),
	]),
	source: Type.String({ minLength: 1, maxLength: 300 }),
	renderedTokens: Type.Integer({ minimum: 0 }),
	truncated: Type.Boolean(),
	cacheScope: Type.Union([Type.Literal("stable"), Type.Literal("session"), Type.Literal("turn")]),
	delivery: Type.Optional(Type.Literal("user")),
});
export const ContextPlanSummarySchema = StrictObject({
	digest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	cachePrefixDigest: Type.String({ pattern: "^sha256:[a-f0-9]{64}$" }),
	estimatedSystemTokens: Type.Integer({ minimum: 0 }),
	estimatedReferenceTokens: Type.Optional(Type.Integer({ minimum: 0 })),
	availableSystemTokens: Type.Integer({ minimum: 0 }),
	fragmentCount: Type.Integer({ minimum: 1, maximum: 257 }),
	omittedCount: Type.Integer({ minimum: 0, maximum: 256 }),
	fragments: Type.Array(ContextPlanFragmentSummarySchema, { minItems: 1, maxItems: 257 }),
});
export type ContextPlanSummary = Static<typeof ContextPlanSummarySchema>;
export const HookAuditSummarySchema = StrictObject({
	hookId: Id,
	hookVersion: Type.String({ minLength: 1, maxLength: 100 }),
	point: Type.Union([
		Type.Literal("operation.before_execute"),
		Type.Literal("operation.after_execute"),
		Type.Literal("operation.on_error"),
	]),
	mode: Type.Union([Type.Literal("enforce"), Type.Literal("observe")]),
	outcome: Type.Union([
		Type.Literal("completed"),
		Type.Literal("denied"),
		Type.Literal("denial_ignored"),
		Type.Literal("failed"),
		Type.Literal("timed_out"),
	]),
	startedAt: Timestamp,
	finishedAt: Timestamp,
	durationMs: Type.Integer({ minimum: 0 }),
	code: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
});
export type HookAuditSummary = Static<typeof HookAuditSummarySchema>;

const Sha256DigestSchema = Type.String({ pattern: "^sha256:[a-f0-9]{64}$" });
export const TrajectoryCriterionSchema = StrictObject({
	id: Type.Union([
		Type.Literal("integrity"),
		Type.Literal("completion"),
		Type.Literal("reliability"),
		Type.Literal("policy"),
		Type.Literal("observability"),
	]),
	status: Type.Union([Type.Literal("pass"), Type.Literal("warn"), Type.Literal("fail")]),
	score: Type.Integer({ minimum: 0, maximum: 100 }),
	weight: Type.Integer({ minimum: 1, maximum: 100 }),
	evidence: Type.String({ minLength: 1, maxLength: 1000 }),
});
export const TrajectoryEvaluationSchema = StrictObject({
	schemaVersion: Type.Literal(1),
	algorithm: Type.Literal("structural-v1"),
	verdict: Type.Union([Type.Literal("pass"), Type.Literal("fail"), Type.Literal("incomplete")]),
	score: Type.Integer({ minimum: 0, maximum: 100 }),
	semanticCorrectness: Type.Literal("not_evaluated"),
	criteria: Type.Array(TrajectoryCriterionSchema, { minItems: 5, maxItems: 5 }),
	metrics: StrictObject({
		durationMs: Type.Optional(Type.Integer({ minimum: 0 })),
		usage: Type.Optional(UsageSchema),
		modelRequestCount: Type.Integer({ minimum: 0 }),
		toolCallCount: Type.Integer({ minimum: 0 }),
		retryCount: Type.Integer({ minimum: 0 }),
		approvalCount: Type.Integer({ minimum: 0 }),
	}),
	digest: Sha256DigestSchema,
});
export type TrajectoryEvaluation = Static<typeof TrajectoryEvaluationSchema>;

const TrajectoryEventDataSchema = Type.Union([
	StrictObject({
		type: Type.Literal("operation.accepted"),
		mode: Type.Union([Type.Literal("prompt"), Type.Literal("steer"), Type.Literal("follow_up")]),
	}),
	StrictObject({
		type: Type.Literal("operation.started"),
		attempt: Type.Integer({ minimum: 1 }),
		traceId: Type.Optional(Id),
	}),
	StrictObject({
		type: Type.Literal("capability.resolved"),
		digest: Sha256DigestSchema,
		capabilityCount: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("context.resolved"),
		digest: Sha256DigestSchema,
		fragmentCount: Type.Integer({ minimum: 0 }),
		estimatedSystemTokens: Type.Integer({ minimum: 0 }),
		availableSystemTokens: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("hook.executed"),
		hookId: Id,
		point: Type.Union([
			Type.Literal("operation.before_execute"),
			Type.Literal("operation.after_execute"),
			Type.Literal("operation.on_error"),
		]),
		mode: Type.Union([Type.Literal("enforce"), Type.Literal("observe")]),
		outcome: Type.Union([
			Type.Literal("completed"),
			Type.Literal("denied"),
			Type.Literal("denial_ignored"),
			Type.Literal("failed"),
			Type.Literal("timed_out"),
		]),
		durationMs: Type.Integer({ minimum: 0 }),
		code: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
	}),
	StrictObject({
		type: Type.Literal("model.request"),
		requestId: Id,
		model: ModelRefSchema,
		usage: UsageSchema,
	}),
	StrictObject({
		type: Type.Literal("tool.summary"),
		toolName: Id,
		callCount: Type.Integer({ minimum: 1 }),
		durationMs: Type.Optional(Type.Integer({ minimum: 0 })),
		succeededCount: Type.Integer({ minimum: 0 }),
		failedCount: Type.Integer({ minimum: 0 }),
		abortedCount: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("approval.state"),
		approvalId: Id,
		toolCallId: Id,
		mode: Type.Union([Type.Literal("preflight"), Type.Literal("failure_retry")]),
		state: Type.Union([
			Type.Literal("waiting"),
			Type.Literal("approved"),
			Type.Literal("executing"),
			Type.Literal("completed"),
			Type.Literal("interrupted"),
			Type.Literal("cancelled"),
		]),
	}),
	StrictObject({
		type: Type.Literal("retry.scheduled"),
		attempt: Type.Integer({ minimum: 1 }),
		maxAttempts: Type.Integer({ minimum: 1 }),
		delayMs: Type.Integer({ minimum: 0 }),
		failureKind: RunFailureKindSchema,
		errorDigest: Sha256DigestSchema,
	}),
	StrictObject({
		type: Type.Literal("compaction.completed"),
		memoryId: Id,
		reason: Type.Union([Type.Literal("manual"), Type.Literal("threshold"), Type.Literal("overflow")]),
		memoryDigest: Sha256DigestSchema,
		tokensBefore: Type.Optional(Type.Integer({ minimum: 0 })),
		estimatedTokensAfter: Type.Optional(Type.Integer({ minimum: 0 })),
		usage: Type.Optional(UsageSchema),
	}),
	StrictObject({
		type: Type.Literal("operation.finished"),
		status: Type.Union([Type.Literal("completed"), Type.Literal("failed"), Type.Literal("interrupted")]),
		failureKind: Type.Optional(RunFailureKindSchema),
		usage: Type.Optional(UsageSchema),
		durationMs: Type.Optional(Type.Integer({ minimum: 0 })),
	}),
]);
export const TrajectoryEventSchema = StrictObject({
	schemaVersion: Type.Literal(1),
	operationId: Id,
	sequence: Type.Integer({ minimum: 1 }),
	timestamp: Timestamp,
	previousDigest: Type.Union([Sha256DigestSchema, Type.Null()]),
	digest: Sha256DigestSchema,
	data: TrajectoryEventDataSchema,
});
export type TrajectoryEvent = Static<typeof TrajectoryEventSchema>;
export const TrajectoryReplaySchema = StrictObject({
	operationId: Id,
	integrity: Type.Boolean(),
	eventCount: Type.Integer({ minimum: 0, maximum: 2000 }),
	headDigest: Type.Union([Sha256DigestSchema, Type.Null()]),
	invalidSequence: Type.Optional(Type.Integer({ minimum: 1 })),
	events: Type.Array(TrajectoryEventSchema, { maxItems: 2000 }),
});
export const TrajectoryReportSchema = StrictObject({
	replay: TrajectoryReplaySchema,
	evaluation: TrajectoryEvaluationSchema,
});
export type TrajectoryReport = Static<typeof TrajectoryReportSchema>;
export const TrajectorySummarySchema = StrictObject({
	eventCount: Type.Integer({ minimum: 1, maximum: 2000 }),
	headDigest: Sha256DigestSchema,
	integrity: Type.Boolean(),
	evaluation: TrajectoryEvaluationSchema,
});
export type TrajectorySummary = Static<typeof TrajectorySummarySchema>;

export const MemorySummarySchema = StrictObject({
	id: Id,
	sessionId: Id,
	operationId: Type.Optional(Id),
	kind: Type.Union([Type.Literal("compaction"), Type.Literal("explicit"), Type.Literal("candidate")]),
	memoryType: Type.Optional(
		Type.Union([
			Type.Literal("preference"),
			Type.Literal("fact"),
			Type.Literal("decision"),
			Type.Literal("knowledge"),
			Type.Literal("procedure"),
			Type.Literal("experience"),
		])
	),
	memoryKey: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
	scope: Type.Optional(
		StrictObject({
			kind: Type.Union([
				Type.Literal("session"),
				Type.Literal("workspace"),
				Type.Literal("user"),
				Type.Literal("project"),
				Type.Literal("team"),
			]),
			id: Type.Optional(Id),
		})
	),
	confidence: Type.Optional(Type.Number({ minimum: 0, maximum: 1 })),
	evidenceClass: Type.Optional(
		Type.Union([
			Type.Literal("explicit_user"),
			Type.Literal("observed"),
			Type.Literal("inferred"),
			Type.Literal("derived"),
		])
	),
	validFrom: Type.Optional(Timestamp),
	validTo: Type.Optional(Timestamp),
	transactionFrom: Type.Optional(Timestamp),
	transactionTo: Type.Optional(Timestamp),
	supersedes: Type.Optional(Id),
	reason: Type.Union([
		Type.Literal("manual"),
		Type.Literal("threshold"),
		Type.Literal("overflow"),
		Type.Literal("explicit"),
	]),
	summary: Type.String({ minLength: 1, maxLength: 20_000 }),
	digest: Sha256DigestSchema,
	source: StrictObject({
		revision: Revision,
		fromItemId: Type.Optional(Id),
		throughItemId: Type.Optional(Id),
		digest: Type.Optional(Sha256DigestSchema),
	}),
	tokensBefore: Type.Optional(Type.Integer({ minimum: 0 })),
	estimatedTokensAfter: Type.Optional(Type.Integer({ minimum: 0 })),
	usage: Type.Optional(UsageSchema),
	createdAt: Timestamp,
});
export type MemorySummary = Static<typeof MemorySummarySchema>;

export const MemoryStatusSchema = Type.Union([
	Type.Literal("active"),
	Type.Literal("candidate"),
	Type.Literal("confirmed"),
	Type.Literal("conflicted"),
	Type.Literal("superseded"),
	Type.Literal("forgotten"),
]);
export type MemoryStatus = Static<typeof MemoryStatusSchema>;
export const MemoryRetentionSchema = Type.Union([Type.Literal("automatic"), Type.Literal("retained")]);
export type MemoryRetention = Static<typeof MemoryRetentionSchema>;
export const MemoryActionSchema = Type.Union([
	Type.Literal("promote"),
	Type.Literal("release"),
	Type.Literal("forget"),
]);
export type MemoryAction = Static<typeof MemoryActionSchema>;
export const MemoryRecordSchema = StrictObject({
	memory: MemorySummarySchema,
	status: MemoryStatusSchema,
	retention: MemoryRetentionSchema,
	updatedAt: Timestamp,
	supersededBy: Type.Optional(Id),
});
export type MemoryRecord = Static<typeof MemoryRecordSchema>;
export const MemorySearchMatchSchema = StrictObject({
	memory: MemoryRecordSchema,
	score: Type.Number({ minimum: 0 }),
	matchedTerms: Type.Array(Type.String({ minLength: 1, maxLength: 500 }), {
		maxItems: 20,
		uniqueItems: true,
	}),
});
export type MemorySearchMatch = Static<typeof MemorySearchMatchSchema>;

export const EvaluationArtifactAssertionSchema = Type.Union([
	StrictObject({ kind: Type.Literal("exists") }),
	StrictObject({
		kind: Type.Literal("sha256"),
		expected: Type.String({ pattern: "^[a-f0-9]{64}$" }),
	}),
	StrictObject({
		kind: Type.Literal("text_contains"),
		value: Type.String({ minLength: 1, maxLength: 4000 }),
		caseSensitive: Type.Optional(Type.Boolean()),
	}),
	StrictObject({
		kind: Type.Literal("text_not_contains"),
		value: Type.String({ minLength: 1, maxLength: 4000 }),
		caseSensitive: Type.Optional(Type.Boolean()),
	}),
	StrictObject({
		kind: Type.Literal("json_equals"),
		pointer: Type.String({ maxLength: 1000, pattern: "^(?:|/.*)$" }),
		expected: JsonValueSchema,
	}),
]);
export type EvaluationArtifactAssertion = Static<typeof EvaluationArtifactAssertionSchema>;
export const EvaluationGraderSchema = Type.Union([
	StrictObject({
		id: Id,
		label: Type.String({ minLength: 1, maxLength: 300 }),
		type: Type.Literal("trajectory"),
		requireIntegrity: Type.Optional(Type.Boolean()),
		minStructuralScore: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
	}),
	StrictObject({
		id: Id,
		label: Type.String({ minLength: 1, maxLength: 300 }),
		type: Type.Literal("artifact"),
		artifactId: Id,
		assertion: EvaluationArtifactAssertionSchema,
	}),
	StrictObject({
		id: Id,
		label: Type.String({ minLength: 1, maxLength: 300 }),
		type: Type.Literal("command"),
		command: Type.String({ minLength: 1, maxLength: 4000 }),
		expectedExitCode: Type.Optional(Type.Integer({ minimum: 0, maximum: 255 })),
		stdoutContains: Type.Optional(Type.String({ minLength: 1, maxLength: 2000 })),
		stderrNotContains: Type.Optional(Type.String({ minLength: 1, maxLength: 2000 })),
		timeoutMs: Type.Optional(Type.Integer({ minimum: 100, maximum: 300_000 })),
	}),
]);
export type EvaluationGrader = Static<typeof EvaluationGraderSchema>;
export const EvaluationDatasetSchema = StrictObject({
	id: Id,
	workspaceId: Id,
	name: Type.String({ minLength: 1, maxLength: 300 }),
	graders: Type.Array(EvaluationGraderSchema, { minItems: 1, maxItems: 20 }),
	digest: Sha256DigestSchema,
	createdAt: Timestamp,
	updatedAt: Timestamp,
});
export type EvaluationDataset = Static<typeof EvaluationDatasetSchema>;
export const RunEvaluationCheckSchema = StrictObject({
	graderId: Id,
	label: Type.String({ minLength: 1, maxLength: 300 }),
	type: Type.Union([Type.Literal("trajectory"), Type.Literal("artifact"), Type.Literal("command")]),
	status: Type.Union([Type.Literal("pass"), Type.Literal("fail"), Type.Literal("error")]),
	evidence: Type.String({ minLength: 1, maxLength: 2000 }),
	durationMs: Type.Integer({ minimum: 0 }),
	artifactId: Type.Optional(Id),
	artifactSha256: Type.Optional(Type.String({ pattern: "^[a-f0-9]{64}$" })),
	outputDigest: Type.Optional(Sha256DigestSchema),
});
export type RunEvaluationCheck = Static<typeof RunEvaluationCheckSchema>;
export const RunEvaluationSchema = StrictObject({
	id: Id,
	sessionId: Id,
	runId: Id,
	workspaceId: Id,
	name: Type.String({ minLength: 1, maxLength: 300 }),
	datasetId: Type.Optional(Id),
	graders: Type.Array(EvaluationGraderSchema, { minItems: 1, maxItems: 20 }),
	specDigest: Sha256DigestSchema,
	status: Type.Union([Type.Literal("pass"), Type.Literal("fail"), Type.Literal("error")]),
	checks: Type.Array(RunEvaluationCheckSchema, { minItems: 1, maxItems: 20 }),
	trajectoryHeadDigest: Type.Union([Sha256DigestSchema, Type.Null()]),
	trajectoryEventCount: Type.Integer({ minimum: 0, maximum: 2000 }),
	createdAt: Timestamp,
	finishedAt: Timestamp,
	digest: Sha256DigestSchema,
});
export type RunEvaluation = Static<typeof RunEvaluationSchema>;
export const EvaluationAttestationSchema = StrictObject({
	schemaVersion: Type.Literal(1),
	id: Id,
	evaluationId: Id,
	evaluationDigest: Sha256DigestSchema,
	sessionId: Id,
	runId: Id,
	trajectoryHeadDigest: Type.Union([Sha256DigestSchema, Type.Null()]),
	issuedAt: Timestamp,
	algorithm: Type.Literal("ed25519"),
	keyId: Sha256DigestSchema,
	publicKey: Type.String({ minLength: 1, maxLength: 1000 }),
	payloadDigest: Sha256DigestSchema,
	signature: Type.String({ minLength: 1, maxLength: 1000 }),
});
export type EvaluationAttestation = Static<typeof EvaluationAttestationSchema>;

export const QueuedFollowUpSchema = StrictObject({
	id: Id,
	content: Type.Array(UserContentPartSchema, { minItems: 1, maxItems: 32 }),
	createdAt: Timestamp,
	updatedAt: Timestamp,
});
export type QueuedFollowUp = Static<typeof QueuedFollowUpSchema>;

export const RunSummarySchema = StrictObject({
	id: Id,
	sessionId: Id,
	mode: Type.Union([Type.Literal("prompt"), Type.Literal("steer"), Type.Literal("follow_up")]),
	status: RunStatusSchema,
	attempt: Type.Integer({ minimum: 0 }),
	createdAt: Timestamp,
	updatedAt: Timestamp,
	startedAt: Type.Optional(Timestamp),
	finishedAt: Type.Optional(Timestamp),
	abortRequested: Type.Boolean(),
	traceId: Type.Optional(Id),
	error: Type.Optional(Type.String({ maxLength: 4000 })),
	usage: Type.Optional(UsageSchema),
	model: Type.Optional(ModelRefSchema),
	tools: Type.Optional(Type.Array(UsageToolSummarySchema)),
	failureKind: Type.Optional(RunFailureKindSchema),
	retryHistory: Type.Optional(
		Type.Array(
			StrictObject({
				attempt: Type.Integer({ minimum: 1 }),
				maxAttempts: Type.Integer({ minimum: 1 }),
				delayMs: Type.Integer({ minimum: 0 }),
				error: Type.String({ maxLength: 4000 }),
				timestamp: Timestamp,
			}),
			{ maxItems: 32 }
		)
	),
	capabilityPlan: Type.Optional(CapabilityPlanSummarySchema),
	contextPlan: Type.Optional(ContextPlanSummarySchema),
	hookEvents: Type.Optional(Type.Array(HookAuditSummarySchema, { maxItems: 100 })),
	trajectory: Type.Optional(TrajectorySummarySchema),
	memoryCount: Type.Optional(Type.Integer({ minimum: 1, maximum: 32 })),
});
export type RunStatus = Static<typeof RunStatusSchema>;
export type RunSummary = Static<typeof RunSummarySchema>;

export const WorkspaceSummarySchema = StrictObject({
	id: Id,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	status: Type.Union([
		Type.Literal("provisioning"),
		Type.Literal("ready"),
		Type.Literal("suspended"),
		Type.Literal("error"),
	]),
	repositoryUrl: Type.Optional(Type.String({ maxLength: 4000 })),
	defaultBranch: Type.Optional(Type.String({ maxLength: 500 })),
	createdAt: Timestamp,
	updatedAt: Timestamp,
});
export type WorkspaceSummary = Static<typeof WorkspaceSummarySchema>;

export const SkillScopeSchema = Type.Union([Type.Literal("workspace"), Type.Literal("global")]);
export type SkillScope = Static<typeof SkillScopeSchema>;

export const SkillSummarySchema = StrictObject({
	scope: Type.Optional(SkillScopeSchema),
	source: Type.Optional(Type.Union([Type.Literal("builtin"), Type.Literal("user")])),
	id: Id,
	workspaceId: Id,
	name: Type.String({ minLength: 1, maxLength: 200 }),
	description: Type.String({ maxLength: 2000 }),
	path: Type.String({ minLength: 1, maxLength: 4000 }),
	updatedAt: Timestamp,
	allowImplicitInvocation: Type.Optional(Type.Boolean()),
});
export type SkillSummary = Static<typeof SkillSummarySchema>;

export const SkillSchema = StrictObject({
	...SkillSummarySchema.properties,
	content: Type.String({ maxLength: 200 * 1024 }),
	truncated: Type.Boolean(),
});
export type Skill = Static<typeof SkillSchema>;

export const McpTransportSchema = Type.Union([
	Type.Literal("stdio"),
	Type.Literal("streamable-http"),
	Type.Literal("sse"),
]);
export type McpTransport = Static<typeof McpTransportSchema>;

export const McpToolSummarySchema = StrictObject({
	name: Id,
	description: Type.Optional(Type.String({ maxLength: 4000 })),
	inputSchema: Type.Optional(JsonValueSchema),
	outputSchema: Type.Optional(JsonValueSchema),
});
export type McpToolSummary = Static<typeof McpToolSummarySchema>;

export const McpScopeSchema = Type.Union([Type.Literal("workspace"), Type.Literal("global")]);
export type McpScope = Static<typeof McpScopeSchema>;

export const McpServerSummarySchema = StrictObject({
	id: Id,
	workspaceId: Id,
	scope: Type.Optional(McpScopeSchema),
	name: Type.String({ minLength: 1, maxLength: 200 }),
	transport: McpTransportSchema,
	readOnly: Type.Boolean(),
	trusted: Type.Boolean(),
	toolCount: Type.Integer({ minimum: 0, maximum: 100 }),
	discoveryStatus: Type.Optional(
		Type.Union([Type.Literal("ready"), Type.Literal("failed"), Type.Literal("untrusted"), Type.Literal("disabled")])
	),
});
export type McpServerSummary = Static<typeof McpServerSummarySchema>;

export const McpServerSchema = StrictObject({
	...McpServerSummarySchema.properties,
	tools: Type.Array(McpToolSummarySchema, { maxItems: 100 }),
});
export type McpServer = Static<typeof McpServerSchema>;
export const McpServerConfigurationSchema = Type.Record(Type.String(), JsonValueSchema);
export type McpServerConfiguration = Static<typeof McpServerConfigurationSchema>;

export const WorkspaceEntrySchema = StrictObject({
	path: Type.String({ minLength: 1, maxLength: 4000 }),
	name: Type.String({ minLength: 1, maxLength: 1000 }),
	kind: Type.Union([Type.Literal("file"), Type.Literal("directory")]),
	size: Type.Optional(Type.Integer({ minimum: 0 })),
	modifiedAt: Timestamp,
});
export type WorkspaceEntry = Static<typeof WorkspaceEntrySchema>;

export const WorkspaceDirectorySchema = StrictObject({
	path: Type.String({ minLength: 1, maxLength: 4000 }),
	entries: Type.Array(WorkspaceEntrySchema),
	truncated: Type.Boolean(),
});
export type WorkspaceDirectory = Static<typeof WorkspaceDirectorySchema>;

export const WorkspaceSearchSchema = StrictObject({
	query: Type.String({ maxLength: 400 }),
	entries: Type.Array(WorkspaceEntrySchema),
	/** True when the walk stopped early, so better matches may exist. */
	truncated: Type.Boolean(),
});
export type WorkspaceSearch = Static<typeof WorkspaceSearchSchema>;

export const WorkspaceFileViewSchema = StrictObject({
	path: Type.String({ minLength: 1, maxLength: 4000 }),
	content: Type.String(),
	bytesRead: Type.Integer({ minimum: 0 }),
	totalBytes: Type.Integer({ minimum: 0 }),
	truncated: Type.Boolean(),
	binary: Type.Boolean(),
});
export type WorkspaceFileView = Static<typeof WorkspaceFileViewSchema>;

export const GitStatusEntrySchema = StrictObject({
	path: Type.String({ minLength: 1, maxLength: 4000 }),
	indexStatus: Type.String({ minLength: 1, maxLength: 1 }),
	worktreeStatus: Type.String({ minLength: 1, maxLength: 1 }),
	originalPath: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
});
export type GitStatusEntry = Static<typeof GitStatusEntrySchema>;

export const GitStatusSchema = StrictObject({
	isRepository: Type.Boolean(),
	branch: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	entries: Type.Array(GitStatusEntrySchema),
	truncated: Type.Boolean(),
});
export type GitStatus = Static<typeof GitStatusSchema>;

export const GitDiffSchema = StrictObject({
	path: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	staged: Type.Boolean(),
	content: Type.String(),
	truncated: Type.Boolean(),
});
export type GitDiff = Static<typeof GitDiffSchema>;

export const GitActionSchema = Type.Union([
	StrictObject({
		type: Type.Union([Type.Literal("branch.switch"), Type.Literal("branch.create")]),
		branch: Type.String({ minLength: 1, maxLength: 1000 }),
	}),
	StrictObject({ type: Type.Literal("init") }),
	StrictObject({ type: Type.Literal("trust"), path: Type.String({ minLength: 1, maxLength: 4000 }) }),
	StrictObject({
		type: Type.Union([Type.Literal("stage"), Type.Literal("unstage")]),
		paths: Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { minItems: 1, maxItems: 2000 }),
	}),
	StrictObject({ type: Type.Literal("commit"), message: Type.String({ minLength: 1, maxLength: 10000 }) }),
	StrictObject({
		type: Type.Literal("remote.save"),
		name: Type.String({ minLength: 1, maxLength: 100 }),
		url: Type.String({ minLength: 1, maxLength: 2000 }),
	}),
	StrictObject({ type: Type.Literal("remote.remove"), name: Type.String({ minLength: 1, maxLength: 100 }) }),
	StrictObject({
		type: Type.Union([Type.Literal("fetch"), Type.Literal("push"), Type.Literal("pull")]),
		remote: Type.String({ minLength: 1, maxLength: 100 }),
		branch: Type.String({ minLength: 1, maxLength: 1000 }),
	}),
]);
export type GitAction = Static<typeof GitActionSchema>;

export interface GitDetails {
	/** Local branches only; includes the current unborn branch before its first commit. */
	branches?: string[];
	writable: boolean;
	isRepository: boolean;
	workspaceRoot?: string;
	repositoryRoot?: string;
	trustRequired?: { path: string };
	branch?: string;
	hasCommits: boolean;
	upstream?: string;
	upstreamRemote?: string;
	upstreamBranch?: string;
	ahead: number;
	behind: number;
	conflicts: number;
	remotes: { name: string; url: string; pushUrl: string }[];
	blockedReason?: string;
}

export interface GitActionResult {
	message: string;
}

export const ToolCapabilitySchema = Type.Union([
	StrictObject({
		type: Type.Literal("computer.use"),
		action: Type.Union([Type.Literal("screenshot"), Type.Literal("input")]),
	}),
	StrictObject({
		type: Type.Literal("filesystem.read"),
		paths: Type.Array(Type.String(), { minItems: 1 }),
	}),
	StrictObject({
		type: Type.Literal("filesystem.write"),
		paths: Type.Array(Type.String(), { minItems: 1 }),
	}),
	StrictObject({
		type: Type.Literal("process.exec"),
		executable: Type.String({ minLength: 1 }),
		args: Type.Array(Type.String()),
	}),
	StrictObject({
		type: Type.Literal("network.connect"),
		hosts: Type.Array(Type.String(), { minItems: 1 }),
	}),
	StrictObject({
		type: Type.Literal("secret.use"),
		names: Type.Array(Type.String(), { minItems: 1 }),
	}),
	StrictObject({
		type: Type.Literal("mcp.call"),
		serverId: Id,
		toolName: Type.String({ minLength: 1, maxLength: 200 }),
		readOnly: Type.Boolean(),
	}),
	StrictObject({
		type: Type.Literal("mcp.manage"),
		serverId: Id,
		action: Type.Union([Type.Literal("configure"), Type.Literal("trust"), Type.Literal("untrust")]),
	}),
	StrictObject({
		type: Type.Literal("skill.manage"),
		skillId: Id,
		action: Type.Union([
			Type.Literal("install"),
			Type.Literal("enable"),
			Type.Literal("disable"),
			Type.Literal("uninstall"),
		]),
	}),
]);
export type ToolCapability = Static<typeof ToolCapabilitySchema>;

export interface ComputerUseStatus {
	activity?: "semantic" | "foreground";
	supported: boolean;
	enabled: boolean;
	requestedEnabled?: boolean;
	authorization?: "settings" | "each_operation";
	setupStage?: "checking" | "creating_environment" | "installing_packages";
	ready: boolean;
	installing: boolean;
	platform: string;
	python: string;
	ownerSessionId?: string;
	error?: string;
}

export const ToolStatusSchema = StrictObject({
	name: Id,
	label: Type.String({ minLength: 1, maxLength: 200 }),
	description: Type.String({ minLength: 1, maxLength: 1000 }),
	category: Type.Union([
		Type.Literal("filesystem"),
		Type.Literal("process"),
		Type.Literal("network"),
		Type.Literal("agent"),
	]),
	status: Type.Union([Type.Literal("ready"), Type.Literal("requires_configuration"), Type.Literal("disabled")]),
	backend: Type.String({ minLength: 1, maxLength: 500 }),
	risk: Type.Union([Type.Literal("low"), Type.Literal("medium"), Type.Literal("high")]),
	sandboxModes: Type.Array(SandboxModeSchema, { minItems: 1, uniqueItems: true }),
	reason: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
});
export type ToolStatus = Static<typeof ToolStatusSchema>;

export const ApprovalStatusSchema = Type.Union([
	Type.Literal("pending"),
	Type.Literal("approved"),
	Type.Literal("denied"),
	Type.Literal("expired"),
	Type.Literal("cancelled"),
]);
export type ApprovalStatus = Static<typeof ApprovalStatusSchema>;
export const ApprovalRequestSchema = StrictObject({
	id: Id,
	sessionId: Id,
	workspaceId: Id,
	toolCallId: Id,
	risk: Type.Union([Type.Literal("low"), Type.Literal("medium"), Type.Literal("high")]),
	summary: Type.String({ minLength: 1, maxLength: 2000 }),
	capabilities: Type.Array(ToolCapabilitySchema, { minItems: 1 }),
	status: ApprovalStatusSchema,
	createdAt: Timestamp,
	expiresAt: Timestamp,
	decidedAt: Type.Optional(Timestamp),
	decidedBy: Type.Optional(Id),
});
export type ApprovalRequest = Static<typeof ApprovalRequestSchema>;

export const SubagentStatusSchema = Type.Union([
	Type.Literal("queued"),
	Type.Literal("running"),
	Type.Literal("awaiting_approval"),
	Type.Literal("cancelling"),
	Type.Literal("completed"),
	Type.Literal("failed"),
	Type.Literal("cancelled"),
]);
export type SubagentStatus = Static<typeof SubagentStatusSchema>;

export const SubagentSummarySchema = StrictObject({
	id: Id,
	sourceToolCallId: Type.Optional(Id),
	parentSessionId: Id,
	sessionId: Id,
	operationId: Id,
	name: Type.String({ minLength: 1, maxLength: 500 }),
	task: Type.String({ minLength: 1, maxLength: 20_000 }),
	depth: Type.Integer({ minimum: 1, maximum: 3 }),
	status: SubagentStatusSchema,
	createdAt: Timestamp,
	updatedAt: Timestamp,
	startedAt: Type.Optional(Timestamp),
	finishedAt: Type.Optional(Timestamp),
	model: ModelRefSchema,
	thinkingLevel: ThinkingLevelSchema,
	sandboxMode: SandboxModeSchema,
	approvalPolicy: ApprovalPolicySchema,
	usage: UsageSchema,
	costBudgetUsd: Type.Optional(Type.Number({ exclusiveMinimum: 0 })),
	tokenBudget: Type.Optional(Type.Integer({ exclusiveMinimum: 0 })),
	pendingApprovals: Type.Array(ApprovalRequestSchema),
	result: Type.Optional(Type.String({ maxLength: 200_000 })),
	error: Type.Optional(Type.String({ maxLength: 4000 })),
});
export type SubagentSummary = Static<typeof SubagentSummarySchema>;

export const GoalStatusSchema = Type.Union([
	Type.Literal("pending"),
	Type.Literal("queued"),
	Type.Literal("running"),
	Type.Literal("awaiting_approval"),
	Type.Literal("cancelling"),
	Type.Literal("paused"),
	Type.Literal("completed"),
	Type.Literal("failed"),
	Type.Literal("cancelled"),
]);
export type GoalStatus = Static<typeof GoalStatusSchema>;

export const GoalExecutionModeSchema = Type.Union([Type.Literal("session"), Type.Literal("subagent")]);
export type GoalExecutionMode = Static<typeof GoalExecutionModeSchema>;

export const GoalReviewPhaseSchema = Type.Union([
	Type.Literal("pending"),
	Type.Literal("executing"),
	Type.Literal("reviewing"),
	Type.Literal("passed"),
	Type.Literal("failed"),
	Type.Literal("cancelled"),
]);
export type GoalReviewPhase = Static<typeof GoalReviewPhaseSchema>;

export const GoalReviewCheckSchema = StrictObject({
	criterion: Type.String({ minLength: 1, maxLength: 500 }),
	status: Type.Union([Type.Literal("pass"), Type.Literal("fail")]),
	evidence: Type.String({ minLength: 1, maxLength: 2000 }),
});
export type GoalReviewCheck = Static<typeof GoalReviewCheckSchema>;

export const GoalReviewRecordSchema = StrictObject({
	round: Type.Integer({ minimum: 1, maximum: 5 }),
	verdict: Type.Union([Type.Literal("pass"), Type.Literal("fail")]),
	feedback: Type.String({ maxLength: 4000 }),
	checks: Type.Optional(Type.Array(GoalReviewCheckSchema, { minItems: 1, maxItems: 20 })),
	toolsUsed: Type.Optional(Type.Array(Id, { maxItems: 50, uniqueItems: true })),
	reviewedAt: Timestamp,
});
export type GoalReviewRecord = Static<typeof GoalReviewRecordSchema>;

export const GoalPlanFailurePolicySchema = Type.Union([
	Type.Literal("fail_fast"),
	Type.Literal("continue_independent"),
]);
export type GoalPlanFailurePolicy = Static<typeof GoalPlanFailurePolicySchema>;

export const GoalPlanPhaseSchema = Type.Union([
	Type.Literal("pending"),
	Type.Literal("running"),
	Type.Literal("completed"),
	Type.Literal("failed"),
	Type.Literal("cancelled"),
]);
export type GoalPlanPhase = Static<typeof GoalPlanPhaseSchema>;

export const GoalPlanStepStatusSchema = Type.Union([
	Type.Literal("blocked"),
	Type.Literal("skipped"),
	GoalStatusSchema,
]);
export type GoalPlanStepStatus = Static<typeof GoalPlanStepStatusSchema>;

export const GoalPlanStepSpecSchema = StrictObject({
	id: Id,
	title: Type.String({ minLength: 1, maxLength: 500 }),
	objective: Type.String({ minLength: 1, maxLength: 20_000 }),
	dependsOn: Type.Array(Id, { maxItems: 20, uniqueItems: true }),
	successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
});
export type GoalPlanStepSpec = Static<typeof GoalPlanStepSpecSchema>;

export const GoalPlanSpecSchema = StrictObject({
	steps: Type.Array(GoalPlanStepSpecSchema, { minItems: 1, maxItems: 20 }),
	maxParallel: Type.Optional(Type.Integer({ minimum: 1, maximum: 4 })),
	failurePolicy: Type.Optional(GoalPlanFailurePolicySchema),
});
export type GoalPlanSpec = Static<typeof GoalPlanSpecSchema>;

export const GoalPlanStepSummarySchema = StrictObject({
	id: Id,
	title: Type.String({ minLength: 1, maxLength: 500 }),
	objective: Type.String({ minLength: 1, maxLength: 20_000 }),
	dependsOn: Type.Array(Id, { maxItems: 20, uniqueItems: true }),
	status: GoalPlanStepStatusSchema,
	goalId: Type.Optional(Id),
	runSessionId: Type.Optional(Id),
	operationId: Type.Optional(Id),
	startedAt: Type.Optional(Timestamp),
	finishedAt: Type.Optional(Timestamp),
	usage: UsageSchema,
	costBudgetUsd: Type.Optional(Type.Number({ exclusiveMinimum: 0 })),
	tokenBudget: Type.Optional(Type.Integer({ exclusiveMinimum: 0 })),
	pendingApprovals: Type.Array(ApprovalRequestSchema),
	result: Type.Optional(Type.String({ maxLength: 200_000 })),
	error: Type.Optional(Type.String({ maxLength: 4000 })),
	skipReason: Type.Optional(Type.String({ maxLength: 1000 })),
	successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	round: Type.Optional(Type.Integer({ minimum: 0, maximum: 5 })),
	maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
	reviewPhase: Type.Optional(GoalReviewPhaseSchema),
	reviewHistory: Type.Optional(Type.Array(GoalReviewRecordSchema, { maxItems: 5 })),
});
export type GoalPlanStepSummary = Static<typeof GoalPlanStepSummarySchema>;

export const GoalPlanSummarySchema = StrictObject({
	phase: GoalPlanPhaseSchema,
	maxParallel: Type.Integer({ minimum: 1, maximum: 4 }),
	failurePolicy: GoalPlanFailurePolicySchema,
	steps: Type.Array(GoalPlanStepSummarySchema, { minItems: 1, maxItems: 20 }),
});
export type GoalPlanSummary = Static<typeof GoalPlanSummarySchema>;

export const GoalSummarySchema = StrictObject({
	id: Id,
	parentSessionId: Id,
	title: Type.String({ minLength: 1, maxLength: 500 }),
	objective: Type.String({ minLength: 1, maxLength: 20_000 }),
	skillId: Type.Optional(Id),
	executionMode: Type.Optional(GoalExecutionModeSchema),
	status: GoalStatusSchema,
	createdAt: Timestamp,
	updatedAt: Timestamp,
	runSessionId: Type.Optional(Id),
	operationId: Type.Optional(Id),
	startedAt: Type.Optional(Timestamp),
	finishedAt: Type.Optional(Timestamp),
	pausedAt: Type.Optional(Timestamp),
	accumulatedRunMs: Type.Optional(Type.Integer({ minimum: 0 })),
	usage: UsageSchema,
	pendingApprovals: Type.Array(ApprovalRequestSchema),
	result: Type.Optional(Type.String({ maxLength: 200_000 })),
	error: Type.Optional(Type.String({ maxLength: 4000 })),
	successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	round: Type.Optional(Type.Integer({ minimum: 0, maximum: 5 })),
	maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
	reviewPhase: Type.Optional(GoalReviewPhaseSchema),
	reviewHistory: Type.Optional(Type.Array(GoalReviewRecordSchema, { maxItems: 5 })),
	plan: Type.Optional(GoalPlanSummarySchema),
});
export type GoalSummary = Static<typeof GoalSummarySchema>;

export const AutomationScheduleSchema = Type.Union([
	StrictObject({ kind: Type.Literal("once"), runAt: Timestamp }),
	StrictObject({
		kind: Type.Literal("interval"),
		startsAt: Timestamp,
		everyMinutes: Type.Integer({ minimum: 1, maximum: 525_600 }),
	}),
	StrictObject({
		kind: Type.Literal("calendar"),
		frequency: Type.Union([Type.Literal("daily"), Type.Literal("weekly"), Type.Literal("monthly")]),
		timeZone: Type.String({ minLength: 1, maxLength: 200 }),
		hour: Type.Integer({ minimum: 0, maximum: 23 }),
		minute: Type.Integer({ minimum: 0, maximum: 59 }),
		weekdays: Type.Optional(
			Type.Array(Type.Integer({ minimum: 0, maximum: 6 }), { minItems: 1, maxItems: 7, uniqueItems: true })
		),
		dayOfMonth: Type.Optional(Type.Integer({ minimum: 1, maximum: 31 })),
	}),
]);
export type AutomationSchedule = Static<typeof AutomationScheduleSchema>;

export const AutomationStatusSchema = Type.Union([
	Type.Literal("active"),
	Type.Literal("paused"),
	Type.Literal("completed"),
]);
export type AutomationStatus = Static<typeof AutomationStatusSchema>;

export const AutomationRunStatusSchema = Type.Union([Type.Literal("dispatching"), GoalStatusSchema]);
export type AutomationRunStatus = Static<typeof AutomationRunStatusSchema>;

export const AutomationRunSummarySchema = StrictObject({
	id: Id,
	automationId: Id,
	trigger: Type.Union([Type.Literal("schedule"), Type.Literal("manual")]),
	scheduledFor: Timestamp,
	triggeredAt: Timestamp,
	status: AutomationRunStatusSchema,
	goalId: Type.Optional(Id),
	runSessionId: Type.Optional(Id),
	finishedAt: Type.Optional(Timestamp),
	usage: UsageSchema,
	pendingApprovals: Type.Optional(Type.Array(ApprovalRequestSchema)),
	result: Type.Optional(Type.String({ maxLength: 200_000 })),
	error: Type.Optional(Type.String({ maxLength: 4000 })),
	plan: Type.Optional(GoalPlanSummarySchema),
});
export type AutomationRunSummary = Static<typeof AutomationRunSummarySchema>;

export const ScheduledTaskConfigSchema = StrictObject({
	description: Type.String({ minLength: 1, maxLength: 2000 }),
	workspaceId: Id,
	model: ModelRefSchema,
	permission: Type.Literal("full_access"),
	missedRuns: Type.Literal("skip"),
});
export type ScheduledTaskConfig = Static<typeof ScheduledTaskConfigSchema>;

export const ScheduledTaskInputSchema = StrictObject({
	title: Type.String({ minLength: 1, maxLength: 500 }),
	objective: Type.String({ minLength: 1, maxLength: 20_000 }),
	schedule: AutomationScheduleSchema,
	execution: ScheduledTaskConfigSchema,
});
export type ScheduledTaskInput = Static<typeof ScheduledTaskInputSchema>;

export const GoalAutomationSummarySchema = StrictObject({
	id: Id,
	parentSessionId: Id,
	title: Type.String({ minLength: 1, maxLength: 500 }),
	objective: Type.String({ minLength: 1, maxLength: 20_000 }),
	schedule: AutomationScheduleSchema,
	status: AutomationStatusSchema,
	execution: Type.Optional(ScheduledTaskConfigSchema),
	createdAt: Timestamp,
	updatedAt: Timestamp,
	nextRunAt: Type.Optional(Timestamp),
	lastRunAt: Type.Optional(Timestamp),
	successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
	plan: Type.Optional(GoalPlanSpecSchema),
});
export type GoalAutomationSummary = Static<typeof GoalAutomationSummarySchema>;

export const WebEvidenceSchema = StrictObject({
	level: Type.Union([
		Type.Literal("candidate_links"),
		Type.Literal("page_content"),
		Type.Literal("insufficient_content"),
		Type.Literal("access_blocked"),
	]),
	note: Type.String({ maxLength: 1000 }),
});
export type WebEvidence = Static<typeof WebEvidenceSchema>;

const TranscriptBase = {
	id: Id,
	createdAt: Timestamp,
} as const;
export const TranscriptItemSchema = Type.Union([
	StrictObject({
		...TranscriptBase,
		type: Type.Literal("user"),
		content: Type.Array(ContentPartSchema),
	}),
	StrictObject({
		...TranscriptBase,
		type: Type.Literal("assistant"),
		status: Type.Union([
			Type.Literal("streaming"),
			Type.Literal("complete"),
			Type.Literal("error"),
			Type.Literal("aborted"),
		]),
		content: Type.Array(ContentPartSchema),
		model: ModelRefSchema,
		usage: Type.Optional(UsageSchema),
		error: Type.Optional(Type.String()),
	}),
	StrictObject({
		...TranscriptBase,
		type: Type.Literal("tool"),
		toolCallId: Id,
		toolName: Id,
		lastProgressAt: Type.Optional(Timestamp),
		status: Type.Union([
			Type.Literal("pending"),
			Type.Literal("awaiting_approval"),
			Type.Literal("running"),
			Type.Literal("complete"),
			Type.Literal("error"),
			Type.Literal("aborted"),
		]),
		input: JsonValueSchema,
		content: Type.Array(ContentPartSchema),
		isError: Type.Boolean(),
		webEvidence: Type.Optional(WebEvidenceSchema),
	}),
]);
export type TranscriptItem = Static<typeof TranscriptItemSchema>;

export const SessionPhaseSchema = Type.Union([
	Type.Literal("idle"),
	Type.Literal("turn"),
	Type.Literal("awaiting_approval"),
	Type.Literal("compaction"),
	Type.Literal("retry"),
	Type.Literal("error"),
]);
export type SessionPhase = Static<typeof SessionPhaseSchema>;

export const SessionSummarySchema = StrictObject({
	id: Id,
	workspaceId: Id,
	name: Type.Optional(Type.String({ maxLength: 500 })),
	phase: SessionPhaseSchema,
	createdAt: Timestamp,
	updatedAt: Timestamp,
	archivedAt: Type.Optional(Timestamp),
	parentSessionId: Type.Optional(Id),
	sourceToolCallId: Type.Optional(Id),
});
export const RuntimeHistoryRewindSchema = StrictObject({
	id: Id,
	leafId: Type.Union([Id, Type.Null()]),
});
export const SessionSnapshotSchema = StrictObject({
	session: SessionSummarySchema,
	runtimeHistoryId: Type.Optional(Id),
	runtimeHistoryRewind: Type.Optional(RuntimeHistoryRewindSchema),
	revision: Revision,
	model: ModelRefSchema,
	thinkingLevel: ThinkingLevelSchema,
	sandboxMode: SandboxModeSchema,
	approvalPolicy: ApprovalPolicySchema,
	transcript: Type.Array(TranscriptItemSchema),
	queuedSteerCount: Type.Integer({ minimum: 0 }),
	queuedFollowUpCount: Type.Integer({ minimum: 0 }),
	pendingApprovals: Type.Array(ApprovalRequestSchema),
	usage: UsageSchema,
	costBudgetUsd: Type.Optional(Type.Number({ exclusiveMinimum: 0 })),
	tokenBudget: Type.Optional(Type.Integer({ exclusiveMinimum: 0 })),
	budgetWarningThreshold: Type.Optional(Type.Number({ exclusiveMinimum: 0, maximum: 1 })),
	usageByModel: Type.Optional(Type.Array(UsageModelSummarySchema, { maxItems: 100 })),
	usageByTool: Type.Optional(Type.Array(UsageToolSummarySchema, { maxItems: 500 })),
	usageByTurn: Type.Optional(Type.Array(UsageTurnSummarySchema, { maxItems: 500 })),
	usageRequests: Type.Optional(Type.Array(UsageRequestSummarySchema)),
	contextUsage: Type.Optional(ContextUsageStateSchema),
	budgetWarnings: Type.Optional(Type.Array(BudgetWarningSchema, { maxItems: 32 })),
	verificationWarnings: Type.Optional(
		Type.Array(
			StrictObject({
				id: Id,
				operationId: Id,
				changedTools: Type.Array(Id, { minItems: 1, maxItems: 20 }),
				createdAt: Timestamp,
			}),
			{ maxItems: 32 }
		)
	),
});
export type SessionSummary = Static<typeof SessionSummarySchema>;
export type SessionSnapshot = Static<typeof SessionSnapshotSchema>;

export const SessionSearchMatchSchema = StrictObject({
	sessionId: Id,
	sessionName: Type.String({ maxLength: 500 }),
	messageId: Id,
	role: Type.Union([Type.Literal("user"), Type.Literal("assistant")]),
	createdAt: Timestamp,
	snippet: Type.String({ maxLength: 600 }),
	highlightStart: Type.Integer({ minimum: 0 }),
	highlightEnd: Type.Integer({ minimum: 0 }),
});
export type SessionSearchMatch = Static<typeof SessionSearchMatchSchema>;

/** Older snapshots only recorded request details at the end of a turn. */
export function sessionUsageRequests(snapshot: SessionSnapshot): UsageRequestSummary[] {
	return snapshot.usageRequests ?? mergeUsageRequests([], snapshot.usageByTurn?.flatMap((turn) => turn.requests) ?? []);
}

const PromptContent = Type.Array(UserContentPartSchema, { minItems: 1, maxItems: 32 });
export const InstalledSkillSchema = StrictObject({
	scope: Type.Optional(SkillScopeSchema),
	id: Id,
	name: Type.String({ minLength: 1, maxLength: 200 }),
	source: Type.Union([Type.Literal("builtin"), Type.Literal("user")]),
	enabled: Type.Boolean(),
	version: Type.String({ minLength: 1, maxLength: 100 }),
	installedAt: Timestamp,
	allowImplicitInvocation: Type.Optional(Type.Boolean()),
});
export type InstalledSkill = Static<typeof InstalledSkillSchema>;

export const CommandSchema = Type.Union([
	...AgentTemplateCommandSchemas,
	...AgentTeamCommandSchemas,
	StrictObject({ type: Type.Literal("workspace.list") }),
	StrictObject({
		type: Type.Literal("usage.overview"),
		workspaceId: Type.Optional(Id),
		days: Type.Optional(Type.Integer({ minimum: 7, maximum: 31 })),
	}),
	StrictObject({ type: Type.Literal("tool.list"), workspaceId: Id }),
	StrictObject({ type: Type.Literal("skill.list"), workspaceId: Id }),
	StrictObject({ type: Type.Literal("skill.get"), workspaceId: Id, skillId: Id }),
	StrictObject({ type: Type.Literal("skill.installed.list"), workspaceId: Id }),
	StrictObject({
		type: Type.Literal("skill.install"),
		scope: Type.Optional(SkillScopeSchema),
		workspaceId: Id,
		sourcePath: Type.String({ minLength: 1, maxLength: 4000 }),
		skillId: Type.Optional(Id),
		version: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
	}),
	StrictObject({ type: Type.Literal("skill.preview"), workspaceId: Id, skillId: Id }),
	StrictObject({
		type: Type.Literal("skill.set_enabled"),
		scope: Type.Optional(SkillScopeSchema),
		workspaceId: Id,
		skillId: Id,
		enabled: Type.Boolean(),
	}),
	StrictObject({
		type: Type.Literal("skill.uninstall"),
		workspaceId: Id,
		skillId: Id,
		scope: Type.Optional(SkillScopeSchema),
	}),
	StrictObject({ type: Type.Literal("mcp.list"), workspaceId: Id }),
	StrictObject({ type: Type.Literal("mcp.get"), workspaceId: Id, serverId: Id }),
	StrictObject({ type: Type.Literal("mcp.configuration.get"), workspaceId: Id, serverId: Id }),
	StrictObject({ type: Type.Literal("mcp.remove"), workspaceId: Id, serverId: Id }),
	StrictObject({
		type: Type.Literal("mcp.configure"),
		workspaceId: Id,
		scope: Type.Optional(McpScopeSchema),
		previousScope: Type.Optional(McpScopeSchema),
		config: McpServerConfigurationSchema,
	}),
	StrictObject({ type: Type.Literal("mcp.trust"), workspaceId: Id, serverId: Id }),
	StrictObject({ type: Type.Literal("mcp.untrust"), workspaceId: Id, serverId: Id }),
	StrictObject({ type: Type.Literal("mcp.setEnabled"), workspaceId: Id, serverId: Id, enabled: Type.Boolean() }),
	StrictObject({ type: Type.Literal("model.list") }),
	StrictObject({ type: Type.Literal("model.official.list") }),
	StrictObject({
		type: Type.Literal("model.official.start"),
		provider: OfficialProviderSchema,
		method: Type.Optional(Type.Union([Type.Literal("browser"), Type.Literal("device_code")])),
	}),
	StrictObject({
		type: Type.Literal("model.official.submit"),
		provider: OfficialProviderSchema,
		loginId: Id,
		code: Type.String({ minLength: 1, maxLength: 8000 }),
	}),
	StrictObject({ type: Type.Literal("model.official.cancel"), provider: OfficialProviderSchema, loginId: Id }),
	StrictObject({ type: Type.Literal("model.official.logout"), provider: OfficialProviderSchema }),
	StrictObject({
		type: Type.Literal("model.custom.discover"),
		connection: CustomModelConnectionSchema,
	}),
	StrictObject({ type: Type.Literal("model.custom.service.list") }),
	StrictObject({ type: Type.Literal("model.custom.service.refresh"), provider: Id }),
	StrictObject({ type: Type.Literal("model.custom.service.remove"), provider: Id }),
	StrictObject({ type: Type.Literal("model.custom.get"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.custom.set"), config: CustomModelConfigSchema }),
	StrictObject({ type: Type.Literal("model.custom.media.list") }),
	StrictObject({ type: Type.Literal("model.custom.remove"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.custom.test"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.media.list") }),
	StrictObject({ type: Type.Literal("model.media.image.default"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.media.image.remove"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.media.video.default"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.media.video.remove"), model: ModelRefSchema }),
	StrictObject({ type: Type.Literal("model.media.discover"), connection: MediaModelDiscoveryConnectionSchema }),
	StrictObject({ type: Type.Literal("model.media.set"), config: MediaModelConfigSchema }),
	StrictObject({ type: Type.Literal("model.media.remove"), kind: MediaKindSchema }),
	StrictObject({
		type: Type.Literal("session.list"),
		workspaceId: Id,
		query: Type.Optional(Type.String({ maxLength: 200 })),
		archived: Type.Optional(Type.Boolean()),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 200 })),
	}),
	StrictObject({
		type: Type.Literal("session.create"),
		workspaceId: Id,
		name: Type.Optional(Type.String({ maxLength: 500 })),
		model: ModelRefSchema,
		thinkingLevel: ThinkingLevelSchema,
		sandboxMode: SandboxModeSchema,
		approvalPolicy: ApprovalPolicySchema,
		costBudgetUsd: Type.Optional(Type.Number({ exclusiveMinimum: 0 })),
		tokenBudget: Type.Optional(Type.Integer({ exclusiveMinimum: 0 })),
		budgetWarningThreshold: Type.Optional(Type.Number({ exclusiveMinimum: 0, maximum: 1 })),
	}),
	StrictObject({ type: Type.Literal("session.attach"), sessionId: Id }),
	StrictObject({
		type: Type.Literal("session.search"),
		workspaceId: Id,
		query: Type.String({ minLength: 1, maxLength: 200 }),
		archived: Type.Optional(Type.Boolean()),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
	}),
	StrictObject({ type: Type.Literal("session.detach"), sessionId: Id }),
	StrictObject({ type: Type.Literal("session.snapshot.get"), sessionId: Id }),
	StrictObject({
		type: Type.Literal("session.rename"),
		sessionId: Id,
		name: Type.String({ minLength: 1, maxLength: 500 }),
	}),
	StrictObject({ type: Type.Literal("session.archive"), sessionId: Id, archived: Type.Boolean() }),
	StrictObject({
		type: Type.Literal("session.run.list"),
		sessionId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	}),
	StrictObject({ type: Type.Literal("session.run.trajectory.get"), sessionId: Id, runId: Id }),
	StrictObject({
		type: Type.Literal("session.memory.list"),
		sessionId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 20 })),
	}),
	StrictObject({
		type: Type.Literal("session.memory.search"),
		sessionId: Id,
		query: Type.String({ minLength: 1, maxLength: 500 }),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 10 })),
	}),
	StrictObject({
		type: Type.Literal("session.memory.manage"),
		sessionId: Id,
		memoryId: Id,
		action: MemoryActionSchema,
	}),
	StrictObject({ type: Type.Literal("evaluation.dataset.list"), workspaceId: Id }),
	StrictObject({
		type: Type.Literal("evaluation.dataset.create"),
		workspaceId: Id,
		name: Type.String({ minLength: 1, maxLength: 300 }),
		graders: Type.Array(EvaluationGraderSchema, { minItems: 1, maxItems: 20 }),
	}),
	StrictObject({ type: Type.Literal("evaluation.dataset.delete"), workspaceId: Id, datasetId: Id }),
	StrictObject({
		type: Type.Literal("session.run.evaluate"),
		sessionId: Id,
		runId: Id,
		datasetId: Type.Optional(Id),
		name: Type.Optional(Type.String({ minLength: 1, maxLength: 300 })),
		graders: Type.Optional(Type.Array(EvaluationGraderSchema, { minItems: 1, maxItems: 20 })),
	}),
	StrictObject({
		type: Type.Literal("session.run.evaluation.list"),
		sessionId: Id,
		runId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 20 })),
	}),
	StrictObject({
		type: Type.Literal("session.run.attestation.create"),
		sessionId: Id,
		runId: Id,
		evaluationId: Id,
	}),
	StrictObject({
		type: Type.Literal("subagent.create"),
		sessionId: Id,
		task: Type.String({ minLength: 1, maxLength: 20_000 }),
		name: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
		costBudgetUsd: Type.Optional(Type.Number({ exclusiveMinimum: 0 })),
		tokenBudget: Type.Optional(Type.Integer({ exclusiveMinimum: 0 })),
		wait: Type.Optional(Type.Boolean()),
	}),
	StrictObject({
		type: Type.Literal("subagent.list"),
		sessionId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	}),
	StrictObject({ type: Type.Literal("subagent.cancel"), sessionId: Id, subagentId: Id }),
	StrictObject({
		type: Type.Literal("goal.create"),
		sessionId: Id,
		title: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
		objective: Type.String({ minLength: 1, maxLength: 20_000 }),
		skillId: Type.Optional(Id),
		executionMode: Type.Optional(GoalExecutionModeSchema),
		successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
		plan: Type.Optional(GoalPlanSpecSchema),
	}),
	StrictObject({
		type: Type.Literal("goal.list"),
		sessionId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	}),
	StrictObject({ type: Type.Literal("goal.start"), sessionId: Id, goalId: Id }),
	StrictObject({ type: Type.Literal("goal.pause"), sessionId: Id, goalId: Id }),
	StrictObject({ type: Type.Literal("goal.resume"), sessionId: Id, goalId: Id }),
	StrictObject({ type: Type.Literal("goal.delete"), sessionId: Id, goalId: Id }),
	StrictObject({ type: Type.Literal("goal.cancel"), sessionId: Id, goalId: Id }),
	StrictObject({ type: Type.Literal("scheduled.create"), input: ScheduledTaskInputSchema }),
	StrictObject({
		type: Type.Literal("scheduled.update"),
		automationId: Id,
		expectedUpdatedAt: Timestamp,
		input: ScheduledTaskInputSchema,
	}),
	StrictObject({
		type: Type.Literal("scheduled.list"),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	}),
	StrictObject({ type: Type.Literal("scheduled.delete"), automationId: Id, expectedUpdatedAt: Timestamp }),
	StrictObject({ type: Type.Literal("scheduled.set_enabled"), automationId: Id, enabled: Type.Boolean() }),
	StrictObject({ type: Type.Literal("scheduled.trigger"), automationId: Id }),
	StrictObject({ type: Type.Literal("scheduled.run.list"), automationId: Id }),
	StrictObject({
		type: Type.Literal("automation.create"),
		sessionId: Id,
		title: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
		objective: Type.String({ minLength: 1, maxLength: 20_000 }),
		schedule: AutomationScheduleSchema,
		successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
		plan: Type.Optional(GoalPlanSpecSchema),
	}),
	StrictObject({
		type: Type.Literal("automation.update"),
		sessionId: Id,
		automationId: Id,
		expectedUpdatedAt: Timestamp,
		title: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
		objective: Type.String({ minLength: 1, maxLength: 20_000 }),
		schedule: AutomationScheduleSchema,
		successCriteria: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		maxRounds: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
		plan: Type.Optional(GoalPlanSpecSchema),
	}),
	StrictObject({
		type: Type.Literal("automation.delete"),
		sessionId: Id,
		automationId: Id,
		expectedUpdatedAt: Timestamp,
	}),
	StrictObject({
		type: Type.Literal("automation.list"),
		sessionId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
	}),
	StrictObject({
		type: Type.Literal("automation.set_enabled"),
		sessionId: Id,
		automationId: Id,
		enabled: Type.Boolean(),
	}),
	StrictObject({ type: Type.Literal("automation.trigger"), sessionId: Id, automationId: Id }),
	StrictObject({
		type: Type.Literal("automation.run.list"),
		sessionId: Id,
		automationId: Id,
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
	}),
	StrictObject({
		type: Type.Literal("session.fork"),
		sessionId: Id,
		fromItemId: Type.Optional(Id),
	}),
	StrictObject({
		type: Type.Literal("session.compact"),
		sessionId: Id,
		instructions: Type.Optional(Type.String({ maxLength: 4000 })),
	}),
	StrictObject({ type: Type.Literal("session.model.set"), sessionId: Id, model: ModelRefSchema }),
	StrictObject({
		type: Type.Literal("session.policy.set"),
		sessionId: Id,
		sandboxMode: SandboxModeSchema,
		approvalPolicy: ApprovalPolicySchema,
	}),
	StrictObject({
		type: Type.Literal("session.thinking.set"),
		sessionId: Id,
		thinkingLevel: ThinkingLevelSchema,
	}),
	StrictObject({
		type: Type.Literal("session.budget.set"),
		sessionId: Id,
		costBudgetUsd: Type.Optional(Type.Union([Type.Number({ exclusiveMinimum: 0 }), Type.Null()])),
		tokenBudget: Type.Optional(Type.Union([Type.Integer({ exclusiveMinimum: 0 }), Type.Null()])),
		budgetWarningThreshold: Type.Optional(Type.Number({ exclusiveMinimum: 0, maximum: 1 })),
	}),
	StrictObject({
		type: Type.Literal("turn.prompt"),
		sessionId: Id,
		content: PromptContent,
		skills: Type.Optional(Type.Array(Id, { maxItems: 8, uniqueItems: true })),
		edit: Type.Optional(StrictObject({ itemId: Id, expectedRevision: Revision })),
	}),
	StrictObject({
		type: Type.Literal("turn.steer"),
		sessionId: Id,
		content: PromptContent,
		skills: Type.Optional(Type.Array(Id, { maxItems: 8, uniqueItems: true })),
	}),
	StrictObject({
		type: Type.Literal("turn.follow_up"),
		sessionId: Id,
		content: PromptContent,
		skills: Type.Optional(Type.Array(Id, { maxItems: 8, uniqueItems: true })),
	}),
	StrictObject({ type: Type.Literal("turn.queue.list"), sessionId: Id }),
	StrictObject({
		type: Type.Literal("turn.queue.update"),
		sessionId: Id,
		operationId: Id,
		expectedUpdatedAt: Timestamp,
		text: Type.String({ maxLength: 100000 }),
	}),
	StrictObject({
		type: Type.Literal("turn.queue.delete"),
		sessionId: Id,
		operationId: Id,
		expectedUpdatedAt: Timestamp,
	}),
	StrictObject({
		type: Type.Literal("turn.queue.send_now"),
		sessionId: Id,
		operationId: Id,
		expectedUpdatedAt: Timestamp,
	}),
	StrictObject({ type: Type.Literal("turn.abort"), sessionId: Id, operationId: Type.Optional(Id) }),
	StrictObject({ type: Type.Literal("background.list"), sessionId: Id }),
	StrictObject({ type: Type.Literal("background.cancel"), sessionId: Id, taskId: Id }),
	StrictObject({
		type: Type.Literal("approval.respond"),
		sessionId: Id,
		approvalId: Id,
		decision: Type.Union([Type.Literal("approve"), Type.Literal("deny")]),
	}),
]);
export type Command = Static<typeof CommandSchema>;

export const ErrorCodeSchema = Type.Union([
	Type.Literal("unauthenticated"),
	Type.Literal("forbidden"),
	Type.Literal("not_found"),
	Type.Literal("conflict"),
	Type.Literal("invalid_request"),
	Type.Literal("not_implemented"),
	Type.Literal("rate_limited"),
	Type.Literal("budget_exceeded"),
	Type.Literal("resync_required"),
	Type.Literal("internal_error"),
]);
export const ProtocolErrorSchema = StrictObject({
	code: ErrorCodeSchema,
	message: Type.String(),
	retryable: Type.Boolean(),
	details: Type.Optional(JsonValueSchema),
});
export type ProtocolError = Static<typeof ProtocolErrorSchema>;

export const CommandResultSchema = Type.Union([
	StrictObject({ type: Type.Literal("background.tasks"), sessionId: Id, tasks: Type.Array(BackgroundTaskSchema) }),
	AgentTemplateResultSchema,
	AgentTeamResultSchema,
	AgentTeamListResultSchema,
	StrictObject({
		type: Type.Literal("workspace.list"),
		workspaces: Type.Array(WorkspaceSummarySchema),
	}),
	StrictObject({
		type: Type.Literal("tool.list"),
		workspaceId: Id,
		runtime: Type.Union([Type.Literal("pi"), Type.Literal("demo")]),
		tools: Type.Array(ToolStatusSchema, { maxItems: 200 }),
	}),
	StrictObject({
		type: Type.Literal("skill.list"),
		workspaceId: Id,
		skills: Type.Array(SkillSummarySchema),
	}),
	StrictObject({ type: Type.Literal("skill.get"), skill: SkillSchema }),
	StrictObject({
		type: Type.Literal("skill.installed.list"),
		workspaceId: Id,
		skills: Type.Array(InstalledSkillSchema),
	}),
	StrictObject({
		type: Type.Literal("skill.updated"),
		workspaceId: Id,
		skill: InstalledSkillSchema,
	}),
	StrictObject({ type: Type.Literal("skill.preview"), skill: SkillSchema }),
	StrictObject({ type: Type.Literal("skill.uninstalled"), workspaceId: Id, skillId: Id }),
	StrictObject({
		type: Type.Literal("mcp.list"),
		workspaceId: Id,
		servers: Type.Array(McpServerSummarySchema),
	}),
	StrictObject({ type: Type.Literal("mcp.get"), server: McpServerSchema }),
	StrictObject({ type: Type.Literal("mcp.updated"), workspaceId: Id, server: McpServerSchema }),
	StrictObject({
		type: Type.Literal("mcp.configuration"),
		workspaceId: Id,
		serverId: Id,
		config: McpServerConfigurationSchema,
	}),
	StrictObject({ type: Type.Literal("mcp.removed"), workspaceId: Id, serverId: Id }),
	StrictObject({ type: Type.Literal("model.list"), models: Type.Array(ModelMetadataSchema) }),
	StrictObject({ type: Type.Literal("model.official.accounts"), accounts: Type.Array(OfficialAccountSchema) }),
	StrictObject({
		type: Type.Literal("model.custom.discovered"),
		provider: Id,
		baseUrl: Type.String({ minLength: 1, maxLength: 2000 }),
		api: CustomModelApiSchema,
		models: Type.Array(CustomModelCandidateSchema, { minItems: 1, maxItems: 1000 }),
		latencyMs: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("model.custom.service.list"),
		services: Type.Array(CustomModelServiceSchema, { maxItems: 100 }),
	}),
	StrictObject({ type: Type.Literal("model.custom.service.removed"), provider: Id }),
	StrictObject({
		type: Type.Literal("model.custom.settings"),
		settings: CustomModelSettingsSchema,
	}),
	StrictObject({ type: Type.Literal("model.custom.configured"), model: ModelMetadataSchema }),
	StrictObject({ type: Type.Literal("model.custom.media.list"), models: Type.Array(CustomModelSettingsSchema) }),
	StrictObject({
		type: Type.Literal("model.media.settings"),
		settings: Type.Array(MediaModelSettingsSchema, { maxItems: 2 }),
	}),
	StrictObject({
		type: Type.Literal("model.media.discovered"),
		kind: MediaKindSchema,
		models: Type.Array(CustomModelCandidateSchema, { maxItems: 1000 }),
	}),
	StrictObject({ type: Type.Literal("model.custom.removed"), model: ModelRefSchema }),
	StrictObject({
		type: Type.Literal("model.custom.tested"),
		model: ModelRefSchema,
		latencyMs: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({ type: Type.Literal("session.list"), sessions: Type.Array(SessionSummarySchema) }),
	StrictObject({
		type: Type.Literal("session.search"),
		matches: Type.Array(SessionSearchMatchSchema, { maxItems: 50 }),
		truncated: Type.Boolean(),
	}),
	StrictObject({ type: Type.Literal("usage.overview"), overview: UsageOverviewSchema }),
	StrictObject({ type: Type.Literal("session.created"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("session.attached"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("session.detached"), sessionId: Id }),
	StrictObject({ type: Type.Literal("session.snapshot"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("turn.queue.list"), sessionId: Id, entries: Type.Array(QueuedFollowUpSchema) }),
	StrictObject({ type: Type.Literal("turn.queue.changed"), sessionId: Id }),
	StrictObject({ type: Type.Literal("session.renamed"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("session.archived"), snapshot: SessionSnapshotSchema }),
	StrictObject({
		type: Type.Literal("session.run.list"),
		sessionId: Id,
		runs: Type.Array(RunSummarySchema),
	}),
	StrictObject({
		type: Type.Literal("session.run.trajectory"),
		sessionId: Id,
		runId: Id,
		report: TrajectoryReportSchema,
	}),
	StrictObject({
		type: Type.Literal("session.memory.list"),
		sessionId: Id,
		memories: Type.Array(MemoryRecordSchema, { maxItems: 20 }),
	}),
	StrictObject({
		type: Type.Literal("session.memory.search"),
		sessionId: Id,
		query: Type.String({ minLength: 1, maxLength: 500 }),
		matches: Type.Array(MemorySearchMatchSchema, { maxItems: 10 }),
	}),
	StrictObject({
		type: Type.Literal("session.memory.managed"),
		sessionId: Id,
		memoryId: Id,
		action: MemoryActionSchema,
		status: MemoryStatusSchema,
		retention: MemoryRetentionSchema,
	}),
	StrictObject({
		type: Type.Literal("session.memory.written"),
		sessionId: Id,
		memory: MemoryRecordSchema,
	}),
	StrictObject({
		type: Type.Literal("evaluation.dataset.list"),
		workspaceId: Id,
		datasets: Type.Array(EvaluationDatasetSchema, { maxItems: 100 }),
	}),
	StrictObject({
		type: Type.Literal("evaluation.dataset.created"),
		dataset: EvaluationDatasetSchema,
	}),
	StrictObject({
		type: Type.Literal("evaluation.dataset.deleted"),
		workspaceId: Id,
		datasetId: Id,
	}),
	StrictObject({ type: Type.Literal("session.run.evaluated"), evaluation: RunEvaluationSchema }),
	StrictObject({
		type: Type.Literal("session.run.evaluation.list"),
		sessionId: Id,
		runId: Id,
		evaluations: Type.Array(RunEvaluationSchema, { maxItems: 20 }),
	}),
	StrictObject({
		type: Type.Literal("session.run.attested"),
		attestation: EvaluationAttestationSchema,
	}),
	StrictObject({ type: Type.Literal("subagent.created"), subagent: SubagentSummarySchema }),
	StrictObject({
		type: Type.Literal("subagent.list"),
		sessionId: Id,
		depth: Type.Integer({ minimum: 0, maximum: 3 }),
		canCreate: Type.Boolean(),
		subagents: Type.Array(SubagentSummarySchema),
	}),
	StrictObject({
		type: Type.Literal("subagent.cancel_requested"),
		subagent: SubagentSummarySchema,
	}),
	StrictObject({ type: Type.Literal("goal.created"), goal: GoalSummarySchema }),
	StrictObject({
		type: Type.Literal("goal.list"),
		sessionId: Id,
		goals: Type.Array(GoalSummarySchema),
	}),
	StrictObject({ type: Type.Literal("goal.started"), goal: GoalSummarySchema }),
	StrictObject({ type: Type.Literal("goal.paused"), goal: GoalSummarySchema }),
	StrictObject({ type: Type.Literal("goal.resumed"), goal: GoalSummarySchema }),
	StrictObject({ type: Type.Literal("goal.deleted"), goalId: Id }),
	StrictObject({ type: Type.Literal("goal.cancel_requested"), goal: GoalSummarySchema }),
	StrictObject({
		type: Type.Literal("automation.created"),
		automation: GoalAutomationSummarySchema,
	}),
	StrictObject({
		type: Type.Literal("automation.list"),
		sessionId: Id,
		automations: Type.Array(GoalAutomationSummarySchema, { maxItems: 100 }),
	}),
	StrictObject({
		type: Type.Literal("automation.configured"),
		automation: GoalAutomationSummarySchema,
	}),
	StrictObject({ type: Type.Literal("automation.deleted"), automationId: Id }),
	StrictObject({ type: Type.Literal("automation.triggered"), run: AutomationRunSummarySchema }),
	StrictObject({
		type: Type.Literal("scheduled.list"),
		tasks: Type.Array(GoalAutomationSummarySchema, { maxItems: 100 }),
		total: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("automation.run.list"),
		sessionId: Id,
		automationId: Id,
		runs: Type.Array(AutomationRunSummarySchema, { maxItems: 50 }),
	}),
	StrictObject({ type: Type.Literal("session.forked"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("session.compacted"), snapshot: SessionSnapshotSchema }),
	StrictObject({ type: Type.Literal("session.configured"), snapshot: SessionSnapshotSchema }),
	StrictObject({
		type: Type.Literal("turn.accepted"),
		sessionId: Id,
		revision: Revision,
		queue: Type.Union([Type.Literal("active"), Type.Literal("steer"), Type.Literal("follow_up")]),
	}),
	StrictObject({ type: Type.Literal("turn.abort_requested"), sessionId: Id, revision: Revision }),
	StrictObject({ type: Type.Literal("approval.accepted"), approval: ApprovalRequestSchema }),
]);
export type CommandResult = Static<typeof CommandResultSchema>;

export const TerminalClientMessageSchema = Type.Union([
	StrictObject({ type: Type.Literal("terminal.shells"), requestId: Id }),
	StrictObject({
		type: Type.Literal("terminal.create"),
		requestId: Id,
		terminalId: Id,
		workspaceId: Id,
		shellId: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
		cols: Type.Integer({ minimum: 20, maximum: 400 }),
		rows: Type.Integer({ minimum: 5, maximum: 200 }),
	}),
	StrictObject({
		type: Type.Literal("terminal.attach"),
		requestId: Id,
		terminalId: Id,
		sinceSeq: Type.Integer({ minimum: 0 }),
		cols: Type.Integer({ minimum: 20, maximum: 400 }),
		rows: Type.Integer({ minimum: 5, maximum: 200 }),
	}),
	StrictObject({
		type: Type.Literal("terminal.input"),
		terminalId: Id,
		data: Type.String({ maxLength: 65536 }),
	}),
	StrictObject({
		type: Type.Literal("terminal.resize"),
		terminalId: Id,
		cols: Type.Integer({ minimum: 20, maximum: 400 }),
		rows: Type.Integer({ minimum: 5, maximum: 200 }),
	}),
	StrictObject({ type: Type.Literal("terminal.close"), requestId: Id, terminalId: Id }),
]);
export type TerminalClientMessage = Static<typeof TerminalClientMessageSchema>;

export const TerminalServerMessageSchema = Type.Union([
	StrictObject({
		type: Type.Literal("terminal.shells"),
		requestId: Id,
		shells: Type.Array(StrictObject({ id: Id, label: Type.String({ minLength: 1, maxLength: 100 }) })),
		defaultShellId: Id,
	}),
	StrictObject({
		type: Type.Literal("terminal.ready"),
		requestId: Id,
		terminalId: Id,
		shell: Type.String({ minLength: 1, maxLength: 1000 }),
		shellId: Type.Optional(Id),
		cwd: Type.Optional(Type.String({ maxLength: 4000 })),
		seq: Type.Integer({ minimum: 0 }),
	}),
	StrictObject({
		type: Type.Literal("terminal.output"),
		terminalId: Id,
		seq: Type.Integer({ minimum: 1 }),
		data: Type.String(),
	}),
	StrictObject({
		type: Type.Literal("terminal.reset"),
		terminalId: Id,
		seq: Type.Integer({ minimum: 0 }),
		data: Type.String(),
	}),
	StrictObject({
		type: Type.Literal("terminal.exit"),
		terminalId: Id,
		exitCode: Type.Optional(Type.Integer()),
		signal: Type.Optional(Type.Integer()),
	}),
	StrictObject({ type: Type.Literal("terminal.closed"), requestId: Id, terminalId: Id }),
	StrictObject({
		type: Type.Literal("terminal.error"),
		requestId: Type.Optional(Id),
		terminalId: Type.Optional(Id),
		code: Type.String({ minLength: 1, maxLength: 100 }),
		message: Type.String({ minLength: 1, maxLength: 4000 }),
	}),
]);
export type TerminalServerMessage = Static<typeof TerminalServerMessageSchema>;

export const ExecutionEnvironmentSchema = StrictObject({
	placement: Type.Union([Type.Literal("local_device"), Type.Literal("server")]),
	processMode: Type.Union([Type.Literal("local"), Type.Literal("docker"), Type.Literal("disabled")]),
	terminalMode: Type.Union([Type.Literal("host"), Type.Literal("docker"), Type.Literal("disabled")]),
	previewEnabled: Type.Boolean(),
	platform: Type.String({ minLength: 1, maxLength: 100 }),
	shell: Type.String({ minLength: 1, maxLength: 1000 }),
});
export type ExecutionEnvironment = Static<typeof ExecutionEnvironmentSchema>;

export const ClientHelloSchema = StrictObject({
	type: Type.Literal("hello"),
	protocolVersion: Type.Integer({ minimum: 1 }),
	clientId: Id,
	capabilities: Type.Array(CapabilitySchema, { uniqueItems: true }),
	resumeCursor: Type.Optional(Id),
});
export const RequestEnvelopeSchema = StrictObject({
	type: Type.Literal("request"),
	requestId: Id,
	idempotencyKey: Id,
	command: CommandSchema,
});
export const ClientMessageSchema = Type.Union([ClientHelloSchema, RequestEnvelopeSchema, TerminalClientMessageSchema]);
export type ClientHello = Static<typeof ClientHelloSchema>;
export type RequestEnvelope = Static<typeof RequestEnvelopeSchema>;
export type ClientMessage = Static<typeof ClientMessageSchema>;

export const DurableEventSchema = Type.Union([
	StrictObject({
		type: Type.Literal("session.request.usage.updated"),
		sessionId: Id,
		revision: Revision,
		request: UsageRequestSummarySchema,
	}),
	StrictObject({
		type: Type.Literal("session.context.updated"),
		sessionId: Id,
		revision: Revision,
		contextUsage: ContextUsageStateSchema,
	}),
	StrictObject({ type: Type.Literal("session.snapshot"), snapshot: SessionSnapshotSchema }),
	StrictObject({
		type: Type.Literal("session.item.upserted"),
		sessionId: Id,
		revision: Revision,
		item: TranscriptItemSchema,
	}),
	StrictObject({
		type: Type.Literal("session.phase.changed"),
		sessionId: Id,
		revision: Revision,
		phase: SessionPhaseSchema,
	}),
	StrictObject({
		type: Type.Literal("approval.requested"),
		sessionId: Id,
		revision: Revision,
		approval: ApprovalRequestSchema,
	}),
	StrictObject({
		type: Type.Literal("approval.settled"),
		sessionId: Id,
		revision: Revision,
		approval: ApprovalRequestSchema,
	}),
	StrictObject({ type: Type.Literal("session.removed"), sessionId: Id, revision: Revision }),
	StrictObject({ type: Type.Literal("resync_required"), reason: Type.String() }),
]);
export const ProgressEventSchema = Type.Union([
	StrictObject({
		type: Type.Literal("background.tasks"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		tasks: Type.Array(BackgroundTaskSchema),
	}),
	StrictObject({
		type: Type.Literal("context.compaction"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		status: Type.Union([
			Type.Literal("running"),
			Type.Literal("complete"),
			Type.Literal("failed"),
			Type.Literal("cancelled"),
		]),
	}),
	StrictObject({
		type: Type.Literal("run.retrying"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		operationId: Id,
		attempt: Type.Integer({ minimum: 1 }),
		nextAttempt: Type.Integer({ minimum: 2 }),
		maxAttempts: Type.Integer({ minimum: 2 }),
		delayMs: Type.Integer({ minimum: 0 }),
		failureKind: RunFailureKindSchema,
		error: Type.String({ maxLength: 4000 }),
	}),
	StrictObject({
		type: Type.Literal("assistant.delta"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		itemId: Id,
		streamSeq: Type.Integer({ minimum: 0 }),
		contentIndex: Type.Integer({ minimum: 0 }),
		kind: Type.Union([Type.Literal("text"), Type.Literal("thinking"), Type.Literal("tool_call")]),
		delta: Type.String(),
	}),
	StrictObject({
		type: Type.Literal("tool.started"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		toolCallId: Id,
		toolName: Id,
		input: JsonValueSchema,
	}),
	StrictObject({
		type: Type.Literal("tool.progress"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		toolCallId: Id,
		streamSeq: Type.Integer({ minimum: 0 }),
		preview: Type.String(),
		truncated: Type.Boolean(),
		artifact: Type.Optional(ArtifactRefSchema),
	}),
	StrictObject({
		type: Type.Literal("tool.finished"),
		sessionId: Id,
		goalId: Type.Optional(Id),
		runSessionId: Type.Optional(Id),
		toolCallId: Id,
		preview: Type.String(),
		truncated: Type.Boolean(),
		isError: Type.Boolean(),
		artifact: Type.Optional(ArtifactRefSchema),
		webEvidence: Type.Optional(WebEvidenceSchema),
	}),
]);
export type DurableEvent = Static<typeof DurableEventSchema>;
export type ProgressEvent = Static<typeof ProgressEventSchema>;

export const ServerMessageSchema = Type.Union([
	StrictObject({ type: Type.Literal("usage.invalidated"), workspaceId: Id }),
	StrictObject({
		type: Type.Literal("task.notification"),
		id: Id,
		sessionId: Id,
		workspaceId: Id,
		kind: Type.Union([Type.Literal("completed"), Type.Literal("failed"), Type.Literal("approval")]),
	}),
	StrictObject({
		type: Type.Literal("team.updated"),
		teamId: Id,
		workspaceId: Id,
		revision: Revision,
		memberStates: Type.Optional(
			Type.Array(
				StrictObject({
					memberId: Id,
					state: Type.Union([
						Type.Literal("idle"),
						Type.Literal("working"),
						Type.Literal("awaiting_approval"),
						Type.Literal("awaiting_model"),
						Type.Literal("stopped"),
					]),
				})
			)
		),
	}),
	StrictObject({
		type: Type.Literal("hello"),
		protocolVersion: Type.Literal(PROTOCOL_VERSION),
		connectionId: Id,
		capabilities: Type.Array(CapabilitySchema, { uniqueItems: true }),
		executionEnvironment: ExecutionEnvironmentSchema,
		serverTime: Timestamp,
	}),
	StrictObject({ type: Type.Literal("hello_error"), error: ProtocolErrorSchema }),
	StrictObject({
		type: Type.Literal("response"),
		requestId: Id,
		ok: Type.Literal(true),
		result: CommandResultSchema,
	}),
	StrictObject({
		type: Type.Literal("response"),
		requestId: Id,
		ok: Type.Literal(false),
		error: ProtocolErrorSchema,
	}),
	StrictObject({ type: Type.Literal("event"), cursor: Id, event: DurableEventSchema }),
	StrictObject({ type: Type.Literal("progress"), event: ProgressEventSchema }),
	TerminalServerMessageSchema,
]);
export type ServerMessage = Static<typeof ServerMessageSchema>;

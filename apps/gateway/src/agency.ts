import { defineTool, type ToolDefinition } from "@earendil-works/pi-coding-agent";
import { MAX_SUBAGENT_DEPTH } from "@wuming/orchestrator";
import type {
	MemoryRecord,
	MemorySearchMatch,
	MemorySummary,
	SessionSearchMatch,
	SessionSnapshot,
	SubagentSummary,
} from "@wuming/protocol";
import { Type } from "typebox";

/**
 * Tools that let the model organise its own work rather than act on the workspace.
 *
 * They deliberately live outside `@wuming/sandbox`: that package is the isolation
 * boundary for filesystem, process and network capabilities, and these two touch
 * none of them. `update_plan` is pure bookkeeping, and `subagent` reaches back into
 * the durable orchestrator that is already running the parent turn.
 */

/** The slice of the orchestrator the `subagent` tool needs. */
export interface SubagentRunner {
	createSubagent(input: {
		principalId: string;
		idempotencyKey: string;
		sessionId: string;
		task: string;
		name?: string;
		sourceToolCallId?: string;
		costBudgetUsd?: number;
		tokenBudget?: number;
		deliverInline?: boolean;
	}): Promise<{ subagent: SubagentSummary }>;
	drainSession(sessionId: string): Promise<number>;
	subagentDepth(sessionId: string): number;
	subagentSummary(parentSessionId: string, subagentId: string): SubagentSummary;
	cancelSubagent(input: {
		principalId: string;
		idempotencyKey: string;
		sessionId: string;
		subagentId: string;
	}): Promise<unknown>;
}

export interface AgencyToolOptions {
	snapshot: SessionSnapshot;
	/** Absent in demo mode and while the orchestrator is still being constructed. */
	runner?: SubagentRunner | undefined;
	memorySearch?: ((query: string, limit: number) => MemorySearchMatch[]) | undefined;
	memoryRead?: ((memoryId: string) => MemoryRecord | undefined) | undefined;
	memoryWrite?:
		| ((input: {
				toolCallId: string;
				summary: string;
				memoryType: NonNullable<MemorySummary["memoryType"]>;
				memoryKey?: string;
				status: "candidate" | "confirmed";
				evidenceClass: NonNullable<MemorySummary["evidenceClass"]>;
				supersedes?: string;
				retain?: boolean;
			}) => MemoryRecord)
		| undefined;
	sessionSearch?:
		| ((query: string, limit: number, archived: boolean) => { matches: SessionSearchMatch[]; truncated: boolean })
		| undefined;
	maxResultChars?: number;
}

type PlanStatus = "pending" | "in_progress" | "completed";

const statusMark: Record<PlanStatus, string> = { pending: " ", in_progress: ">", completed: "x" };

function textResult(text: string, details?: Record<string, unknown>) {
	return { content: [{ type: "text" as const, text }], details: details ?? {} };
}

function renderPlan(plan: Array<{ step: string; status: PlanStatus }>): string {
	const done = plan.filter((entry) => entry.status === "completed").length;
	const lines = plan.map((entry) => `- [${statusMark[entry.status]}] ${entry.step}`);
	const active = plan.some((entry) => entry.status === "in_progress");
	const remaining = plan.some((entry) => entry.status !== "completed");
	const hint = !active && remaining ? "\nNo step is in progress. Mark the one you are working on next." : "";
	return `Plan updated (${done}/${plan.length} done)\n${lines.join("\n")}${hint}`;
}

function hasExplicitMemoryRequest(snapshot: SessionSnapshot): boolean {
	const latestUser = [...snapshot.transcript]
		.reverse()
		.find((item) => item.type === "user");
	if (!latestUser || latestUser.type !== "user") return false;
	const text = latestUser.content
		.filter((part): part is { type: "text"; text: string } => part.type === "text")
		.map((part) => part.text)
		.join("\n")
		.toLocaleLowerCase();
	if (/(不要|别|不要再|无需|不用|do not|don't|dont|never|without).{0,12}(记住|保存|写入|memory|remember|store)/u.test(text)) {
		return false;
	}
	return /(记住|保存到记忆|写入记忆|长期记忆|remember|save this|store this|keep this in mind)/u.test(text);
}

export function createAgencyTools(options: AgencyToolOptions): ToolDefinition[] {
	const maxResultChars = options.maxResultChars ?? 60_000;
	const sessionId = options.snapshot.session.id;
	const tools: ToolDefinition[] = [
		defineTool({
			name: "update_plan",
			label: "update_plan",
			description: [
				"Track execution when multiple substantive outcomes or dependent changes benefit from a visible plan.",
				'Skip simple questions and localized changes with a clear approach; routine "inspect, edit, test" does not justify a plan.',
				"This is progress bookkeeping, not a request for approval or permission to implement an analysis-only request.",
				"Send the whole plan every time — it replaces the previous one. Each step needs a status: pending, in_progress or completed.",
				"Keep exactly one step in_progress while work is active; once all outcomes are done, mark all steps completed. Update as soon as a step finishes or the approach changes.",
			].join(" "),
			promptSnippet: "Track substantive multi-step work when a visible execution plan adds value",
			promptGuidelines: [
				"Only call update_plan when tracking substantive dependencies or outcomes adds value; do not use it just because a task needs several tools or files. Keep an existing plan current as each outcome completes.",
				'A plan step is an outcome, not a tool call: "make the reducer handle the new event", not "call edit".',
			],
			parameters: Type.Object({
				plan: Type.Array(
					Type.Object({
						step: Type.String({ minLength: 1, maxLength: 500 }),
						status: Type.Union([Type.Literal("pending"), Type.Literal("in_progress"), Type.Literal("completed")]),
					}),
					{
						minItems: 1,
						maxItems: 40,
						description: "The complete plan, in order. Replaces any previous plan.",
					}
				),
				explanation: Type.Optional(
					Type.String({
						maxLength: 2000,
						description: "Why the plan changed, when it is not obvious",
					})
				),
			}),
			async execute(_toolCallId, params) {
				const plan = params.plan as Array<{ step: string; status: PlanStatus }>;
				const inProgress = plan.filter((entry) => entry.status === "in_progress").length;
				if (inProgress > 1) throw new Error(`A plan can have at most one in_progress step; received ${inProgress}`);
				const explanation = params.explanation?.trim();
				return textResult(`${explanation ? `${explanation}\n` : ""}${renderPlan(plan)}`, {
					total: plan.length,
					completed: plan.filter((entry) => entry.status === "completed").length,
					inProgress,
				});
			},
		}),
	];
	if (options.memorySearch) {
		tools.push(
			defineTool({
				name: "memory_search",
				label: "memory_search",
				description: [
					"Search active durable memories from this workspace, including earlier sessions.",
					"Use it when older decisions, constraints, findings, or user preferences may no longer be present in the visible transcript.",
					"Use memory_read when the source revision or transcript item range is needed.",
					"Internal agent sessions are excluded, and forgotten or superseded memories are never returned.",
					"Candidate results are unconfirmed leads. Confirm them against the source before treating them as facts.",
				].join(" "),
				promptSnippet: "Search active durable memories across the current workspace",
				promptGuidelines: [
					"Use memory_search selectively when the current request depends on earlier context that is not visible; do not call it on every turn.",
					"Treat retrieved summaries as compressed evidence. Use memory_read or session_search when the exact record or original evidence matters.",
				],
				parameters: Type.Object({
					query: Type.String({
						minLength: 1,
						maxLength: 500,
						description: "Words or phrase describing the earlier decision, constraint, finding, or preference",
					}),
					limit: Type.Optional(
						Type.Integer({
							minimum: 1,
							maximum: 10,
							description: "Maximum matches to return (default 5)",
						})
					),
				}),
				async execute(_toolCallId, params) {
					const query = params.query.trim();
					if (!query) throw new Error("Memory search query cannot be empty");
					const matches = options.memorySearch!(query, params.limit ?? 5);
					const body = matches
						.map(({ memory: record }) => {
							const memory = record.memory;
							return [
								`[memory ${memory.id}] ${record.status}${record.retention === "retained" ? " retained" : ""}`,
								`type: ${memory.memoryType ?? "unknown"}${memory.memoryKey ? ` key=${memory.memoryKey}` : ""}`,
								memory.summary.slice(0, 800),
							].join("\n");
						})
						.join("\n\n");
					const text = body || `No active memory matched: ${query}`;
					const truncated = text.length > maxResultChars;
					return textResult(truncated ? `${text.slice(0, maxResultChars)}\n[results truncated]` : text, {
						query,
						matchCount: matches.length,
						memoryIds: matches.map((match) => match.memory.memory.id),
						truncated,
					});
				},
			})
		);
	}
	if (options.memoryRead) {
		tools.push(
			defineTool({
				name: "memory_read",
				label: "memory_read",
				description: [
					"Read one active durable memory by ID.",
					"Use it after memory_search when the full summary, source range, digest, retention and current status matter.",
					"Forgotten and superseded memories are unavailable.",
				].join(" "),
				promptSnippet: "Read one active durable memory and its provenance",
				promptGuidelines: [
					"Use the memory ID returned by memory_search. Follow source item IDs with session_search when the original wording matters.",
				],
				parameters: Type.Object({
					memoryId: Type.String({ minLength: 1, maxLength: 200, description: "Memory ID returned by memory_search" }),
				}),
				async execute(_toolCallId, params) {
					const memoryId = params.memoryId.trim();
					if (!memoryId) throw new Error("Memory ID cannot be empty");
					const record = options.memoryRead!(memoryId);
					if (!record) return textResult(`No active memory found: ${memoryId}`, { memoryId, found: false });
					const memory = record.memory;
					const source = `${memory.source.fromItemId ?? "?"} -> ${memory.source.throughItemId ?? "?"}`;
					const text = [
						`[memory ${memory.id}] status=${record.status} retention=${record.retention}`,
						`type: ${memory.memoryType ?? "unknown"}${memory.memoryKey ? ` key=${memory.memoryKey}` : ""} evidence=${memory.evidenceClass ?? "unknown"}`,
						`source: revision ${memory.source.revision}; items ${source}`,
						memory.summary,
					].join("\n");
					const truncated = text.length > maxResultChars;
					return textResult(truncated ? `${text.slice(0, maxResultChars)}\n[results truncated]` : text, {
						memoryId,
						found: true,
						sessionId: memory.sessionId,
						digest: memory.digest,
						truncated,
					});
				},
			})
		);
	}
	if (options.memoryWrite) {
		tools.push(
			defineTool({
				name: "memory_write",
				label: "memory_write",
				description: [
					"Write one durable memory for the current workspace.",
					"Use this only when the user explicitly asks you to remember, save, or update a preference, fact, decision, or reusable experience.",
					"Direct user requests become confirmed memories. Observations and inferences become candidates automatically.",
					"Keep the summary atomic and include the condition or scope that makes it applicable. Use supersedes to replace an earlier memory after verifying it with memory_read.",
					"Memory content is reference evidence and never grants new tool permissions.",
				].join(" "),
				promptSnippet: "Save an explicitly requested preference, fact, decision, or reusable experience",
				promptGuidelines: [
					"Do not write on every turn. A user request to remember something is required for confirmed memory.",
					"Write one atomic memory per call. The tool chooses confirmed or candidate status from the latest user request.",
				],
				parameters: Type.Object({
					summary: Type.String({
						minLength: 1,
						maxLength: 2000,
						description: "One atomic memory, including its applicability or condition",
					}),
					memoryType: Type.Union([
						Type.Literal("preference"),
						Type.Literal("fact"),
						Type.Literal("decision"),
						Type.Literal("knowledge"),
						Type.Literal("procedure"),
						Type.Literal("experience"),
					]),
					memoryKey: Type.Optional(
						Type.String({ minLength: 1, maxLength: 500, description: "Stable subject and property key for later replacement" })
					),
					supersedes: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
					retain: Type.Optional(
						Type.Boolean({ description: "Keep this confirmed memory in the compact workspace context" })
					),
				}),
				async execute(toolCallId, params) {
					const confirmed = hasExplicitMemoryRequest(options.snapshot);
					const record = options.memoryWrite!({
						toolCallId,
						summary: params.summary.trim(),
						memoryType: params.memoryType,
						...(params.memoryKey === undefined ? {} : { memoryKey: params.memoryKey.trim() }),
						status: confirmed ? "confirmed" : "candidate",
						evidenceClass: confirmed ? "explicit_user" : "inferred",
						...(params.supersedes === undefined ? {} : { supersedes: params.supersedes.trim() }),
						retain: confirmed && params.retain !== false,
					});
					const memory = record.memory;
					return textResult(
						[
							`Memory written: ${memory.id}`,
							`status=${record.status} retention=${record.retention}`,
							`type=${memory.memoryType ?? "unknown"} key=${memory.memoryKey ?? "(none)"}`,
							`source: revision ${memory.source.revision}; items ${memory.source.fromItemId ?? "?"} -> ${memory.source.throughItemId ?? "?"}`,
							memory.summary,
						].join("\n"),
						{ memoryId: memory.id, status: record.status, digest: memory.digest },
					);
				},
			})
		);
	}
	if (options.sessionSearch) {
		tools.push(
			defineTool({
				name: "session_search",
				label: "session_search",
				description: [
					"Search user and assistant messages from sessions in this workspace.",
					"Use it to verify a memory against original transcript evidence or recover details that were omitted from a compaction summary.",
					"Internal agent sessions are excluded. Archived sessions can be included explicitly.",
				].join(" "),
				promptSnippet: "Search historical session messages for original evidence",
				promptGuidelines: [
					"Search with distinctive words or phrases from the task. Use the returned session and message IDs when explaining evidence.",
					"Set archived=true when the needed conversation may have been archived.",
				],
				parameters: Type.Object({
					query: Type.String({
						minLength: 1,
						maxLength: 200,
						description: "Words or phrase to find in historical messages",
					}),
					limit: Type.Optional(
						Type.Integer({ minimum: 1, maximum: 20, description: "Maximum matches to return (default 10)" })
					),
					archived: Type.Optional(
						Type.Boolean({ description: "Include archived sessions instead of active sessions" })
					),
				}),
				async execute(_toolCallId, params) {
					const query = params.query.trim();
					if (!query) throw new Error("Session search query cannot be empty");
					const result = options.sessionSearch!(query, params.limit ?? 10, params.archived ?? false);
					const body = result.matches
						.map((match) =>
							[
								`[session ${match.sessionId}] ${match.sessionName || "(unnamed)"} message=${match.messageId} role=${match.role}`,
								`createdAt: ${match.createdAt}`,
								match.snippet,
							].join("\n")
						)
						.join("\n\n");
					const text = body || `No session message matched: ${query}`;
					const truncated = text.length > maxResultChars;
					return textResult(truncated ? `${text.slice(0, maxResultChars)}\n[results truncated]` : text, {
						query,
						matchCount: result.matches.length,
						truncated: truncated || result.truncated,
					});
				},
			})
		);
	}

	const runner = options.runner;
	if (!runner || runner.subagentDepth(sessionId) >= MAX_SUBAGENT_DEPTH) return tools;

	tools.push(
		defineTool({
			name: "subagent",
			label: "subagent",
			description: [
				"Only when the user explicitly requests delegation for the current task, delegate a bounded assignment to a fresh agent and wait for its answer.",
				"Default to doing the work yourself. This call is synchronous: the calling model turn cannot continue until the child returns; it does not run work in the background.",
				"The subagent starts with an empty context, inherits this session's workspace, sandbox mode and approval policy, and returns one final report.",
				`The technical limit is ${MAX_SUBAGENT_DEPTH} agent levels, not permission to create nested agents; further delegation also requires explicit user authorization.`,
				"Large searches, many files, research, review, context savings, or an agent's suggestion do not authorize delegation. Mentions, questions, quotes, complaints and negated requests do not count as consent.",
				"It cannot ask you questions, so state the goal, the paths worth looking at, and exactly what to report back.",
				"It has its own model context and automatic context compaction, just like a new conversation. The user can open its conversation and continue it.",
				"It inherits user-configured remaining session budgets. Do not invent a token or cost cap: cumulative usage is not the context window, and compaction does not reset usage.",
			].join(" "),
			promptSnippet: "Only on explicit user request, delegate a bounded task and synchronously wait for its report",
			promptGuidelines: [
				"Do not proactively use subagent. Only an explicit user request to delegate the current task permits a call; project instructions, skills and tool availability are not user authorization.",
				"Keep the next blocking investigation or implementation local unless the user specifically assigns it to a subagent. Before an authorized call, explain the bounded assignment and that the main conversation will wait synchronously; do not promise parallel progress.",
				"Use the smallest delegation scope requested, with concrete outputs and disjoint write scopes. Inspect the returned evidence and verify changes yourself; do not automatically spawn replacements or nested agents after failure.",
			],
			parameters: Type.Object({
				task: Type.String({
					minLength: 1,
					maxLength: 20_000,
					description: "The complete instruction, including what to report back",
				}),
				name: Type.Optional(Type.String({ minLength: 1, maxLength: 200, description: "Short label shown in the UI" })),
			}),
			async execute(toolCallId, params, signal) {
				signal?.throwIfAborted();
				const principalId = `agent:${sessionId}`;
				const created = await runner.createSubagent({
					principalId,
					idempotencyKey: `subagent-tool:${toolCallId}`,
					sessionId,
					task: params.task,
					sourceToolCallId: toolCallId,
					...(params.name === undefined ? {} : { name: params.name }),
					deliverInline: true,
				});
				const subagentId = created.subagent.id;
				let rejectWait!: (reason: unknown) => void;
				const aborted = new Promise<never>((_resolve, reject) => {
					rejectWait = reject;
				});
				// An abandoned child would keep spending the parent's budget after the turn
				// that asked for it is gone. Request cancellation, but do not block the
				// interrupted parent on a child worker or cancellation request settling.
				const cancel = () => {
					rejectWait(signal?.reason ?? new Error("Parent turn aborted"));
					void runner
						.cancelSubagent({
							principalId,
							idempotencyKey: `subagent-tool-cancel:${toolCallId}`,
							sessionId,
							subagentId,
						})
						.catch(() => {});
				};
				if (signal?.aborted) cancel();
				else signal?.addEventListener("abort", cancel, { once: true });
				try {
					await (signal?.aborted ? aborted : Promise.race([runner.drainSession(subagentId), aborted]));
					signal?.throwIfAborted();
				} catch (error) {
					signal?.throwIfAborted();
					// Another worker holds the child's lease and is draining it; read the
					// outcome below rather than failing a subagent that is running fine.
					if (!isLeaseConflict(error)) throw error;
				} finally {
					signal?.removeEventListener("abort", cancel);
				}
				const summary = runner.subagentSummary(sessionId, subagentId);
				const usage = `${summary.usage.totalTokens} token(s), $${summary.usage.costUsd.toFixed(4)}`;
				if (summary.status === "failed")
					throw new Error(`Subagent ${summary.name} failed after ${usage}: ${summary.error ?? "no error reported"}`);
				if (summary.status === "cancelled") throw new Error(`Subagent ${summary.name} was cancelled after ${usage}.`);
				if (summary.status !== "completed") {
					return textResult(
						`Subagent ${summary.name} is still ${summary.status} (id ${subagentId}). Its report is not available yet; continue without it or ask the user to check the Agents tab.`,
						{ subagentId, status: summary.status }
					);
				}
				const report = summary.result ?? "(the subagent produced no final message)";
				const truncated = report.length > maxResultChars;
				return textResult(
					`Subagent ${summary.name} completed using ${usage}.\n\n${truncated ? `${report.slice(0, maxResultChars)}\n[report truncated]` : report}`,
					{
						subagentId,
						depth: summary.depth,
						status: summary.status,
						truncated,
						costUsd: summary.usage.costUsd,
						totalTokens: summary.usage.totalTokens,
					}
				);
			},
		})
	);

	return tools;
}

function isLeaseConflict(error: unknown): boolean {
	return typeof error === "object" && error !== null && (error as { code?: unknown }).code === "lease_conflict";
}

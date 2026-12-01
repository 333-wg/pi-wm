import { describe, expect, it } from "vitest";
import { createDurableMemory, SessionOrchestrator, SqliteOrchestratorStore } from "../src/index.js";

async function session(store: SqliteOrchestratorStore, workspaceId: string) {
	const orchestrator = new SessionOrchestrator(store, { async executeTurn() { return { items: [] }; } });
	const result = await orchestrator.createSession({
		principalId: "test",
		idempotencyKey: crypto.randomUUID(),
		workspaceId,
		model: { provider: "test", id: "model" },
		thinkingLevel: "off",
		sandboxMode: "read_only",
		approvalPolicy: "never",
	});
	return result.snapshot;
}

function memory(sessionId: string, id: string, summary: string, now: number) {
	return createDurableMemory({
		id,
		sessionId,
		kind: "explicit",
		reason: "explicit",
		memoryType: "preference",
		memoryKey: "editor",
		scope: { kind: "workspace", id: "workspace" },
		confidence: 1,
		evidenceClass: "explicit_user",
		summary,
		source: { revision: 0 },
		createdAt: now,
	});
}

describe("controlled memory writes", () => {
	it("is idempotent and supersedes the prior fact", async () => {
		using store = new SqliteOrchestratorStore(":memory:");
		const snapshot = await session(store, "workspace");
		const now = 100;
		const first = memory(snapshot.session.id, "memory-first", "Use Vim.", now);
		const initial = store.writeMemory({
			principalId: "test",
			idempotencyKey: "write-first",
			sessionId: snapshot.session.id,
			workspaceId: "workspace",
			memory: first,
			status: "confirmed",
			retained: true,
			now,
			expiresAt: now + 1000,
		});
		const replay = store.writeMemory({
			principalId: "test",
			idempotencyKey: "write-first",
			sessionId: snapshot.session.id,
			workspaceId: "workspace",
			memory: first,
			status: "confirmed",
			retained: true,
			now,
			expiresAt: now + 1000,
		});
		expect(replay).toEqual(initial);

		const replacement = memory(snapshot.session.id, "memory-second", "Use Emacs.", now + 1);
		store.writeMemory({
			principalId: "test",
			idempotencyKey: "write-second",
			sessionId: snapshot.session.id,
			workspaceId: "workspace",
			memory: replacement,
			status: "confirmed",
			retained: true,
			supersedes: first.id,
			now: now + 1,
			expiresAt: now + 1000,
		});
		expect(store.readWorkspaceMemory("workspace", first.id)).toBeUndefined();
		expect(store.readWorkspaceMemory("workspace", replacement.id)?.memory.summary).toBe("Use Emacs.");
		expect(store.listMemoryRecords(snapshot.session.id, { includeInactive: true }).map((record) => record.status)).toEqual([
			"confirmed",
			"superseded",
		]);
	});

	it("rejects writes from another workspace and preserves candidates as unretained", async () => {
		using store = new SqliteOrchestratorStore(":memory:");
		const snapshot = await session(store, "workspace");
		const candidate = createDurableMemory({
			...memory(snapshot.session.id, "memory-candidate", "Likely preference.", 100),
			kind: "candidate",
			evidenceClass: "inferred",
		});
		expect(() =>
			store.writeMemory({
				principalId: "test",
				idempotencyKey: "candidate",
				sessionId: snapshot.session.id,
				workspaceId: "other-workspace",
				memory: candidate,
				status: "candidate",
				now: 100,
				expiresAt: 1100,
			})
		).toThrow(/current workspace/);
		const written = store.writeMemory({
			principalId: "test",
			idempotencyKey: "candidate",
			sessionId: snapshot.session.id,
			workspaceId: "workspace",
			memory: candidate,
			status: "candidate",
			now: 100,
			expiresAt: 1100,
		});
		expect(written.memory.status).toBe("candidate");
		expect(store.listWorkspaceMemoryRecords("workspace")).toEqual([]);
	});
});

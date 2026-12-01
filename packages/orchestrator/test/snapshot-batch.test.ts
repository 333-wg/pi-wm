import { mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { DatabaseSync } from "node:sqlite";
import { expect, it, vi } from "vitest";
import { SqliteOrchestratorStore } from "../src/store.js";
import { SessionOrchestrator } from "../src/orchestrator.js";

it("migrates the original snapshot schema before creating indexes", () => {
	const root = mkdtempSync(join(tmpdir(), "snapshot-migration-"));
	const path = join(root, "sessions.db");
	const legacy = new DatabaseSync(path);
	legacy.exec(`CREATE TABLE session_snapshots (
		session_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL,
		revision INTEGER NOT NULL, snapshot_json TEXT NOT NULL, updated_at INTEGER NOT NULL)`);
	legacy.close();
	try {
		using store = new SqliteOrchestratorStore(path);
		expect(store.loadSnapshotsBatch([]).size).toBe(0);
		const db = new DatabaseSync(path);
		try {
			const columns = db
				.prepare("PRAGMA table_info(session_snapshots)")
				.all()
				.map((row) => row.name);
			expect(columns).toEqual(expect.arrayContaining(["archived_at", "parent_session_id", "name"]));
			const parent = db.prepare("SELECT sql FROM sqlite_master WHERE name='session_snapshots_parent'").get();
			expect(parent?.sql).toContain("updated_at DESC");
		} finally {
			db.close();
		}
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

it("matches single reads, deduplicates ids, chunks large batches and rejects corrupt snapshots", async () => {
	const root = mkdtempSync(join(tmpdir(), "snapshot-batch-"));
	const path = join(root, "sessions.db");
	const store = new SqliteOrchestratorStore(path);
	try {
		const runner = new SessionOrchestrator(store, {
			async executeTurn() {
				throw new Error("No model calls");
			},
		});
		const created = await runner.createSession({
			principalId: "test",
			idempotencyKey: "create",
			workspaceId: "workspace",
			model: { provider: "demo", id: "demo" },
			thinkingLevel: "off",
			sandboxMode: "read_only",
			approvalPolicy: "on_risk",
		});
		const id = created.snapshot.session.id;
		const prepare = vi.spyOn(DatabaseSync.prototype, "prepare");
		try {
			expect(store.loadSnapshotsBatch([id, id, "missing"]).get(id)).toEqual(created.snapshot);
			expect(prepare).toHaveBeenCalledTimes(1);
			prepare.mockClear();
			const ids = Array.from({ length: 1001 }, (_, index) => `missing-${index}`);
			expect(store.loadSnapshotsBatch([id, ...ids]).size).toBe(1);
			expect(prepare).toHaveBeenCalledTimes(3);
			prepare.mockClear();
			store.loadSnapshotsBatch([]);
			expect(prepare).not.toHaveBeenCalled();
		} finally {
			prepare.mockRestore();
		}
		const writer = new DatabaseSync(path);
		try {
			writer.prepare("UPDATE session_snapshots SET snapshot_json = '{}' WHERE session_id = ?").run(id);
		} finally {
			writer.close();
		}
		expect(() => store.loadSnapshot(id)).toThrow();
		expect(() => store.loadSnapshotsBatch([id])).toThrow();
	} finally {
		store.close();
		rmSync(root, { recursive: true, force: true });
	}
});

import { expect, it, vi } from "vitest";
import type { AgentTeam } from "@wuming/protocol";
import { AgentTeamStore } from "../src/agent-team-store.js";

it("only notifies committed changes and isolates notification failures from durable writes", () => {
	const store = new AgentTeamStore(":memory:");
	const team: AgentTeam = {
		id: "team",
		sessionId: "lead-session",
		workspaceId: "workspace",
		name: "Team",
		objective: "Verify notifications",
		status: "running",
		revision: 1,
		createdAt: 1,
		updatedAt: 1,
		members: [],
		tasks: [],
		messages: [],
	};
	const notice = vi.fn((value: AgentTeam) => {
		expect(store.get(value.id)?.revision).toBe(value.revision);
	});
	const log = vi.spyOn(console, "error").mockImplementation(() => {});
	try {
		store.setChangeListener(notice);
		store.create(team);
		expect(notice).toHaveBeenCalledOnce();
		expect(() =>
			store.change(team.id, () => {
				throw new Error("rollback");
			})
		).toThrow("rollback");
		expect(notice).toHaveBeenCalledOnce();
		store.setChangeListener(() => {
			throw new Error("socket failure");
		});
		expect(
			store.change(
				team.id,
				(value) => {
					value.name = "Saved";
					return true;
				},
				"change"
			)
		).toBe(true);
		expect(store.get(team.id)).toMatchObject({ name: "Saved", revision: 2 });
		expect(store.history(team.id, 2)?.name).toBe("Saved");
		store.setChangeListener(notice);
		store.change(
			team.id,
			() => {
				throw new Error("must not rerun an idempotent action");
			},
			"change"
		);
		expect(notice).toHaveBeenCalledOnce();
		store.setChangeListener(undefined);
		store.change(team.id, () => null);
		expect(notice).toHaveBeenCalledOnce();
	} finally {
		log.mockRestore();
		store.close();
	}
});

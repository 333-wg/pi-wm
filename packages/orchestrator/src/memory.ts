import type { MemoryRecord, MemorySearchMatch, MemorySummary } from "@wuming/protocol";
import { trajectoryDigest } from "@wuming/trajectory";

export type MemoryDraft = Omit<MemorySummary, "digest">;

export interface MemoryAdmission {
	summary: string;
	confidence: number;
}

export function isMemoryCurrent(memory: MemorySummary, now = Date.now()): boolean {
	if (memory.validFrom !== undefined && now < memory.validFrom) return false;
	if (memory.validTo !== undefined && now >= memory.validTo) return false;
	if (memory.transactionFrom !== undefined && now < memory.transactionFrom) return false;
	if (memory.transactionTo !== undefined && now >= memory.transactionTo) return false;
	return true;
}

const sensitiveMemoryPatterns = [
	/(?:api[_ -]?key|access[_ -]?token|secret|password|passwd|private[_ -]?key)\s*[:=]\s*\S+/iu,
	/\b(?:sk|rk|ghp|github_pat|xox[baprs]-)[a-z0-9_-]{12,}\b/iu,
	/-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----/u,
	/\bBearer\s+[A-Za-z0-9._~+/=-]{16,}\b/iu,
];

/**
 * Apply the cheap, synchronous admission checks that must happen before a
 * memory reaches durable storage. LLM extraction can propose a candidate, but
 * it cannot bypass these checks.
 */
export function admitMemory(input: {
	summary: string;
	status: "candidate" | "confirmed";
	evidenceClass: NonNullable<MemorySummary["evidenceClass"]>;
}): MemoryAdmission {
	const summary = input.summary.replace(/\s+/gu, " ").trim();
	if (!summary) throw new Error("Memory summary cannot be empty");
	if (summary.length > 2_000) throw new Error("Memory summary exceeds the admission limit of 2000 characters");
	if (sensitiveMemoryPatterns.some((pattern) => pattern.test(summary))) {
		throw new Error("Memory summary appears to contain a credential or private key");
	}
	const confidence =
		input.status === "confirmed" && input.evidenceClass === "explicit_user"
			? 1
			: input.evidenceClass === "observed"
				? 0.7
				: input.evidenceClass === "derived"
					? 0.6
					: 0.5;
	return { summary, confidence };
}

export function createDurableMemory(draft: MemoryDraft): MemorySummary {
	const summary = draft.summary.trim();
	if (!summary) throw new Error("Memory summary cannot be empty");
	if (summary.length > 20_000) throw new Error("Memory summary exceeds 20000 characters");
	const unsigned: MemoryDraft = { ...draft, summary };
	return Object.freeze({ ...unsigned, digest: trajectoryDigest(unsigned) });
}

export function verifyDurableMemory(memory: MemorySummary): boolean {
	try {
		const { digest, ...unsigned } = memory;
		return digest === trajectoryDigest(unsigned) && createDurableMemory(unsigned).digest === digest;
	} catch {
		return false;
	}
}

function queryTerms(query: string): string[] {
	const normalized = query.trim().toLocaleLowerCase();
	if (!normalized) return [];
	const split = normalized.match(/[\p{L}\p{N}_-]+/gu) ?? [];
	const cjkBigrams = split.flatMap((chunk) => {
		if (
			!/[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]/u.test(chunk) ||
			[...chunk].length < 2
		)
			return [];
		const characters = [...chunk];
		return characters.slice(0, -1).map((character, index) => `${character}${characters[index + 1]}`);
	});
	return [...new Set([normalized, ...split, ...cjkBigrams])].filter((term) => term.length > 0).slice(0, 20);
}

function occurrences(haystack: string, needle: string): number {
	let count = 0;
	let offset = 0;
	while (count < 20) {
		const index = haystack.indexOf(needle, offset);
		if (index < 0) break;
		count += 1;
		offset = index + Math.max(1, needle.length);
	}
	return count;
}

/** Deterministic lexical ranking for the bounded durable-memory corpus. */
export function searchMemoryRecords(records: readonly MemoryRecord[], query: string, limit = 5): MemorySearchMatch[] {
	const normalizedQuery = query.trim().toLocaleLowerCase();
	const terms = queryTerms(query);
	if (!normalizedQuery || terms.length === 0) return [];
	return records
		.filter(
			(record) =>
				(record.status === "active" || record.status === "candidate" || record.status === "confirmed") &&
				isMemoryCurrent(record.memory)
		)
		.map((record): MemorySearchMatch | undefined => {
			const text = [
				record.memory.summary,
				record.memory.memoryKey ?? "",
				record.memory.memoryType ?? "",
				record.memory.scope?.kind ?? "",
			]
				.join(" ")
				.toLocaleLowerCase();
			const matchedTerms = terms.filter((term) => text.includes(term));
			if (matchedTerms.length === 0) return undefined;
			const exact = text.includes(normalizedQuery) ? 100 : 0;
			const frequency = matchedTerms.reduce((total, term) => total + Math.min(5, occurrences(text, term)), 0);
			const coverage = matchedTerms.length / terms.length;
			const retained = record.retention === "retained" ? 10 : 0;
			const evidence = record.status === "confirmed" ? 6 : record.status === "candidate" ? -4 : 0;
			return { memory: record, score: exact + coverage * 50 + frequency + retained + evidence, matchedTerms };
		})
		.filter((match): match is MemorySearchMatch => match !== undefined)
		.sort(
			(left, right) =>
				right.score - left.score ||
				right.memory.memory.createdAt - left.memory.memory.createdAt ||
				left.memory.memory.id.localeCompare(right.memory.memory.id)
		)
		.slice(0, Math.max(1, Math.min(10, Math.trunc(limit))));
}

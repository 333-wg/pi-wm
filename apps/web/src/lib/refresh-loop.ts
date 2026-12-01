/** Visible-only fallback polling with coalesced push invalidations. */
export function startRefreshLoop(
	task: () => Promise<unknown>,
	intervalMs: number,
	visibility: Pick<Document, "hidden" | "addEventListener" | "removeEventListener"> = document
) {
	let stopped = false;
	let running = false;
	let dirty = false;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let scheduledPush = false;
	const schedule = (delay: number, push = false) => {
		clearTimeout(timer);
		scheduledPush = push;
		timer = setTimeout(() => void refresh(), delay);
	};
	const refresh = async () => {
		clearTimeout(timer);
		scheduledPush = false;
		if (stopped || visibility.hidden || running) return;
		running = true;
		dirty = false;
		try {
			await task();
		} catch {
			// Callers report failures; the fallback poll retries them.
		} finally {
			running = false;
			if (!stopped && !visibility.hidden) schedule(dirty ? 50 : intervalMs, dirty);
		}
	};
	const request = () => {
		if (stopped) return;
		dirty = true;
		// Do not debounce indefinitely when pushes arrive continuously.
		if (!running && !visibility.hidden && !scheduledPush) schedule(50, true);
	};
	const changed = () => {
		clearTimeout(timer);
		scheduledPush = false;
		if (!visibility.hidden) {
			if (running) dirty = true;
			else void refresh();
		}
	};
	visibility.addEventListener("visibilitychange", changed);
	void refresh();
	return {
		request,
		stop() {
			stopped = true;
			clearTimeout(timer);
			visibility.removeEventListener("visibilitychange", changed);
		},
	};
}

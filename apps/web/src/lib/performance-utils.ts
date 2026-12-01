import { useEffect, useMemo, useRef, useState } from "react";

type ScheduledCallback<Args extends unknown[]> = ((...args: Args) => void) & { cancel: () => void };

export function debounce<Args extends unknown[]>(
	func: (...args: Args) => unknown,
	wait: number
): ScheduledCallback<Args> {
	let timer: ReturnType<typeof setTimeout> | undefined;
	const cancel = () => {
		clearTimeout(timer);
		timer = undefined;
	};
	const call = (...args: Args) => {
		cancel();
		timer = setTimeout(() => {
			timer = undefined;
			func(...args);
		}, wait);
	};
	return Object.assign(call, { cancel });
}

/** Leading and trailing throttle, retaining only the latest pending arguments. */
export function throttle<Args extends unknown[]>(
	func: (...args: Args) => unknown,
	wait: number
): ScheduledCallback<Args> {
	let lastCall = -Infinity;
	let timer: ReturnType<typeof setTimeout> | undefined;
	const cancel = () => {
		clearTimeout(timer);
		timer = undefined;
		lastCall = -Infinity;
	};
	const call = (...args: Args) => {
		clearTimeout(timer);
		timer = undefined;
		const remaining = wait - (Date.now() - lastCall);
		if (remaining <= 0) {
			lastCall = Date.now();
			func(...args);
		} else
			timer = setTimeout(() => {
				timer = undefined;
				lastCall = Date.now();
				func(...args);
			}, remaining);
	};
	return Object.assign(call, { cancel });
}

export function useDebouncedValue<T>(value: T, delay: number): T {
	const [debouncedValue, setDebouncedValue] = useState(value);
	useEffect(() => {
		const timer = setTimeout(() => setDebouncedValue(value), delay);
		return () => clearTimeout(timer);
	}, [value, delay]);
	return debouncedValue;
}

function useScheduledCallback<Args extends unknown[]>(
	callback: (...args: Args) => unknown,
	delay: number,
	schedule: typeof debounce<Args>
): ScheduledCallback<Args> {
	const callbackRef = useRef(callback);
	useEffect(() => {
		callbackRef.current = callback;
	}, [callback]);
	const scheduled = useMemo(() => schedule((...args: Args) => callbackRef.current(...args), delay), [delay, schedule]);
	useEffect(() => () => scheduled.cancel(), [scheduled]);
	return scheduled;
}

export function useDebouncedCallback<Args extends unknown[]>(callback: (...args: Args) => unknown, delay: number) {
	return useScheduledCallback(callback, delay, debounce<Args>);
}
export function useThrottledCallback<Args extends unknown[]>(callback: (...args: Args) => unknown, delay: number) {
	return useScheduledCallback(callback, delay, throttle<Args>);
}

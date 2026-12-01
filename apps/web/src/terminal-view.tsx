import { FitAddon } from "@xterm/addon-fit";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import { Eraser, Play, RotateCcw, Square, Unplug, X } from "lucide-react";
import { useEffect, useImperativeHandle, useRef, useState, type Ref } from "react";
import { useLocale } from "./lib/locale.js";
import { terminalTheme } from "./lib/terminal-theme.js";
import { TerminalSession, type TerminalState } from "./lib/terminal-session.js";
import "./terminal.css";

const labels = {
	connecting: "连接中",
	reconnecting: "重新连接中",
	ready: "就绪",
	closing: "正在关闭",
	closed: "已关闭",
	error: "错误",
};

function preferredShell(): string {
	try {
		return localStorage.getItem("wuming.terminal.shell") ?? "";
	} catch {
		return "";
	}
}

interface TerminalViewHandle {
	close: () => void;
}

export function TerminalWorkbench({
	token,
	workspaceId,
	active,
	onClose,
}: {
	token: string;
	workspaceId?: string;
	active: boolean;
	onClose: () => void;
}) {
	const { locale } = useLocale();
	const label = (zh: string, en: string) => (locale === "en" ? en : zh);
	const panel = useRef<HTMLElement>(null);
	const terminals = useRef(new Map<string, TerminalViewHandle>());
	const drag = useRef<{ x: number; width: number } | null>(null);
	const [width, setWidth] = useState(0);
	const resize = (value: number) => {
		const shell = panel.current?.parentElement;
		if (!shell) return;
		const sidebar = shell.querySelector<HTMLElement>(".sidebar")?.getBoundingClientRect().width ?? 0;
		const maximum = window.innerWidth <= 1080 ? shell.clientWidth - 24 : shell.clientWidth - sidebar - 320;
		const next = Math.round(Math.max(280, Math.min(maximum, value)));
		shell.style.setProperty("--terminal-width", `${next}px`);
		setWidth(next);
	};
	useEffect(() => {
		const element = panel.current;
		if (!element) return;
		const observer = new ResizeObserver(() => {
			if (element.clientWidth) setWidth(Math.round(element.getBoundingClientRect().width));
		});
		observer.observe(element);
		return () => observer.disconnect();
	}, []);
	const [workspaces, setWorkspaces] = useState<string[]>([]);
	useEffect(() => {
		if (active && workspaceId)
			setWorkspaces((current) => (current.includes(workspaceId) ? current : [...current, workspaceId]));
	}, [workspaceId, active]);
	return (
		<aside
			id="terminal-dock"
			className="terminal-dock"
			ref={panel}
			hidden={!active}
			aria-label={label("终端面板", "Terminal panel")}
		>
			<div
				className="terminal-resizer"
				role="separator"
				aria-label={label("调整终端宽度", "Resize terminal")}
				aria-orientation="vertical"
				aria-valuenow={width}
				aria-valuemin={280}
				tabIndex={0}
				onKeyDown={(event) => {
					if (!["ArrowLeft", "ArrowRight"].includes(event.key)) return;
					event.preventDefault();
					resize(width + (event.key === "ArrowLeft" ? 32 : -32));
				}}
				onPointerDown={(event) => {
					if (event.button !== 0) return;
					event.preventDefault();
					drag.current = { x: event.clientX, width };
					event.currentTarget.setPointerCapture(event.pointerId);
				}}
				onPointerMove={(event) => {
					if (drag.current && event.currentTarget.hasPointerCapture(event.pointerId))
						resize(drag.current.width + drag.current.x - event.clientX);
				}}
				onPointerUp={(event) => {
					if (event.currentTarget.hasPointerCapture(event.pointerId))
						event.currentTarget.releasePointerCapture(event.pointerId);
					drag.current = null;
				}}
				onLostPointerCapture={() => {
					drag.current = null;
				}}
				onDoubleClick={() => panel.current?.parentElement?.style.removeProperty("--terminal-width")}
			/>
			<header className="terminal-dock-header">
				<strong>{label("终端", "Terminal")}</strong>
				<button
					className="icon-button"
					type="button"
					title={label("关闭终端面板并退出所有终端", "Close panel and exit all terminals")}
					aria-label={label("关闭终端面板", "Close terminal panel")}
					onClick={() => {
						// Keep views mounted until close acknowledgements arrive, including after reconnecting.
						for (const terminal of terminals.current.values()) terminal.close();
						onClose();
					}}
				>
					<X size={16} />
				</button>
			</header>
			{!workspaceId && <div className="workbench-empty">{label("请先选择项目", "Select a project first")}</div>}
			{workspaces.map((workspace) => (
				<TerminalView
					key={workspace}
					ref={(handle) => {
						if (handle) terminals.current.set(workspace, handle);
						else terminals.current.delete(workspace);
					}}
					token={token}
					workspaceId={workspace}
					active={active && workspaceId === workspace}
				/>
			))}
		</aside>
	);
}

export function TerminalView({
	ref,
	token,
	workspaceId,
	active = true,
}: {
	ref?: Ref<TerminalViewHandle>;
	token: string;
	workspaceId: string;
	active?: boolean;
}) {
	const containerRef = useRef<HTMLDivElement>(null);
	const sessionRef = useRef<TerminalSession | undefined>(undefined);
	useImperativeHandle(ref, () => ({ close: () => sessionRef.current?.close() }), []);
	const termRef = useRef<Terminal | undefined>(undefined);
	const resizeRef = useRef<(() => void) | undefined>(undefined);
	const activeRef = useRef(active);
	activeRef.current = active;
	const [state, setState] = useState<TerminalState>({
		status: "connecting",
		error: undefined,
		shells: [],
		shellId: "",
		shell: "",
		cwd: "",
		hasProcess: false,
	});
	const [shellId, setShellId] = useState(preferredShell);

	useEffect(() => {
		const container = containerRef.current;
		if (!container) return;
		const readTheme = () =>
			terminalTheme(
				(name) => getComputedStyle(container).getPropertyValue(name),
				document.documentElement.dataset.wallpaper === "true"
			);
		const term = new Terminal({
			convertEol: true,
			allowTransparency: true,
			cursorBlink: true,
			disableStdin: true,
			fontFamily: "ui-monospace, SFMono-Regular, Consolas, monospace",
			fontSize: 12,
			lineHeight: 1.25,
			theme: readTheme(),
			scrollback: 5000,
		});
		const fit = new FitAddon();
		term.loadAddon(fit);
		term.open(container);
		termRef.current = term;
		const session = new TerminalSession({
			token,
			workspaceId,
			preferredShell: preferredShell(),
			onState: (next) => {
				setState(next);
				setShellId((current) => (next.shells.some((shell) => shell.id === current) ? current : next.shellId));
				term.options.disableStdin = next.status !== "ready";
			},
			onOutput: (data, reset) => {
				if (reset) term.reset();
				if (data) term.write(data);
			},
		});
		sessionRef.current = session;
		const resize = () => {
			// Hidden panels have no usable dimensions; retain the last PTY size.
			if (!activeRef.current || !container.clientWidth || !container.clientHeight) return;
			fit.fit();
			session.resize(term.cols, term.rows);
		};
		resizeRef.current = resize;
		resize();
		const observer = new ResizeObserver(resize);
		observer.observe(container);
		const themeObserver = new MutationObserver(() => {
			term.options.theme = readTheme();
		});
		themeObserver.observe(document.documentElement, { attributeFilter: ["data-theme", "data-wallpaper"] });
		const input = term.onData((data) => session.input(data));
		session.connect();
		return () => {
			// Only the owning workbench/authentication teardown disposes this view.
			session.dispose();
			observer.disconnect();
			themeObserver.disconnect();
			input.dispose();
			term.dispose();
			sessionRef.current = undefined;
			termRef.current = undefined;
			resizeRef.current = undefined;
		};
	}, [token, workspaceId]);

	useEffect(() => {
		if (!active) return;
		const frame = requestAnimationFrame(() => {
			resizeRef.current?.();
			termRef.current?.focus();
		});
		return () => cancelAnimationFrame(frame);
	}, [active]);

	const selectShell = (value: string) => {
		setShellId(value);
		try {
			localStorage.setItem("wuming.terminal.shell", value);
		} catch {
			/* Storage is optional. */
		}
	};
	const close = (restart: boolean) => {
		if (restart && !window.confirm("重启会结束当前终端及其中运行的命令，是否继续？")) return;
		sessionRef.current?.close(restart ? shellId : undefined);
	};
	const busy = ["connecting", "reconnecting", "closing"].includes(state.status);

	return (
		<section className="terminal-workbench" aria-label="终端" hidden={!active} data-workspace-id={workspaceId}>
			<header className="terminal-heading">
				<strong>终端</strong>
				<span className={`terminal-status terminal-${state.status}`} role="status">
					{labels[state.status]}
				</span>
				<div className="terminal-actions">
					<select
						aria-label="新终端 Shell"
						title="新终端 Shell"
						value={shellId}
						onChange={(event) => selectShell(event.target.value)}
						disabled={!state.shells.length || busy}
					>
						{!state.shells.length && <option value="">Shell</option>}
						{state.shells.map((shell) => (
							<option key={shell.id} value={shell.id}>
								{shell.label}
							</option>
						))}
					</select>
					{state.status === "error" && (state.hasProcess || !state.shells.length) && (
						<button type="button" title="重新连接" aria-label="重新连接" onClick={() => sessionRef.current?.retry()}>
							<Unplug size={15} />
						</button>
					)}
					{!state.hasProcess && !busy && (
						<button
							type="button"
							title="新建终端"
							aria-label="新建终端"
							onClick={() => sessionRef.current?.start(shellId)}
						>
							<Play size={15} />
						</button>
					)}
					<button type="button" title="清屏" aria-label="清屏" onClick={() => termRef.current?.clear()}>
						<Eraser size={15} />
					</button>
					<button
						type="button"
						title="中断当前命令"
						aria-label="中断当前命令"
						disabled={state.status !== "ready"}
						onClick={() => sessionRef.current?.input("\x03")}
					>
						<Square size={14} />
					</button>
					<button
						type="button"
						title="重启终端"
						aria-label="重启终端"
						disabled={!state.hasProcess || busy}
						onClick={() => close(true)}
					>
						<RotateCcw size={15} />
					</button>
					<button
						type="button"
						title="关闭终端"
						aria-label="关闭终端"
						disabled={state.status === "closed" || state.status === "closing"}
						onClick={() => close(false)}
					>
						<X size={16} />
					</button>
				</div>
			</header>
			{state.cwd && (
				<div className="terminal-location">
					<span>{state.shell}</span>
					<span title={`初始目录：${state.cwd}`}>初始目录：{state.cwd}</span>
				</div>
			)}
			<div className="terminal-surface" ref={containerRef} />
			{state.error && (
				<div className="terminal-error" role="alert">
					{state.error}
				</div>
			)}
		</section>
	);
}

/**
 * TeamHistoryViewer - Agent Teams 历史回放组件
 *
 * 负责显示团队状态的历史快照，支持时间线浏览和播放
 */

import { History, ChevronLeft, ChevronRight, Pause, Play, X } from "lucide-react";
import { useEffect, useState } from "react";
import type { AgentTeam } from "@wuming/protocol";
import { useLocale } from "../lib/locale";

export interface TeamHistoryViewerProps {
	team: AgentTeam;
	currentRevision?: number;
	frame: AgentTeam | null;
	playing: boolean;
	speed: number;
	onRevisionChange: (revision: number | undefined) => void;
	onPlayingChange: (playing: boolean) => void;
	onSpeedChange: (speed: number) => void;
	onClose: () => void;
}

export function TeamHistoryViewer({
	team,
	currentRevision,
	frame,
	playing,
	speed,
	onRevisionChange,
	onPlayingChange,
	onSpeedChange,
	onClose,
}: TeamHistoryViewerProps) {
	const { locale } = useLocale();
	const en = locale === "en";
	const label = (zh: string, english: string) => (en ? english : zh);

	const [localRevision, setLocalRevision] = useState(currentRevision ?? team.revision);

	useEffect(() => {
		if (currentRevision !== undefined) {
			setLocalRevision(currentRevision);
		}
	}, [currentRevision]);

	const handleRevisionChange = (newRevision: number) => {
		setLocalRevision(newRevision);
		onRevisionChange(newRevision);
	};

	const handlePrevious = () => {
		if (localRevision > 1) {
			handleRevisionChange(localRevision - 1);
		}
	};

	const handleNext = () => {
		if (localRevision < team.revision) {
			handleRevisionChange(localRevision + 1);
		}
	};

	const handlePlayPause = () => {
		if (playing) {
			onPlayingChange(false);
		} else {
			if (localRevision >= team.revision) {
				handleRevisionChange(1);
			}
			onPlayingChange(true);
		}
	};

	const handleExit = () => {
		onRevisionChange(undefined);
		onPlayingChange(false);
		onClose();
	};

	const displayTeam = frame ?? team;
	const atEnd = localRevision >= team.revision;
	const atStart = localRevision <= 1;

	return (
		<div className="team-history-viewer">
			<header className="team-history-header">
				<div className="team-history-title">
					<History size={18} />
					<h3>{label("历史回放", "History Playback")}</h3>
					<span className="team-history-revision">
						{label("版本", "Rev")} {localRevision} / {team.revision}
					</span>
				</div>
				<button
					type="button"
					className="icon-button"
					aria-label={label("关闭历史回放", "Close history")}
					onClick={handleExit}
				>
					<X size={18} />
				</button>
			</header>

			<div className="team-history-timeline">
				<button
					type="button"
					aria-label={label("上一个版本", "Previous revision")}
					disabled={atStart || playing}
					onClick={handlePrevious}
				>
					<ChevronLeft size={16} />
				</button>

				<input
					type="range"
					min={1}
					max={team.revision}
					value={localRevision}
					onChange={(e) => handleRevisionChange(Number(e.target.value))}
					disabled={playing}
					className="team-history-slider"
					aria-label={label("选择版本", "Select revision")}
				/>

				<button
					type="button"
					aria-label={label("下一个版本", "Next revision")}
					disabled={atEnd || playing}
					onClick={handleNext}
				>
					<ChevronRight size={16} />
				</button>

				<button
					type="button"
					className="team-history-play"
					aria-label={playing ? label("暂停", "Pause") : label("播放", "Play")}
					onClick={handlePlayPause}
					disabled={atEnd && !playing}
				>
					{playing ? <Pause size={16} /> : <Play size={16} />}
				</button>

				<div className="team-history-speed">
					<label htmlFor="history-speed">{label("速度", "Speed")}:</label>
					<select
						id="history-speed"
						value={speed}
						onChange={(e) => onSpeedChange(Number(e.target.value))}
						disabled={playing}
					>
						<option value={0.5}>0.5x</option>
						<option value={1}>1x</option>
						<option value={2}>2x</option>
						<option value={4}>4x</option>
					</select>
				</div>

				<button type="button" onClick={handleExit} className="team-history-exit">
					{label("退出历史模式", "Exit History")}
				</button>
			</div>

			<div className="team-history-info">
				<div className="team-history-stat">
					<span className="team-history-stat-label">{label("成员", "Members")}:</span>
					<span className="team-history-stat-value">{displayTeam.members.length}</span>
				</div>
				<div className="team-history-stat">
					<span className="team-history-stat-label">{label("任务", "Tasks")}:</span>
					<span className="team-history-stat-value">{displayTeam.tasks.length}</span>
				</div>
				<div className="team-history-stat">
					<span className="team-history-stat-label">{label("消息", "Messages")}:</span>
					<span className="team-history-stat-value">{displayTeam.messages.length}</span>
				</div>
				<div className="team-history-stat">
					<span className="team-history-stat-label">{label("更新时间", "Updated")}:</span>
					<span className="team-history-stat-value">
						{new Date(displayTeam.updatedAt).toLocaleString(locale === "en" ? "en-US" : "zh-CN")}
					</span>
				</div>
			</div>

			{playing && (
				<div className="team-history-playing-indicator">
					<span>
						{label("正在播放历史记录...", "Playing history...")} ({speed}x)
					</span>
				</div>
			)}
		</div>
	);
}

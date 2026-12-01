import { useVirtualizer } from "@tanstack/react-virtual";
import { useRef } from "react";
import type { AgentTeam, AgentTeamMessage } from "@wuming/protocol";
import { readableTeamMessage } from "../lib/team-studio";

export interface VirtualMessageListProps {
	team: AgentTeam;
	messages: AgentTeamMessage[];
	memberName: (id?: string) => string;
	rawMessages: boolean;
	locale: string;
	height: number;
	/** Estimated height only; multiline messages are measured after rendering. */
	itemHeight?: number;
	onMemberClick: (memberId: string) => void;
}

/** Prepared for long lists; callers must supply a bounded scroll viewport. */
export function VirtualMessageList({
	team,
	messages,
	memberName,
	rawMessages,
	locale,
	height,
	itemHeight = 100,
	onMemberClick,
}: VirtualMessageListProps) {
	const scrollRef = useRef<HTMLDivElement>(null);
	const virtualizer = useVirtualizer({
		count: messages.length,
		getScrollElement: () => scrollRef.current,
		getItemKey: (index) => messages[index]!.id,
		estimateSize: () => itemHeight,
		overscan: 3,
	});
	const en = locale === "en";
	return (
		<div ref={scrollRef} className="team-messages-list-virtual" style={{ height, overflow: "auto" }}>
			{messages.length === 0 ? (
				<p>{en ? "No messages yet" : "暂无消息"}</p>
			) : (
				<div style={{ height: virtualizer.getTotalSize(), position: "relative", width: "100%" }}>
					{virtualizer.getVirtualItems().map((row) => {
						const message = messages[row.index]!;
						return (
							<article
								key={row.key}
								data-index={row.index}
								ref={virtualizer.measureElement}
								className={`team-message team-message-${message.kind}`}
								style={{
									position: "absolute",
									top: 0,
									left: 0,
									width: "100%",
									transform: `translateY(${row.start}px)`,
								}}
							>
								<div className="team-message-header">
									<button type="button" className="team-message-from" onClick={() => onMemberClick(message.from)}>
										{memberName(message.from)}
									</button>
									<span className="team-message-arrow">→</span>
									<button type="button" className="team-message-to" onClick={() => onMemberClick(message.to)}>
										{memberName(message.to)}
									</button>
									<time className="team-message-time">
										{new Date(message.createdAt).toLocaleTimeString(en ? "en-US" : "zh-CN", {
											hour: "2-digit",
											minute: "2-digit",
										})}
									</time>
								</div>
								<div className="team-message-content">
									{rawMessages ? message.text : readableTeamMessage(message, team, en)}
								</div>
								{!!message.artifacts?.length && (
									<small>
										{message.artifacts.length} {en ? "attachment(s)" : "个附件"}
									</small>
								)}
							</article>
						);
					})}
				</div>
			)}
		</div>
	);
}

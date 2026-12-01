/**
 * TeamMessagePanel - Agent Teams 消息面板组件
 *
 * 负责显示和管理团队成员之间的消息通信
 */

import { Send, X } from "lucide-react";
import { useState, type FormEvent } from "react";
import type { AgentTeam } from "@wuming/protocol";
import { useLocale } from "../lib/locale";
import { readableTeamMessage } from "../lib/team-studio";

export interface TeamMessagePanelProps {
	team: AgentTeam;
	selectedMember?: string;
	rawMessages: boolean;
	importantOnly: boolean;
	messageMember: string;
	onRawMessagesChange: (value: boolean) => void;
	onImportantOnlyChange: (value: boolean) => void;
	onMessageMemberChange: (value: string) => void;
	onSendMessage: (recipient: string, message: string) => Promise<boolean>;
	onMemberSelect: (memberId: string) => void;
	onClose?: () => void;
}

export function TeamMessagePanel({
	team,
	selectedMember,
	rawMessages,
	importantOnly,
	messageMember,
	onRawMessagesChange,
	onImportantOnlyChange,
	onMessageMemberChange,
	onSendMessage,
	onMemberSelect,
	onClose,
}: TeamMessagePanelProps) {
	const { locale } = useLocale();
	const en = locale === "en";
	const label = (zh: string, english: string) => (en ? english : zh);

	const [recipient, setRecipient] = useState("lead");
	const [message, setMessage] = useState("");
	const [sending, setSending] = useState(false);

	const handleSendMessage = async (event: FormEvent) => {
		event.preventDefault();
		if (!message.trim() || sending) return;

		setSending(true);
		try {
			const success = await onSendMessage(recipient, message.trim());
			if (success) {
				setMessage("");
			}
		} finally {
			setSending(false);
		}
	};

	// Filter messages
	const filteredMessages = team.messages.filter((msg) => {
		if (importantOnly && msg.kind === "message") return false;
		if (messageMember && msg.from !== messageMember && msg.to !== messageMember) return false;
		return true;
	});

	const memberName = (id: string | undefined) => {
		if (!id) return label("未分配", "Unassigned");
		const member = team.members.find((m) => m.id === id);
		return member?.name ?? id;
	};

	const leader = team.members.find((m) => m.lead);

	return (
		<div className="persistent-team-messages">
			<header>
				<h3>{label("团队消息", "Team Messages")}</h3>
				{onClose && (
					<button
						type="button"
						className="icon-button"
						aria-label={label("关闭消息面板", "Close message panel")}
						onClick={onClose}
					>
						<X size={18} />
					</button>
				)}
			</header>

			<div className="team-message-filters">
				<label>
					<input type="checkbox" checked={rawMessages} onChange={(e) => onRawMessagesChange(e.target.checked)} />
					{label("显示原始消息", "Show raw messages")}
				</label>
				<label>
					<input type="checkbox" checked={importantOnly} onChange={(e) => onImportantOnlyChange(e.target.checked)} />
					{label("仅显示重要消息", "Important only")}
				</label>
				<select
					value={messageMember}
					onChange={(e) => onMessageMemberChange(e.target.value)}
					aria-label={label("筛选成员", "Filter by member")}
				>
					<option value="">{label("所有成员", "All members")}</option>
					{team.members.map((member) => (
						<option key={member.id} value={member.id}>
							{member.name}
						</option>
					))}
				</select>
			</div>

			<div className="team-messages-list">
				{filteredMessages.length === 0 ? (
					<div className="team-messages-empty">
						<p>{label("暂无消息", "No messages yet")}</p>
					</div>
				) : (
					filteredMessages.map((msg) => (
						<article key={msg.id} className={`team-message team-message-${msg.kind}`}>
							<div className="team-message-header">
								<strong
									className="team-message-from"
									onClick={() => onMemberSelect(msg.from)}
									style={{ cursor: "pointer" }}
								>
									{memberName(msg.from)}
								</strong>
								<span className="team-message-arrow">→</span>
								<span className="team-message-to" onClick={() => onMemberSelect(msg.to)} style={{ cursor: "pointer" }}>
									{memberName(msg.to)}
								</span>
								<time className="team-message-time">
									{new Date(msg.createdAt).toLocaleTimeString(locale === "en" ? "en-US" : "zh-CN", {
										hour: "2-digit",
										minute: "2-digit",
									})}
								</time>
							</div>
							<div className="team-message-content">{rawMessages ? msg.text : readableTeamMessage(msg, team, en)}</div>
							{msg.artifacts && msg.artifacts.length > 0 && (
								<div className="team-message-artifacts">
									<small>
										{msg.artifacts.length} {label("个附件", "attachment(s)")}
									</small>
								</div>
							)}
						</article>
					))
				)}
			</div>

			{team.status === "running" && (
				<form className="team-message-compose" onSubmit={handleSendMessage}>
					<div className="team-message-compose-header">
						<label htmlFor="team-message-recipient">{label("发送给", "To")}:</label>
						<select
							id="team-message-recipient"
							value={recipient}
							onChange={(e) => setRecipient(e.target.value)}
							disabled={sending}
						>
							<option value="lead">{leader?.name ?? "Leader"}</option>
							{team.members
								.filter((m) => !m.lead)
								.map((member) => (
									<option key={member.id} value={member.id}>
										{member.name}
									</option>
								))}
						</select>
					</div>
					<div className="team-message-compose-input">
						<textarea
							value={message}
							onChange={(e) => setMessage(e.target.value)}
							placeholder={label("输入消息...", "Type a message...")}
							disabled={sending}
							rows={3}
							onKeyDown={(e) => {
								if (e.key === "Enter" && !e.shiftKey) {
									e.preventDefault();
									void handleSendMessage(e);
								}
							}}
						/>
						<button type="submit" disabled={!message.trim() || sending}>
							<Send size={16} />
							{label("发送", "Send")}
						</button>
					</div>
				</form>
			)}
		</div>
	);
}

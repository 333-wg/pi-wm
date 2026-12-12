/**
 * Model Preset Selector Component
 * Allows users to quickly select and apply model presets
 */

import React, { useState, useMemo } from "react";
import type { ModelPreset } from "@wuming/pi-adapter";
import styles from "./ModelPresetSelector.module.css";

export interface ModelPresetSelectorProps {
	presets: ModelPreset[];
	onSelectPreset?: (preset: ModelPreset) => void;
	selectedProvider?: string;
	className?: string;
}

/**
 * Dropdown selector for model presets grouped by provider
 */
export function ModelPresetSelector({
	presets,
	onSelectPreset,
	selectedProvider,
	className,
}: ModelPresetSelectorProps) {
	const [selectedGroup, setSelectedGroup] = useState<string>(selectedProvider ?? "");
	const [selectedPreset, setSelectedPreset] = useState<string>("");

	// Group presets by provider
	const groupedPresets = useMemo(() => {
		const groups: Record<string, ModelPreset[]> = {};
		for (const preset of presets) {
			if (!groups[preset.provider]) {
				groups[preset.provider] = [];
			}
			groups[preset.provider]!.push(preset);
		}
		return groups;
	}, [presets]);

	const providers = Object.keys(groupedPresets).sort();
	const currentPresets = selectedGroup ? groupedPresets[selectedGroup] || [] : [];

	const handleSelectPreset = (presetId: string) => {
		setSelectedPreset(presetId);
		const preset = presets.find((p) => `${p.provider}:${p.id}` === presetId);
		if (preset && onSelectPreset) {
			onSelectPreset(preset);
		}
	};

	return (
		<div className={`${styles["model-preset-selector"]} ${className || ""}`}>
			{/* Provider selector */}
			<label className={styles["preset-label"]}>
				<span>快速预设选择</span>
				<select
					value={selectedGroup}
					onChange={(e) => {
						setSelectedGroup(e.target.value);
						setSelectedPreset(""); // Reset preset when provider changes
					}}
					className={styles["preset-select"]}
				>
					<option value="">选择供应商...</option>
					{providers.map((provider) => (
						<option key={provider} value={provider}>
							{provider}
						</option>
					))}
				</select>
			</label>

			{/* Model selector */}
			{selectedGroup && (
				<label className={styles["preset-label"]}>
					<span>选择模型预设</span>
					<select
						value={selectedPreset}
						onChange={(e) => handleSelectPreset(e.target.value)}
						className={styles["preset-select"]}
					>
						<option value="">选择模型...</option>
						{currentPresets.map((preset) => (
							<option key={`${preset.provider}:${preset.id}`} value={`${preset.provider}:${preset.id}`}>
								{preset.name} (上下文: {formatTokens(preset.contextWindow)}, 输出: {preset.maxOutputTokens})
							</option>
						))}
					</select>
				</label>
			)}

			{/* Preview of selected preset */}
			{selectedPreset && presets.find((p) => `${p.provider}:${p.id}` === selectedPreset) && (
				<PresetPreview preset={presets.find((p) => `${p.provider}:${p.id}` === selectedPreset)!} styles={styles} />
			)}
		</div>
	);
}

interface PresetPreviewProps {
	preset: ModelPreset;
	styles?: any;
}

/**
 * Shows a preview of the selected preset's configuration
 */
function PresetPreview({ preset, styles }: PresetPreviewProps) {
	return (
		<div className={styles?.["preset-preview"] ?? "preset-preview"}>
			<h4>预设配置</h4>
			<div className={styles?.["preset-details"] ?? "preset-details"}>
				<div className={styles?.["detail-item"] ?? "detail-item"}>
					<span className={styles?.["label"] ?? "label"}>模型名称：</span>
					<span className={styles?.["value"] ?? "value"}>{preset.name}</span>
				</div>
				<div className={styles?.["detail-item"] ?? "detail-item"}>
					<span className={styles?.["label"] ?? "label"}>上下文窗口：</span>
					<span className={styles?.["value"] ?? "value"}>{formatTokens(preset.contextWindow)}</span>
				</div>
				<div className={styles?.["detail-item"] ?? "detail-item"}>
					<span className={styles?.["label"] ?? "label"}>最大输出：</span>
					<span className={styles?.["value"] ?? "value"}>{preset.maxOutputTokens.toLocaleString()} tokens</span>
				</div>
				{preset.inputCostPer1M !== undefined && (
					<div className={styles?.["detail-item"] ?? "detail-item"}>
						<span className={styles?.["label"] ?? "label"}>输入成本：</span>
						<span className={styles?.["value"] ?? "value"}>${preset.inputCostPer1M.toFixed(2)} / 1M</span>
					</div>
				)}
				{preset.outputCostPer1M !== undefined && (
					<div className={styles?.["detail-item"] ?? "detail-item"}>
						<span className={styles?.["label"] ?? "label"}>输出成本：</span>
						<span className={styles?.["value"] ?? "value"}>${preset.outputCostPer1M.toFixed(2)} / 1M</span>
					</div>
				)}
			</div>
		</div>
	);
}

/**
 * Format large token numbers for display
 */
function formatTokens(tokens: number): string {
	if (tokens >= 1_000_000) {
		return `${(tokens / 1_000_000).toFixed(1)}M`;
	}
	if (tokens >= 1_000) {
		return `${(tokens / 1_000).toFixed(0)}k`;
	}
	return tokens.toLocaleString();
}

export default ModelPresetSelector;

import type { ModelContextMode } from "@wuming/protocol";
import { useT } from "../lib/locale.js";

export function ModelContextFields({
	mode,
	officialAvailable,
	loading,
	multiple,
	contextWindow,
	maxOutputTokens,
	onMode,
	onContext,
	onOutput,
}: {
	mode: ModelContextMode;
	officialAvailable: boolean;
	loading: boolean;
	multiple?: boolean;
	contextWindow: number | string;
	maxOutputTokens: number | string;
	onMode: (mode: ModelContextMode) => void;
	onContext: (value: string) => void;
	onOutput: (value: string) => void;
}) {
	const t = useT();
	const manual = mode === "manual";
	const legacyLabel =
		mode === "recommended-32k"
			? "32K"
			: mode === "recommended-64k"
				? "64K"
				: mode === "recommended-128k"
					? "128K"
					: undefined;
	return (
		<>
			<label>
				{t("modelContextMode")}
				<select value={mode} onChange={(event) => onMode(event.target.value as ModelContextMode)}>
					<option value="official" disabled={!officialAvailable}>
						{t("modelContextOfficial")}
					</option>
					<option value="recommended-258k">{t("modelContextRecommended")} · 258K</option>
					<option value="recommended-475k">{t("modelContextRecommended")} · 475K</option>
					<option value="recommended-1m">{t("modelContextRecommended")} · 1M</option>
					{legacyLabel && (
						<option value={mode}>
							{t("modelContextRecommended")} · {legacyLabel}
						</option>
					)}
					<option value="manual">{t("modelContextManual")}</option>
				</select>
			</label>
			{(loading || !officialAvailable) && (
				<small>{t(loading ? "modelContextLoading" : "modelContextUnavailable")}</small>
			)}
			{multiple && !manual ? (
				<small>{t("modelContextPerModel")}</small>
			) : (
				<div className="custom-model-inline">
					<label>
						{t("contextLength")}
						<input
							type="number"
							min="1"
							value={contextWindow}
							readOnly={!manual}
							required={manual}
							onChange={(event) => onContext(event.target.value)}
						/>
					</label>
					<label>
						{t("maxOutput")}
						<input
							type="number"
							min="1"
							max={contextWindow || undefined}
							value={maxOutputTokens}
							readOnly={!manual}
							required={manual}
							onChange={(event) => onOutput(event.target.value)}
						/>
					</label>
				</div>
			)}
		</>
	);
}

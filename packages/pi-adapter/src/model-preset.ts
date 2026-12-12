/**
 * Model preset type definitions shared across packages
 */

export interface ModelPreset {
	id: string;
	name: string;
	provider: string;
	contextWindow: number;
	maxOutputTokens: number;
	inputCostPer1M?: number;
	outputCostPer1M?: number;
}

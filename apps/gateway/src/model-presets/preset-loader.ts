/**
 * 模型预设加载器
 * 提供预设管理、查找和配置功能
 */

import type { ModelPreset } from "@wuming/pi-adapter";
import { ALL_PRESETS, findPreset } from "./presets.js";

/**
 * 模型预设加载器类
 */
export class ModelPresetLoader {
	private presets: Map<string, ModelPreset>;
	private initialized = false;

	constructor() {
		this.presets = new Map();
	}

	/**
	 * 懒性唯一次加载所有预设
	 */
	private ensureLoaded(): void {
		if (this.initialized) return;
		this.loadPresets();
		this.initialized = true;
	}

	/**
	 * 加载所有预设
	 */
	private loadPresets(): void {
		if (!ALL_PRESETS) return; // Guard against uninitialized ALL_PRESETS
		for (const preset of ALL_PRESETS) {
			const key = `${preset.provider}:${preset.id}`;
			this.presets.set(key, preset);
		}
	}

	/**
	 * 根据 provider 和 id 查找预设
	 */
	getPreset(provider: string, id: string): ModelPreset | undefined {
		this.ensureLoaded();
		return this.presets.get(`${provider}:${id}`);
	}

	/**
	 * 根据名称查找预设（模糊匹配）
	 */
	findPresetByName(name: string): ModelPreset | undefined {
		this.ensureLoaded();
		return ALL_PRESETS.find((p) => p.name.toLowerCase().includes(name.toLowerCase()));
	}

	/**
	 * 获取所有预设
	 */
	getAllPresets(): ModelPreset[] {
		this.ensureLoaded();
		return [...this.presets.values()];
	}

	/**
	 * 获取指定 provider 的所有模型
	 */
	getModelsByProvider(provider: string): ModelPreset[] {
		this.ensureLoaded();
		return ALL_PRESETS.filter((p) => p.provider.toLowerCase() === provider.toLowerCase());
	}

	/**
	 * 获取所有 provider 列表
	 */
	getProviders(): string[] {
		this.ensureLoaded();
		const providers = new Set<string>();
		for (const preset of ALL_PRESETS) {
			providers.add(preset.provider);
		}
		return [...providers].sort();
	}

	/**
	 * 获取预设数量
	 */
	count(): number {
		this.ensureLoaded();
		return this.presets.size;
	}

	/**
	 * 检查指定的 provider 和 id 是否有预设
	 */
	hasPreset(provider: string, id: string): boolean {
		this.ensureLoaded();
		return this.presets.has(`${provider}:${id}`);
	}

	/**
	 * 从预设创建模型配置
	 */
	createConfigFromPreset(provider: string, id: string): Partial<ModelPreset> | undefined {
		const preset = this.getPreset(provider, id);
		if (!preset) {
			return undefined;
		}
		return {
			contextWindow: preset.contextWindow,
			maxOutputTokens: preset.maxOutputTokens,
		};
	}
}

// 懒性唯一实例化
let _loaderInstance: ModelPresetLoader | undefined;

function getLoaderInstance(): ModelPresetLoader {
	if (!_loaderInstance) {
		_loaderInstance = new ModelPresetLoader();
	}
	return _loaderInstance;
}

export const modelPresetLoader = {
	getPreset: (provider: string, id: string) => getLoaderInstance().getPreset(provider, id),
	findPresetByName: (name: string) => getLoaderInstance().findPresetByName(name),
	getAllPresets: () => getLoaderInstance().getAllPresets(),
	getModelsByProvider: (provider: string) => getLoaderInstance().getModelsByProvider(provider),
	getProviders: () => getLoaderInstance().getProviders(),
	count: () => getLoaderInstance().count(),
	hasPreset: (provider: string, id: string) => getLoaderInstance().hasPreset(provider, id),
	createConfigFromPreset: (provider: string, id: string) => getLoaderInstance().createConfigFromPreset(provider, id),
};

// 导出便利函数
export function getPreset(provider: string, id: string): ModelPreset | undefined {
	return getLoaderInstance().getPreset(provider, id);
}

export function findPresetByName(name: string): ModelPreset | undefined {
	return getLoaderInstance().findPresetByName(name);
}

export function getAllPresets(): ModelPreset[] {
	return getLoaderInstance().getAllPresets();
}

export function getModelsByProvider(provider: string): ModelPreset[] {
	return getLoaderInstance().getModelsByProvider(provider);
}

export function getProviders(): string[] {
	return getLoaderInstance().getProviders();
}

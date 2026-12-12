# Agent Teams 默认模型模式修复说明

## 问题描述

在选择**默认模型模式**（shared mode）创建 Agent Team 后，新成员 Leader 不会主动干活。

### 根本原因

当 Leader 在**默认模型模式**下创建新成员时，代码会按以下优先级继承模型：

1. 显式指定的模型 (`options.model`)
2. 模板的模型 (`template?.model`)
3. **Lead 的模型** (`parent.model`) ← **这里是问题**

如果 Leader 本身配置的模型不可用（比如还在等待用户确认、或服务不可用），新成员会继承这个**不可用的状态**，导致成员被创建后卡在等待确认阶段，无法主动执行任何任务。

## 修复方案

**文件**: `apps/gateway/src/agent-teams.ts`

**方法**: `#addMember()`（第 265 行）

### 修复逻辑

在**默认模型模式**下（即 `!options.model && !template`），如果继承的 Leader 模型不可用，系统会自动**降级到工作区的第一个可用默认模型**，而不是直接失败：

```typescript
// 在共享模型模式下，如果继承的模型不可用，
// 使用工作区的默认模型，而不是阻止成员创建
if (!options.model && !template && this.availableModels && !metadata?.authenticated) {
	// 继承的模型不可用，尝试使用工作区默认模型
	const defaultModel = this.availableModels()[0]?.model;
	if (defaultModel) {
		model = defaultModel;
		metadata = this.availableModels().find(
			(item) => item.model.provider === model.provider && item.model.id === model.id
		);
	} else {
		return fail("Agent model is unavailable or not authenticated, and no default model is available");
	}
} else if (this.availableModels && !metadata?.authenticated) {
	return fail("Agent model is unavailable or not authenticated");
}
```

### 修复的关键点

1. **区分场景**：
   - **默认模型模式**（`!options.model && !template`）：允许降级到工作区默认模型
   - **显式指定或模板模式**：保持原有严格验证，不允许降级

2. **降级策略**：
   - 如果 Leader 的模型不可用，自动用 `this.availableModels()[0]` 作为备选
   - 如果连备选都没有，才返回明确的错误消息

3. **元数据更新**：
   - 切换到新模型后，重新查询该模型的元数据
   - 确保后续思考等级 (thinking level) 的限制能正确应用

## 效果

**修复前**：

- Leader 在默认模型模式下创建成员 → 成员继承 Leader 的"不可用"模型 → 成员卡住，无法工作

**修复后**：

- Leader 在默认模型模式下创建成员 → 检测到继承模型不可用 → 自动切换到工作区可用模型 → 成员正常创建并主动干活

## 兼容性

- ✅ 显式指定模型的成员：不受影响（严格验证保持不变）
- ✅ 使用模板的成员：不受影响（严格验证保持不变）
- ✅ 默认模型模式：**现在能正常工作**（自动降级）

## 测试覆盖

相关测试文件：

- `apps/gateway/test/agent-teams.test.ts` - Agent Teams 功能测试
- `e2e/persistent-agent-teams.spec.ts` - 端到端集成测试

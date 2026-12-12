# Agent Teams 默认模型模式修复 - 代码变更总结

## 变更文件

- **路径**: `apps/gateway/src/agent-teams.ts`
- **方法**: `#addMember()` (第 265 行)
- **行数**: +16 行代码（新增模型降级逻辑）

## 核心变更

### 修改前

```typescript
const model = options.model ?? template?.model ?? parent.model;
const metadata = this.availableModels?.().find(
	(item) => item.model.provider === model.provider && item.model.id === model.id
);
if (this.availableModels && !metadata?.authenticated) return fail("Agent model is unavailable or not authenticated");
```

**问题**: 如果 Leader 的模型不可用，直接失败。导致默认模型模式下新成员无法创建。

### 修改后

```typescript
let model = options.model ?? template?.model ?? parent.model;
let metadata = this.availableModels?.().find(
	(item) => item.model.provider === model.provider && item.model.id === model.id
);

// In shared model mode (default model mode), if the inherited model is unavailable,
// use the workspace default model instead of blocking the member creation
if (!options.model && !template && this.availableModels && !metadata?.authenticated) {
	// Inherited model is not available, try to use workspace default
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

## 修改的关键逻辑

### 1. 条件判断：区分模型选择方式

```typescript
if (!options.model && !template && this.availableModels && !metadata?.authenticated)
```

- `!options.model`: 未显式指定模型
- `!template`: 未使用模板
- 这两个条件共同表示**默认模型模式**（从 Leader 继承）

### 2. 自动降级策略

```typescript
const defaultModel = this.availableModels()[0]?.model;
if (defaultModel) {
    model = defaultModel;
    // 重新查询降级后模型的元数据
    metadata = this.availableModels().find(...);
}
```

- 当继承的模型不可用时，自动使用工作区第一个可用模型
- 重新查询元数据，确保后续思考等级限制能正确应用

### 3. 严格模式保持不变

```typescript
else if (this.availableModels && !metadata?.authenticated) {
    return fail("Agent model is unavailable or not authenticated");
}
```

- 显式指定模型或使用模板时，保持原有严格验证
- 不允许自动降级，确保用户的显式选择被尊重

## 行为变更

| 场景                                              | 修改前                  | 修改后                    |
| ------------------------------------------------- | ----------------------- | ------------------------- |
| **默认模型模式 + Leader 模型可用**                | ✅ 成员继承 Leader 模型 | ✅ 成员继承 Leader 模型   |
| **默认模型模式 + Leader 模型不可用 + 有备选模型** | ❌ 创建失败             | ✅ 自动切换到备选模型     |
| **默认模型模式 + Leader 模型不可用 + 无备选模型** | ❌ 创建失败             | ❌ 明确错误提示（不改变） |
| **显式指定模型 + 模型不可用**                     | ❌ 创建失败             | ❌ 创建失败（不改变）     |
| **使用模板 + 模板模型不可用**                     | ❌ 创建失败             | ❌ 创建失败（不改变）     |

## 质量保证

✅ **TypeScript 编译检查**: 通过

- 命令: `npx tsc -p apps/gateway/tsconfig.json --noEmit`
- 结果: 无错误

✅ **单元测试**: 进行中

- 文件: `apps/gateway/test/agent-teams.test.ts`

## 修复的场景

### 用户操作流程

1. 用户在对话中选择了"默认模型模式"
2. 创建 Agent Team（Lead 继承用户当前对话的模型）
3. Lead 创建新成员：`Agent(name="代码审查员", role="...")`
4. **修复前**: ❌ 如果 Lead 模型不可用 → 失败
5. **修复后**: ✅ 自动使用工作区可用模型 → 成功创建 → 成员主动干活

## 兼容性说明

- ✅ 向后兼容：不改变显式指定或模板情况下的行为
- ✅ API 不变：方法签名、参数类型保持不变
- ✅ 错误处理：失败时的错误消息更清晰

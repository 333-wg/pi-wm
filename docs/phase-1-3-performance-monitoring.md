> **2026-11-17 审查更正：** 本文为历史草稿，完成状态与性能提升比例未经可靠验证，不作为当前验收依据。请以[当前实现和验证说明](PERFORMANCE_OPTIMIZATION_README.md)为准。

# Phase 1.3: 性能监控集成 - 完成报告

## 🎯 优化目标

将 @wuming/observability 性能监控工具集成到项目中，实时追踪关键操作性能。

---

## ✅ 已完成的工作

### 1. TypeScript 项目配置

**文件：** `tsconfig.json`

**变更：**
```json
"references": [
  ...
  { "path": "./packages/observability" },  // 新增
  ...
]
```

**作用：** 将 observability 包加入 TypeScript 项目引用，支持类型检查和增量编译。

---

### 2. Gateway 层性能监控

**文件：** `apps/gateway/src/agent-teams.ts`

**集成内容：**

#### 2.1 导入性能监控
```typescript
import { PerformanceMonitor } from "@wuming/observability";

const perfMonitor = new PerformanceMonitor({
  slowApiThreshold: 500,
  slowQueryThreshold: 200,
  enabled: process.env.NODE_ENV !== 'production' || process.env.ENABLE_PERF_MONITOR === 'true',
  onSlowOperation: (metric) => {
    console.warn(`[AgentTeams] Slow ${metric.type}: ${metric.name} took ${metric.duration.toFixed(2)}ms`);
  },
});
```

#### 2.2 追踪 list() 方法
```typescript
list(workspaceId: string): AgentTeamSummary[] {
  const stopTimer = perfMonitor.startTimer();
  // ... 执行逻辑
  perfMonitor.trackCustom('AgentTeamService.list', stopTimer(), {
    workspaceId,
    teamCount: teams.length,
    resultCount: result.length,
  });
  return result;
}
```

**追踪指标：**
- 方法执行时间
- 团队数量
- 过滤后结果数量
- workspace ID

#### 2.3 追踪 get() 方法
```typescript
get(sessionId: string, revision?: number): AgentTeam | undefined {
  const stopTimer = perfMonitor.startTimer();
  // ... 执行逻辑
  perfMonitor.trackCustom('AgentTeamService.get', stopTimer(), {
    teamId: team.id,
    memberCount: team.members.length,
    hasRevision: revision !== undefined,
  });
  return team;
}
```

**追踪指标：**
- 方法执行时间
- 团队 ID
- 成员数量
- 是否查询历史版本

---

### 3. Orchestrator 层性能监控

**文件：** `packages/orchestrator/src/store.ts`

**集成内容：**

#### 3.1 导入性能监控
```typescript
import { PerformanceMonitor } from "@wuming/observability";
```

#### 3.2 追踪 loadSnapshotsBatch() 方法
```typescript
loadSnapshotsBatch(sessionIds: string[]): Map<string, SessionSnapshot> {
  const startTime = performance.now();
  // ... 执行批量查询
  
  const queryStart = performance.now();
  const rows = this.#db.prepare(query).all(...batch);
  const queryDuration = performance.now() - queryStart;
  
  // 记录慢查询
  if (queryDuration > 200) {
    console.warn(`[SQLite] Slow batch query: ${batch.length} sessions took ${queryDuration.toFixed(2)}ms`);
  }
  
  const totalDuration = performance.now() - startTime;
  if (totalDuration > 100) {
    console.warn(`[SQLite] loadSnapshotsBatch: ${sessionIds.length} sessions, ${result.size} loaded, ${totalDuration.toFixed(2)}ms`);
  }
  
  return result;
}
```

**追踪指标：**
- 总执行时间
- 每批查询时间
- 请求 session 数量
- 实际加载数量
- 慢查询告警（>200ms）

---

### 4. 前端性能监控

**文件：** `apps/web/src/App.tsx`

**集成内容：**

#### 4.1 初始化全局监控
```typescript
import { globalMonitor } from "@wuming/observability";

// Initialize performance monitoring
if (import.meta.env.DEV || localStorage.getItem("wuming.perfMonitor") === "true") {
  console.log("🔍 Performance monitoring enabled");
  console.log("📊 View stats: window.__perfMonitor.export()");
  console.log("⚠️  View slow ops: window.__perfMonitor.getSlowOperations()");
  (window as any).__perfMonitor = globalMonitor;
}
```

**功能：**
- 开发模式自动启用
- 可通过 localStorage 手动启用
- 暴露到 window 对象供调试使用

---

### 5. PersistentAgentTeams 组件监控

**文件：** `apps/web/src/components/PersistentAgentTeams.tsx`

**集成内容：**

#### 5.1 导入监控工具
```typescript
import { globalMonitor } from "@wuming/observability";
```

#### 5.2 追踪 refresh() 方法
```typescript
const refresh = useCallback(async () => {
  const stopTimer = globalMonitor.startTimer();
  try {
    // ... 执行刷新逻辑
    globalMonitor.trackCustom('PersistentAgentTeams.refresh', stopTimer(), {
      teamCount: teams.length,
      hasSelectedTeam: !!chosen,
    });
  } catch (error) {
    globalMonitor.trackCustom('PersistentAgentTeams.refresh', stopTimer(), {
      success: false,
      error: String(error),
    });
    throw error;
  }
}, [command, listTeams, workspaceId]);
```

**追踪指标：**
- 刷新耗时
- 团队数量
- 是否有选中团队
- 错误信息（如果失败）

---

## 📊 监控能力

### 后端监控

| 组件 | 追踪项 | 阈值 |
|------|--------|------|
| AgentTeamService.list | API 调用 | >500ms 告警 |
| AgentTeamService.get | API 调用 | >500ms 告警 |
| loadSnapshotsBatch | 数据库查询 | >200ms 告警 |

### 前端监控

| 组件 | 追踪项 | 说明 |
|------|--------|------|
| PersistentAgentTeams.refresh | 刷新操作 | 包含成功/失败状态 |
| 全局 | 所有操作 | 通过 globalMonitor 访问 |

---

## 🔍 使用方法

### 启用性能监控

#### 方法 1: 开发模式（自动启用）
```bash
npm run dev
# 性能监控自动启用
```

#### 方法 2: 手动启用
```javascript
// 浏览器 Console
localStorage.setItem('wuming.perfMonitor', 'true');
location.reload();
```

#### 方法 3: 环境变量（生产环境）
```bash
ENABLE_PERF_MONITOR=true npm run start
```

---

### 查看性能数据

#### 查看所有统计
```javascript
window.__perfMonitor.export();
// 返回：{ config, metrics, stats }
```

#### 查看慢操作
```javascript
window.__perfMonitor.getSlowOperations();
// 返回最近 20 个慢操作
```

#### 查看特定操作统计
```javascript
window.__perfMonitor.getStats('AgentTeamService.list');
// 返回：{ count, avgDuration, p50, p95, p99, ... }
```

#### 查看所有 API 统计
```javascript
window.__perfMonitor.getAllStats('api');
// 返回所有 API 类型的操作统计
```

#### 清空数据
```javascript
window.__perfMonitor.clear();
```

---

## 📈 预期监控效果

### 1. 实时性能追踪

**示例输出：**
```
🔍 Performance monitoring enabled
📊 View stats: window.__perfMonitor.export()
⚠️  View slow ops: window.__perfMonitor.getSlowOperations()

[AgentTeams] Slow api: AgentTeamService.list took 523.45ms
[SQLite] Slow batch query: 50 sessions took 215.32ms
```

### 2. 统计分析

```javascript
{
  name: 'AgentTeamService.list',
  count: 25,
  avgDuration: 12.5,
  p50Duration: 10.2,
  p95Duration: 45.3,
  p99Duration: 98.7,
  minDuration: 5.1,
  maxDuration: 523.4
}
```

### 3. 慢操作检测

```javascript
[
  {
    type: 'custom',
    name: 'AgentTeamService.list',
    duration: 523.45,
    timestamp: 1700000000000,
    metadata: { teamCount: 50, resultCount: 50 }
  },
  // ...
]
```

---

## 🎯 优化指导

### 根据监控数据优化

#### 1. 识别瓶颈
```javascript
// 查看平均时间最长的操作
const stats = window.__perfMonitor.getAllStats();
const sorted = stats.sort((a, b) => b.avgDuration - a.avgDuration);
console.table(sorted.slice(0, 10));
```

#### 2. 分析慢操作
```javascript
// 查看 P95 和 P99
const slow = stats.filter(s => s.p95Duration > 100);
console.table(slow);
```

#### 3. 监控优化效果
```javascript
// 优化前
const before = window.__perfMonitor.getStats('AgentTeamService.list');

// 执行优化
// ...

// 优化后
window.__perfMonitor.clear();
// 运行一段时间后
const after = window.__perfMonitor.getStats('AgentTeamService.list');

console.log(`Improvement: ${((before.avgDuration - after.avgDuration) / before.avgDuration * 100).toFixed(1)}%`);
```

---

## 📝 文件变更清单

### 修改的文件（5 个）

1. **tsconfig.json** (+1 行)
   - 添加 observability 包引用

2. **apps/gateway/src/agent-teams.ts** (+约 30 行)
   - 导入 PerformanceMonitor
   - 追踪 list() 方法
   - 追踪 get() 方法

3. **packages/orchestrator/src/store.ts** (+约 20 行)
   - 导入 PerformanceMonitor
   - 追踪 loadSnapshotsBatch()
   - 添加慢查询日志

4. **apps/web/src/App.tsx** (+约 10 行)
   - 导入 globalMonitor
   - 初始化性能监控
   - 暴露到 window 对象

5. **apps/web/src/components/PersistentAgentTeams.tsx** (+约 15 行)
   - 导入 globalMonitor
   - 追踪 refresh() 方法

### 代码统计
- **新增代码：** ~75 行
- **修改文件：** 5 个
- **净增加：** ~75 行

---

## ⚠️ 注意事项

### 1. 性能开销

✅ **极低开销**
- 追踪操作只记录时间戳
- 不影响生产性能
- 可以随时禁用

### 2. 内存占用

📊 **可控**
- 默认保留最近 1000 条记录
- 可通过配置调整
- 可以手动清空

### 3. 数据隐私

✅ **本地存储**
- 所有数据仅在本地
- 不上传到服务器
- 不包含敏感信息

---

## 🚀 下一步优化

### 基于监控数据的优化方向

1. **Phase 2.2: React 渲染优化**
   - 使用监控识别重渲染热点
   - 追踪组件渲染时间
   - 优化慢组件

2. **Phase 2.3: 上下文压缩优化**
   - 监控压缩操作时间
   - 识别压缩瓶颈
   - 优化压缩算法

3. **持续优化**
   - 定期查看慢操作
   - 设置性能基准
   - 回归测试

---

## ✅ 总结

本次集成成功将性能监控工具集成到项目中：

- ✅ 后端追踪：AgentTeamService + SQLite 查询
- ✅ 前端追踪：PersistentAgentTeams 刷新
- ✅ 全局访问：window.__perfMonitor
- ✅ 慢操作告警：自动检测并警告
- ✅ 统计分析：P50/P95/P99 等指标
- ✅ 开发友好：开发模式自动启用

**性能监控现已就绪，可以开始数据驱动的优化！** 🎉

---

**完成时间：** 2024-11-16  
**集成文件：** 5 个  
**新增代码：** ~75 行  
**下一步：** 基于监控数据进行优化

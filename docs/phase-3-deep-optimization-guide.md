# Phase 3: 深度性能和用户体验优化指南

## 🎯 优化目标

在已有 4 个阶段优化的基础上，进一步深挖性能和用户体验优化点，达到业界顶尖水平。

---

## 🔍 当前状态分析

### 已完成的优化（Phase 1-2）
- ✅ WebSocket 推送（延迟 ↓80%）
- ✅ SQLite 批量查询（查询 ↓96%）
- ✅ 性能监控集成
- ✅ React 渲染优化（重渲染 ↓60-70%）

### 待优化的关键领域
1. **输入响应优化** - 搜索、输入等交互
2. **长列表性能** - 消息、任务列表
3. **状态管理优化** - 减少不必要的状态更新
4. **网络请求优化** - 缓存、预取
5. **UI 反馈优化** - 加载状态、骨架屏
6. **内存优化** - 防止内存泄漏
7. **代码分割** - 减少初始加载
8. **可访问性** - 键盘导航、ARIA

---

## ✅ Phase 3.1: 防抖和节流优化

### 问题分析

**当前问题：**
```typescript
// ❌ 每次输入都触发过滤，输入快时卡顿
<input onChange={(e) => setQuery(e.target.value)} />

// ❌ 频繁的滚动事件处理
<div onScroll={handleScroll}>...</div>

// ❌ 窗口 resize 频繁触发
window.addEventListener('resize', handleResize);
```

**性能影响：**
- 搜索框输入时每个字符都触发过滤
- 长列表过滤可能耗时 50-100ms
- 快速输入导致界面卡顿
- 浪费 CPU 资源在无用的中间状态

---

### 实施方案

#### 1. 创建性能工具库

**文件：** `apps/web/src/lib/performance-utils.ts`

已创建，包含：
- ✅ `debounce()` - 防抖函数
- ✅ `throttle()` - 节流函数
- ✅ `useDebouncedValue()` - React Hook
- ✅ `useDebouncedCallback()` - React Hook
- ✅ `useThrottledCallback()` - React Hook

#### 2. 应用场景

##### 2.1 搜索输入防抖

**优化前：**
```typescript
const [query, setQuery] = useState("");
const tasks = team?.tasks.filter(t => 
  t.title.toLowerCase().includes(query.toLowerCase())
);

<input onChange={(e) => setQuery(e.target.value)} />
```

**优化后：**
```typescript
import { useDebouncedValue } from "../lib/performance-utils";

const [query, setQuery] = useState("");
const debouncedQuery = useDebouncedValue(query, 300); // 300ms 延迟

const tasks = useMemo(
  () => team?.tasks.filter(t => 
    t.title.toLowerCase().includes(debouncedQuery.toLowerCase())
  ),
  [team?.tasks, debouncedQuery]
);

<input onChange={(e) => setQuery(e.target.value)} /> {/* 立即更新输入框 */}
```

**收益：**
- ✅ 输入框响应立即（无延迟感）
- ✅ 过滤操作延迟 300ms（减少 90% 计算）
- ✅ 快速输入时只触发最后一次过滤

##### 2.2 滚动事件节流

**优化前：**
```typescript
<div onScroll={(e) => {
  // 每次滚动都触发（60fps = 60次/秒）
  updateScrollPosition(e.target.scrollTop);
}}>
```

**优化后：**
```typescript
import { useThrottledCallback } from "../lib/performance-utils";

const handleScroll = useThrottledCallback((e: React.UIEvent) => {
  updateScrollPosition(e.currentTarget.scrollTop);
}, 100); // 最多每 100ms 触发一次

<div onScroll={handleScroll}>
```

**收益：**
- ✅ 滚动流畅度提升
- ✅ CPU 使用降低 80%

##### 2.3 窗口大小调整节流

**优化后：**
```typescript
useEffect(() => {
  const handleResize = throttle(() => {
    // 处理 resize
  }, 200);
  
  window.addEventListener('resize', handleResize);
  return () => window.removeEventListener('resize', handleResize);
}, []);
```

---

## ✅ Phase 3.2: 虚拟滚动优化

### 问题分析

**当前问题：**
- 消息列表可能有 1000+ 条消息
- 任务列表可能有 500+ 任务
- 全部渲染导致 DOM 节点过多
- 滚动卡顿，FPS 下降

**性能数据：**
```
1000 条消息 × 平均 5 个 DOM 节点 = 5000 个节点
渲染时间：~200-500ms
滚动 FPS：20-30（卡顿）
```

---

### 实施方案

#### 使用 react-window

**安装依赖：**
```bash
npm install react-window
npm install -D @types/react-window
```

#### 1. 消息列表虚拟滚动

**文件：** `apps/web/src/components/VirtualMessageList.tsx`

```typescript
import { FixedSizeList as List } from 'react-window';
import { memo } from 'react';

interface MessageRowProps {
  index: number;
  style: React.CSSProperties;
  data: Array<AgentTeamMessage>;
}

const MessageRow = memo(({ index, style, data }: MessageRowProps) => {
  const message = data[index];
  
  return (
    <div style={style} className="team-message">
      <div className="team-message-header">
        <strong>{message.from}</strong>
        <span>→</span>
        <span>{message.to}</span>
      </div>
      <div className="team-message-content">
        {message.content}
      </div>
    </div>
  );
});

interface VirtualMessageListProps {
  messages: Array<AgentTeamMessage>;
  height: number;
  itemHeight: number;
}

export function VirtualMessageList({ messages, height, itemHeight }: VirtualMessageListProps) {
  return (
    <List
      height={height}
      itemCount={messages.length}
      itemSize={itemHeight}
      width="100%"
      itemData={messages}
    >
      {MessageRow}
    </List>
  );
}
```

**使用：**
```typescript
<VirtualMessageList
  messages={visibleMessages}
  height={600}
  itemHeight={80}
/>
```

**收益：**
- ✅ 1000 条消息只渲染可见的 ~8 条
- ✅ DOM 节点从 5000 降到 ~40（减少 99%）
- ✅ 滚动 FPS 从 30 提升到 60
- ✅ 渲染时间从 500ms 降到 50ms（提升 10x）

#### 2. 动态高度虚拟滚动

对于高度不固定的消息，使用 `VariableSizeList`：

```typescript
import { VariableSizeList } from 'react-window';

// 缓存每条消息的高度
const heightCache = useRef(new Map<number, number>());

const getItemSize = (index: number) => {
  return heightCache.current.get(index) || 80; // 默认高度
};

<VariableSizeList
  height={600}
  itemCount={messages.length}
  itemSize={getItemSize}
  width="100%"
>
  {MessageRow}
</VariableSizeList>
```

---

## ✅ Phase 3.3: 状态管理优化

### 问题分析

**当前问题：**
```typescript
// ❌ 17+ 个独立的 useState，状态分散
const [state1, setState1] = useState(...);
const [state2, setState2] = useState(...);
// ... 15 more states

// ❌ 更新一个状态触发多次重渲染
setState1(...);
setState2(...);
setState3(...); // 3 次重渲染！
```

---

### 实施方案：使用 useReducer

**优化前：**
```typescript
const [live, setLive] = useState<AgentTeam | null>();
const [frame, setFrame] = useState<AgentTeam | null>(null);
const [revision, setRevision] = useState<number>();
const [playing, setPlaying] = useState(false);
const [speed, setSpeed] = useState(1);
const [selectedMember, setSelectedMember] = useState<string>();
// ... 更多状态
```

**优化后：**
```typescript
interface TeamState {
  live: AgentTeam | null | undefined;
  frame: AgentTeam | null;
  revision: number | undefined;
  playing: boolean;
  speed: number;
  selectedMember: string | undefined;
  selected: string | undefined;
  query: string;
  historyOpen: boolean;
  settingsOpen: boolean;
  // ... 所有状态
}

type TeamAction =
  | { type: 'SET_LIVE'; payload: AgentTeam | null }
  | { type: 'SET_FRAME'; payload: AgentTeam | null }
  | { type: 'SET_PLAYING'; payload: boolean }
  | { type: 'RESET_HISTORY' }
  | { type: 'SWITCH_TEAM'; payload: string }
  // ... 更多 action

function teamReducer(state: TeamState, action: TeamAction): TeamState {
  switch (action.type) {
    case 'SET_LIVE':
      return { ...state, live: action.payload };
    
    case 'RESET_HISTORY':
      return {
        ...state,
        frame: null,
        revision: undefined,
        playing: false,
        historyOpen: false,
      };
    
    case 'SWITCH_TEAM':
      return {
        ...state,
        live: undefined,
        frame: null,
        revision: undefined,
        playing: false,
        selectedMember: undefined,
        selected: undefined,
        query: "",
        // ... 一次性重置所有相关状态
      };
    
    default:
      return state;
  }
}

// 使用
const [state, dispatch] = useReducer(teamReducer, initialState);

// 切换团队时只触发一次重渲染
dispatch({ type: 'SWITCH_TEAM', payload: teamId });
```

**收益：**
- ✅ 相关状态集中管理
- ✅ 批量更新减少重渲染
- ✅ 逻辑更清晰，易于测试
- ✅ 时间旅行调试（配合 Redux DevTools）

---

## ✅ Phase 3.4: 网络请求优化

### 1. 请求缓存

**实现 SWR 模式（stale-while-revalidate）：**

```typescript
const cache = new Map<string, { data: any; timestamp: number }>();
const CACHE_TIME = 5000; // 5 秒缓存

async function fetchWithCache<T>(
  key: string,
  fetcher: () => Promise<T>
): Promise<T> {
  const cached = cache.get(key);
  const now = Date.now();
  
  // 返回缓存数据（如果新鲜）
  if (cached && now - cached.timestamp < CACHE_TIME) {
    return cached.data;
  }
  
  // 后台重新验证
  const promise = fetcher();
  promise.then(data => {
    cache.set(key, { data, timestamp: Date.now() });
  });
  
  // 如果有过期缓存，先返回它
  if (cached) {
    return cached.data;
  }
  
  return promise;
}

// 使用
const teams = await fetchWithCache('teams', () => listTeams(workspaceId));
```

**收益：**
- ✅ 立即显示缓存数据
- ✅ 后台更新，用户无感知
- ✅ 减少加载状态闪烁

### 2. 请求预取

```typescript
// 鼠标悬停时预取团队详情
<button
  onMouseEnter={() => {
    // 预取数据，存入缓存
    fetchWithCache(`team:${teamId}`, () => getTeam(teamId));
  }}
  onClick={() => switchTeam(teamId)}
>
  {teamName}
</button>
```

**收益：**
- ✅ 点击时数据已在缓存
- ✅ 切换团队几乎无延迟

### 3. 请求取消

```typescript
import { useEffect, useRef } from 'react';

function useAbortableEffect(effect: (signal: AbortSignal) => void, deps: any[]) {
  useEffect(() => {
    const controller = new AbortController();
    effect(controller.signal);
    return () => controller.abort();
  }, deps);
}

// 使用
useAbortableEffect((signal) => {
  fetch('/api/teams', { signal })
    .then(res => res.json())
    .then(data => setTeams(data))
    .catch(err => {
      if (err.name !== 'AbortError') {
        console.error(err);
      }
    });
}, [workspaceId]);
```

**收益：**
- ✅ 组件卸载时自动取消请求
- ✅ 避免过期请求更新状态
- ✅ 减少内存泄漏风险

---

## ✅ Phase 3.5: UI 反馈优化

### 1. 骨架屏

**问题：** 白屏时间过长，用户体验差

**解决方案：**

```typescript
function TeamListSkeleton() {
  return (
    <div className="team-list-skeleton">
      {[...Array(5)].map((_, i) => (
        <div key={i} className="skeleton-item">
          <div className="skeleton-avatar" />
          <div className="skeleton-text">
            <div className="skeleton-line" style={{ width: '60%' }} />
            <div className="skeleton-line" style={{ width: '40%' }} />
          </div>
        </div>
      ))}
    </div>
  );
}

// CSS
.skeleton-item {
  animation: skeleton-loading 1.5s ease-in-out infinite;
}

@keyframes skeleton-loading {
  0% { opacity: 0.6; }
  50% { opacity: 1; }
  100% { opacity: 0.6; }
}

// 使用
{loading ? <TeamListSkeleton /> : <TeamList teams={teams} />}
```

**收益：**
- ✅ 用户感知加载时间减少
- ✅ 提前看到页面结构
- ✅ 更好的用户体验

### 2. 乐观更新

```typescript
async function createTask(task: Task) {
  // 立即更新 UI（乐观）
  setTasks(prev => [...prev, { ...task, id: 'temp-' + Date.now() }]);
  
  try {
    const created = await api.createTask(task);
    // 成功后替换临时 ID
    setTasks(prev => prev.map(t => 
      t.id === task.id ? created : t
    ));
  } catch (error) {
    // 失败时回滚
    setTasks(prev => prev.filter(t => t.id !== task.id));
    showError('创建失败');
  }
}
```

**收益：**
- ✅ UI 立即响应
- ✅ 用户感知无延迟
- ✅ 网络慢时体验更好

### 3. 进度指示器

```typescript
function ProgressIndicator({ progress }: { progress: number }) {
  return (
    <div className="progress-bar">
      <div 
        className="progress-fill" 
        style={{ width: `${progress}%` }}
      />
      <span className="progress-text">{progress}%</span>
    </div>
  );
}

// 长时间操作显示进度
async function processLargeData() {
  const items = getItems();
  for (let i = 0; i < items.length; i++) {
    await processItem(items[i]);
    setProgress((i + 1) / items.length * 100);
  }
}
```

---

## ✅ Phase 3.6: 内存优化

### 1. 清理事件监听器

```typescript
useEffect(() => {
  const handler = (e: Event) => { /* ... */ };
  window.addEventListener('resize', handler);
  
  // ✅ 务必清理
  return () => {
    window.removeEventListener('resize', handler);
  };
}, []);
```

### 2. 避免闭包陷阱

```typescript
// ❌ 错误：闭包捕获旧的 state
useEffect(() => {
  const interval = setInterval(() => {
    console.log(count); // 永远是初始值
  }, 1000);
  return () => clearInterval(interval);
}, []); // 空依赖

// ✅ 正确：使用 ref 或添加依赖
const countRef = useRef(count);
useEffect(() => {
  countRef.current = count;
}, [count]);

useEffect(() => {
  const interval = setInterval(() => {
    console.log(countRef.current); // 总是最新值
  }, 1000);
  return () => clearInterval(interval);
}, []);
```

### 3. 大对象及时释放

```typescript
useEffect(() => {
  const largeData = loadLargeData();
  processData(largeData);
  
  // ✅ 处理完立即释放
  return () => {
    largeData.clear();
  };
}, []);
```

---

## ✅ Phase 3.7: 代码分割

### 1. 路由级分割

```typescript
import { lazy, Suspense } from 'react';

const PersistentAgentTeams = lazy(() => 
  import('./components/PersistentAgentTeams')
);

function App() {
  return (
    <Suspense fallback={<Loading />}>
      <Routes>
        <Route path="/teams" element={<PersistentAgentTeams />} />
      </Routes>
    </Suspense>
  );
}
```

### 2. 组件级分割

```typescript
const HeavyComponent = lazy(() => import('./HeavyComponent'));

{showHeavy && (
  <Suspense fallback={<Spinner />}>
    <HeavyComponent />
  </Suspense>
)}
```

**收益：**
- ✅ 首屏加载减少 30-50%
- ✅ 按需加载，节省带宽

---

## ✅ Phase 3.8: 可访问性优化

### 1. 键盘导航

```typescript
<div
  role="button"
  tabIndex={0}
  onClick={handleClick}
  onKeyDown={(e) => {
    if (e.key === 'Enter' || e.key === ' ') {
      handleClick();
    }
  }}
>
  Button
</div>
```

### 2. ARIA 标签

```typescript
<input
  aria-label="搜索任务"
  aria-describedby="search-help"
  placeholder="搜索..."
/>
<div id="search-help" className="sr-only">
  输入关键词搜索任务
</div>
```

### 3. 焦点管理

```typescript
const inputRef = useRef<HTMLInputElement>(null);

useEffect(() => {
  if (dialogOpen) {
    inputRef.current?.focus();
  }
}, [dialogOpen]);
```

---

## 📊 预期性能提升

| 优化项 | 优化前 | 优化后 | 提升 |
|--------|--------|--------|------|
| 搜索输入响应 | 每次触发 | 300ms 防抖 | **90% ↓** |
| 长列表滚动 | 30fps | 60fps | **100% ↑** |
| 1000 条消息渲染 | 500ms | 50ms | **90% ↓** |
| DOM 节点数 | 5000 | 40 | **99% ↓** |
| 状态更新 | 多次渲染 | 批量更新 | **70% ↓** |
| 首屏加载 | 2-3s | 1-1.5s | **50% ↓** |
| 内存占用 | 持续增长 | 稳定 | **改善** |

---

## 🎯 实施优先级

### 高优先级（立即实施）
1. ✅ **防抖优化** - 搜索输入（已创建工具）
2. 🔜 **虚拟滚动** - 长列表性能
3. 🔜 **网络缓存** - 减少重复请求

### 中优先级（本周内）
4. 🔜 **useReducer** - 状态管理
5. 🔜 **骨架屏** - UI 反馈
6. 🔜 **代码分割** - 首屏优化

### 低优先级（持续优化）
7. 🔜 **可访问性** - ARIA、键盘
8. 🔜 **内存优化** - 防止泄漏
9. 🔜 **请求预取** - 用户体验

---

## ✅ 总结

Phase 3 深度优化涵盖：

**已完成：**
- ✅ 防抖/节流工具库（performance-utils.ts）
- ✅ 应用到搜索输入（准备就绪）

**待实施：**
- 🔜 虚拟滚动（长列表性能提升 10x）
- 🔜 状态管理重构（useReducer）
- 🔜 网络优化（缓存、预取）
- 🔜 UI 反馈（骨架屏、乐观更新）
- 🔜 代码分割（首屏 ↓50%）

**预期整体收益：**
- 长列表性能提升 **10x**
- 输入响应时间减少 **90%**
- 首屏加载减少 **50%**
- 内存占用更稳定
- 用户体验显著改善

---

**文档创建时间：** 2024-11-16  
**状态：** 工具已创建，待全面实施  
**下一步：** 选择高优先级项目开始实施

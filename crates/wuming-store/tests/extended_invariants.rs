use chrono::{Duration, Utc};
use serde_json::json;
use tempfile::tempdir;
use wuming_protocol::{ApprovalPolicy, GoalPlanStep, MemoryLifecycle, SandboxPolicy};
use wuming_store::Store;

#[test]
fn idempotency_depth_dag_automation_and_memory_invariants() {
    let data = tempdir().unwrap();
    let ws_dir = tempdir().unwrap();
    let (store, _) = Store::open(data.path()).unwrap();
    let ws = store.ensure_workspace(ws_dir.path(), Some("inv")).unwrap();
    let model = store.get_default_model().unwrap();
    let root = store
        .create_session(
            &ws.id,
            Some("根会话"),
            &model.id,
            SandboxPolicy::WorkspaceWrite,
            ApprovalPolicy::OnRisk,
        )
        .unwrap();

    // 1. Idempotency deduplication & payload mismatch rejection
    let cached_val = json!({ "session": root.id });
    store
        .save_idempotency("key-1", "hash-a", &cached_val)
        .unwrap();
    assert_eq!(
        store.lookup_idempotency("key-1", "hash-a").unwrap(),
        Some(cached_val)
    );
    assert!(store.lookup_idempotency("key-1", "hash-DIFFERENT").is_err());

    // 2. Subagent 3-level depth limit enforced
    let c1 = store.create_child_session(&root.id, "L1", Some(1.0)).unwrap();
    assert_eq!(c1.depth, 1);
    let c2 = store.create_child_session(&c1.id, "L2", None).unwrap();
    assert_eq!(c2.depth, 2);
    let c3 = store.create_child_session(&c2.id, "L3", None).unwrap();
    assert_eq!(c3.depth, 3);
    assert!(store.create_child_session(&c3.id, "L4-must-fail", None).is_err());

    // 3. Goal DAG cycle detection rejects cycles
    let cyclic = store.create_goal(
        &root.id,
        &ws.id,
        "cyclic",
        "bad",
        vec![],
        1,
        vec![
            GoalPlanStep {
                id: "a".into(),
                title: "A".into(),
                objective: "A".into(),
                depends_on: vec!["b".into()],
                success_criteria: vec![],
            },
            GoalPlanStep {
                id: "b".into(),
                title: "B".into(),
                objective: "B".into(),
                depends_on: vec!["a".into()],
                success_criteria: vec![],
            },
        ],
    );
    assert!(cyclic.is_err());

    // 4. Automation atomic claim + missed-interval coalescing
    let past = Utc::now() - Duration::minutes(35);
    let auto = store
        .create_automation(&root.id, &ws.id, "巡检", "跑测试", Some(10), past)
        .unwrap();
    let now = Utc::now();
    let claimed = store.claim_due_automations(now).unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, auto.id);
    // Second immediate claim yields 0 (coalesced to future slot, no replay storm!)
    assert!(store.claim_due_automations(now).unwrap().is_empty());

    // 5. Memory lifecycle: retain survives supersession; forget physically nulls body
    let m1 = store
        .save_memory(&root.id, "manual", "重要架构决定", "d1", 2, 1, 2)
        .unwrap();
    let m1 = store.manage_memory(&m1.id, "promote").unwrap();
    assert_eq!(m1.lifecycle, MemoryLifecycle::Retained);

    let m2 = store
        .save_memory(&root.id, "auto", "中间记录", "d2", 4, 1, 4)
        .unwrap();
    let _m3 = store
        .save_memory(&root.id, "auto", "最新总结", "d3", 6, 1, 6)
        .unwrap();

    // m1 (retained) and m3 (active) remain active; m2 was superseded
    let active = store.list_memories(&root.id, false).unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0].id, m1.id);
    assert!(active.iter().all(|m| m.id != m2.id));

    let forgotten = store.manage_memory(&m1.id, "forget").unwrap();
    assert_eq!(forgotten.lifecycle, MemoryLifecycle::Forgotten);
    assert!(forgotten.summary.is_none());
}

//! `wuming-pi-dive` (`pi-dive`): 100% pure-Rust voice + screen desktop agent
//! with full Freefall parity for Windows and macOS.
//!
//! Talk, it clicks — with any model (OpenAI, Anthropic, Gemini, OpenRouter, DeepSeek,
//! Ollama/LM Studio/vLLM local models, or zero-key offline Demo), four operating modes
//! (Dry-run, Background, Drive, Guide), transparent visual companion & drawing overlay,
//! strict privacy & password-manager blackout, Esc-twice kill switch, and built-in MCP server.

pub mod audio;
pub mod brain;
pub mod clock;
pub mod commands;
pub mod decider;
pub mod done_check;
pub mod draw;
pub mod edge_tts;
pub mod elements;
pub mod frame_gate;
pub mod instant;
pub mod keys;
pub mod links;
pub mod live;
pub mod live_echo;
pub mod mac_core;
pub mod mcp_server;
pub mod named_press;
pub mod notes_routines;
pub mod open_sites;
pub mod platform;
pub mod pointer_lease;
pub mod privacy;
pub mod prompt;
pub mod protocol;
pub mod providers;
pub mod readback;
pub mod recover;
pub mod redraw;
pub mod safety;
pub mod sayhand_frame;
pub mod sayhand_phrases;
pub mod settle;
pub mod task_queue;
pub mod vision_crops;
pub mod win_core;

pub use brain::{PiDiveEvent, PiDiveRuntime, PiDiveSettings};
pub use clock::{ActionClock, ClockRecorder};
pub use commands::{Command, CoordinateSpace, LineParser, Parsed};
pub use decider::{DecisionAnswer, DecisionKind, DecisionQuestion, LocalDecider};
pub use draw::DrawShape;
pub use elements::ElementTable;
pub use mcp_server::{call_pi_dive_tool, handle_mcp_jsonrpc, mcp_tool_definitions, serve_mcp_stdio};
pub use notes_routines::{AppNotesStore, RoutineStep, RoutinesStore, SavedRoutine};
pub use platform::{
    create_native_backend, CapturedFrame, DesktopBackend, FakeDesktopBackend, OverlaySnapshot,
    PermissionStatus, PlatformDiagnostics,
};
pub use protocol::{AxElement, CompanionVisualState, ConfirmRequest, DisplayInfo, Mode, Platform, TaskRecord};
pub use safety::{SafetyAction, SafetyGate, SafetyVerdict};

#[cfg(test)]
mod integration_tests {
    use super::*;
    #[cfg(target_os = "windows")]
    use crate::commands::parse_line;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::TempDir;
    use wuming_ai::AiClient;

    #[tokio::test]
    async fn end_to_end_demo_dry_run_guide_and_mcp_parity() {
        let dir = TempDir::new().unwrap();
        let fake = Arc::new(FakeDesktopBackend::new());
        let rt = PiDiveRuntime::with_backend(dir.path(), AiClient::new(), fake.clone());

        // 1. Observe works and returns JPEG + elements
        let (frame, elements, meta) = rt.observe().unwrap();
        assert_eq!(frame.width, 1280);
        assert_eq!(elements.elements.len(), 3);
        assert!(meta["jpeg"].as_str().unwrap().len() > 20);

        // 2. Instant local command executes without LLM or API key in DryRun
        let task = rt
            .start_task("scroll down".into(), Some(Mode::DryRun), Some("fake:demo".into()), None)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let done_task = rt.get_task(task.id).unwrap();
        assert_eq!(done_task.state, "done");
        assert!(done_task.steps.iter().any(|st| st.contains("本地即时口令")));
        let summary = done_task.summary.unwrap_or_default();
        assert!(!summary.is_empty());
        assert!(!summary.contains("本地即时口令"));
        assert!(!summary.contains("ok ("));

        // 3. Guide mode draws on overlay and refuses acting commands
        let guide_res = rt
            .act_lines(&["click 100 100".into()], Some(Mode::Guide))
            .await
            .unwrap();
        assert!(guide_res[0].starts_with("denied:"));

        let draw_res = rt
            .act_lines(&["circle 200 200 32 color=orange".into()], Some(Mode::Guide))
            .await
            .unwrap();
        assert!(draw_res[0].starts_with("overlay:"));
        assert_eq!(fake.overlay.lock().unwrap().shapes.len(), 1);

        // 4. Drive mode refuses without explicit consent
        assert!(rt.set_mode(Mode::Drive, None).is_err());
        assert!(rt.set_mode(Mode::Drive, Some(true)).is_ok());

        // 5. MCP JSON-RPC lists all 9 tools and handles pi_dive_observe & pi_dive_stop
        let list_resp = handle_mcp_jsonrpc(&rt, &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
        assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 9);

        let stop_resp = handle_mcp_jsonrpc(
            &rt,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"pi_dive_stop","arguments":{}}}),
        )
        .await;
        assert_eq!(stop_resp["result"]["isError"], false);

        // 6. App notes and saved routines persist cleanly
        let notes = rt.add_app_note("Mail", "Sign with Best, Sam").unwrap();
        assert_eq!(notes.notes_for(Some("mail")).len(), 1);

        // 7. Observe emits Freefall FrameGate fields (`changed`, `changed_rect`)
        assert_eq!(meta["changed"], json!(true));
        assert!(meta["changed_rect"].is_array());

        // 8. `copy X Y W H` allowed in DryRun and denied in Guide
        let copy_dry = rt
            .act_lines(&["copy 10 10 100 80".into()], Some(Mode::DryRun))
            .await
            .unwrap();
        assert!(copy_dry[0].starts_with("ok (dry-run"));
        let copy_guide = rt
            .act_lines(&["copy 10 10 100 80".into()], Some(Mode::Guide))
            .await
            .unwrap();
        assert!(copy_guide[0].starts_with("denied:"));

        // 9. `open_again` 30-second duplicate URL guard stops spamming the same link
        let _ = rt.set_enabled(true, Some(vec!["local".into()]));
        let open1 = rt
            .act_lines(
                &["open \"https://example.com/news\"".into()],
                Some(Mode::Background),
            )
            .await
            .unwrap();
        assert!(open1[0].starts_with("ok ("));
        let open2 = rt
            .act_lines(
                &["open \"https://example.com/news\"".into()],
                Some(Mode::Background),
            )
            .await
            .unwrap();
        assert!(open2[0].contains("already_opened"));
    }

    #[tokio::test]
    async fn freefall_parity_named_press_task_queue_readback_and_prompt_space() {
        let dir = TempDir::new().unwrap();
        let fake = Arc::new(FakeDesktopBackend::new());
        let rt = PiDiveRuntime::with_backend(dir.path(), AiClient::new(), fake.clone());
        let _ = rt.set_enabled(true, Some(vec!["local".into()]));

        // 1. `press "Search"` cleanly refuses when ambiguous (`#1 field` vs `#2 button`),
        //    `press button "Search"` disambiguates by role to `#2`, and `press "Password"` refuses password fields!
        let ambig = rt
            .act_lines(&[r#"press "Search""#.into()], Some(Mode::DryRun))
            .await
            .unwrap();
        assert!(ambig[0].contains("2 controls are called"), "got {ambig:?}");

        let by_role = rt
            .act_lines(&[r#"press button "Search""#.into()], Some(Mode::DryRun))
            .await
            .unwrap();
        assert!(by_role[0].starts_with("ok ("), "expected ok for press button \"Search\", got {by_role:?}");

        let pw_refused = rt
            .act_lines(&[r#"press "Password""#.into()], Some(Mode::DryRun))
            .await
            .unwrap();
        assert!(pw_refused[0].contains("password"), "expected password refusal, got {pw_refused:?}");

        // 2. Instant named-control 1ms press (`press Save`) works without LLM on a unique visible button!
        fake.elements.lock().unwrap().push(AxElement {
            n: Some(4),
            role: "button".into(),
            title: Some("Save".into()),
            x: 520,
            y: 60,
            w: 80,
            h: 36,
            ..Default::default()
        });
        let _ = rt.observe().unwrap();
        let t_named = rt
            .start_task("press Save".into(), Some(Mode::DryRun), Some("fake:demo".into()), None)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let done_named = rt.get_task(t_named.id).unwrap();
        assert_eq!(done_named.state, "done");
        assert!(done_named.steps.iter().any(|st| st.contains("本地即时口令")));

        // 3. Multi-task checklist queue runs sequential items & skips already-checked items
        let t_all_checked = rt
            .start_task(
                "- [x] scroll down\n- [x] scroll up".into(),
                Some(Mode::DryRun),
                Some("fake:demo".into()),
                None,
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let done_checked = rt.get_task(t_all_checked.id).unwrap();
        assert_eq!(done_checked.state, "done");
        assert_eq!(done_checked.summary.as_deref(), Some(task_queue::ALL_CHECKED));

        let t_queue = rt
            .start_task(
                "Tasks:\n1. scroll down\n2. scroll up".into(),
                Some(Mode::DryRun),
                Some("fake:demo".into()),
                None,
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(160)).await;
        let done_queue = rt.get_task(t_queue.id).unwrap();
        assert_eq!(done_queue.state, "done");
        assert!(
            done_queue.summary.as_deref().unwrap_or("").contains("2/2"),
            "expected 2/2 list report, got {:?}",
            done_queue.summary
        );

        // 4. `perStepReadback` setting updates and persists cleanly
        let st0 = rt.status_json();
        assert_eq!(st0["settings"]["perStepReadback"], json!(true));
        let updated = rt
            .update_settings(json!({ "perStepReadback": false }))
            .unwrap();
        assert!(!updated.per_step_readback);
        let updated2 = rt
            .update_settings(json!({ "perStepReadback": true }))
            .unwrap();
        assert!(updated2.per_step_readback);

        // 5. Coordinate-space-matched UIA prompt formatting + open layers first + focused marker
        let (_, elements, _) = rt.observe().unwrap();
        let norm_prompt = elements.format_for_prompt_in_space(20, CoordinateSpace::Norm1000);
        assert!(norm_prompt.contains("@("));
        let px_prompt = elements.format_for_prompt_in_space(20, CoordinateSpace::Pixels);
        assert!(px_prompt.contains("@("));
        assert_ne!(norm_prompt, px_prompt);

        // 6. HiDPI `pointer_in_frame` maps global coordinates accurately into scaled frame pixels
        let mapped = instant::pointer_in_frame(960.0, 540.0, [0.0, 0.0, 1920.0, 1080.0], [1088, 612]).unwrap();
        assert_eq!(mapped, (544, 306));
        assert!(instant::pointer_in_frame(-10.0, 50.0, [0.0, 0.0, 1920.0, 1080.0], [1088, 612]).is_none());

        // 7. Curated `open_sites` fallback resolves English & Chinese roots
        assert_eq!(instant::fallback_site_for_open("github"), Some("https://github.com"));
        assert_eq!(instant::fallback_site_for_open("B站"), Some("https://www.bilibili.com"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_native_backend_capture_and_uia_smoke() {
        let backend = platform::windows::WindowsDesktopBackend::new();
        let displays = backend.displays();
        assert!(!displays.is_empty());
        let diag = backend.diagnose();
        assert_eq!(diag.platform, "windows");
        assert!(diag.native_supported);
        let wins = backend.list_windows();
        // Own test process must never appear in external window list
        let my_pid = std::process::id();
        assert!(wins.iter().all(|w| w.owner.pid != my_pid));
        // Real screen capture (WGC or GDI fallback) + FrameGate 256x160 diff
        let scope = privacy::CaptureScope::FullScreen { display: 1 };
        let f1 = backend.capture_frame(&scope, 1, true, 1280).expect("capture frame 1");
        assert!(f1.width > 0 && f1.height > 0);
        assert!(f1.jpeg_bytes.len() > 1000);
        assert!(f1.changed);
        // Live UIA single-trip BuildCache element read
        let table = backend.read_elements(None, f1.region, [f1.width, f1.height], f1.seq);
        assert_eq!(table.frame_seq, f1.seq);
        // Windows Background mode explicitly refuses modifier shortcuts (Freefall parity)
        let parsed = match parse_line("press ctrl+l", 1280, 720, CoordinateSpace::Pixels, None, 0).unwrap() {
            Parsed::Command(c) => c,
            _ => panic!("expected press ctrl+l"),
        };
        let bg_err = backend
            .execute_command(&parsed, Mode::Background, None, f1.region, [f1.width, f1.height], None, false)
            .unwrap_err();
        assert!(
            bg_err.contains("drive mode") || bg_err.contains("no_target_app"),
            "unexpected Windows Background ctrl+l result: {bg_err}"
        );
    }
}

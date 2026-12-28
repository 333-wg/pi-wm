use std::fs;
use std::process::Command;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use wuming_sandbox::{docker, git, terminal};

#[tokio::test]
async fn real_git_repo_status_and_working_staged_diffs() {
    let dir = tempdir().unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("git must be installed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init"]);
    // Empty repo before first commit should still report a clean branch name
    let empty_status = git::git_status(dir.path()).await.unwrap();
    assert!(empty_status.is_repo);
    let b = empty_status.branch.expect("branch name");
    assert!(!b.starts_with("No commits yet on "), "unexpected raw branch: {b}");
    assert!(!b.starts_with("Initial commit on "), "unexpected raw branch: {b}");

    run_git(&["config", "user.name", "Wuming Test"]);
    run_git(&["config", "user.email", "test@wuming.local"]);

    fs::write(dir.path().join("a.txt"), "line1\nline2\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-m", "initial"]);

    // Modify working tree and add staged file
    fs::write(dir.path().join("a.txt"), "line1\nline2-edited\n").unwrap();
    fs::write(dir.path().join("b.txt"), "staged-content\n").unwrap();
    run_git(&["add", "b.txt"]);

    let status = git::git_status(dir.path()).await.unwrap();
    assert!(status.is_repo);
    assert!(status.branch.is_some());
    assert!(status.changes.iter().any(|c| c.path == "a.txt"));
    assert!(status.changes.iter().any(|c| c.path == "b.txt"));

    let wt_diff = git::git_diff(dir.path(), false, None).await.unwrap();
    assert!(wt_diff.contains("line2-edited"));

    let staged_diff = git::git_diff(dir.path(), true, None).await.unwrap();
    assert!(staged_diff.contains("staged-content"));
}

#[test]
fn ansi_stripper_removes_csi_and_osc_cleanly() {
    let raw = "\x1b]0;PowerShell\x07\x1b[32mHello\x1b[0m \x1b[1;34mRust\x1b[0m\r\n";
    let clean = terminal::strip_ansi_codes(raw);
    assert_eq!(clean, "Hello Rust\n");
}

#[tokio::test]
async fn docker_sandbox_fails_closed_without_host_fallback() {
    let dir = tempdir().unwrap();
    // Empty image must be rejected
    let res = docker::exec_in_docker(dir.path(), "", "echo hi", 5, CancellationToken::new()).await;
    assert!(res.is_err());
}

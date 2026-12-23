#![cfg(windows)]

use std::path::Path;

use aionui_ai_agent::handoff_guard::{HandoffPathScope, verify_handoff_file};
use aionui_api_types::ContextResetDiagnostic;

#[tokio::test]
async fn handoff_rejects_windows_junction_and_directory_escape() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("note.md"), "outside").unwrap();
    let link = workspace.join("outside-link");

    let mut command = aionui_runtime::Builder::clean_cli("cmd.exe");
    command.args(["/d", "/c", "mklink", "/J"]).arg(&link).arg(&outside);
    let output = command.output().await.unwrap();
    assert!(
        output.status.success(),
        "junction fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let scope = || HandoffPathScope::ConversationWorkspace(&workspace);
    assert_eq!(
        verify_handoff_file(Path::new("outside-link/note.md"), scope()).unwrap_err(),
        ContextResetDiagnostic::HandoffPathOutsideAllowedRoots,
    );
    assert_eq!(
        verify_handoff_file(Path::new("outside-link"), scope()).unwrap_err(),
        ContextResetDiagnostic::HandoffPathReparsePoint,
    );
}

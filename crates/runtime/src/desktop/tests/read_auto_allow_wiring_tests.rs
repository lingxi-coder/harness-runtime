/// File tools must use the same live session gate as request assembly.
#[test]
fn file_tools_use_session_permission_gate() {
    let code = code_only(include_str!("../assembly.rs"));
    assert!(code.contains("permission_gate: Some(perms.clone())"));
    assert!(!code.contains("set_read_auto_allow_probe("));
}

/// The strip itself, pinned: without this the test above cannot tell a live
/// publication from a commented-out one.
#[test]
fn the_strip_removes_comment_lines_and_keeps_code() {
    let stripped = code_only("    // set_x(1);\n    set_x(2);\n/// set_x(3);\n");
    assert!(
        !stripped.contains("set_x(1)"),
        "a `//` line must be stripped"
    );
    assert!(
        !stripped.contains("set_x(3)"),
        "a `///` line must be stripped"
    );
    assert!(stripped.contains("set_x(2)"), "real code must survive");
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

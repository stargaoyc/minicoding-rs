#![allow(clippy::pedantic)]
use super::*;

#[test]
fn input_state_insert_and_backspace() {
    let mut s = InputState::default();
    s.insert_char('你');
    s.insert_char('好');
    assert_eq!(s.buffer, "你好");
    assert_eq!(s.cursor, 6); // 2 个中文字符 = 6 字节
    s.backspace();
    assert_eq!(s.buffer, "你");
    assert_eq!(s.cursor, 3);
}

#[test]
fn input_state_cursor_movement() {
    let mut s = InputState::default();
    s.insert_char('a');
    s.insert_char('b');
    s.insert_char('c');
    assert_eq!(s.cursor, 3);
    s.cursor_left();
    assert_eq!(s.cursor, 2);
    s.cursor_left();
    assert_eq!(s.cursor, 1);
    s.cursor_right();
    assert_eq!(s.cursor, 2);
    s.cursor_home();
    assert_eq!(s.cursor, 0);
    s.cursor_end();
    assert_eq!(s.cursor, 3);
}

#[test]
fn input_state_submit_records_history() {
    let mut s = InputState::default();
    s.insert_char('h');
    s.insert_char('i');
    let text = s.submit();
    assert_eq!(text.as_deref(), Some("hi"));
    assert!(s.buffer.is_empty(), "expected empty: s.buffer");
    assert_eq!(s.history, vec!["hi".to_string()]);
    // 重复内容不重复记录
    s.insert_char('h');
    s.insert_char('i');
    s.submit();
    assert_eq!(s.history.len(), 1);
}

#[test]
fn input_state_submit_empty_returns_none() {
    let mut s = InputState::default();
    s.insert_char(' ');
    assert!(s.submit().is_none());
}

#[test]
fn input_state_history_navigation() {
    let mut s = InputState {
        buffer: "first".to_string(),
        cursor: 5,
        history: Vec::new(),
        history_idx: None,
    };
    s.submit();
    s.buffer = "second".to_string();
    s.cursor = 6;
    s.submit();
    assert_eq!(s.history.len(), 2);
    // 从空缓冲按上 → 最近一条
    s.history_prev();
    assert_eq!(s.buffer, "second");
    s.history_prev();
    assert_eq!(s.buffer, "first");
    s.history_next();
    assert_eq!(s.buffer, "second");
    s.history_next();
    assert!(s.buffer.is_empty(), "expected empty: s.buffer");
}

#[test]
fn input_state_cursor_col_counts_chars_not_bytes() {
    let mut s = InputState::default();
    s.insert_char('a');
    s.insert_char('中');
    s.insert_char('b');
    // 光标在末尾：3 个字符
    assert_eq!(s.cursor_col(), 3);
    s.cursor_left();
    assert_eq!(s.cursor_col(), 2);
}

/// 构造无 Runtime 依赖的 App（斜杠命令为纯 UI 路径，无需桥接在位）。
fn make_app() -> App {
    let (ui_tx, _ui_rx) = mpsc::channel::<UiCommand>(16);
    App::new(ui_tx, Vec::new(), "test-session".to_string())
}

/// 模拟键入文本后回车提交。
fn type_and_submit(app: &mut App, text: &str) {
    for c in text.chars() {
        app.input.insert_char(c);
    }
    app.submit_input();
}

#[test]
fn slash_help_pushes_system_help_lines() {
    let mut app = make_app();
    type_and_submit(&mut app, "/help");
    assert!(
        app.lines
            .iter()
            .any(|l| matches!(l, ChatLine::System(s) if s.contains("/clear"))),
        "帮助应含 /clear 条目: {:?}",
        app.lines
    );
    assert!(!app.is_turning);
}

#[test]
fn slash_unknown_command_shows_hint() {
    let mut app = make_app();
    type_and_submit(&mut app, "/frobnicate");
    assert!(
        app.lines.iter().any(|l| matches!(
            l,
            ChatLine::System(s) if s.contains("未知命令: /frobnicate")
        )),
        "应有未知命令提示: {:?}",
        app.lines
    );
    assert!(!app.is_turning);
}

#[test]
fn slash_clear_empties_chat_lines_only() {
    let mut app = make_app();
    type_and_submit(&mut app, "/help");
    assert!(!app.lines.is_empty());
    type_and_submit(&mut app, "/clear");
    assert!(app.lines.is_empty(), "clear 应清空聊天区: {:?}", app.lines);
    assert!(!app.is_turning, "clear 不启动 turn");
}

#[test]
fn slash_runtime_commands_dispatch_to_bridge() {
    let mut app = make_app();
    for raw in ["/tokens", "/status", "/model gpt-x", "/plan", "/undo 2"] {
        type_and_submit(&mut app, raw);
    }
    let degraded = app
        .lines
        .iter()
        .filter(|l| matches!(l, ChatLine::System(s) if s.contains("当前版本 TUI 暂不支持")))
        .count();
    assert_eq!(degraded, 0, "斜杠命令不再降级为暂不支持: {:?}", app.lines);
    assert!(!app.is_turning);
}

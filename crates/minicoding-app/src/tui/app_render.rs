//! `App` 终端渲染方法（自 `tui/app.rs` 拆分）。

use super::{
    App, Block, Borders, Color, Constraint, Frame, Layout, Line, Modifier, PanelMode, Paragraph,
    PendingPermission, PromptOption, Rect, Span, Style, Wrap,
};

impl App {
    /// 渲染到 frame。
    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let main_chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(3),
        ])
        .split(area);

        self.render_titlebar(frame, main_chunks[0]);

        let middle = main_chunks[1];
        if self.sidebar_visible {
            let middle_chunks =
                Layout::horizontal([Constraint::Length(24), Constraint::Min(1)]).split(middle);
            crate::tui::view::sidebar::render_sidebar(
                frame,
                middle_chunks[0],
                &self.sessions,
                &self.current_session_id,
                &mut self.sidebar_state,
            );
            self.render_chat_with_panel(frame, middle_chunks[1]);
        } else {
            self.render_chat_with_panel(frame, middle);
        }

        self.render_input(frame, main_chunks[2]);

        if let Some(pending) = &self.pending_permission {
            Self::render_permission_popup(frame, area, pending);
        }
    }

    fn render_chat_with_panel(&mut self, frame: &mut Frame, area: Rect) {
        match self.panel_mode {
            PanelMode::Off => {
                crate::tui::view::chat::render_chat(
                    frame,
                    area,
                    &self.lines,
                    &self.streaming,
                    &self.reasoning,
                    self.scroll_offset,
                );
            }
            PanelMode::Tool => {
                let chunks =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(8)]).split(area);
                crate::tui::view::chat::render_chat(
                    frame,
                    chunks[0],
                    &self.lines,
                    &self.streaming,
                    &self.reasoning,
                    self.scroll_offset,
                );
                crate::tui::view::tool_panel::render_tool_panel(frame, chunks[1], &self.lines);
            }
            PanelMode::Task => {
                let chunks =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(8)]).split(area);
                crate::tui::view::chat::render_chat(
                    frame,
                    chunks[0],
                    &self.lines,
                    &self.streaming,
                    &self.reasoning,
                    self.scroll_offset,
                );
                crate::tui::view::task_panel::render_task_panel(
                    frame,
                    chunks[1],
                    &self.tasks,
                    &mut self.task_panel_state,
                    &self.theme,
                );
            }
        }
    }

    fn render_titlebar(&self, frame: &mut Frame, area: Rect) {
        let indicator = if self.is_turning {
            "● 生成中"
        } else {
            "○ 就绪"
        };
        let indicator_color = if self.is_turning {
            Color::Yellow
        } else {
            Color::Green
        };
        let session_short: String = if self.current_session_id.len() >= 8 {
            self.current_session_id[..8].to_string()
        } else {
            self.current_session_id.clone()
        };
        #[allow(clippy::cast_precision_loss)]
        let cost_usd = (self.cost_usd_micros as f64) / 1_000_000.0;
        let cache_pct = f64::from(self.cache_hit_pct_x10) / 10.0;
        let telemetry_badge = format!("[${cost_usd:.4} | cache {cache_pct:.0}%] ");
        let title = Line::from(vec![
            Span::styled(
                " minicoding-tui ",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(indicator, Style::default().fg(indicator_color)),
            Span::raw("  "),
            Span::styled(
                format!("[{session_short}] "),
                Style::default().fg(Color::Blue),
            ),
            Span::styled(telemetry_badge, Style::default().fg(Color::Cyan)),
            Span::styled(
                self.status_msg.as_str(),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw("  "),
            Span::styled(
                "[F2 会话] [F3 工具] [Ctrl+T 任务] [F4 主题]",
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        let block = Block::default().style(Style::default().bg(Color::Black));
        let para = Paragraph::new(title).block(block);
        frame.render_widget(para, area);
    }

    fn render_input(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(" 输入（Enter 发送 / ↑↓ 历史 / F2 会话 / F3 工具 / Ctrl+T 任务 / F4 主题 / Ctrl-C 退出）");
        let para = Paragraph::new(self.input.buffer.as_str())
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(para, area);

        let cursor_x = area.x + 1 + u16::try_from(self.input.cursor_col()).unwrap_or(u16::MAX);
        let cursor_y = area.y + 1;
        frame.set_cursor_position((cursor_x, cursor_y));
    }

    fn render_permission_popup(frame: &mut Frame, area: Rect, pending: &PendingPermission) {
        let preview_lines: Vec<&str> = pending
            .prompt
            .preview
            .as_deref()
            .map_or_default(|p| p.lines().take(12).collect());
        let desired_width: u16 = if preview_lines.is_empty() { 64 } else { 84 };
        let desired_height: u16 =
            8u16.saturating_add(u16::try_from(preview_lines.len()).unwrap_or(12));
        let width = desired_width.min(area.width);
        let height = desired_height.min(area.height);
        let x = area.x + (area.width - width) / 2;
        let y = if area.height > height {
            area.y + (area.height - height) / 2
        } else {
            area.y
        };
        let popup = Rect::new(x, y, width, height);

        let risk_color = match pending.prompt.risk {
            minicoding_core::policy::Risk::Low => Color::Green,
            minicoding_core::policy::Risk::Medium => Color::Yellow,
            minicoding_core::policy::Risk::High => Color::Red,
        };
        let options: Vec<String> = pending
            .prompt
            .options
            .iter()
            .map(|opt| option_label(*opt))
            .collect();
        let mut text = vec![
            Line::from(vec![
                Span::styled("权限请求 ", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    format!(
                        "[{}]",
                        minicoding_core::util::terminal::permission_risk_label(pending.prompt.risk)
                    ),
                    Style::default().fg(risk_color),
                ),
            ]),
            Line::from(format!("工具: {}", pending.prompt.tool)),
            Line::from(format!("说明: {}", pending.prompt.summary)),
        ];
        if !preview_lines.is_empty() {
            text.push(Line::styled(
                "── Diff 预览 ──",
                Style::default().fg(Color::DarkGray),
            ));
            for diff_line in preview_lines {
                let style = match minicoding_core::util::terminal::classify_diff_line(diff_line) {
                    minicoding_core::util::terminal::DiffLineKind::Added => {
                        Style::default().fg(Color::Green)
                    }
                    minicoding_core::util::terminal::DiffLineKind::Removed => {
                        Style::default().fg(Color::Red)
                    }
                    minicoding_core::util::terminal::DiffLineKind::Hunk => {
                        Style::default().fg(Color::Cyan)
                    }
                    minicoding_core::util::terminal::DiffLineKind::Context => {
                        Style::default().fg(Color::Gray)
                    }
                };
                text.push(Line::styled(diff_line.to_string(), style));
            }
        }
        text.push(Line::raw(""));
        text.push(Line::from(format!("选项: {}", options.join(" / "))));
        text.push(Line::styled(
            format!(
                "{}  [Esc] 拒绝",
                minicoding_core::util::terminal::permission_shortcuts_hint(&pending.prompt.options)
            ),
            Style::default().fg(Color::Cyan),
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Black));
        let para = Paragraph::new(text).block(block).wrap(Wrap { trim: false });
        frame.render_widget(para, popup);
    }
}

fn option_label(opt: PromptOption) -> String {
    minicoding_core::util::terminal::permission_option_label(opt).to_string()
}

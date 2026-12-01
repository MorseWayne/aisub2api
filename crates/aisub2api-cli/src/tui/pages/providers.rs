use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, Paragraph},
};

use aisub2api_config::settings::{ClaudeCodeContextMode, ProviderConfig, ProviderType};

use super::super::app::{App, Focus, ProviderCheckStatus, ProviderFocus};
use super::super::{theme, widgets};

pub fn render_providers(f: &mut Frame, app: &App, area: Rect) {
    if app.settings.providers.is_empty() {
        render_empty_state(f, app, area);
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(area);

    render_provider_list(f, app, chunks[0]);
    render_provider_detail(f, app, chunks[1]);
}

fn render_empty_state(f: &mut Frame, app: &App, area: Rect) {
    let inner = widgets::render_content_frame(f, area, app, "Providers");

    let title_style = Style::default().fg(theme::FG).add_modifier(Modifier::BOLD);
    let subtitle_style = Style::default().fg(theme::FG_DIM);
    let action_style = Style::default()
        .fg(theme::BG_DARK)
        .bg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);

    let text = vec![
        Line::from(""),
        Line::from(Span::styled("  No providers configured", title_style)),
        Line::from(""),
        Line::from(Span::styled(
            "  Add a provider to get started.",
            subtitle_style,
        )),
        Line::from(""),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(" a ", action_style),
            Span::styled("  Add provider", Style::default().fg(theme::FG)),
        ]),
    ];
    f.render_widget(Paragraph::new(text), inner);
}

fn render_provider_list(f: &mut Frame, app: &App, area: Rect) {
    let is_focused =
        matches!(app.focus, Focus::Content) && matches!(app.provider_focus, ProviderFocus::List);

    let block = Block::default()
        .title(" Providers ")
        .title_style(if is_focused {
            Style::default().fg(theme::FG).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::FG_DIM)
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::pane_border_style(is_focused))
        .style(Style::default().bg(theme::BG_DARK));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let items: Vec<ListItem> = app
        .settings
        .providers
        .iter()
        .map(|(id, cfg)| {
            let is_default = app
                .settings
                .model
                .default
                .name
                .starts_with(&format!("{id}/"));
            let marker = if is_default { " ★" } else { "" };
            let (status, status_style) = provider_status_label(app, id, cfg);
            let line = Line::from(vec![
                Span::styled(format!("  {id}"), Style::default().fg(theme::FG)),
                Span::styled(marker, Style::default().fg(theme::WARN)),
                Span::styled(format!("  [{status}]"), status_style),
            ]);
            ListItem::new(line)
        })
        .collect();

    let highlight = if is_focused {
        widgets::selection_style()
    } else {
        Style::default().fg(theme::FG_DIM).bg(theme::BG_SURFACE)
    };

    let idx = app.content_idx.min(items.len().saturating_sub(1));
    f.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        inner,
        &mut ratatui::widgets::ListState::default().with_selected(Some(idx)),
    );
}

fn render_provider_detail(f: &mut Frame, app: &App, area: Rect) {
    let detail_focused =
        matches!(app.focus, Focus::Content) && matches!(app.provider_focus, ProviderFocus::Detail);

    // Use custom block for detail pane with its own focus styling
    let block = Block::default()
        .title(" Detail ")
        .title_style(if detail_focused {
            Style::default().fg(theme::FG).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::FG_DIM)
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::pane_border_style(detail_focused))
        .style(Style::default().bg(theme::BG));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if app.settings.providers.is_empty() {
        return;
    }

    let idx = app
        .content_idx
        .min(app.settings.providers.len().saturating_sub(1));
    let (id, cfg) = app.settings.providers.iter().nth(idx).unwrap();
    let pt = cfg.resolve_type(id);
    let is_chatgpt = pt == ProviderType::ChatGPT;
    let oauth_account = app.cached_oauth_account(&pt);
    let shared_ids = if oauth_account.is_some() {
        app.provider_ids_for_type(&pt)
    } else {
        Vec::new()
    };

    let base_readonly = if is_chatgpt { 8 } else { 5 };
    let account_row = oauth_account.map(|_| base_readonly);
    let check_row = base_readonly + usize::from(account_row.is_some());
    let status_row = check_row + 1;
    let info_row = check_row + 2;
    let hints_row = check_row + 3;
    let total_rows = check_row + 4;
    let account_layout = oauth_account
        .map(|account| build_oauth_account_layout(account, &pt, &shared_ids, inner.width as usize));

    let rows = if let (Some(row_idx), Some(layout)) = (account_row, account_layout.as_ref()) {
        provider_detail_rows(inner, total_rows, row_idx, layout.total_lines())
    } else {
        widgets::field_rows(inner, total_rows)
    };

    widgets::render_field(
        f,
        rows[0],
        "Name",
        id,
        detail_focused && app.detail_idx == 0,
        false,
    );

    let compatibility = provider_compatibility_label(&pt);
    widgets::render_field(
        f,
        rows[1],
        "Compatibility",
        compatibility,
        detail_focused && app.detail_idx == 1,
        false,
    );

    // API Key (detail_idx == 2)
    let key_display = if !pt.needs_api_key() {
        "OAuth (auto)"
    } else {
        &cfg.api_key
    };
    widgets::render_field(
        f,
        rows[2],
        "API Key",
        key_display,
        detail_focused && app.detail_idx == 2,
        pt.needs_api_key(),
    );

    // Base URL (detail_idx == 3)
    widgets::render_field(
        f,
        rows[3],
        "Base URL",
        &cfg.base_url,
        detail_focused && app.detail_idx == 3,
        false,
    );

    // Proxy (detail_idx == 4)
    let proxy_display = if cfg.proxy.is_empty() {
        "(none)"
    } else {
        &cfg.proxy
    };
    widgets::render_field(
        f,
        rows[4],
        "Proxy",
        proxy_display,
        detail_focused && app.detail_idx == 4,
        false,
    );

    if is_chatgpt {
        let fast_mode = cfg.chatgpt.as_ref().is_some_and(|c| c.fast_mode);
        widgets::render_toggle(
            f,
            rows[5],
            "Codex Fast Mode",
            fast_mode,
            detail_focused && app.detail_idx == 5,
        );
        let context_mode = cfg
            .chatgpt
            .as_ref()
            .map(|config| config.claude_code_context)
            .unwrap_or_default();
        let context_label = match context_mode {
            ClaudeCodeContextMode::Auto => "AUTO · virtual 1M when upstream >200K",
            ClaudeCodeContextMode::Standard => "OFF · use upstream window",
        };
        widgets::render_field(
            f,
            rows[6],
            "Claude Context",
            context_label,
            detail_focused && app.detail_idx == 6,
            false,
        );
        let mode = cfg
            .chatgpt
            .as_ref()
            .map(|c| c.responses_lite)
            .unwrap_or_default();
        widgets::render_field(
            f,
            rows[7],
            "Responses Lane",
            super::super::responses_lane::provider_label(mode),
            detail_focused && app.detail_idx == 7,
            false,
        );
        f.render_widget(
            Paragraph::new("  Auto uses model policy; Full/Lite force all models.")
                .style(widgets::dim_style()),
            rows[info_row],
        );
    }

    // Cached OAuth account summary (read-only, distinct from live Check)
    if let (Some(row_idx), Some(account), Some(layout)) =
        (account_row, oauth_account, account_layout.as_ref())
    {
        render_oauth_account_row(f, rows[row_idx], account, layout);
    }

    // Connectivity/auth check (read-only)
    let (check_status, _) = provider_status_detail(app, id, cfg);
    widgets::render_field(f, rows[check_row], "Check", &check_status, false, false);

    // Status (read-only)
    let is_default = app
        .settings
        .model
        .default
        .name
        .starts_with(&format!("{id}/"));
    let status = if is_default {
        format!("Default ({})", app.settings.model.default.name)
    } else {
        "Not default".into()
    };
    widgets::render_field(f, rows[status_row], "Status", &status, false, false);

    // Copilot info (read-only)
    if pt == ProviderType::Copilot
        && let Some(ref cc) = cfg.copilot
    {
        let info = format!(
            "oauth={} small={} warmup={}",
            cc.oauth_app, cc.small_model, cc.enable_warmup
        );
        widgets::render_field(f, rows[info_row], "Copilot", &info, false, false);
    }

    // Actions hint at bottom
    let hints = if detail_focused {
        let mut hints = vec![
            Span::styled(
                " e ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Edit  ", widgets::dim_style()),
            Span::styled(
                " t ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Test  ", widgets::dim_style()),
            Span::styled(
                " ← ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Back to list", widgets::dim_style()),
        ];
        if !pt.needs_api_key() {
            hints.push(Span::styled(
                "  o ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ));
            hints.push(Span::styled(" Re-auth", widgets::dim_style()));
        }
        if oauth_account.is_some() {
            hints.push(Span::styled(
                "  i ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ));
            hints.push(Span::styled(" Account", widgets::dim_style()));
        }
        if is_chatgpt && matches!(app.detail_idx, 5 | 6) {
            hints.push(Span::styled(
                "  Space ",
                Style::default()
                    .fg(theme::BG_DARK)
                    .bg(theme::ACCENT2)
                    .add_modifier(Modifier::BOLD),
            ));
            hints.push(Span::styled(" Toggle", widgets::dim_style()));
        }
        hints
    } else {
        let mut hints = vec![Span::styled(
            "  Press → or Enter to edit fields, t to test",
            widgets::dim_style(),
        )];
        if !pt.needs_api_key() {
            hints.push(Span::styled("  o ", widgets::dim_style()));
            hints.push(Span::styled("Re-auth", widgets::dim_style()));
        }
        if oauth_account.is_some() {
            hints.push(Span::styled("  i ", widgets::dim_style()));
            hints.push(Span::styled("Account", widgets::dim_style()));
        }
        hints
    };
    f.render_widget(Paragraph::new(Line::from(hints)), rows[hints_row]);
}

struct OAuthAccountLayout {
    account_lines: Vec<Line<'static>>,
    shared_line: Option<Line<'static>>,
}

impl OAuthAccountLayout {
    fn total_lines(&self) -> usize {
        self.account_lines.len() + usize::from(self.shared_line.is_some())
    }
}

fn oauth_account_value_style(account: &str) -> Style {
    if account.eq_ignore_ascii_case("not signed in") {
        Style::default().fg(theme::WARN)
    } else if account.eq_ignore_ascii_case("identity unknown") {
        Style::default().fg(theme::FG_DIM)
    } else {
        Style::default().fg(theme::FG)
    }
}

fn build_oauth_account_layout(
    account: &str,
    provider_type: &ProviderType,
    shared_ids: &[String],
    width: usize,
) -> OAuthAccountLayout {
    let label_prefix_width = 20usize; // "   " (3) + {:<16} (16) + " " (1)
    let inline_budget = width.saturating_sub(label_prefix_width);
    let value_style = oauth_account_value_style(account);

    let account_lines = if inline_budget > 0 && account.chars().count() <= inline_budget {
        vec![Line::from(vec![
            Span::styled(
                format!("   {:<16}", "OAuth Account"),
                Style::default().fg(theme::FG_DIM),
            ),
            Span::styled(format!(" {account}"), value_style),
        ])]
    } else {
        let indent = if width > 8 { "     " } else { "  " };
        let wrap_width = width.saturating_sub(indent.len()).max(1);
        let mut lines = vec![Line::from(Span::styled(
            "   OAuth Account",
            Style::default().fg(theme::FG_DIM),
        ))];
        for chunk in widgets::wrap_chars(account, wrap_width) {
            lines.push(Line::from(Span::styled(
                format!("{indent}{chunk}"),
                value_style,
            )));
        }
        lines
    };

    let shared_line = if shared_ids.len() > 1 {
        let note = format_shared_account_note(provider_type, shared_ids, width);
        Some(Line::from(Span::styled(note, widgets::dim_style())))
    } else {
        None
    };

    OAuthAccountLayout {
        account_lines,
        shared_line,
    }
}

fn provider_detail_rows(
    area: Rect,
    count: usize,
    account_row: usize,
    desired_account_height: usize,
) -> Vec<Rect> {
    let other_rows = count.saturating_sub(1);
    let desired = desired_account_height.max(1);
    let spaced_min = desired.max(2);
    if (area.height as usize) >= other_rows * 2 + spaced_min {
        let account_height = if desired >= 2 && (area.height as usize) > other_rows * 2 + desired {
            desired + 1
        } else {
            spaced_min
        };
        let constraints: Vec<Constraint> = (0..count)
            .map(|idx| {
                if idx == account_row {
                    Constraint::Length(account_height as u16)
                } else {
                    Constraint::Length(2)
                }
            })
            .chain(std::iter::once(Constraint::Min(0)))
            .collect();
        return Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(area)
            .to_vec();
    }

    let max_account_height = (area.height as usize).saturating_sub(other_rows).max(1);
    let account_height = desired.min(max_account_height);
    let constraints: Vec<Constraint> = (0..count)
        .map(|idx| {
            if idx == account_row {
                Constraint::Length(account_height as u16)
            } else {
                Constraint::Length(1)
            }
        })
        .chain(std::iter::once(Constraint::Min(0)))
        .collect();
    Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area)
        .to_vec()
}

fn render_oauth_account_row(f: &mut Frame, area: Rect, account: &str, layout: &OAuthAccountLayout) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let available_lines = area.height as usize;
    if layout.total_lines() <= available_lines {
        let mut lines = layout.account_lines.clone();
        if let Some(shared) = layout.shared_line.as_ref() {
            lines.push(shared.clone());
        }
        f.render_widget(Paragraph::new(lines), area);
        return;
    }

    if available_lines == 1 {
        let label_prefix_width = 20usize;
        let value_budget = (area.width as usize).saturating_sub(label_prefix_width);
        let hint = " [i]";
        let line = if value_budget >= hint.len() + 3 {
            let prefix = truncate_text(account, value_budget - hint.len());
            Line::from(vec![
                Span::styled(
                    format!("   {:<16}", "OAuth Account"),
                    Style::default().fg(theme::FG_DIM),
                ),
                Span::styled(format!(" {prefix}"), oauth_account_value_style(account)),
                Span::styled(
                    hint,
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
            ])
        } else {
            Line::from(Span::styled(
                truncate_text("   OAuth Account [i]", area.width as usize),
                Style::default().fg(theme::ACCENT),
            ))
        };
        f.render_widget(Paragraph::new(line), area);
        return;
    }

    let mut lines: Vec<Line<'static>> = layout
        .account_lines
        .iter()
        .take(available_lines - 1)
        .cloned()
        .collect();
    lines.push(overflow_hint_line(area.width as usize));
    f.render_widget(Paragraph::new(lines), area);
}

fn overflow_hint_line(width: usize) -> Line<'static> {
    let accent = Style::default()
        .fg(theme::ACCENT)
        .add_modifier(Modifier::BOLD);
    if width >= 31 {
        Line::from(vec![
            Span::styled("     … Press ", widgets::dim_style()),
            Span::styled("i", accent),
            Span::styled(" for full details", widgets::dim_style()),
        ])
    } else if width >= 21 {
        Line::from(vec![
            Span::styled("   … Press ", widgets::dim_style()),
            Span::styled("i", accent),
            Span::styled(" for full", widgets::dim_style()),
        ])
    } else if width >= 8 {
        Line::from(vec![
            Span::styled("   … ", widgets::dim_style()),
            Span::styled("[i]", accent),
        ])
    } else {
        Line::from(Span::styled(truncate_text("[i]", width), accent))
    }
}

fn provider_type_short_name(provider_type: &ProviderType) -> &str {
    match provider_type {
        ProviderType::ChatGPT => "ChatGPT",
        ProviderType::Copilot => "Copilot",
        other => other.display_name(),
    }
}

fn format_shared_account_note(
    provider_type: &ProviderType,
    shared_ids: &[String],
    max_width: usize,
) -> String {
    let type_name = provider_type_short_name(provider_type);
    let full = format!(
        "   Shared by {} {type_name} configs: {}",
        shared_ids.len(),
        shared_ids.join(", ")
    );
    if full.chars().count() <= max_width {
        return full;
    }

    let compact = format!("   Shared by {} {type_name} configs", shared_ids.len());
    if compact.chars().count() <= max_width {
        return compact;
    }

    truncate_text(
        &format!("   Shared ({} {type_name})", shared_ids.len()),
        max_width,
    )
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        format!(
            "{}…",
            text.chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    } else {
        text.to_string()
    }
}

fn provider_compatibility_label(provider_type: &ProviderType) -> &'static str {
    match provider_type {
        ProviderType::CustomAnthropic(_) => "Anthropic-compatible",
        ProviderType::Custom(_) => "OpenAI-compatible",
        ProviderType::OpenAI | ProviderType::OpenRouter | ProviderType::Google => {
            "OpenAI-compatible"
        }
        ProviderType::Anthropic => "Anthropic-compatible",
        ProviderType::Copilot => "Copilot OAuth",
        ProviderType::ChatGPT => "ChatGPT OAuth",
    }
}

fn provider_status_label(app: &App, id: &str, cfg: &ProviderConfig) -> (&'static str, Style) {
    let pt = cfg.resolve_type(id);
    if pt.needs_api_key() && cfg.api_key.trim().is_empty() {
        return ("missing", Style::default().fg(theme::ERR));
    }

    match app.provider_statuses.get(id) {
        Some(ProviderCheckStatus::Checking) => ("checking", Style::default().fg(theme::WARN)),
        Some(ProviderCheckStatus::Ok(_)) => ("ok", Style::default().fg(theme::ACCENT2)),
        Some(ProviderCheckStatus::Warning(_)) => ("config", Style::default().fg(theme::WARN)),
        Some(ProviderCheckStatus::Failed(_)) => ("failed", Style::default().fg(theme::ERR)),
        None => ("unknown", Style::default().fg(theme::FG_DIM)),
    }
}

fn provider_status_detail(app: &App, id: &str, cfg: &ProviderConfig) -> (String, Style) {
    let pt = cfg.resolve_type(id);
    if pt.needs_api_key() && cfg.api_key.trim().is_empty() {
        return ("Missing API key".into(), Style::default().fg(theme::ERR));
    }

    match app.provider_statuses.get(id) {
        Some(ProviderCheckStatus::Checking) => (
            "Checking connectivity/auth...".into(),
            Style::default().fg(theme::WARN),
        ),
        Some(ProviderCheckStatus::Ok(message)) => {
            (message.clone(), Style::default().fg(theme::ACCENT2))
        }
        Some(ProviderCheckStatus::Warning(message)) => {
            (message.clone(), Style::default().fg(theme::WARN))
        }
        Some(ProviderCheckStatus::Failed(message)) => (
            format!("Failed: {message}"),
            Style::default().fg(theme::ERR),
        ),
        None => ("Not checked".into(), Style::default().fg(theme::FG_DIM)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{CachedOAuthAccount, NavItem};
    use aisub2api_config::{
        Settings,
        settings::{ChatGptProviderConfig, CopilotProviderConfig},
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn render_buffer_lines(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| super::super::super::ui::render(frame, app))
            .unwrap();
        let buf = terminal.backend().buffer();
        let stride = usize::from(width);
        (0..usize::from(height))
            .map(|y| {
                buf.content[y * stride..(y + 1) * stride]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn render_buffer_text(app: &App, width: u16, height: u16) -> String {
        render_buffer_lines(app, width, height).concat()
    }

    fn detail_pane_inner_lines(lines: &[String]) -> Vec<String> {
        let header_idx = lines
            .iter()
            .position(|line| line.contains(" Detail "))
            .expect("expected Detail pane header");
        let header = &lines[header_idx];
        let header_chars: Vec<char> = header.chars().collect();
        let detail_byte = header.find(" Detail ").unwrap();
        let detail_pos = header[..detail_byte].chars().count();
        let left_col = (0..detail_pos)
            .rev()
            .find(|&i| header_chars[i] == '╭')
            .expect("expected Detail top-left border");
        let right_col = (detail_pos..header_chars.len())
            .find(|&i| header_chars[i] == '╮')
            .expect("expected Detail top-right border");

        let mut inner = Vec::new();
        for line in &lines[header_idx + 1..] {
            let chars: Vec<char> = line.chars().collect();
            if chars.get(left_col) == Some(&'╰') {
                break;
            }
            if chars.get(left_col) == Some(&'│') && chars.get(right_col) == Some(&'│') {
                inner.push(chars[left_col + 1..right_col].iter().collect());
            }
        }
        inner
    }

    fn reconstruct_detail_oauth_account(inner: &[String]) -> String {
        let start = inner
            .iter()
            .position(|line| line.contains("OAuth Account"))
            .expect("expected OAuth Account row");
        let first = inner[start].trim_end();
        if let Some(after_label) = first
            .split_once("OAuth Account")
            .map(|(_, rest)| rest.trim())
            && !after_label.is_empty()
        {
            return after_label.to_string();
        }
        let mut combined = String::new();
        for line in &inner[start + 1..] {
            let trimmed = line.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("Shared by")
                || trimmed.starts_with("Shared (")
                || trimmed.starts_with("Check")
                || trimmed.starts_with("Status")
                || trimmed.starts_with('…')
            {
                break;
            }
            combined.push_str(trimmed);
        }
        combined
    }

    fn test_provider(provider_type: ProviderType) -> ProviderConfig {
        ProviderConfig {
            api_key: if provider_type.needs_api_key() {
                "sk-fixture".into()
            } else {
                String::new()
            },
            base_url: provider_type.default_base_url().to_string(),
            proxy: String::new(),
            provider_type: Some(provider_type.clone()),
            copilot: (provider_type == ProviderType::Copilot).then(|| CopilotProviderConfig {
                oauth_app: "vscode".into(),
                ..CopilotProviderConfig::default()
            }),
            chatgpt: (provider_type == ProviderType::ChatGPT).then(ChatGptProviderConfig::default),
            runtime: Default::default(),
            reasoning_markers: Default::default(),
        }
    }

    #[test]
    fn non_oauth_provider_detail_hides_oauth_account_row() {
        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("openai".into(), test_provider(ProviderType::OpenAI));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: "alice@example.com".into(),
        });

        assert_eq!(app.provider_detail_field_count(), 5);

        for (width, height) in [(120, 32), (80, 24)] {
            let content = render_buffer_text(&app, width, height);
            assert!(!content.contains("OAuth Account"), "{width}x{height}");
            assert!(!content.contains("alice@example.com"), "{width}x{height}");
            assert!(content.contains("API Key"), "{width}x{height}");
            assert!(content.contains("Check"), "{width}x{height}");
            assert!(content.contains("Not checked"), "{width}x{height}");
            assert!(content.contains("Status"), "{width}x{height}");
        }
    }

    #[test]
    fn single_chatgpt_detail_shows_oauth_account_distinct_from_check() {
        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("chatgpt".into(), test_provider(ProviderType::ChatGPT));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: "not signed in".into(),
        });

        assert_eq!(app.provider_detail_field_count(), 8);

        for (width, height) in [(120, 32), (80, 24)] {
            let content = render_buffer_text(&app, width, height);
            assert!(content.contains("OAuth Account"), "{width}x{height}");
            assert!(content.contains("not signed in"), "{width}x{height}");
            assert!(!content.contains("Shared by"), "{width}x{height}");
            assert!(content.contains("Check"), "{width}x{height}");
            assert!(content.contains("Not checked"), "{width}x{height}");
            assert!(content.contains("Responses Lane"), "{width}x{height}");
            assert!(content.contains("Status"), "{width}x{height}");
        }
    }

    #[test]
    fn shared_chatgpt_detail_shows_shared_note_without_clipping_existing_fields() {
        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("chatgpt".into(), test_provider(ProviderType::ChatGPT));
        settings
            .providers
            .insert("chatgpt-work".into(), test_provider(ProviderType::ChatGPT));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: "alice@example.com".into(),
        });
        for id in ["chatgpt", "chatgpt-work"] {
            app.provider_statuses
                .insert(id.into(), ProviderCheckStatus::Ok("OK, 9 models".into()));
        }

        assert_eq!(app.provider_detail_field_count(), 8);

        for (width, height) in [(120, 32), (80, 24)] {
            let lines = render_buffer_lines(&app, width, height);
            let content = lines.concat();
            let inner = detail_pane_inner_lines(&lines);
            assert!(content.contains("OAuth Account"), "{width}x{height}");
            assert_eq!(
                reconstruct_detail_oauth_account(&inner),
                "alice@example.com",
                "{width}x{height}"
            );
            assert!(content.contains("alice@example.com"), "{width}x{height}");
            assert!(
                content.contains("Shared by 2 ChatGPT configs"),
                "{width}x{height}"
            );
            assert!(content.contains("Check"), "{width}x{height}");
            assert!(content.contains("OK, 9 models"), "{width}x{height}");
            assert!(content.contains("Responses Lane"), "{width}x{height}");
            assert!(content.contains("Status"), "{width}x{height}");
            if width >= 120 {
                assert!(
                    content.contains("Shared by 2 ChatGPT configs: chatgpt, chatgpt-work"),
                    "{width}x{height}"
                );
            }
        }
    }

    #[test]
    fn shared_copilot_detail_shows_oauth_account_shared_note_and_copilot_info() {
        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("copilot".into(), test_provider(ProviderType::Copilot));
        settings
            .providers
            .insert("copilot-work".into(), test_provider(ProviderType::Copilot));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::Copilot,
            summary: "octocat".into(),
        });

        assert_eq!(app.provider_detail_field_count(), 5);

        for (width, height) in [(120, 32), (80, 24)] {
            let content = render_buffer_text(&app, width, height);
            assert!(content.contains("OAuth Account"), "{width}x{height}");
            assert!(content.contains("octocat"), "{width}x{height}");
            assert!(
                content.contains("Shared by 2 Copilot configs"),
                "{width}x{height}"
            );
            assert!(content.contains("Check"), "{width}x{height}");
            assert!(content.contains("Not checked"), "{width}x{height}");
            assert!(content.contains("oauth=vscode"), "{width}x{height}");
            if width >= 120 {
                assert!(
                    content.contains("Shared by 2 Copilot configs: copilot, copilot-work"),
                    "{width}x{height}"
                );
            }
        }
    }

    #[test]
    fn eighty_by_twenty_four_wraps_full_long_email_and_shared_note() {
        let full_email = "engineering-team-prod+subaccount@department.example-company.com";
        let mut settings = Settings::default();
        settings.providers.clear();
        for id in ["chatgpt", "chatgpt-work", "chatgpt-extra"] {
            settings
                .providers
                .insert(id.into(), test_provider(ProviderType::ChatGPT));
        }

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: full_email.into(),
        });

        for (width, height) in [(120, 32), (80, 24)] {
            let lines = render_buffer_lines(&app, width, height);
            let content = lines.concat();
            let inner = detail_pane_inner_lines(&lines);
            assert_eq!(
                reconstruct_detail_oauth_account(&inner),
                full_email,
                "{width}x{height}"
            );
            assert!(
                content.contains("Shared by 3 ChatGPT configs"),
                "{width}x{height}"
            );
            assert!(content.contains("Check"), "{width}x{height}");
            assert!(content.contains("Responses Lane"), "{width}x{height}");
            assert!(content.contains("Status"), "{width}x{height}");
        }
    }

    #[test]
    fn eighty_by_twenty_four_wraps_full_account_id_and_copilot_login() {
        let full_account_id = "acct_01JXYZ9876543210ABCDEFGH1234567890-workspace-prod";
        let full_login = "@very-long-enterprise-copilot-bot-account-login";

        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("chatgpt".into(), test_provider(ProviderType::ChatGPT));
        settings
            .providers
            .insert("copilot".into(), test_provider(ProviderType::Copilot));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: full_account_id.into(),
        });
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::Copilot,
            summary: full_login.into(),
        });

        let chatgpt_idx = app
            .settings
            .providers
            .keys()
            .position(|id| id == "chatgpt")
            .unwrap();
        let copilot_idx = app
            .settings
            .providers
            .keys()
            .position(|id| id == "copilot")
            .unwrap();

        app.content_idx = chatgpt_idx;
        let lines = render_buffer_lines(&app, 80, 24);
        let content = lines.concat();
        let inner = detail_pane_inner_lines(&lines);
        assert_eq!(reconstruct_detail_oauth_account(&inner), full_account_id);
        assert!(content.contains("Check"));
        assert!(content.contains("Responses Lane"));
        assert!(content.contains("Status"));

        app.content_idx = copilot_idx;
        let lines = render_buffer_lines(&app, 80, 24);
        let content = lines.concat();
        let inner = detail_pane_inner_lines(&lines);
        assert_eq!(reconstruct_detail_oauth_account(&inner), full_login);
        assert!(content.contains("Check"));
        assert!(content.contains("oauth=vscode"));
        assert!(content.contains("Status"));
    }

    #[test]
    fn overflowing_extreme_account_shows_explicit_inspect_key_hint() {
        let extreme_account = format!(
            "acct_{}@very-long-subdomain.enterprise.example.com",
            "0123456789abcdef".repeat(14)
        );
        let mut settings = Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("chatgpt".into(), test_provider(ProviderType::ChatGPT));

        let mut app = App::new(settings);
        app.nav = NavItem::Providers;
        app.focus = Focus::Content;
        app.provider_focus = ProviderFocus::Detail;
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: extreme_account,
        });

        let content = render_buffer_text(&app, 80, 24);
        assert!(content.contains("OAuth Account"));
        assert!(content.contains("Press i for full details"));
        assert!(content.contains("Check"));
        assert!(content.contains("Responses Lane"));
        assert!(content.contains("Status"));
    }
}

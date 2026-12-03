use std::collections::BTreeMap;

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};

use super::super::app::App;
use super::super::app::ErrorDiagnostics;
use super::super::app::LiveModelMetrics;
use super::super::app::ModelCapability;
use super::super::app::ObservabilitySummary;
use super::super::{theme, widgets};
use aisub2api_config::settings::ProviderType;
use aisub2api_providers::provider::{RateLimitSnapshot, RateLimitSource, RateLimitWindow};

struct DashboardOAuthAccountRow<'a> {
    provider_type: &'a ProviderType,
    summary: &'a str,
    provider_ids: Vec<String>,
}

pub fn render_dashboard(f: &mut Frame, app: &App, area: Rect) {
    let oauth_rows = dashboard_oauth_account_rows(app);
    let (top_row, mid_row, accounts_row, quota_row, usage_row) = if oauth_rows.is_empty() {
        // Four-row layout for dashboard cards
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Length(6),
                Constraint::Min(0),
            ])
            .split(area);
        (rows[0], rows[1], None, rows[2], rows[3])
    } else {
        let accounts_h = (oauth_rows.len() as u16 + 2).min(4);
        let quota_h = if area.height <= 20 && accounts_h >= 4 {
            4
        } else if area.height >= 30 {
            6
        } else {
            5
        };
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(7),
                Constraint::Length(5),
                Constraint::Length(accounts_h),
                Constraint::Length(quota_h),
                Constraint::Min(0),
            ])
            .split(area);
        (rows[0], rows[1], Some(rows[2]), rows[3], rows[4])
    };

    // Top row: Overview + Metrics side by side
    let top_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(top_row);

    // Middle row: Server + Limits side by side
    let bot_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(mid_row);

    // Overview card
    let overview = widgets::render_content_frame(f, top_cols[0], app, "Overview");
    let provider_count = app.settings.providers.len();
    let provider_names: Vec<&str> = app.settings.providers.keys().map(|s| s.as_str()).collect();
    render_card_details(
        f,
        overview,
        &[
            ("Providers", &format!("{provider_count} configured")),
            ("Names", &provider_names.join(", ")),
            ("Default", &app.settings.model.default.name),
        ],
    );

    // Live Metrics card
    let metrics_area = widgets::render_content_frame(f, top_cols[1], app, "Live Metrics");
    if let Some(ref metrics) = app.live_metrics {
        let avg_lat = format!("{}ms", metrics.avg_latency_ms);
        let observability_summary = preferred_observability_summary(&metrics.observability);
        let observability = observability_status(observability_summary);
        let observability_details = observability_details(observability_summary);
        let errors = combined_error_status(
            &metrics.diagnostics,
            metrics.stored.as_ref().map(|stored| &stored.diagnostics),
        );
        if let Some(ref stored) = metrics.stored {
            let total_reqs = metrics.requests_total + stored.requests_total;
            let total_errs = metrics.errors_total + stored.errors_total;
            render_card_details(
                f,
                metrics_area,
                &[
                    (
                        "Requests",
                        &format!("{total_reqs} (session: {})", metrics.requests_total),
                    ),
                    (
                        "Errors",
                        &format!("{total_errs} (session: {})", metrics.errors_total),
                    ),
                    ("Avg Latency", &avg_lat),
                    ("Observe", &observability),
                    ("Context", &observability_details),
                    ("Top Error", &errors),
                ],
            );
        } else {
            render_card_details(
                f,
                metrics_area,
                &[
                    ("Requests", &format!("{}", metrics.requests_total)),
                    ("Errors", &format!("{}", metrics.errors_total)),
                    ("Avg Latency", &avg_lat),
                    ("Observe", &observability),
                    ("Context", &observability_details),
                    ("Top Error", &errors),
                ],
            );
        }
    } else {
        render_card_details(
            f,
            metrics_area,
            &[("Status", "connecting..."), ("", ""), ("", "")],
        );
    }

    // Server card
    let server_area = widgets::render_content_frame(f, bot_cols[0], app, "Server");
    render_card_details(
        f,
        server_area,
        &[
            (
                "Listen",
                &format!("{}:{}", app.settings.server.host, app.settings.server.port),
            ),
            (
                "Auth Token",
                &widgets::mask_value(&app.settings.server.auth_token),
            ),
            (
                "Admin Token",
                app.settings
                    .admin
                    .auth_token
                    .as_deref()
                    .map(|_| "set")
                    .unwrap_or("fallback to auth"),
            ),
        ],
    );

    // Limits card
    let limits_area = widgets::render_content_frame(f, bot_cols[1], app, "Rate Limits");
    render_card_details(
        f,
        limits_area,
        &[
            (
                "Rate Limit",
                &format!(
                    "{} req / {}s",
                    app.settings.limits.rate_limit, app.settings.limits.rate_window
                ),
            ),
            (
                "Concurrency",
                &app.settings.limits.max_concurrency.to_string(),
            ),
        ],
    );

    // OAuth accounts card (only shown when OAuth providers have cached summaries)
    if let Some(accounts_area) = accounts_row {
        render_oauth_accounts_card(f, app, accounts_area, &oauth_rows);
    }

    // ChatGPT quota card
    render_rate_limit_card(f, app, quota_row);

    // Usage overview section (takes remaining space)
    render_model_usage(f, app, usage_row);
}

fn dashboard_oauth_account_rows(app: &App) -> Vec<DashboardOAuthAccountRow<'_>> {
    app.oauth_accounts
        .iter()
        .filter_map(|entry| {
            let provider_ids = app.provider_ids_for_type(&entry.provider_type);
            (!provider_ids.is_empty()).then_some(DashboardOAuthAccountRow {
                provider_type: &entry.provider_type,
                summary: entry.summary.as_str(),
                provider_ids,
            })
        })
        .collect()
}

fn oauth_type_short_label(provider_type: &ProviderType) -> &str {
    match provider_type {
        ProviderType::ChatGPT => "ChatGPT",
        ProviderType::Copilot => "Copilot",
        other => other.display_name(),
    }
}

fn oauth_summary_style(summary: &str) -> Style {
    if summary.eq_ignore_ascii_case("not signed in") {
        Style::default().fg(theme::WARN)
    } else if summary.eq_ignore_ascii_case("identity unknown") {
        Style::default().fg(theme::FG_DIM)
    } else {
        Style::default().fg(theme::ACCENT)
    }
}

fn format_dashboard_oauth_account_parts(
    provider_type: &ProviderType,
    summary: &str,
    provider_ids: &[String],
    max_chars: usize,
) -> (String, Option<String>) {
    let summary_chars = summary.chars().count();

    if provider_ids.len() > 1 {
        let full_suffix = format!(
            " · shared ({}: {})",
            provider_ids.len(),
            provider_ids.join(", ")
        );
        if summary_chars + full_suffix.chars().count() <= max_chars {
            return (summary.to_string(), Some(full_suffix));
        }

        let compact_suffix = format!(" · shared ({} configs)", provider_ids.len());
        if summary_chars + compact_suffix.chars().count() <= max_chars {
            return (summary.to_string(), Some(compact_suffix));
        }
        // Only keep a shared suffix if it leaves enough room for the account identity itself.
        let min_identity_with_compact = summary_chars.min(18);
        if max_chars >= compact_suffix.chars().count() + min_identity_with_compact {
            let budget = max_chars - compact_suffix.chars().count();
            return (truncate_name(summary, budget), Some(compact_suffix));
        }

        let tiny_suffix = format!(" · shared ({})", provider_ids.len());
        let min_identity_with_tiny = summary_chars.min(14);
        if max_chars >= tiny_suffix.chars().count() + min_identity_with_tiny {
            let budget = max_chars - tiny_suffix.chars().count();
            return (truncate_name(summary, budget), Some(tiny_suffix));
        }

        let micro_suffix = format!(" (x{})", provider_ids.len());
        let min_identity_with_micro = summary_chars.min(10);
        if max_chars >= micro_suffix.chars().count() + min_identity_with_micro {
            let budget = max_chars - micro_suffix.chars().count();
            return (truncate_name(summary, budget), Some(micro_suffix));
        }

        return (truncate_name(summary, max_chars), None);
    }

    if let Some(only_id) = provider_ids.first()
        && only_id != provider_type.as_str()
    {
        let id_suffix = format!(" · {only_id}");
        if summary_chars + id_suffix.chars().count() <= max_chars {
            return (summary.to_string(), Some(id_suffix));
        }
    }

    (truncate_name(summary, max_chars), None)
}

fn render_oauth_accounts_card(
    f: &mut Frame,
    app: &App,
    area: Rect,
    oauth_rows: &[DashboardOAuthAccountRow<'_>],
) {
    if area.height < 3 || oauth_rows.is_empty() {
        return;
    }

    let content_area = widgets::render_content_frame(f, area, app, "OAuth Accounts");
    let label_prefix_width = 14usize; // "   " (3) + {:<10} (10) + " " (1)
    let max_value_chars = (content_area.width as usize).saturating_sub(label_prefix_width);
    let max_rows = content_area.height as usize;

    let lines: Vec<Line> = oauth_rows
        .iter()
        .take(max_rows)
        .map(|row| {
            let label = oauth_type_short_label(row.provider_type);
            let (summary_text, suffix) = format_dashboard_oauth_account_parts(
                row.provider_type,
                row.summary,
                &row.provider_ids,
                max_value_chars,
            );
            let mut spans = vec![
                Span::styled(
                    format!("   {:<10}", label),
                    Style::default().fg(theme::FG_DIM),
                ),
                Span::styled(format!(" {summary_text}"), oauth_summary_style(row.summary)),
            ];
            if let Some(suffix) = suffix {
                spans.push(Span::styled(suffix, Style::default().fg(theme::FG_DIM)));
            }
            Line::from(spans)
        })
        .collect();

    f.render_widget(Paragraph::new(lines), content_area);
}

fn render_rate_limit_card(f: &mut Frame, app: &App, area: Rect) {
    if area.height < 3 {
        return;
    }

    let content_area = widgets::render_content_frame(f, area, app, "ChatGPT / Codex Quota");
    let Some(ref metrics) = app.live_metrics else {
        let lines = vec![Line::from(Span::styled(
            "   Waiting for server connection...",
            Style::default().fg(theme::FG_DIM),
        ))];
        f.render_widget(Paragraph::new(lines), content_area);
        return;
    };

    if metrics.provider_rate_limits.is_empty() {
        let lines = vec![Line::from(Span::styled(
            "   Not available yet — login required or waiting for quota data",
            Style::default().fg(theme::FG_DIM),
        ))];
        f.render_widget(Paragraph::new(lines), content_area);
        return;
    }

    let mut lines = Vec::new();
    push_rate_limit_rows(
        &mut lines,
        &metrics.provider_rate_limits,
        content_area.height as usize,
        false,
    );
    f.render_widget(Paragraph::new(lines), content_area);
}

fn render_model_usage(f: &mut Frame, app: &App, area: Rect) {
    if area.height < 3 {
        return;
    }

    let content_area = widgets::render_content_frame(f, area, app, "Usage Overview");

    let Some(ref metrics) = app.live_metrics else {
        let lines = vec![Line::from(Span::styled(
            "   Waiting for server connection...",
            Style::default().fg(theme::FG_DIM),
        ))];
        f.render_widget(Paragraph::new(lines), content_area);
        return;
    };

    let model_list =
        combine_usage_metrics(&metrics.models, metrics.stored.as_ref().map(|s| &s.models));
    let provider_list = combine_usage_metrics(
        &metrics.providers,
        metrics.stored.as_ref().map(|s| &s.providers),
    );
    let initiator_list = combine_usage_metrics(
        &metrics.initiators,
        metrics.stored.as_ref().map(|s| &s.initiators),
    );

    if model_list.is_empty()
        && provider_list.is_empty()
        && initiator_list.is_empty()
        && metrics.model_capabilities.is_empty()
    {
        let lines = vec![Line::from(Span::styled(
            "   No requests recorded yet",
            Style::default().fg(theme::FG_DIM),
        ))];
        f.render_widget(Paragraph::new(lines), content_area);
        return;
    }

    let max_rows = content_area.height as usize;
    let mut lines: Vec<Line> = Vec::new();
    let available = max_rows.saturating_sub(lines.len());
    push_usage_table(&mut lines, "Models", &model_list, available);
    let available = max_rows.saturating_sub(lines.len());
    push_usage_table(&mut lines, "Providers", &provider_list, available);
    let available = max_rows.saturating_sub(lines.len());
    push_usage_table(&mut lines, "Initiators", &initiator_list, available);
    let available = max_rows.saturating_sub(lines.len());
    push_capability_rows(&mut lines, &metrics.model_capabilities, available);

    f.render_widget(Paragraph::new(lines), content_area);
}

fn preferred_observability_summary(
    metrics: &super::super::app::ObservabilityMetrics,
) -> &ObservabilitySummary {
    metrics
        .stored_summary
        .as_ref()
        .filter(|summary| summary.requests > 0)
        .unwrap_or(&metrics.summary)
}

fn observability_status(summary: &ObservabilitySummary) -> String {
    if summary.requests == 0 {
        return "no samples".to_string();
    }
    format!(
        "e2e {}ms · up {}ms · gap {}ms",
        summary.avg_total_latency_ms, summary.avg_upstream_connect_ms, summary.max_event_gap_ms
    )
}

fn observability_details(summary: &ObservabilitySummary) -> String {
    if summary.requests == 0 {
        return "no samples".to_string();
    }
    format!(
        "{} · 1M {} · Block {} · Miss {}",
        format_number(summary.responses_lite_requests),
        format_number(summary.virtual_context_requests),
        format_number(summary.context_local_blocks),
        format_number(summary.context_upstream_overflows),
    )
}

fn combined_error_status(session: &ErrorDiagnostics, stored: Option<&ErrorDiagnostics>) -> String {
    let total_errors = session.errors + stored.map(|diagnostics| diagnostics.errors).unwrap_or(0);
    if total_errors == 0 {
        return "none".to_string();
    }

    let mut error_kinds = session.error_kinds.clone();
    let mut terminal_reasons = session.terminal_reasons.clone();
    if let Some(stored) = stored {
        add_counts(&mut error_kinds, &stored.error_kinds);
        add_counts(&mut terminal_reasons, &stored.terminal_reasons);
    }

    if let Some((kind, count)) = top_count(&error_kinds) {
        return format!("kind {kind} ({count})");
    }
    if let Some((reason, count)) = top_count(&terminal_reasons) {
        return format!("reason {reason} ({count})");
    }
    format!("{total_errors} errors")
}

fn add_counts(target: &mut BTreeMap<String, u64>, source: &BTreeMap<String, u64>) {
    for (key, value) in source {
        *target.entry(key.clone()).or_default() += value;
    }
}

fn top_count(items: &BTreeMap<String, u64>) -> Option<(&str, u64)> {
    items
        .iter()
        .max_by_key(|(key, value)| (*value, std::cmp::Reverse((*key).as_str())))
        .map(|(key, value)| (key.as_str(), *value))
}

fn combine_usage_metrics(
    session: &[(String, LiveModelMetrics)],
    stored: Option<&Vec<(String, LiveModelMetrics)>>,
) -> Vec<(String, LiveModelMetrics)> {
    let mut combined: std::collections::BTreeMap<String, LiveModelMetrics> =
        std::collections::BTreeMap::new();

    for (name, m) in session {
        combined.insert(name.clone(), m.clone());
    }
    if let Some(stored) = stored {
        for (name, m) in stored {
            combined
                .entry(name.clone())
                .and_modify(|e| add_usage(e, m))
                .or_insert_with(|| m.clone());
        }
    }

    let mut items: Vec<(String, LiveModelMetrics)> = combined.into_iter().collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.1.total_tokens()));
    items
}

fn add_usage(target: &mut LiveModelMetrics, source: &LiveModelMetrics) {
    target.requests += source.requests;
    target.input_tokens += source.input_tokens;
    target.output_tokens += source.output_tokens;
    target.cache_creation_input_tokens += source.cache_creation_input_tokens;
    target.cache_read_input_tokens += source.cache_read_input_tokens;
}

fn push_rate_limit_rows(
    lines: &mut Vec<Line>,
    provider_rate_limits: &[(String, Vec<RateLimitSnapshot>)],
    available: usize,
    show_title: bool,
) {
    if available < 2 || provider_rate_limits.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    if show_title {
        lines.push(Line::from(Span::styled(
            "   ChatGPT / Codex Quota",
            Style::default().fg(theme::ACCENT),
        )));
    }

    let row_budget = available.saturating_sub(usize::from(show_title));
    let mut used_rows = 0;
    for (provider_id, snapshots) in provider_rate_limits {
        for snapshot in snapshots {
            if used_rows >= row_budget {
                return;
            }
            lines.push(Line::from(vec![
                Span::styled(
                    format!("   {:<16}", truncate_name(provider_id, 16)),
                    Style::default().fg(theme::FG),
                ),
                Span::styled(
                    format!(
                        " 5h left {:>6}",
                        format_remaining_quota(snapshot.primary.as_ref())
                    ),
                    Style::default().fg(theme::FG),
                ),
                Span::styled(
                    format!(
                        " weekly left {:>6}",
                        format_remaining_quota(snapshot.secondary.as_ref())
                    ),
                    Style::default().fg(theme::FG),
                ),
                Span::styled(
                    format!(" {:<14}", truncate_name(&rate_limit_label(snapshot), 12)),
                    Style::default().fg(theme::ACCENT2),
                ),
                Span::styled(
                    format!(" {}", format_rate_limit_extra(snapshot)),
                    Style::default().fg(theme::FG_DIM),
                ),
            ]));
            used_rows += 1;
        }
    }
}

fn rate_limit_label(snapshot: &RateLimitSnapshot) -> String {
    snapshot
        .limit_name
        .clone()
        .or_else(|| snapshot.feature.clone())
        .unwrap_or_else(|| "codex".to_string())
}

fn format_remaining_quota(window: Option<&RateLimitWindow>) -> String {
    window
        .filter(|window| window.used_percent.is_finite())
        .map(|window| format!("{:.1}%", 100.0 - window.used_percent.clamp(0.0, 100.0)))
        .unwrap_or_else(|| "—".to_string())
}

fn format_rate_limit_extra(snapshot: &RateLimitSnapshot) -> String {
    let mut parts = Vec::new();
    if let Some(credits) = snapshot.credits.as_ref() {
        if credits.unlimited == Some(true) {
            parts.push("credits unlimited".to_string());
        } else if let Some(balance) = credits.balance.as_deref() {
            parts.push(format!("credits {balance}"));
        } else if credits.has_credits == Some(true) {
            parts.push("credits available".to_string());
        } else if credits.has_credits == Some(false) {
            parts.push("no credits".to_string());
        }
    }
    if snapshot.spend_control_reached == Some(true) {
        parts.push("spend control reached".to_string());
    }
    if let Some(plan_type) = snapshot.plan_type.as_ref() {
        parts.push(plan_type.clone());
    }
    parts.push(match snapshot.source {
        RateLimitSource::UsageEndpoint => "usage".to_string(),
        RateLimitSource::ResponseHeaders => "headers".to_string(),
        RateLimitSource::StreamEvent => "stream".to_string(),
    });
    parts.join(" · ")
}

fn push_usage_table(
    lines: &mut Vec<Line>,
    title: &str,
    metrics: &[(String, LiveModelMetrics)],
    available: usize,
) {
    if available < 3 || metrics.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        format!("   {title}"),
        Style::default().fg(theme::ACCENT),
    )));
    lines.push(Line::from(vec![
        Span::styled(
            format!("   {:<28}", "Name"),
            Style::default().fg(theme::ACCENT2),
        ),
        Span::styled(
            format!("{:>8}", "Reqs"),
            Style::default().fg(theme::ACCENT2),
        ),
        Span::styled(
            format!("{:>12}", "Input"),
            Style::default().fg(theme::ACCENT2),
        ),
        Span::styled(
            format!("{:>12}", "Output"),
            Style::default().fg(theme::ACCENT2),
        ),
        Span::styled(
            format!("{:>12}", "Total"),
            Style::default().fg(theme::ACCENT2),
        ),
    ]));

    let row_budget = available.saturating_sub(2);
    for (name, m) in metrics.iter().take(row_budget) {
        lines.push(Line::from(vec![
            Span::styled(
                format!("   {:<28}", truncate_name(name, 26)),
                Style::default().fg(theme::FG),
            ),
            Span::styled(
                format!("{:>8}", format_number(m.requests)),
                Style::default().fg(theme::ACCENT),
            ),
            Span::styled(
                format!("{:>12}", format_tokens(m.input_tokens)),
                Style::default().fg(theme::FG),
            ),
            Span::styled(
                format!("{:>12}", format_tokens(m.output_tokens)),
                Style::default().fg(theme::FG),
            ),
            Span::styled(
                format!("{:>12}", format_tokens(m.total_tokens())),
                Style::default().fg(theme::ACCENT),
            ),
        ]));
    }
}

fn push_capability_rows(
    lines: &mut Vec<Line>,
    capabilities: &[(String, ModelCapability)],
    available: usize,
) {
    if available < 3 || capabilities.is_empty() {
        return;
    }
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "   Model Capabilities",
        Style::default().fg(theme::ACCENT),
    )));
    let row_budget = available.saturating_sub(1);
    for (name, capability) in capabilities.iter().take(row_budget) {
        let context_window = capability
            .context_window
            .map(format_tokens)
            .unwrap_or_else(|| "-".to_string());
        let max_output = capability
            .max_output_tokens
            .map(format_tokens)
            .unwrap_or_else(|| "-".to_string());
        let flags = capability_flags(capability);
        lines.push(Line::from(vec![
            Span::styled(
                format!("   {:<28}", truncate_name(name, 26)),
                Style::default().fg(theme::FG),
            ),
            Span::styled(
                format!(" {:<10}", capability.provider),
                Style::default().fg(theme::FG_DIM),
            ),
            Span::styled(
                format!(" ctx {:>7}", context_window),
                Style::default().fg(theme::ACCENT2),
            ),
            Span::styled(
                format!(" out {:>7}", max_output),
                Style::default().fg(theme::ACCENT2),
            ),
            Span::styled(format!(" {flags}"), Style::default().fg(theme::FG_DIM)),
        ]));
    }
}

fn capability_flags(capability: &ModelCapability) -> String {
    let mut flags = Vec::new();
    if capability.streaming {
        flags.push("stream");
    }
    if capability.tools {
        flags.push("tools");
    }
    if capability.vision {
        flags.push("vision");
    }
    if capability.thinking {
        flags.push("think");
    }
    if capability.adaptive_thinking {
        flags.push("adaptive");
    }
    if !capability.reasoning_effort_levels.is_empty() {
        flags.push("effort");
    }
    if capability.prompt_cache {
        match capability.prompt_cache_scope.as_deref() {
            Some("global_scope") => flags.push("cache:g"),
            Some("basic") => flags.push("cache"),
            _ => flags.push("cache"),
        }
    }
    if capability.tool_search {
        flags.push("search");
    }
    if capability.structured_outputs {
        flags.push("json");
    }
    if capability.strict_tools {
        flags.push("strict");
    }
    if capability.fast_mode {
        flags.push("fast");
    }
    if let Some(mode) = capability.token_counting_mode.as_deref()
        && mode != "unknown"
        && mode != "none"
    {
        flags.push(match mode {
            "native" => "tok:n",
            "rough" => "tok:r",
            _ => "tok",
        });
    }
    if capability
        .supported_endpoints
        .iter()
        .any(|e| e == "/responses")
    {
        flags.push("resp");
    }
    flags.join(",")
}

fn truncate_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() > max_chars {
        format!(
            "{}…",
            name.chars()
                .take(max_chars.saturating_sub(1))
                .collect::<String>()
        )
    } else {
        name.to_string()
    }
}

fn render_card_details(f: &mut Frame, area: Rect, rows: &[(&str, &str)]) {
    let lines: Vec<Line> = rows
        .iter()
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("   {:<14}", k), Style::default().fg(theme::FG_DIM)),
                Span::styled(format!(" {}", v), Style::default().fg(theme::ACCENT)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

/// Format token count with K/M suffix for readability.
fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Format number with commas.
fn format_number(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_windows_show_remaining_percent_or_dash() {
        for (used_percent, expected) in [
            (0.0, "100.0%"),
            (80.0, "20.0%"),
            (12.5, "87.5%"),
            (100.0, "0.0%"),
            (110.0, "0.0%"),
            (-1.0, "100.0%"),
            (f64::NAN, "—"),
        ] {
            let window = RateLimitWindow {
                used_percent,
                ..Default::default()
            };
            assert_eq!(format_remaining_quota(Some(&window)), expected);
        }
        assert_eq!(format_remaining_quota(None), "—");
    }

    #[test]
    fn rate_limit_extra_labels_stream_event_source() {
        let snapshot = RateLimitSnapshot {
            source: RateLimitSource::StreamEvent,
            ..Default::default()
        };

        assert_eq!(format_rate_limit_extra(&snapshot), "stream");
    }

    #[test]
    fn rate_limit_extra_labels_available_credits_and_spend_control() {
        let snapshot = RateLimitSnapshot {
            credits: Some(aisub2api_providers::provider::RateLimitCredits {
                has_credits: Some(true),
                ..Default::default()
            }),
            spend_control_reached: Some(true),
            source: RateLimitSource::UsageEndpoint,
            ..Default::default()
        };

        assert_eq!(
            format_rate_limit_extra(&snapshot),
            "credits available · spend control reached · usage"
        );
    }

    #[test]
    fn combined_error_status_prefers_top_error_kind() {
        let session = ErrorDiagnostics {
            errors: 2,
            error_kinds: BTreeMap::from([("stream".to_string(), 2)]),
            ..Default::default()
        };
        let stored = ErrorDiagnostics {
            errors: 3,
            error_kinds: BTreeMap::from([("rate_limited".to_string(), 3)]),
            ..Default::default()
        };

        assert_eq!(
            combined_error_status(&session, Some(&stored)),
            "kind rate_limited (3)"
        );
    }

    #[test]
    fn observability_status_formats_latency_summary() {
        let summary = ObservabilitySummary {
            requests: 1,
            avg_total_latency_ms: 1200,
            avg_upstream_connect_ms: 300,
            max_event_gap_ms: 450,
            ..Default::default()
        };

        assert_eq!(
            observability_status(&summary),
            "e2e 1200ms · up 300ms · gap 450ms"
        );
    }

    #[test]
    fn observability_details_formats_virtual_context_counters() {
        let summary = ObservabilitySummary {
            requests: 10,
            responses_lite_requests: 7,
            virtual_context_requests: 6,
            context_local_blocks: 5,
            context_upstream_overflows: 2,
            ..Default::default()
        };

        assert_eq!(
            observability_details(&summary),
            "7 · 1M 6 · Block 5 · Miss 2"
        );
    }

    #[test]
    fn preferred_observability_summary_uses_stored_totals_when_available() {
        let metrics = super::super::super::app::ObservabilityMetrics {
            summary: ObservabilitySummary {
                requests: 1,
                continuation_saved_bytes: 512,
                ..Default::default()
            },
            stored_summary: Some(ObservabilitySummary {
                requests: 2,
                continuation_saved_bytes: 2048,
                ..Default::default()
            }),
        };

        assert_eq!(
            preferred_observability_summary(&metrics).continuation_saved_bytes,
            2048
        );
    }

    fn render_buffer_text(app: &App, width: u16, height: u16) -> String {
        use ratatui::{Terminal, backend::TestBackend};

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| super::super::super::ui::render(frame, app))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn test_provider(provider_type: ProviderType) -> aisub2api_config::settings::ProviderConfig {
        aisub2api_config::settings::ProviderConfig {
            api_key: if provider_type.needs_api_key() {
                "sk-fixture".into()
            } else {
                String::new()
            },
            base_url: provider_type.default_base_url().to_string(),
            proxy: String::new(),
            provider_type: Some(provider_type),
            copilot: None,
            chatgpt: None,
            runtime: Default::default(),
            reasoning_markers: Default::default(),
        }
    }

    #[test]
    fn dashboard_keeps_non_oauth_layout_unchanged() {
        let mut settings = aisub2api_config::Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("openai".into(), test_provider(ProviderType::OpenAI));
        let app = App::new(settings);

        for (width, height) in [(120, 32), (80, 24)] {
            let content = render_buffer_text(&app, width, height);
            assert!(!content.contains("OAuth Accounts"), "{width}x{height}");
            assert!(content.contains("Overview"), "{width}x{height}");
            assert!(content.contains("Live Metrics"), "{width}x{height}");
            assert!(content.contains("Server"), "{width}x{height}");
            assert!(content.contains("Rate Limits"), "{width}x{height}");
            assert!(
                content.contains("ChatGPT / Codex Quota"),
                "{width}x{height}"
            );
            if height >= 30 {
                assert!(content.contains("Usage Overview"), "{width}x{height}");
            }
        }
    }

    #[test]
    fn dashboard_renders_oauth_accounts_and_shared_indicator_without_hiding_cards() {
        use super::super::super::app::CachedOAuthAccount;

        let mut settings = aisub2api_config::Settings::default();
        settings.providers.clear();
        settings
            .providers
            .insert("chatgpt".into(), test_provider(ProviderType::ChatGPT));
        settings
            .providers
            .insert("chatgpt-work".into(), test_provider(ProviderType::ChatGPT));
        settings
            .providers
            .insert("copilot".into(), test_provider(ProviderType::Copilot));
        settings
            .providers
            .insert("openai".into(), test_provider(ProviderType::OpenAI));

        let mut app = App::new(settings);
        app.oauth_accounts = vec![
            CachedOAuthAccount {
                provider_type: ProviderType::ChatGPT,
                summary: "alice@example.com".into(),
            },
            CachedOAuthAccount {
                provider_type: ProviderType::Copilot,
                summary: "not signed in".into(),
            },
        ];

        for (width, height) in [(120, 32), (80, 24)] {
            let content = render_buffer_text(&app, width, height);
            assert!(content.contains("OAuth Accounts"), "{width}x{height}");
            assert!(content.contains("alice@example.com"), "{width}x{height}");
            assert!(content.contains("shared (2"), "{width}x{height}");
            assert!(content.contains("Copilot"), "{width}x{height}");
            assert!(content.contains("not signed in"), "{width}x{height}");
            assert!(content.contains("Overview"), "{width}x{height}");
            assert!(content.contains("Live Metrics"), "{width}x{height}");
            assert!(content.contains("Server"), "{width}x{height}");
            assert!(content.contains("Listen"), "{width}x{height}");
            assert!(content.contains("Auth Token"), "{width}x{height}");
            assert!(content.contains("Admin Token"), "{width}x{height}");
            assert!(content.contains("Rate Limits"), "{width}x{height}");
            assert!(content.contains("Concurrency"), "{width}x{height}");
            assert!(
                content.contains("ChatGPT / Codex Quota"),
                "{width}x{height}"
            );
            if width >= 120 {
                assert!(
                    content.contains("chatgpt, chatgpt-work"),
                    "{width}x{height}"
                );
                assert!(content.contains("Usage Overview"), "{width}x{height}");
            }
        }
    }

    #[test]
    fn dashboard_oauth_formatter_handles_custom_id_and_narrow_shared_width() {
        let (summary, suffix) = format_dashboard_oauth_account_parts(
            &ProviderType::ChatGPT,
            "alice@example.com",
            &["work-codex".into()],
            40,
        );
        assert_eq!(summary, "alice@example.com");
        assert_eq!(suffix.as_deref(), Some(" · work-codex"));

        let shared = ["chatgpt".to_string(), "chatgpt-work".to_string()];

        let (summary, suffix) = format_dashboard_oauth_account_parts(
            &ProviderType::ChatGPT,
            "very-long-account-name@example.com",
            &shared,
            36,
        );
        assert_eq!(summary, "very-long-account-name…");
        assert_eq!(suffix.as_deref(), Some(" · shared (2)"));
        assert!(summary.chars().count() + suffix.unwrap().chars().count() <= 36);

        let (summary, suffix) = format_dashboard_oauth_account_parts(
            &ProviderType::ChatGPT,
            "very-long-account-name@example.com",
            &shared,
            24,
        );
        assert_eq!(summary, "very-long-account-…");
        assert_eq!(suffix.as_deref(), Some(" (x2)"));
        assert!(summary.chars().count() + suffix.unwrap().chars().count() <= 24);

        let (summary, suffix) = format_dashboard_oauth_account_parts(
            &ProviderType::ChatGPT,
            "very-long-account-name@example.com",
            &shared,
            14,
        );
        assert_eq!(summary, "very-long-acc…");
        assert_eq!(suffix, None);

        let (summary, suffix) = format_dashboard_oauth_account_parts(
            &ProviderType::Copilot,
            "octocat",
            &["copilot".into(), "copilot-work".into()],
            26,
        );
        assert_eq!(summary, "octocat");
        assert_eq!(suffix.as_deref(), Some(" · shared (2)"));
    }

    #[test]
    fn dashboard_80x24_preserves_long_account_prefix_ahead_of_shared_suffix() {
        use super::super::super::app::CachedOAuthAccount;

        let mut settings = aisub2api_config::Settings::default();
        settings.providers.clear();
        for id in ["chatgpt", "chatgpt-work", "chatgpt-extra"] {
            settings
                .providers
                .insert(id.into(), test_provider(ProviderType::ChatGPT));
        }

        let mut app = App::new(settings);
        app.oauth_accounts.push(CachedOAuthAccount {
            provider_type: ProviderType::ChatGPT,
            summary: "engineering-team-prod@example.com".into(),
        });

        let content = render_buffer_text(&app, 80, 24);
        assert!(content.contains("OAuth Accounts"));
        assert!(content.contains("ChatGPT    engineering-team-pro… · shared (3 configs)"));
    }
}

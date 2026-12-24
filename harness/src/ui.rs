//! Draws [`App`] with ratatui. Layout and visual language follow DESIGN.md §4.

use std::path::{Component, Path};
use std::time::Instant;

use nixxa_contracts::{
    AccountUsage, Action, ActionRequest, ApprovalMode, AuthMethod, BudgetLeft, KnowledgeAction, NetResult,
    NetworkAccess, NetworkPolicy, Outcome, SandboxAction, SourceStatus, Timestamp,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::app::{Activity, ActivityState, App, Completing, Focus, Happening, Speaker};
use crate::network::{self, Mode};
use crate::policy_view::Tone;
use crate::safe;
use crate::sessions::ago;
use crate::setup::{
    CHOICES, LM_STUDIO_URL, OLLAMA_URL, PRIVACY_NOTICE, PRIVACY_SHORT, SetupState, SignInKind, Source, Step, VaultStage,
};
use crate::terminal::State as TermState;
use crate::undo::{self, Diff as UndoDiff};
use nixxa_controller::scrub::Found;
use nixxa_sandbox::network::PRESETS;

/// Width of the speaker label column in the conversation.
const LABEL: usize = 6;
/// The column the suggestion popup keeps for a command or file name.
const NAME_COLUMN: usize = 24;
/// The most rows the suggestion popup shows at once; it scrolls for the rest.
const HINTS_SHOWN: usize = 8;

/// Colour with meaning, or no colour at all (`NO_COLOR`).
#[derive(Clone, Copy)]
struct Theme {
    color: bool,
}

impl Theme {
    fn fg(self, color: Color) -> Style {
        if self.color { Style::new().fg(color) } else { Style::new() }
    }
    fn ok(self) -> Style {
        self.fg(Color::Green)
    }
    fn pending(self) -> Style {
        self.fg(Color::Yellow)
    }
    fn bad(self) -> Style {
        self.fg(Color::Red)
    }
    fn dim(self) -> Style {
        if self.color { Style::new().add_modifier(Modifier::DIM) } else { Style::new() }
    }
    fn accent(self) -> Style {
        self.fg(Color::Cyan)
    }
}

/// Draws the whole screen.
#[cfg(test)]
pub(crate) fn draw(frame: &mut Frame, app: &mut App) {
    draw_with_tabs(frame, app, &[], 0);
}

/// Draws the app, with the tabs above it when there is more than one (Stage 13): each tab's
/// title, the active one highlighted.
pub(crate) fn draw_with_tabs(frame: &mut Frame, app: &mut App, titles: &[String], active: usize) {
    let theme = Theme { color: app.color };
    let secrets = app.input_secrets();
    let area = if titles.len() > 1 {
        let [bar, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(frame.area());
        frame.render_widget(Paragraph::new(tab_line(titles, active, theme)), bar);
        rest
    } else {
        frame.area()
    };
    // The message box grows with what is typed, wrapped to its width, up to four rows.
    let (input_rows, _) = input_rows(&app.input, usize::from(area.width).saturating_sub(2));
    let input_lines = u16::try_from(input_rows.len()).unwrap_or(u16::MAX).clamp(1, 4)
        + u16::try_from(secret_lines(&secrets, &app.send_anyway).len()).unwrap_or(0);
    // One column (D-163): the transcript, the input, the keys only when something needs them,
    // and one status line.
    let hints = hint_line(app, theme, area.width);
    let [body, input, hint_row, status] = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(input_lines + 2),
        Constraint::Length(u16::from(hints.is_some())),
        Constraint::Length(1),
    ])
    .areas(area);

    if app.terminal.shown {
        // The terminal fills the screen above the keys and the status line until ctrl+t hides
        // it; an approval prompt waits in the key line, never over the shell while keys go to it
        // (D-164). Once the user leaves the shell (ctrl+]), `y` answers the prompt, so it is
        // drawn: nothing is approved that isn't on screen.
        draw_terminal(frame, app, theme, body.union(input));
        if !app.typing_in_terminal() {
            draw_approval(frame, app, theme, body);
        }
    } else {
        // The left pane (`ctrl+l`) takes its width from the transcript's place; the input, the
        // keys and the status line keep the whole width, and a narrow screen keeps the
        // transcript alone.
        let main = if app.sidebar && body.width >= SIDEBAR_WIDTH + SIDEBAR_MIN_MAIN {
            let [side, main] = Layout::horizontal([Constraint::Length(SIDEBAR_WIDTH), Constraint::Min(0)]).areas(body);
            draw_sidebar(frame, app, theme, side);
            main
        } else {
            body
        };
        if app.landing() {
            draw_landing(frame, app, theme, main);
        } else {
            draw_transcript(frame, app, theme, main);
        }
        draw_input(frame, app, theme, input);
        draw_hints(frame, app, theme, body);
        draw_approval(frame, app, theme, body);
    }
    if let Some(hints) = hints {
        frame.render_widget(Paragraph::new(hints), hint_row);
    }
    frame.render_widget(Paragraph::new(status_line(app, theme)), status);
    draw_plan(frame, app, theme, body);
    // The place question comes before setup: nothing of the screen underneath shows.
    if app.place.is_none() {
        draw_setup(frame, app, theme, body);
    }
    draw_sessions(frame, app, theme, body);
    draw_replay(frame, app, theme, body);
    draw_accounts(frame, app, theme, body);
    draw_profile(frame, app, theme, body);
    draw_network(frame, app, theme, body);
    draw_policy(frame, app, theme, body);
    draw_knowledge(frame, app, theme, body);
    draw_mcp(frame, app, theme, body);
    draw_worktrees(frame, app, theme, body);
    draw_undo(frame, app, theme, body);
    draw_place(frame, app, theme, body);
    safe::scrub(frame.buffer_mut());
}

/// The tabs' bar: each tab's number and title, the active one highlighted.
fn tab_line(titles: &[String], active: usize, theme: Theme) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (index, title) in titles.iter().enumerate() {
        let style = if index == active { theme.accent().add_modifier(Modifier::REVERSED) } else { theme.dim() };
        spans.push(Span::styled(safe::line(&format!(" {} {} ", index + 1, title)), style));
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

fn pane(title: &str, focused: bool, theme: Theme) -> Block<'static> {
    let block = Block::bordered().title(format!(" {title} "));
    if focused { block.border_style(theme.accent()) } else { block }
}

fn status_line(app: &App, theme: Theme) -> Line<'static> {
    let mut spans = vec![Span::styled(" nixxa", theme.accent())];
    let part = |spans: &mut Vec<Span<'static>>, text: String, style: Style| {
        spans.push(Span::raw(" ─ "));
        spans.push(Span::styled(text, style));
    };
    match &app.sandbox {
        Some(caps) if caps.isolated => {
            part(&mut spans, format!("{} ● isolated", safe::line(&caps.backend)), theme.ok())
        }
        Some(caps) => part(&mut spans, format!("{} ○ NOT ISOLATED", safe::line(&caps.backend)), theme.bad()),
        None => {}
    }
    let (mode, style) = match app.mode {
        ApprovalMode::Auto => ("mode: AUTO", theme.bad().add_modifier(Modifier::BOLD)),
        ApprovalMode::Plan => ("mode: plan", Style::new()),
        ApprovalMode::Locked => ("mode: LOCKED", Style::new()),
        ApprovalMode::Ask => ("mode: ask", Style::new()),
    };
    part(&mut spans, mode.to_string(), style);
    if !app.directory.is_empty() {
        part(&mut spans, format!("cwd {}", safe::line(&short_path(Path::new(&app.directory)))), theme.dim());
    }
    if let Some(account) = &app.account {
        let model = app.brain.as_ref().map(|b| format!(" · {}", b.model)).unwrap_or_default();
        part(&mut spans, safe::line(&format!("{account}{model}")), Style::new());
    }
    if let Some(caps) = &app.sandbox {
        let style = match &caps.network {
            NetworkAccess::Controlled(NetworkPolicy::Off) => theme.dim(),
            NetworkAccess::Controlled(NetworkPolicy::Allow(_)) => theme.ok(),
            NetworkAccess::Controlled(NetworkPolicy::Open) | NetworkAccess::Unrestricted => {
                theme.bad().add_modifier(Modifier::BOLD)
            }
        };
        part(&mut spans, network::status(&caps.network), style);
    }
    if let Some((text, tone)) = app.policy.status() {
        part(&mut spans, text, tone_style(tone, theme));
    }
    if let Some(left) = &app.budget_left {
        if left.any() {
            part(&mut spans, budget_status(left), theme.pending());
        }
    }
    if let Some((text, ok)) = &app.checks_status {
        part(&mut spans, text.clone(), if *ok { theme.ok() } else { theme.bad() });
    }
    if app.notifications.unseen > 0 {
        part(&mut spans, format!("● {} new", app.notifications.unseen), theme.pending().add_modifier(Modifier::BOLD));
    }
    match app.terminal.state {
        TermState::Open => part(&mut spans, "terminal ●".into(), theme.ok()),
        TermState::Opening => part(&mut spans, "terminal …".into(), theme.pending()),
        TermState::Closed | TermState::Ended(_) => {}
    }
    if !app.sources.is_empty() {
        spans.push(Span::raw(" ─"));
        for source in &app.sources {
            let on = app.knowledge_sources.as_ref().is_none_or(|sources| sources.is_enabled(&source.id));
            let (icon, style) = match (&source.status, on) {
                (SourceStatus::Ready, true) => ("●", theme.ok()),
                (SourceStatus::Ready, false) | (SourceStatus::Missing, _) => ("○", theme.dim()),
                (SourceStatus::Error(_), true) => ("✗", theme.bad()),
                (SourceStatus::Error(_), false) => ("○", theme.dim()),
            };
            spans.push(Span::raw(format!(" {} ", safe::line(source.id.as_str()))));
            spans.push(Span::styled(icon, style));
        }
    }
    if let Some(release) = &app.update {
        part(&mut spans, format!("⬆ {} available", release.version), theme.pending());
    }
    let (cost, style) = cost(app.cost_micro_usd, app.cost_unknown, theme);
    part(&mut spans, cost, style);
    Line::from(spans)
}

/// A directory short enough for the status line: its last two components, with `…` in front
/// when there were more, so a deep path still says which folder it is and where it sits. A
/// path of one or two components is shown whole.
fn short_path(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect();
    if parts.len() <= 2 {
        return path.display().to_string();
    }
    let (parent, name) = (&parts[parts.len() - 2], &parts[parts.len() - 1]);
    let sep = std::path::MAIN_SEPARATOR;
    format!("…{sep}{parent}{sep}{name}")
}

/// A cost in dollars; `+?` when some of it isn't known, so it never reads as the whole (D-103).
fn cost(micro_usd: u64, unknown: bool, theme: Theme) -> (String, Style) {
    let dollars = dollars(micro_usd);
    if unknown { (format!("{dollars}+?"), theme.pending()) } else { (dollars, Style::new()) }
}

/// What is left of the configured budgets, briefly (Stage 14).
fn budget_status(left: &BudgetLeft) -> String {
    let tokens = |n: u64| if n >= 1_000 { format!("{:.1}k", n as f64 / 1_000.0) } else { n.to_string() };
    let mut parts: Vec<String> = Vec::new();
    if let Some(steps) = left.steps {
        parts.push(format!("{steps} steps"));
    }
    if let Some(n) = left.tokens {
        parts.push(format!("{} tokens", tokens(n)));
    }
    if let Some(minutes) = left.minutes {
        parts.push(format!("{minutes} min"));
    }
    if let Some(cost) = left.cost_micro_usd {
        parts.push(dollars(cost));
    }
    if let Some(cost) = left.account_cost_micro_usd {
        parts.push(format!("{} account", dollars(cost)));
    }
    format!("budget: {}{}", parts.join(" · "), if left.cost_unknown { " +?" } else { "" })
}

/// Dollars to the cent; under a cent but not nothing is `<$0.01`, so a cost never reads as free.
fn dollars(micro_usd: u64) -> String {
    if (1..10_000).contains(&micro_usd) {
        return "<$0.01".into();
    }
    format!("${}.{:02}", micro_usd / 1_000_000, micro_usd / 10_000 % 100)
}

/// The transcript (D-164): the conversation, each action as one line where it happened with
/// its output under it while expanded (`ctrl+o`), and job ends, wake-ups, plans and checks as
/// lines of their own. Everything drawn is safe.
fn draw_transcript(frame: &mut Frame, app: &mut App, theme: Theme, area: Rect) {
    let width = usize::from(area.width).max(1);
    let text_width = width.saturating_sub(LABEL).max(1);
    let chosen = app.selected();
    let marked = app.selected_explicitly();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut chosen_row = None;
    let (mut actions, mut happenings) = (0, 0);
    for message in 0..=app.conversation.len() {
        // What happened before this entry, in order.
        loop {
            if let Some((at, happening)) = app.happenings.get(happenings) {
                if at.message <= message && at.action <= actions {
                    lines.push(happening_line(happening, theme, width));
                    happenings += 1;
                    continue;
                }
            }
            let Some(activity) = app.activity.get(actions).filter(|activity| activity.at <= message) else { break };
            let line = activity_line(activity, theme, width);
            if chosen == Some(actions) {
                chosen_row = Some(lines.len());
            }
            lines.push(if marked && chosen == Some(actions) {
                line.patch_style(Style::new().add_modifier(Modifier::REVERSED))
            } else {
                line
            });
            if app.expanded.contains(&actions) {
                lines.extend(output_of(activity, theme, text_width));
            }
            actions += 1;
        }
        if let Some(entry) = app.conversation.get(message) {
            message_lines(&mut lines, entry.speaker, &entry.text, false, theme, text_width);
        }
    }
    if let Some(text) = app.streaming.as_ref().filter(|text| !text.trim().is_empty()) {
        message_lines(&mut lines, Speaker::Agent, &format!("{text}▌"), false, theme, text_width);
    }
    for text in &app.queued {
        message_lines(&mut lines, Speaker::User, &format!("{text} (queued)"), true, theme, text_width);
    }
    // Waiting on the model: a collapsed line under the chat, dimmed, its dots moving with the
    // spinner and the seconds counting from the turn's start (D-197). The first answer text,
    // an approval or the turn's end takes it away. Expanded (`ctrl+x`, or a click on it,
    // D-198), the reasoning streamed so far is shown under it.
    let mut thinking_at = None;
    if let Some(thinking) = app.thinking_line(Instant::now()) {
        thinking_at = Some(lines.len());
        lines.push(Line::from(Span::styled(thinking, theme.dim())));
        if app.thinking_open && app.reasoning.trim().is_empty() {
            // Some models never send it, or send it encrypted: say so, not an empty fold (D-204).
            lines.push(Line::from(Span::styled("  no readable reasoning from this model so far", theme.dim())));
        } else if app.thinking_open {
            for row in wrap(&safe::lines(&app.reasoning).join("\n"), text_width) {
                lines.push(Line::from(Span::styled(row, theme.dim())));
            }
        }
    }

    let height = usize::from(area.height);
    let max_back = lines.len().saturating_sub(height);
    // Reading history while the agent writes: what was read stays put instead of sliding up
    // with every new line.
    let grew = lines.len().saturating_sub(app.seen_lines);
    if app.scroll_back > 0 && grew > 0 {
        app.scroll_back = app.scroll_back.saturating_add(grew);
    }
    app.seen_lines = lines.len();
    // A newly chosen or expanded action's line is scrolled into view, once.
    if let (true, Some(row)) = (std::mem::take(&mut app.reveal), chosen_row) {
        let top = max_back - app.scroll_back.min(max_back);
        if row < top || row >= top + height {
            app.scroll_back = max_back - row.min(max_back);
        }
    }
    app.scroll_back = app.scroll_back.min(max_back);
    let top = max_back - app.scroll_back;
    // Where the thinking line is on screen, for a click on it (D-198). Reasoning longer than the
    // screen would push it off the top: it stays on the first row instead (D-204).
    let pinned = thinking_at.filter(|at| *at < top).map(|at| lines[at].clone());
    app.thinking_row = thinking_at
        .map(|at| at.saturating_sub(top))
        .filter(|row| *row < height)
        .and_then(|row| u16::try_from(row).ok())
        .map(|row| area.y + row);
    let mut visible: Vec<Line> = lines.into_iter().skip(top).take(height).collect();
    if let (Some(line), Some(first)) = (pinned, visible.first_mut()) {
        *first = line;
    }
    frame.render_widget(Paragraph::new(visible), area);
}

/// The landing for a new session: the mark, where Nixxa works, and the first things to try,
/// centered in the transcript's place. The first message gives way to the transcript.
fn draw_landing(frame: &mut Frame, app: &App, theme: Theme, area: Rect) {
    let lines = landing_lines(app, theme, area.width);
    let room = usize::from(area.height);
    let top = room.saturating_sub(lines.len()) / 2;
    let mut shown: Vec<Line<'static>> = vec![Line::default(); top];
    shown.extend(lines.into_iter().take(room.saturating_sub(top)));
    frame.render_widget(Paragraph::new(shown), area);
}

/// The landing's lines, each centered in `width`: the mark, the directory Nixxa works in, the
/// notes already on the conversation (startup warnings), then the first things to try. The
/// directory and the notes are untrusted, so they go through `safe::line`.
fn landing_lines(app: &App, theme: Theme, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width);
    let mark = theme.accent();
    let mut lines = vec![
        centered(Line::from(Span::styled("╭───────────╮", mark)), width),
        centered(Line::from(Span::styled("│   nixxa   │", mark.add_modifier(Modifier::BOLD))), width),
        centered(Line::from(Span::styled("╰───────────╯", mark)), width),
        centered(Line::from(Span::styled("a sandboxed agent harness", theme.dim())), width),
    ];
    if !app.directory.is_empty() {
        lines.push(Line::default());
        lines.push(centered(Line::from(Span::styled("working in", theme.dim())), width));
        lines.push(centered(Line::from(Span::styled(safe::line(&app.directory), Style::new())), width));
    }
    // Notes are why the session may differ from the usual one: kept in sight on the landing,
    // in the transcript's own label column, wrapped.
    if !app.conversation.is_empty() {
        lines.push(Line::default());
        for entry in &app.conversation {
            // The label column the note takes, then the text: a row never passes the width.
            for row in wrap(&safe::lines(&entry.text).join("\n"), width.saturating_sub(6)) {
                lines.push(Line::from(vec![
                    Span::styled("note  ", theme.dim().add_modifier(Modifier::BOLD)),
                    Span::styled(row, theme.dim()),
                ]));
            }
        }
    }
    lines.push(Line::default());
    lines.push(centered(Line::from(Span::styled("type a message to start", Style::new())), width));
    lines.push(centered(Line::from(Span::styled("/ commands · @ files · ctrl+k knowledge", theme.dim())), width));
    lines.push(centered(
        Line::from(Span::styled("ctrl+s sessions · ctrl+p policy · ctrl+l session · shift-tab mode", theme.dim())),
        width,
    ));
    lines
}

/// `line` with the spaces that center it in `width` in front (none when it is wider).
fn centered(line: Line<'static>, width: usize) -> Line<'static> {
    let pad = width.saturating_sub(line.width()) / 2;
    let mut spans = vec![Span::raw(" ".repeat(pad))];
    spans.extend(line.spans);
    Line::from(spans)
}

/// The width of the left pane (`ctrl+l`), and the columns the transcript keeps beside it: a
/// narrower screen shows the transcript alone.
const SIDEBAR_WIDTH: u16 = 30;
const SIDEBAR_MIN_MAIN: u16 = 40;

/// The left pane (`ctrl+l`): the session's title, its context, its skills and its MCP servers,
/// one section each. Untrusted names go through [`safe::line`].
fn draw_sidebar(frame: &mut Frame, app: &App, theme: Theme, area: Rect) {
    let block = Block::bordered().title(" Session ").border_style(theme.dim());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let heading = |lines: &mut Vec<Line<'static>>, title: &str| {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(title.to_string(), theme.accent().add_modifier(Modifier::BOLD)));
    };
    // The title: what was asked first, else the session's id, else "new"; the brain under it.
    lines.push(Line::from(Span::styled(truncate(&app.tab_title(), width), Style::new().add_modifier(Modifier::BOLD))));
    if let Some(brain) = &app.brain {
        let brain = format!("{} · {}", brain.provider, brain.model);
        lines.push(Line::styled(truncate(&safe::line(&brain), width), theme.dim()));
    }
    heading(&mut lines, "Context");
    let row = |label: &str, value: String| {
        Line::from(vec![Span::styled(format!("{label:<7}"), theme.dim()), Span::raw(value)])
    };
    lines.push(row("tokens", token_count(app.tokens.input + app.tokens.output)));
    // The latest step's input against the window, when the brain knows it: how full the context
    // is. Without a window the tokens are shown, never a guessed percentage.
    let window = app.brain.as_ref().and_then(|brain| brain.context_window).filter(|window| *window > 0);
    let used = match window {
        Some(window) => format!("{}%", (app.tokens.last_input.saturating_mul(100) / window).min(100)),
        None => token_count(app.tokens.last_input),
    };
    lines.push(row("used", used));
    lines.push(row("cached", token_count(app.tokens.cached)));
    heading(&mut lines, "Skills");
    let skills = app.skills.as_ref().map(|skills| skills.list()).unwrap_or_default();
    if skills.is_empty() {
        lines.push(Line::styled("none", theme.dim()));
    }
    for skill in skills {
        let (mark, style) = if skill.approved { ("●", theme.ok()) } else { ("○", theme.dim()) };
        lines.push(Line::from(vec![
            Span::styled(format!("{mark} "), style),
            Span::styled(truncate(&safe::line(&skill.name), width.saturating_sub(2)), style),
        ]));
    }
    heading(&mut lines, "MCPs");
    if app.mcp.is_empty() {
        lines.push(Line::styled("none", theme.dim()));
    }
    for name in &app.mcp {
        let status = app.sources.iter().find(|source| source.id.as_str() == name.as_str()).map(|source| &source.status);
        let (mark, style) = match status {
            Some(SourceStatus::Ready) => ("●", theme.ok()),
            Some(SourceStatus::Error(_)) => ("✗", theme.bad()),
            Some(SourceStatus::Missing) | None => ("○", theme.dim()),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{mark} "), style),
            Span::styled(truncate(&safe::line(name), width.saturating_sub(2)), style),
        ]));
    }
    let room = usize::from(inner.height);
    frame.render_widget(Paragraph::new(lines.into_iter().take(room).collect::<Vec<_>>()), inner);
}

/// A token count short enough for a narrow pane: `812`, `8.1k`, `1.2M`.
fn token_count(n: u64) -> String {
    if n < 1_000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{}.{}k", n / 1_000, n % 1_000 / 100)
    } else {
        format!("{}.{}M", n / 1_000_000, n % 1_000_000 / 100_000)
    }
}

/// A conversation entry's lines, its speaker in the label column, set apart by blank lines.
fn message_lines(
    lines: &mut Vec<Line<'static>>,
    speaker: Speaker,
    text: &str,
    waiting: bool,
    theme: Theme,
    width: usize,
) {
    if lines.last().is_some_and(|line| line.width() > 0) {
        lines.push(Line::default());
    }
    let (label, style) = match speaker {
        Speaker::User if waiting => ("you", theme.dim()),
        Speaker::User => ("you", Style::new()),
        Speaker::Agent => ("nixxa", theme.accent()),
        Speaker::System => ("note", theme.dim()),
        Speaker::Error => ("error", theme.bad()),
    };
    for (i, row) in wrap(&safe::lines(text).join("\n"), width).into_iter().enumerate() {
        let label = if i == 0 { label } else { "" };
        lines.push(Line::from(vec![
            Span::styled(format!("{label:<LABEL$}"), style.add_modifier(Modifier::BOLD)),
            Span::styled(row, if speaker == Speaker::User && !waiting { Style::new() } else { style }),
        ]));
    }
    lines.push(Line::default());
}

/// A job end, a wake-up, a missing checkpoint, a plan or the checks, as a transcript line.
/// Safe to draw.
fn happening_line(happening: &Happening, theme: Theme, width: usize) -> Line<'static> {
    let (icon, style, kind, target, how) = match happening {
        Happening::JobEnded { job, command, exit_code, status } => {
            let (icon, style) = if *exit_code == Some(0) { ("✓", theme.ok()) } else { ("✗", theme.bad()) };
            let how = match exit_code {
                Some(code) => format!("exit {code}"),
                None if status.contains("was lost") => "lost".to_string(),
                None if status.contains("time limit") => "timed out".to_string(),
                None if status.contains("stopped") => "stopped".to_string(),
                None => "killed".to_string(),
            };
            (icon, style, "Job", format!("{job} ended: {command}"), how)
        }
        Happening::WakeUp { jobs } => {
            let jobs: Vec<&str> = jobs.iter().map(|job| job.as_str()).collect();
            ("↻", theme.accent(), "Woke", format!("{} ended: the agent carries on", jobs.join(", ")), String::new())
        }
        Happening::NotUndoable { label, reason } => {
            ("✗", theme.bad(), "Undo", format!("no checkpoint {label}: {reason}"), "can't undo".to_string())
        }
        Happening::Plan { summary, steps } => {
            ("▸", theme.accent(), "Plan", format!("proposed: {summary}"), format!("{steps} steps"))
        }
        Happening::PlanEnded { what, how, ok } => {
            let style = if *ok { theme.ok() } else { theme.pending() };
            ("▪", style, "Plan", what.clone(), how.clone())
        }
        Happening::Checks { text, ok } => {
            let (icon, style) = if *ok { ("✓", theme.ok()) } else { ("✗", theme.bad()) };
            (icon, style, "Checks", text.clone(), String::new())
        }
    };
    entry_line((icon, style), kind, &safe::line(&target), &how, width)
}

/// One action as a transcript line: its state, what it did, its target and how long it took.
fn activity_line(activity: &Activity, theme: Theme, width: usize) -> Line<'static> {
    let timing = match activity.state {
        ActivityState::Proposed => "proposed".to_string(),
        ActivityState::Asking => "needs you".to_string(),
        ActivityState::Running => "running…".to_string(),
        ActivityState::Done => activity.observation.as_ref().map_or_else(String::new, |o| duration(o.duration_ms)),
        ActivityState::Denied => "denied".to_string(),
        ActivityState::Failed => "failed".to_string(),
    };
    let timing = if activity.auto_approved { format!("auto · {timing}") } else { timing };
    // A patch says how much it changed.
    let timing = match activity.observation.as_ref().map(|o| &o.outcome) {
        Some(Outcome::Patched { diff, .. }) => {
            let (added, removed) = diff_counts(diff);
            format!("+{added} -{removed} · {timing}")
        }
        _ => timing,
    };
    let (kind, target) = describe(&activity.request);
    // The project's checks and an approved plan's steps say so.
    let id = activity.request.id.as_str();
    let kind = if id.starts_with("check-") {
        "Check".to_string()
    } else if id.starts_with("plan") && id.contains('-') {
        format!("·{}", verb(&kind))
    } else {
        verb(&kind)
    };
    entry_line(state_icon(activity.state, theme), &kind, &target, &timing, width)
}

/// `✓ Ran cargo test  1.2 s`: the icon, the kind in bold, the target cut to fit, then how it
/// went.
fn entry_line(
    (icon, style): (&'static str, Style),
    kind: &str,
    target: &str,
    how: &str,
    width: usize,
) -> Line<'static> {
    let room = width.saturating_sub(2 + kind.chars().count() + 1 + 2 + how.chars().count());
    Line::from(vec![
        Span::styled(format!("{icon} "), style),
        Span::styled(format!("{kind} "), Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(truncate(target, room)),
        Span::styled(format!("  {how}"), style),
    ])
}

/// An action's kind as the word on its line: `Ran`, `Read`, `Edited`…; the others as they are.
fn verb(kind: &str) -> String {
    match kind {
        "exec" => "Ran",
        "read" => "Read",
        "write" => "Wrote",
        "edit" => "Edited",
        "list" => "Listed",
        other => other,
    }
    .to_string()
}

/// How long something took: `14 ms` under a second, else `1.2 s`.
fn duration(ms: u64) -> String {
    if ms < 1_000 { format!("{ms} ms") } else { format!("{:.1} s", ms as f64 / 1_000.0) }
}

fn state_icon(state: ActivityState, theme: Theme) -> (&'static str, Style) {
    match state {
        ActivityState::Proposed => ("·", theme.dim()),
        ActivityState::Asking => ("?", theme.pending()),
        ActivityState::Running => ("●", theme.pending()),
        ActivityState::Done => ("✓", theme.ok()),
        ActivityState::Denied | ActivityState::Failed => ("✗", theme.bad()),
    }
}

/// Lines added and removed by a unified diff (its `+++`/`---` headers aside).
fn diff_counts(diff: &str) -> (usize, usize) {
    let lines = || diff.lines().filter(|line| !line.starts_with("+++") && !line.starts_with("---"));
    (lines().filter(|line| line.starts_with('+')).count(), lines().filter(|line| line.starts_with('-')).count())
}

/// A unified diff's lines, coloured: what goes in green, what goes out red, hunk heads dim.
/// Every line through `safe::line`.
fn diff_lines(diff: &str, theme: Theme) -> Vec<Line<'static>> {
    output_lines(diff)
        .into_iter()
        .map(|line| {
            let style = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@") {
                theme.dim()
            } else if line.starts_with('+') {
                theme.ok()
            } else if line.starts_with('-') {
                theme.bad()
            } else {
                Style::new()
            };
            Line::styled(line, style)
        })
        .collect()
}

/// `(kind, target)` for an action, e.g. `("exec", "cargo test")` or `("notes", "search")`.
/// Both are safe to draw.
pub(crate) fn describe(request: &ActionRequest) -> (String, String) {
    let (kind, target) = match &request.action {
        Action::Subagent { task } => ("worker".into(), task.clone()),
        Action::Sandbox { action } => match action {
            SandboxAction::Exec { command, .. } => ("exec".into(), command.clone()),
            SandboxAction::ReadFile { path } => ("read".into(), path.clone()),
            SandboxAction::WriteFile { path, .. } => ("write".into(), path.clone()),
            SandboxAction::Patch { path, .. } => ("edit".into(), path.clone()),
            SandboxAction::ListDir { path } => ("list".into(), path.clone()),
            SandboxAction::JobStatus { job } => ("job-status".into(), job.to_string()),
            SandboxAction::JobOutput { job, .. } => ("job-output".into(), job.to_string()),
            SandboxAction::JobStop { job } => ("job-stop".into(), job.to_string()),
            SandboxAction::Diagnostics { paths } => ("diagnostics".into(), paths.join(" ")),
            SandboxAction::Definition { path, position } => {
                ("definition".into(), format!("{path}:{}:{}", position.line, position.column))
            }
            SandboxAction::References { path, position, .. } => {
                ("references".into(), format!("{path}:{}:{}", position.line, position.column))
            }
            SandboxAction::Hover { path, position } => {
                ("hover".into(), format!("{path}:{}:{}", position.line, position.column))
            }
            SandboxAction::RepoMap { budget, .. } => ("repo-map".into(), format!("{budget} tokens")),
        },
        Action::Knowledge { action } => match action {
            KnowledgeAction::Call { source, tool, args } => (source.to_string(), format!("{tool} {args}")),
            KnowledgeAction::Record { source, entry } => (source.to_string(), format!("record {}", entry.title)),
        },
        // The tool name is the model's: drawn safely, marked as a call that couldn't run.
        Action::Unavailable { tool, .. } => ("✗call".into(), format!("{tool} (can't run)")),
    };
    (safe::line(&kind), safe::line(&target))
}

/// An action's output, under its line while expanded (`ctrl+o`): why it ran, then what came of
/// it, indented and wrapped to `width`. Safe to draw.
fn output_of(activity: &Activity, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(reason) = &activity.request.reason {
        lines.push(Line::from(vec![
            Span::styled("why  ", theme.dim()),
            Span::raw(format!("\"{}\"", safe::line(reason))),
        ]));
    }
    match activity.observation.as_ref().map(|o| &o.outcome) {
        None => lines.push(Line::styled("waiting…", theme.dim())),
        Some(Outcome::Exec { exit_code, stdout, stderr }) => {
            let code = exit_code.map_or_else(|| "killed".to_string(), |c| c.to_string());
            lines.push(Line::from(vec![Span::styled("exit ", theme.dim()), Span::raw(code)]));
            lines.extend(output_lines(stdout).into_iter().map(Line::raw));
            lines.extend(output_lines(stderr).into_iter().map(|l| Line::styled(l, theme.bad())));
        }
        Some(Outcome::Text { content }) => lines.extend(output_lines(content).into_iter().map(Line::raw)),
        Some(Outcome::File { content, hash }) => {
            lines.push(Line::styled(format!("sha256 {}", safe::line(hash)), theme.dim()));
            lines.extend(output_lines(content).into_iter().map(Line::raw));
        }
        Some(Outcome::Patched { diff, hash }) => {
            let (added, removed) = diff_counts(diff);
            lines.push(Line::styled(format!("+{added} -{removed} · new sha256 {}", safe::line(hash)), theme.dim()));
            lines.extend(diff_lines(diff, theme));
        }
        Some(Outcome::Listing { entries }) => lines.extend(
            entries
                .iter()
                .map(|e| Line::raw(safe::line(&if e.is_dir { format!("{}/", e.name) } else { e.name.clone() }))),
        ),
        Some(Outcome::Written { bytes }) => lines.push(Line::raw(format!("wrote {bytes} bytes"))),
        Some(Outcome::Recorded { location }) => {
            lines.push(Line::raw(format!(
                "recorded{}",
                location.as_ref().map(|l| format!(" at {}", safe::line(l))).unwrap_or_default()
            )));
        }
        Some(Outcome::Denied { reason }) => {
            lines.push(Line::styled(format!("denied: {}", safe::line(reason)), theme.bad()))
        }
        Some(Outcome::Failed { message }) => {
            lines.push(Line::styled(format!("failed: {}", safe::line(message)), theme.bad()))
        }
        Some(Outcome::Started { job }) => lines.push(Line::raw(format!("started job {job}"))),
        Some(Outcome::Diagnostics { diagnostics, settled }) => {
            if !settled {
                lines.push(Line::styled("the server had not settled: this list may be incomplete", theme.pending()));
            } else if diagnostics.is_empty() {
                lines.push(Line::styled("no diagnostics", theme.dim()));
            }
            for d in diagnostics {
                let code = d.code.as_ref().map(|c| format!(" [{c}]")).unwrap_or_default();
                let text = format!(
                    "{:?} {}:{}:{} {}{code}",
                    d.severity, d.path, d.range.start.line, d.range.start.column, d.message
                );
                let style = if d.severity == nixxa_contracts::Severity::Error { theme.bad() } else { Style::default() };
                lines.push(Line::styled(safe::line(&text), style));
            }
        }
        Some(Outcome::Locations { locations }) => {
            if locations.is_empty() {
                lines.push(Line::styled("no places found", theme.dim()));
            }
            lines.extend(locations.iter().map(|l| {
                Line::raw(safe::line(&format!("{}:{}:{}", l.path, l.range.start.line, l.range.start.column)))
            }));
        }
        Some(Outcome::Hover { text }) => match text {
            Some(text) => lines.extend(output_lines(text).into_iter().map(Line::raw)),
            None => lines.push(Line::styled("nothing to say about that position", theme.dim())),
        },
        Some(Outcome::NoLanguageServer { why }) => {
            lines.push(Line::styled(format!("no language server: {}", safe::line(why)), theme.dim()))
        }
    }
    if activity.observation.as_ref().is_some_and(|o| o.truncated) {
        lines.push(Line::styled("(output truncated)", theme.dim()));
    }
    lines
        .into_iter()
        .flat_map(|line| {
            let style = line.spans.first().map_or(line.style, |span| line.style.patch(span.style));
            let text: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
            wrap(&text, width).into_iter().map(move |row| Line::styled(format!("{:LABEL$}{row}", ""), style))
        })
        .collect()
}

/// The user's terminal, full screen (`ctrl+t`): the emulator's cells, sized to the area.
fn draw_terminal(frame: &mut Frame, app: &mut App, theme: Theme, area: Rect) {
    let focused = app.focus == Focus::Terminal;
    let title = match &app.terminal.state {
        TermState::Opening => "Terminal: starting…".to_string(),
        TermState::Ended(why) => format!("Terminal: closed: {}", safe::line(why)),
        _ if app.terminal.share.is_some() => "Terminal: choose the lines to share".to_string(),
        _ if focused && app.terminal.typing => "Terminal: typing · ctrl+] leaves".to_string(),
        _ => "Terminal".to_string(),
    };
    let block = pane(&title, focused, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    app.terminal.layout(inner);
    app.terminal.render(frame.buffer_mut(), inner, theme.color);
    let back = app.terminal.scrolled();
    if back > 0 && inner.width > 0 {
        let note = format!(" ↑ {back} lines back · End returns ");
        let width = u16::try_from(note.chars().count()).unwrap_or(u16::MAX).min(inner.width);
        let corner = Rect { x: inner.right() - width, y: inner.y, width, height: 1 };
        frame.render_widget(Paragraph::new(Line::styled(note, theme.pending())), corner);
    }
    if focused {
        if let Some(position) = app.terminal.cursor(inner) {
            frame.set_cursor_position(position);
        }
    }
}

/// The most secrets the message pane lists; the rest are counted.
const SECRETS_SHOWN: usize = 3;

/// What the message pane says about the secrets in the message: what replaces each, or that it
/// goes as it is. Safe to draw.
fn secret_lines(secrets: &[Found], send_anyway: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = secrets
        .iter()
        .take(SECRETS_SHOWN)
        .enumerate()
        .map(|(n, found)| {
            let what = if send_anyway.contains(&found.placeholder) {
                "goes as it is (you chose; alt+".to_string() + &(n + 1).to_string() + " undoes)"
            } else {
                format!("becomes {} (alt+{} sends it as it is)", found.placeholder, n + 1)
            };
            safe::line(&format!("⚠ a {} {what}", found.kind))
        })
        .collect();
    if secrets.len() > SECRETS_SHOWN {
        lines.push(format!("⚠ … and {} more secrets are replaced", secrets.len() - SECRETS_SHOWN));
    }
    lines
}

/// The frames of the spinner by the message box while a turn runs: braille dots, one step a
/// tick of the terminal loop (#4).
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner's frame at `step`: it wraps around, so any step has one.
fn spinner(step: usize) -> &'static str {
    SPINNER[step % SPINNER.len()]
}

fn draw_input(frame: &mut Frame, app: &mut App, theme: Theme, area: Rect) {
    // A running turn turns the spinner in the title, so a model that is still working looks
    // different from one that is stuck (#4).
    let title = if app.busy { format!("Message {}", spinner(app.spinner)) } else { "Message".to_string() };
    let block = pane(&title, app.focus == Focus::Input, theme);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let ghost = app.ghost();
    let warnings = secret_lines(&app.input_secrets(), &app.send_anyway);
    let room = usize::from(inner.height).saturating_sub(warnings.len());
    let (rows, cursor) = input_rows(&app.input, usize::from(inner.width));
    let visible = rows.len().saturating_sub(room);
    let mut lines: Vec<Line> = rows.iter().skip(visible).map(|row| Line::raw(row.clone())).collect();
    // The rest of the chosen suggestion, after the cursor, as grey text; an empty message box
    // shows the keys instead, the only place they wait (D-164).
    let ghost = ghost.or_else(|| app.input.is_empty().then(|| idle_keys(app)));
    if let Some(ghost) = ghost {
        if let Some(last) = lines.last_mut() {
            last.spans.push(Span::styled(ghost, theme.dim()));
        }
    }
    lines.extend(warnings.into_iter().map(|warning| Line::styled(warning, theme.pending())));
    frame.render_widget(Paragraph::new(lines), inner);
    if app.focus == Focus::Input && inner.area() > 0 {
        let x =
            inner.x.saturating_add(u16::try_from(cursor.1).unwrap_or(u16::MAX)).min(inner.right().saturating_sub(1));
        let y =
            inner.y.saturating_add(u16::try_from(rows.len().saturating_sub(visible).saturating_sub(1)).unwrap_or(0));
        frame.set_cursor_position((x, y));
    }
}

/// The message box's rows as drawn: the input wrapped to `width`, the first row prefixed `> `
/// and every other row `  `, and where the cursor (after the last character) goes as
/// (row, column). A full last row puts the cursor on the row after it. Widths are terminal
/// columns, so a wide character (CJK, most emoji) counts as two.
fn input_rows(input: &str, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(3);
    let text_width = width - 2;
    let mut rows: Vec<String> = Vec::new();
    let mut cursor = (0, 2);
    let mut last_width = 0;
    for line in input.split('\n') {
        let line = safe::line(line);
        let chars: Vec<(char, usize)> = line.chars().map(|c| (c, cell_width(c))).collect();
        let mut start = 0;
        loop {
            let prefix = if rows.is_empty() { "> " } else { "  " };
            let remaining: usize = chars[start..].iter().map(|(_, w)| w).sum();
            if remaining <= text_width {
                rows.push(format!("{prefix}{}", chars[start..].iter().map(|(c, _)| c).collect::<String>()));
                cursor = (rows.len() - 1, 2 + remaining);
                last_width = 2 + remaining;
                break;
            }
            // How many characters fit; at least one, so a character wider than the row moves on.
            let mut fit = 0;
            let mut used = 0;
            while start + fit < chars.len() && used + chars[start + fit].1 <= text_width {
                used += chars[start + fit].1;
                fit += 1;
            }
            let fit = fit.max(1);
            // Break at the last space, keeping it at the end of the row; a long word is split.
            let window = &chars[start..start + fit];
            let take = window.iter().rposition(|(c, _)| *c == ' ').filter(|at| *at > 0).map_or(fit, |at| at + 1);
            rows.push(format!("{prefix}{}", chars[start..start + take].iter().map(|(c, _)| c).collect::<String>()));
            start += take;
        }
    }
    if last_width >= width {
        rows.push("  ".to_string());
        cursor = (rows.len() - 1, 2);
    }
    (rows, cursor)
}

/// The terminal columns a character takes, as ratatui draws it.
fn cell_width(c: char) -> usize {
    Span::raw(&*c.encode_utf8(&mut [0; 4])).width()
}

/// The keys, for the empty message box.
fn idle_keys(app: &App) -> String {
    let accounts = if app.setup_available { " · /connect accounts · /model" } else { "" };
    format!(
        "enter send · tab transcript · ctrl-o output · shift-tab mode · ctrl-t terminal · ctrl-s sessions{accounts} · ctrl-z undo · ctrl-p policy · ctrl-n network · ctrl-k knowledge · /mcp MCPs · ctrl-r worktrees · alt-enter newline · ctrl-c interrupt"
    )
}

/// The suggestion popup above the input: the commands or files matching the token being typed,
/// the chosen one highlighted. It covers the bottom of `area` (the conversation).
fn draw_hints(frame: &mut Frame, app: &mut App, theme: Theme, area: Rect) {
    let Some(completion) = app.popup() else { return };
    let shown = completion.hints.len().min(HINTS_SHOWN);
    let rows = u16::try_from(shown).unwrap_or(8);
    let height = rows + 2;
    if area.height < height {
        return;
    }
    let popup = Rect { x: area.x, y: area.bottom() - height, width: area.width.min(80), height };
    let selected = app.selected_hint().min(completion.hints.len().saturating_sub(1));
    // The window scrolls with the selection, so a hint below the first rows is still drawn.
    let first = (selected + 1).saturating_sub(shown);
    let room = usize::from(popup.width).saturating_sub(2 + 1 + NAME_COLUMN);
    let more = completion.hints.len() > shown;
    let lines: Vec<Line> = completion
        .hints
        .iter()
        .enumerate()
        .skip(first)
        .take(shown)
        .map(|(i, hint)| {
            let style = if i == selected { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
            Line::from(vec![
                Span::styled(format!(" {:<NAME_COLUMN$}", cut(&hint.text, NAME_COLUMN)), style),
                Span::styled(cut(&hint.description, room), theme.dim()),
            ])
        })
        .collect();
    let name = match completion.kind {
        Completing::Slash => "Commands",
        Completing::Mention => "Files",
    };
    let title = if more { format!("{name} {}/{}", selected + 1, completion.hints.len()) } else { name.to_string() };
    frame.render_widget(Clear, popup);
    frame.render_widget(Paragraph::new(lines).block(pane(&title, true, theme)), popup);
}

/// `text` cut to `cap` characters.
fn cut(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    text.chars().take(cap).collect()
}

/// The keys for what is on screen, or `None` when nothing needs them: then only the status line
/// shows under the input (D-164).
fn hint_line(app: &mut App, theme: Theme, width: u16) -> Option<Line<'static>> {
    let setup_keys = app.setup.as_ref().map(|setup| {
        let leave = match setup.step {
            Step::Choose { .. } if setup.first_run => "ctrl-c twice quit",
            Step::Choose { .. } => "esc cancel",
            _ => "esc back",
        };
        match &setup.step {
            Step::Vault(form) if form.stage == VaultStage::Offer => {
                "y keep accounts in an encrypted file · esc go on without saving".to_string()
            }
            Step::Vault(form) if form.stage == VaultStage::Found => {
                "m move them into the keychain · f keep using the file · esc use the keychain only".to_string()
            }
            Step::Vault(form) if form.keychain_works => "enter go on · ctrl-u clear · esc back".to_string(),
            Step::Vault(form) if form.stage == VaultStage::Unlock => {
                "enter unlock · ctrl-u clear · esc go on without your accounts".to_string()
            }
            Step::Vault(_) => "enter next · ctrl-u clear · esc back".to_string(),
            Step::Choose { .. } => format!("↑/↓ choose · enter select · {leave}"),
            Step::Pick(_) => format!("type to filter · ↑/↓ choose · enter select · {leave}"),
            Step::OpenRouterNotice => "y sign in · esc back".to_string(),
            Step::AnthropicChoice { .. } => "↑/↓ choose · enter sign in · esc back".to_string(),
            Step::SigningIn(wait) if wait.pastes_code() => "paste the code · enter sign in · esc cancel".to_string(),
            Step::SigningIn(_) => "esc cancel".to_string(),
            Step::Key(_) | Step::LocalUrl(_) => format!("enter check & save · ctrl-u clear · {leave}"),
            Step::Cloud(_) => format!(
                "↑/↓ field · type to edit · space change a choice · enter next / check & save · ctrl-u clear · {leave}"
            ),
        }
    });
    let keys = if let Some(picker) = &app.place {
        let back = if picker.second { " · esc back" } else { "" };
        format!("↑/↓ choose · enter select · 1-{} pick{back} · ctrl-c twice quit", picker.rows().len())
    } else if let Some(keys) = setup_keys {
        keys
    } else if app.replay.is_some() {
        "j/k or ↑/↓ step · pgup/pgdn ten · home/end ends · esc close (read-only: it never resumes the session)"
            .to_string()
    } else if app.sessions.is_some() {
        "type to search · ↑/↓ choose · enter resume · ctrl-v replay · ctrl-e export · ctrl-u clear · esc close"
            .to_string()
    } else if let Some(view) = &app.profile {
        if view.editing.is_some() {
            "type the value (empty: server default) · enter keep · ctrl-u clear · esc cancel".to_string()
        } else {
            let unsaved = if view.changed() { " (unsaved changes)" } else { "" };
            format!("↑/↓ choose · enter change · d server default · p preset · s save · esc back{unsaved}")
        }
    } else if let Some(view) = &app.accounts {
        match view.mode {
            crate::accounts_view::Mode::Renaming(_) => "type the new name · enter rename · ctrl-u clear · esc cancel",
            crate::accounts_view::Mode::ConfirmRemove => "y remove it · any other key keeps it",
            crate::accounts_view::Mode::LoadingModel(_) => "listing the models… · esc back",
            crate::accounts_view::Mode::ChoosingModel(_) => {
                "type to filter · ↑/↓ choose · enter use it · esc back"
            }
            crate::accounts_view::Mode::List => {
                "↑/↓ choose · enter use in this session · d default · p pin here · m model · e profile (local) · r rename · x remove · a add · esc close"
            }
        }
        .to_string()
    } else if app.network.open && app.network.adding.is_some() {
        "type a host, *.domain or an IP, with :port if not 443/80 · enter add · esc cancel".to_string()
    } else if app.network.open && !app.network.requested.is_empty() {
        "1 off · 2 allow · 3 open · ↑/↓ choose · space preset on/off · a add host · r add the hosts the project asks for · d remove · esc close".to_string()
    } else if app.network.open {
        "1 off · 2 allow · 3 open · ↑/↓ choose · space preset on/off · a add host · d remove · esc close".to_string()
    } else if app.policy.open && app.policy.pending.is_some() {
        "y accept the change · n keep the policy in force · esc close".to_string()
    } else if app.policy.open && app.checks.as_ref().is_some_and(|(_, confirmed)| !confirmed) {
        "c confirm the checks · esc close".to_string()
    } else if app.policy.open {
        "esc close".to_string()
    } else if let Some(view) = &app.undo {
        if view.confirming {
            "enter restore these files · esc back".to_string()
        } else {
            "←/→ further back / forward · ↑/↓ pgup/pgdn scroll · enter undo · esc close".to_string()
        }
    } else if app.typing_in_terminal() {
        if app.approval().is_some() {
            "an action waits for you: ctrl+] then y/n · until then every key goes to the shell".to_string()
        } else {
            "typing in the terminal: every key goes to the shell · ctrl+] leaves".to_string()
        }
    } else if app.focus == Focus::Terminal && app.terminal.share.is_some() {
        "↑/↓ first line · shift-↑/↓ last line · a all · enter put in the message · esc cancel".to_string()
    } else if let Some((_, view)) = &app.plan {
        match &view.typing {
            Some(crate::plan_view::Typing::Command(_)) => "type the command · enter keep it · esc cancel".to_string(),
            Some(crate::plan_view::Typing::Feedback(_)) => {
                "type what should change · enter send · esc cancel".to_string()
            }
            None => "a approve · ↑/↓ step · d remove/restore · e edit command · f feedback · r reject · pgup/pgdn"
                .to_string(),
        }
    } else if app.approval().is_some() {
        match &app.notice {
            Some(notice) if app.confirming_auto(std::time::Instant::now()) => safe::line(notice),
            _ => "y allow · n deny · shift-tab auto · ctrl-c interrupt".to_string(),
        }
    } else if let Some(notice) = &app.notice {
        safe::line(notice)
    } else if app.focus == Focus::Input && !app.input_secrets().is_empty() {
        "secrets in your message are replaced before it is sent · alt+1… send one as it is · enter send".to_string()
    } else if app.focus == Focus::Terminal {
        "i type · ↑/↓ pgup/pgdn scroll · s share with the agent · ctrl-t back to the transcript · ctrl+] twice sends ctrl+]"
            .to_string()
    } else if let Some(completion) = app.popup() {
        match completion.kind {
            Completing::Slash => "↑/↓ choose · tab complete · enter run · esc close".to_string(),
            Completing::Mention => "↑/↓ choose · tab or enter insert · esc close".to_string(),
        }
    } else if app.focus == Focus::Conversation {
        "↑/↓ choose an action · ctrl-o show/hide its output · pgup/pgdn scroll · end newest · tab back to the message"
            .to_string()
    } else {
        return None;
    };
    let urgent = app.place.is_some()
        || app.setup.is_some()
        || app.sessions.is_some()
        || app.network.open
        || app.policy.open
        || app.plan.is_some()
        || app.undo.is_some()
        || app.approval().is_some()
        || app.notice.is_some();
    let style = if urgent { theme.pending() } else { theme.dim() };
    Some(Line::styled(format!(" {}", truncate(&keys, usize::from(width).saturating_sub(1))), style))
}

/// The setup screen, over the panes. A key is only ever drawn masked.
fn draw_setup(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(setup) = app.setup.as_ref() else { return };
    let mut cursor: Option<(usize, usize)> = None;
    let (title, mut lines): (&str, Vec<Line>) = match &setup.step {
        Step::Vault(form) => {
            let path = safe::line(&form.path);
            let mut lines = if form.keychain_works {
                vec![
                    Line::raw(
                        "The OS keychain works, and accounts you added on a day it didn't are in an encrypted file:",
                    ),
                    Line::styled(path.clone(), theme.accent()),
                    Line::default(),
                ]
            } else {
                vec![
                    Line::raw("The OS keychain can't be used, so Nixxa can't keep your accounts there:"),
                    Line::styled(safe::line(&form.why), theme.dim()),
                    Line::default(),
                ]
            };
            match form.stage {
                VaultStage::Found => {
                    lines.push(Line::raw("They aren't listed until you choose:"));
                    lines.push(Line::default());
                    lines.push(Line::from(vec![
                        Span::styled("[m]", theme.ok()),
                        Span::raw(" move them into the keychain (the file is deleted once they are)"),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("[f]", theme.ok()),
                        Span::raw(" keep using the file this session"),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("[esc]", theme.dim()),
                        Span::raw(" use the keychain only; the file stays as it is"),
                    ]));
                }
                VaultStage::Offer => {
                    lines.push(Line::raw("Nixxa can keep them in a file encrypted with a passphrase you choose:"));
                    lines.push(Line::styled(path, theme.accent()));
                    lines.push(Line::styled(
                        "You type the passphrase once each session; it is never stored. Lose it and the accounts in the file are lost; nothing else is.",
                        theme.dim(),
                    ));
                    lines.push(Line::default());
                    lines.push(Line::from(vec![
                        Span::styled("[y]", theme.ok()),
                        Span::raw(" use an encrypted file    "),
                        Span::styled("[esc]", theme.dim()),
                        Span::raw(" go on without saving accounts (environment keys still work)"),
                    ]));
                }
                VaultStage::Create | VaultStage::Unlock | VaultStage::Move => {
                    let (prompt, label) = match (form.stage, form.confirming) {
                        (VaultStage::Move, _) => ("The file's passphrase, to move its accounts:", "Passphrase  "),
                        (VaultStage::Unlock, _) => ("Your accounts are in an encrypted file:", "Passphrase  "),
                        (_, false) => ("Choose a passphrase for the new file:", "Passphrase  "),
                        (_, true) => ("Type it again:", "Again       "),
                    };
                    lines.push(Line::raw(prompt));
                    // With a working keychain the file is already named above.
                    if !form.keychain_works {
                        lines.push(Line::styled(path, theme.dim()));
                    }
                    lines.push(Line::default());
                    let masked = form.masked();
                    cursor = Some((lines.len(), label.chars().count() + masked.chars().count()));
                    lines.push(Line::from(vec![Span::styled(label, theme.dim()), Span::raw(masked)]));
                    lines.push(Line::default());
                    let hint = if form.stage != VaultStage::Create {
                        "Typed once per session, never stored."
                    } else {
                        "At least 8 characters. Typed once per session, never stored."
                    };
                    lines.push(state_line(&form.state, hint, "Deriving the key…", theme));
                }
            }
            (
                if form.keychain_works {
                    " Accounts in an encrypted file "
                } else {
                    " Keep accounts without a keychain "
                },
                lines,
            )
        }
        Step::Choose { selected } => {
            let mut lines = vec![Line::raw("How should Nixxa think?"), Line::default()];
            let details = [
                "Claude, with your API key",
                "LM Studio, Ollama or another server on this machine",
                "many models, billed to your OpenRouter account",
                "a Claude subscription (Pro/Max), or a Console API key",
                "Gemini models, with a key from Google AI Studio",
                "GPT models, with a key from the OpenAI platform",
                "Mistral models, with a key from La Plateforme",
                "fast open models, with a Groq key",
                "a server you name, with its URL and a key",
                crate::cloud::CloudKind::Bedrock.blurb(),
                crate::cloud::CloudKind::Vertex.blurb(),
                crate::cloud::CloudKind::Azure.blurb(),
            ];
            for (i, (choice, detail)) in CHOICES.iter().zip(details).enumerate() {
                let marker = if i == *selected { "›" } else { " " };
                let style = if i == *selected { theme.accent() } else { Style::new() };
                lines.push(Line::from(vec![
                    Span::styled(format!("{marker} {}  {choice}", i + 1), style.add_modifier(Modifier::BOLD)),
                    Span::styled(format!(" — {detail}"), theme.dim()),
                ]));
            }
            (" Set up a model ", lines)
        }
        Step::Key(form) => {
            let masked = form.masked();
            cursor = Some((3, 5 + masked.chars().count()));
            let (ask, checked) = match (form.provider, &form.url) {
                (None, _) => (
                    "Paste an API key from the Anthropic Console (console.anthropic.com).".to_string(),
                    "It is checked with Anthropic, then kept in the OS keychain, never in a file.".to_string(),
                ),
                (Some(provider), Some(url)) if provider.custom_url => (
                    format!("Paste the API key for {}.", safe::line(url)),
                    "Its models are listed to check it; then it is kept in the OS keychain, never in a file."
                        .to_string(),
                ),
                (Some(provider), _) => (
                    format!("Paste an API key for {} ({}).", provider.name, provider.console),
                    format!(
                        "{} lists its models to check it; then it is kept in the OS keychain, never in a file.",
                        provider.name
                    ),
                ),
            };
            let mut lines = vec![
                Line::raw(ask),
                Line::styled(checked, theme.dim()),
                Line::default(),
                Line::from(vec![Span::styled("Key  ", theme.dim()), Span::raw(masked)]),
                Line::default(),
            ];
            let checking =
                if form.provider.is_some() { "Listing the models…" } else { "Checking the key with Anthropic…" };
            lines.push(state_line(&form.state, "Only the last four characters are ever shown.", checking, theme));
            (if form.provider.is_some() { " API key " } else { " Anthropic API key " }, lines)
        }
        Step::Cloud(form) => {
            let mut lines = vec![
                Line::raw(format!("{}: your own profile, which Nixxa reads but never copies.", form.kind.name())),
                Line::styled(form.kind.sign_in(), theme.dim()),
                Line::default(),
            ];
            let width = form.fields.iter().map(|f| f.label.chars().count()).max().unwrap_or(0) + 2;
            for (i, field) in form.fields.iter().enumerate() {
                let here = i == form.selected;
                let marker = if here { "›" } else { " " };
                let label = format!("{marker} {:<width$}", field.label);
                let value = safe::line(&field.value);
                if here && field.choices.is_empty() {
                    cursor = Some((lines.len(), label.chars().count() + value.chars().count()));
                }
                let style = if here { theme.accent() } else { Style::new() };
                lines.push(Line::from(vec![Span::styled(label, style), Span::raw(value)]));
                if here {
                    lines.push(Line::styled(format!("  {:<width$}{}", "", field.hint), theme.dim()));
                }
            }
            lines.push(Line::default());
            let checking = "Asking the cloud's tool for a session and the model for one short answer…";
            lines.push(state_line(&form.state, "enter on the last field checks and saves it", checking, theme));
            (" Cloud account ", lines)
        }
        Step::LocalUrl(form) => {
            let url = safe::line(&form.url);
            cursor = Some((3, 5 + url.chars().count()));
            let (ask, example) = if form.custom {
                (
                    "The address of an OpenAI-compatible server (ending in /v1). A key is next.",
                    "https:// for anything but this machine: a key never goes over plain http elsewhere.".to_string(),
                )
            } else {
                (
                    "The address of an OpenAI-compatible server on this machine (ending in /v1).",
                    format!("LM Studio: {LM_STUDIO_URL}   Ollama: {OLLAMA_URL}"),
                )
            };
            let mut lines = vec![
                Line::raw(ask),
                Line::styled(example, theme.dim()),
                Line::default(),
                Line::from(vec![Span::styled("URL  ", theme.dim()), Span::raw(url)]),
                Line::default(),
            ];
            let hint = if form.custom { "enter: next, the key" } else { "Start the server and load a model first." };
            lines.push(state_line(&form.state, hint, "Asking the server for its models…", theme));
            if form.custom {
                // One `custom:default` until the accounts screen (Stage 9 PR C) names more.
                lines.push(Line::default());
                lines.push(Line::styled(
                    "One such server for now: saving replaces the one set up before, if any (its URL and key).",
                    theme.pending(),
                ));
            }
            (if form.custom { " OpenAI-compatible server " } else { " Local model server " }, lines)
        }
        Step::Pick(picker) => {
            let openrouter = picker.source == Source::OpenRouter;
            let place = match &picker.source {
                Source::OpenRouter => "OpenRouter".to_string(),
                Source::Key(provider) if !provider.custom_url => provider.name.to_string(),
                Source::Account(account) => account.to_string(),
                _ => safe::line(&picker.url),
            };
            let mut lines = vec![
                Line::from(vec![Span::raw("Models on "), Span::styled(place, theme.dim())]),
                Line::from(vec![Span::styled("Filter ", theme.dim()), Span::raw(safe::line(&picker.filter))]),
            ];
            if openrouter {
                lines.push(Line::styled(PRIVACY_SHORT, theme.pending()));
            }
            if picker.env {
                lines.push(Line::styled(
                    "For the key in the environment: only the model you pick is saved, never the key.",
                    theme.dim(),
                ));
            }
            lines.push(Line::default());
            let visible = picker.visible();
            let room = usize::from(over.height).saturating_sub(if openrouter { 11 } else { 9 }).max(3);
            let first = (picker.selected + 1).saturating_sub(room);
            for (i, model) in visible.iter().enumerate().skip(first).take(room) {
                let chosen = i == picker.selected;
                let marker = if chosen { "›" } else { " " };
                let mut marks = String::new();
                if model.supports_tools == Some(true) && !openrouter {
                    marks.push_str("  tools ✓");
                }
                if model.free == Some(true) {
                    marks.push_str("  free");
                }
                let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
                lines.push(Line::from(vec![
                    Span::styled(format!("{marker} {}", safe::line(&model.id)), style),
                    Span::styled(marks, theme.ok()),
                ]));
            }
            if visible.is_empty() {
                lines.push(Line::styled("  no model matches", theme.dim()));
            } else if visible.len() > room {
                lines.push(Line::styled(format!("  … {} models, type to narrow", visible.len()), theme.dim()));
            }
            lines.push(Line::default());
            lines.push(state_line(
                &picker.state,
                "The model must be able to call tools to run actions.",
                "Checking the model…",
                theme,
            ));
            let title = match &picker.source {
                Source::OpenRouter => " Pick an OpenRouter model ",
                Source::Local => " Pick a local model ",
                Source::Key(_) => " Pick a model ",
                Source::Account(_) => " Pick a model for the account ",
            };
            (title, lines)
        }
        Step::OpenRouterNotice => {
            let mut lines = vec![Line::raw("Sign in with OpenRouter in your browser. Before you do:"), Line::default()];
            for line in PRIVACY_NOTICE {
                lines.push(Line::raw(format!("• {line}")));
            }
            lines.push(Line::default());
            lines.push(Line::from(vec![
                Span::styled("[y]", theme.ok()),
                Span::raw(" I understand, sign in    "),
                Span::styled("[esc]", theme.dim()),
                Span::raw(" back"),
            ]));
            (" OpenRouter: privacy ", lines)
        }
        Step::AnthropicChoice { selected } => {
            let mut lines = vec![
                Line::raw("Sign in with Anthropic in your browser."),
                Line::styled(
                    "Anthropic shows a code on its page; you paste it back here. Nixxa never sees your password.",
                    theme.dim(),
                ),
                Line::default(),
            ];
            let methods = [
                ("Claude subscription (Pro/Max)", "use your Claude plan with Nixxa"),
                ("Create an API key (Console)", "a permanent key for your Anthropic Console account"),
            ];
            for (i, (name, detail)) in methods.iter().enumerate() {
                let marker = if i == *selected { "›" } else { " " };
                let style = if i == *selected { theme.accent() } else { Style::new() };
                lines.push(Line::from(vec![
                    Span::styled(format!("{marker} {}  {name}", i + 1), style.add_modifier(Modifier::BOLD)),
                    Span::styled(format!(" — {detail}"), theme.dim()),
                ]));
            }
            lines.push(Line::default());
            lines.push(Line::styled("Your use of a Claude plan is between you and Anthropic.", theme.dim()));
            (" Sign in with Anthropic ", lines)
        }
        Step::SigningIn(wait) => {
            let provider = match wait.kind {
                SignInKind::OpenRouter => "OpenRouter",
                SignInKind::Anthropic(_) => "Anthropic",
            };
            let mut lines = Vec::new();
            match &wait.url {
                None => lines.push(Line::raw("Starting the sign-in…")),
                Some(url) => {
                    lines.push(Line::raw(if wait.browser_opened {
                        format!("Your browser opened {provider}'s sign-in page. If it didn't, open this address:")
                    } else {
                        "Open this address in your browser to sign in:".to_string()
                    }));
                    lines.push(Line::styled(safe::line(url), theme.accent()));
                }
            }
            lines.push(Line::default());
            if wait.pastes_code() {
                lines.push(Line::raw("After you approve, Anthropic shows a code. Paste it here:"));
                let masked = wait.masked();
                cursor = Some((lines.len(), 6 + masked.chars().count()));
                lines.push(Line::from(vec![Span::styled("Code  ", theme.dim()), Span::raw(masked)]));
                lines.push(Line::default());
                match &wait.state {
                    SetupState::Failed(message) => {
                        lines.push(Line::styled(format!("✗ {}", safe::line(message)), theme.bad()));
                        lines.push(Line::styled("enter: start again · esc: back", theme.dim()));
                    }
                    _ if wait.signed_in => {
                        lines.push(Line::styled("● Signed in. Saving the account…", theme.pending()))
                    }
                    SetupState::Checking => {
                        lines.push(Line::styled("● Waiting for the code… (esc to cancel)", theme.pending()))
                    }
                    SetupState::Editing => lines.push(Line::raw("enter: sign in · esc: cancel")),
                }
            } else {
                let waiting = if wait.signed_in {
                    "Signed in. Loading OpenRouter's models…"
                } else {
                    "Waiting for sign-in… (esc to cancel)"
                };
                match &wait.state {
                    SetupState::Failed(message) => {
                        lines.push(Line::styled(format!("✗ {}", safe::line(message)), theme.bad()));
                        lines.push(Line::styled("enter: try again · esc: back", theme.dim()));
                    }
                    _ => lines.push(Line::styled(format!("● {waiting}"), theme.pending())),
                }
            }
            (if wait.pastes_code() { " Sign in with Anthropic " } else { " Sign in with OpenRouter " }, lines)
        }
    };
    lines.insert(0, Line::default());
    // The sign-in page's address must copy cleanly: full width, no side borders to select by
    // accident.
    let full_width = matches!(setup.step, Step::SigningIn(_));
    let width = if full_width { over.width } else { over.width.min(84) };
    let side = if full_width { 0 } else { 2 };
    // Rows once wrapped to the panel's inner width, plus the border.
    let inner_width = usize::from(width.saturating_sub(side)).max(1);
    let rows: usize = lines.iter().map(|line| line.width().max(1).div_ceil(inner_width)).sum();
    let needed = u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(2);
    let height = needed.min(over.height);
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y + (over.height - height) / 2, width, height };
    let borders = if full_width { Borders::TOP | Borders::BOTTOM } else { Borders::ALL };
    let block = Block::default().borders(borders).title(title).border_style(theme.accent());
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), area);
    if let Some((row, column)) = cursor.filter(|_| setup.state() != Some(&SetupState::Checking)) {
        let x = inner.x.saturating_add(u16::try_from(column).unwrap_or(u16::MAX)).min(inner.right().saturating_sub(1));
        let y = inner.y.saturating_add(u16::try_from(row + 1).unwrap_or(u16::MAX));
        if y < inner.bottom() {
            frame.set_cursor_position((x, y));
        }
    }
}

/// The start-up question: the sandbox, or the real files of the current directory.
fn draw_place(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(picker) = app.place.as_ref() else { return };
    let question = if picker.second {
        "Sandbox with this directory: your real files, or a copy?"
    } else {
        "Where should the agent work?"
    };
    let mut lines = vec![
        Line::default(),
        Line::raw(question),
        Line::from(vec![Span::styled("Directory  ", theme.dim()), Span::raw(safe::line(&app.directory))]),
    ];
    if let Some(label) = crate::workplace::container_label() {
        lines.push(Line::from(vec![Span::styled("Sandbox    ", theme.dim()), Span::raw(label)]));
    }
    lines.push(Line::default());
    for (i, (_row, name, detail)) in picker.rows().iter().enumerate() {
        let chosen = i == picker.selected;
        let marker = if chosen { "›" } else { " " };
        let reason = picker.reason(i);
        let style = match (reason.is_some(), chosen) {
            (true, _) => theme.dim(),
            (false, true) => theme.accent(),
            (false, false) => Style::new(),
        };
        let (detail, detail_style) = match reason {
            Some(why) => (safe::line(why), theme.bad()),
            None => ((*detail).to_string(), theme.dim()),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{marker} {}  {name}", i + 1), style.add_modifier(Modifier::BOLD)),
            Span::styled(format!(" — {detail}"), detail_style),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled("Every action asks you first; shift-tab switches to Auto at any time.", theme.dim()));
    let width = over.width.min(84);
    let inner_width = usize::from(width.saturating_sub(2)).max(1);
    let rows: usize = lines.iter().map(|line| line.width().max(1).div_ceil(inner_width)).sum();
    // Two borders, plus one row for word wrapping, which can take more rows than the width says.
    let height = u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(3).min(over.height);
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y + (over.height - height) / 2, width, height };
    let block = Block::bordered().title(" Start ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), area);
}

/// The session list (`ctrl-s`), over the panes: this directory's sessions, then the others.
fn draw_sessions(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(list) = app.sessions.as_ref() else { return };
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
        .unwrap_or(Timestamp(0));
    let mut head = vec![
        Line::from(vec![
            Span::styled("Search  ", theme.dim()),
            Span::styled(format!("{}▌", safe::line(&list.query)), theme.accent()),
        ]),
        Line::default(),
    ];
    if list.loading() {
        head.push(Line::styled("Loading…", theme.dim()));
    }
    if let Some(why) = list.list_error() {
        head.push(Line::styled(format!("✗ {}", truncate(&safe::line(why), inner.saturating_sub(2))), theme.bad()));
    }
    if let Some(why) = &list.search_error {
        let why = truncate(&safe::line(why), inner.saturating_sub(18));
        head.push(Line::styled(format!("✗ search failed: {why}"), theme.bad()));
    }
    let rows = list.rows();
    if rows.is_empty() && !list.loading() && list.list_error().is_none() {
        let empty = if list.query.trim().is_empty() { "No sessions yet." } else { "Nothing matches." };
        head.push(Line::styled(empty, theme.dim()));
    }

    // Each row is a line, plus its snippet; a header starts each group.
    let mut body: Vec<Line> = Vec::new();
    let mut selected_line = 0;
    let mut group = None;
    for (i, row) in rows.iter().enumerate() {
        if group != Some(row.here) {
            group = Some(row.here);
            let title = if row.here { "This directory" } else { "Elsewhere" };
            body.push(Line::styled(title, theme.dim().add_modifier(Modifier::BOLD)));
        }
        let chosen = i == list.selected;
        if chosen {
            selected_line = body.len();
        }
        let workspace =
            if row.here { row.info.workspace.name.clone() } else { row.info.workspace.root.display().to_string() };
        let first = row.info.first_message.as_deref().and_then(|t| t.lines().next()).unwrap_or("(no message)");
        let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
        let mut spans = vec![
            Span::styled(if chosen { "› " } else { "  " }, style),
            Span::styled(format!("{:<11}", ago(now, row.info.started_at)), theme.dim()),
            Span::styled(truncate(&safe::line(&workspace), 24), style),
            Span::styled(format!("  {}  ", truncate(&safe::line(&row.info.account.to_string()), 24)), theme.dim()),
        ];
        if row.open {
            spans.push(Span::styled("(open) ", theme.ok()));
        } else if row.busy {
            spans.insert(1, Span::styled("(open in another Nixxa) ", theme.bad()));
        }
        let used: usize = spans.iter().map(Span::width).sum();
        spans.push(Span::styled(truncate(&safe::line(first), inner.saturating_sub(used)), style));
        body.push(Line::from(spans));
        if let Some(snippet) = row.snippet {
            let snippet = truncate(&safe::line(snippet), inner.saturating_sub(15));
            body.push(Line::styled(format!("             {snippet}"), theme.dim()));
        }
    }

    let height = over.height;
    let room = usize::from(height.saturating_sub(2)).saturating_sub(head.len()).max(1);
    // Keep the selected row (and its snippet) in view.
    let skip = (selected_line + 2).saturating_sub(room);
    let lines: Vec<Line> = head.into_iter().chain(body.into_iter().skip(skip).take(room)).collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height };
    let block = Block::bordered().title(" Sessions ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// The replay of a stored session (#4, Stage 14), over the panes: a read-only timeline. Every
/// string is the session's own (already scrubbed when stored), through `safe::line`.
fn draw_replay(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = &app.replay else { return };
    let width = over.width.min(120);
    let inner = usize::from(width.saturating_sub(2));
    let lines: Vec<Line> = view
        .lines(usize::from(over.height.saturating_sub(2)))
        .into_iter()
        .map(|(tone, text)| Line::styled(truncate(&safe::line(&text), inner), tone_style(tone, theme)))
        .collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let title = format!(" Replay (read-only) · {}/{} ", view.selected + 1, view.len());
    let block = Block::bordered().title(title).border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// How an account signs in, in a word or two.
fn method_words(method: AuthMethod) -> &'static str {
    match method {
        AuthMethod::ApiKey => "API key",
        AuthMethod::Cloud => "cloud",
        AuthMethod::SignIn => "signed in",
        AuthMethod::Local => "local server",
        AuthMethod::Env => "environment",
    }
}

/// What an account has used, in one line; an unknown cost is never shown as the whole (D-103).
pub(crate) fn usage_words(usage: Option<&AccountUsage>) -> String {
    let Some(usage) = usage.filter(|u| u.steps + u.unknown_steps > 0) else { return "nothing used yet".into() };
    let tokens = |n: u64| if n >= 1_000 { format!("{:.1}k", n as f64 / 1_000.0) } else { n.to_string() };
    // A model on the user's own server costs nothing, even for a step cut short (D-112).
    let unknown =
        usage.account.provider.as_str() != crate::wiring::LOCAL && usage.unpriced_steps + usage.unknown_steps > 0;
    let dollars = dollars(usage.cost_micro_usd);
    let mut words = format!(
        "{dollars}{} · {} step{} · {} in / {} out",
        if unknown { "+?" } else { "" },
        usage.steps,
        if usage.steps == 1 { "" } else { "s" },
        tokens(usage.input_tokens),
        tokens(usage.output_tokens)
    );
    if usage.unpriced_steps > 0 {
        words.push_str(&format!(" · {} unpriced", usage.unpriced_steps));
    }
    if usage.unknown_steps > 0 {
        words.push_str(&format!(" · {} cut short (unknown)", usage.unknown_steps));
    }
    words
}

/// The accounts screen (`/connect`, D-106), over the panes. Labels, hints and models are the
/// user's or a server's: every one goes through `safe::line`.
fn draw_accounts(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = app.accounts.as_ref() else { return };
    let width = over.width.min(120);
    let inner = usize::from(width.saturating_sub(2));
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    // Choosing a model replaces the list with the picker.
    if let crate::accounts_view::Mode::ChoosingModel(picker) = &view.mode {
        let account = match &picker.source {
            Source::Account(account) => account.to_string(),
            _ => String::new(),
        };
        let mut lines = vec![
            Line::from(vec![
                Span::raw("A new model for "),
                Span::styled(safe::line(&account), theme.accent()),
                Span::styled(" (used from the next turn on)", theme.dim()),
            ]),
            Line::from(vec![Span::styled("Filter ", theme.dim()), Span::raw(safe::line(&picker.filter))]),
            Line::default(),
        ];
        let visible = picker.visible();
        let room = usize::from(over.height).saturating_sub(7).max(1);
        let first = (picker.selected + 1).saturating_sub(room);
        for (i, model) in visible.iter().enumerate().skip(first).take(room) {
            let chosen = i == picker.selected;
            let marker = if chosen { "›" } else { " " };
            let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
            lines.push(Line::from(Span::styled(format!("{marker} {}", safe::line(&model.id)), style)));
        }
        if visible.is_empty() {
            lines.push(Line::styled("  no model matches", theme.dim()));
        } else if visible.len() > room {
            lines.push(Line::styled(format!("  … {} models, type to narrow", visible.len()), theme.dim()));
        }
        lines.push(Line::default());
        lines.push(state_line(&picker.state, "enter uses it from the next turn on", "Checking the model…", theme));
        let block = Block::bordered().title(" Change model ").border_style(theme.accent());
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines).block(block), area);
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    if view.loading() {
        lines.push(Line::styled("Loading…", theme.dim()));
    }
    if let Some(why) = view.error() {
        lines.push(Line::styled(format!("✗ {}", truncate(&safe::line(why), inner.saturating_sub(2))), theme.bad()));
    }
    let rows = view.rows();
    if rows.is_empty() && !view.loading() && view.error().is_none() {
        lines.push(Line::styled("No accounts yet: a adds one.", theme.dim()));
    }
    let mut selected_line = 0;
    for (i, row) in rows.iter().enumerate() {
        let chosen = i == view.selected;
        if chosen {
            selected_line = lines.len();
        }
        let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
        let in_use = view.in_use.as_ref() == Some(&row.info.account);
        let mut spans = vec![
            Span::styled(if chosen { "› " } else { "  " }, style),
            Span::styled(if in_use { "● " } else { "  " }, theme.ok()),
            Span::styled(truncate(&safe::line(&row.info.account.to_string()), 28), style),
        ];
        let model = row.model.as_deref().unwrap_or("no model chosen");
        spans.push(Span::styled(format!("  {}", truncate(&safe::line(model), 28)), theme.dim()));
        let hint = row.info.hint.as_deref().map(|h| format!(" …{}", safe::line(h))).unwrap_or_default();
        spans.push(Span::styled(format!("  {}{hint}", method_words(row.info.method)), theme.dim()));
        for (on, tag, tone) in [
            (in_use, "in use", theme.ok()),
            (row.default, "default", theme.accent()),
            (row.pinned_here, "pinned here", theme.pending()),
            (row.env, "from the environment", theme.dim()),
        ] {
            if on {
                spans.push(Span::styled(format!("  {tag}"), tone));
            }
        }
        lines.push(Line::from(spans));
        lines.push(Line::styled(
            format!("      {}", truncate(&usage_words(row.usage.as_ref()), inner.saturating_sub(6))),
            theme.dim(),
        ));
    }
    if let Some(overview) = view.overview() {
        if !overview.gone.is_empty() {
            lines.push(Line::default());
            lines.push(Line::styled("Earlier names and removed accounts", theme.dim().add_modifier(Modifier::BOLD)));
            for usage in &overview.gone {
                let name = truncate(&safe::line(&usage.account.to_string()), 28);
                lines.push(Line::styled(format!("    {name}  {}", usage_words(Some(usage))), theme.dim()));
            }
        }
        for problem in &overview.problems {
            lines.push(Line::styled(
                format!("✗ {}", truncate(&safe::line(problem), inner.saturating_sub(2))),
                theme.bad(),
            ));
        }
    }
    let selected = rows.get(view.selected).map(|r| safe::line(&r.info.account.to_string())).unwrap_or_default();
    let mut foot: Vec<Line> = Vec::new();
    match &view.mode {
        crate::accounts_view::Mode::Renaming(label) => foot.push(Line::from(vec![
            Span::styled(format!("New name for {selected}: "), theme.dim()),
            Span::styled(format!("{}▌", safe::line(label)), theme.accent()),
        ])),
        crate::accounts_view::Mode::ConfirmRemove => foot.push(Line::styled(
            format!("Remove {selected}? Its key or sign-in leaves this machine; what it used stays in the totals."),
            theme.pending(),
        )),
        crate::accounts_view::Mode::LoadingModel(account) => {
            foot.push(Line::styled(format!("Listing {account}'s models…"), theme.pending()))
        }
        crate::accounts_view::Mode::ChoosingModel(_) | crate::accounts_view::Mode::List => {}
    }
    if let Some((message, ok)) = &view.message {
        foot.push(Line::styled(truncate(&safe::line(message), inner), if *ok { theme.ok() } else { theme.bad() }));
    }
    let room =
        usize::from(over.height.saturating_sub(2)).saturating_sub(foot.len() + usize::from(!foot.is_empty())).max(1);
    let skip = (selected_line + 2).saturating_sub(room);
    let mut shown: Vec<Line> = lines.into_iter().skip(skip).take(room).collect();
    if !foot.is_empty() {
        shown.push(Line::default());
        shown.extend(foot);
    }
    let block = Block::bordered().title(" Accounts ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(shown).block(block), area);
}

/// A local model's profile (#13, D-110), over the accounts screen. The model's name and the
/// server's words are untrusted: every one goes through `safe::line`.
fn draw_profile(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    use crate::profile_view::FIELDS;
    use nixxa_brain::ServerContext;
    let Some(view) = app.profile.as_ref() else { return };
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let data = &view.data;
    let mut lines = vec![Line::from(vec![
        Span::styled(safe::line(&data.account.to_string()), theme.accent()),
        Span::styled(format!(" · {}", truncate(&safe::line(&data.model), inner.saturating_sub(30))), theme.dim()),
    ])];
    let cap = view.draft.context_window;
    let (context, tone) = match &data.context {
        Ok(ServerContext::Loaded(n)) => (
            format!(
                "The server has it loaded with {n} tokens of context; Nixxa keeps each request inside {}.",
                cap.map_or(*n, |cap| cap.min(*n))
            ),
            theme.ok(),
        ),
        Ok(ServerContext::NotLoaded { max }) => (
            format!(
                "Not loaded yet{}: {}",
                max.map(|m| format!(" (the model takes up to {m} tokens)")).unwrap_or_default(),
                match cap {
                    Some(cap) => format!("{cap} tokens are assumed (the context window below) until it is."),
                    None => "load it, or set the context window below to what the server loads it at; until \
                             then Nixxa can't size a request for it."
                        .to_string(),
                }
            ),
            theme.pending(),
        ),
        Ok(ServerContext::Unknown) => (
            format!(
                "The server doesn't say what context it loads with: {} tokens are assumed (the context window below).",
                cap.unwrap_or(32_768)
            ),
            theme.pending(),
        ),
        Err(why) => (format!("✗ couldn't ask the server: {why}"), theme.bad()),
    };
    lines.push(Line::styled(truncate(&safe::line(&context), inner), tone));
    lines.push(Line::styled(
        match &data.preset {
            Some((name, _)) => format!("Preset for this model: {name} (p fills it in)."),
            None => "No preset for this model: unset settings are the server's and the model's own.".to_string(),
        },
        theme.dim(),
    ));
    lines.push(Line::default());
    for (i, field) in FIELDS.iter().enumerate() {
        let chosen = i == view.selected;
        let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
        let edited = field.value(&view.draft) != field.value(&data.profile);
        let value = truncate(&safe::line(&field.value(&view.draft)), inner.saturating_sub(42));
        lines.push(Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, style),
            Span::styled(format!("{:<36}", field.label()), style),
            Span::styled(value, if edited { theme.pending() } else { theme.dim() }),
            Span::styled(if edited { " •" } else { "" }, theme.pending()),
        ]));
    }
    if view.draft.tool_mode == nixxa_brain::ToolMode::Prompted {
        lines.push(Line::default());
        lines.push(Line::styled(
            "Prompted tool calls: for models without tool calling. The tools are described in the instructions and \
             the model answers with a JSON block.",
            theme.dim(),
        ));
    }
    if let Some(text) = &view.editing {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled(format!("{}: ", view.field().label()), theme.dim()),
            Span::styled(format!("{}▌", safe::line(text)), theme.accent()),
        ]));
    }
    if let Some((message, ok)) = &view.message {
        lines.push(Line::default());
        lines.push(Line::styled(truncate(&safe::line(message), inner), if *ok { theme.ok() } else { theme.bad() }));
    }
    let height = (u16::try_from(lines.len()).unwrap_or(u16::MAX) + 2).min(over.height);
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height };
    let block = Block::bordered().title(" Model profile ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), area);
}

/// The undo view (`/undo`, `ctrl+z`), over the panes: which checkpoint, what going back to it
/// changes, and what it can't bring back. Paths, diffs, link targets and labels come from the
/// workspace or the agent: every one goes through `safe::line`.
fn draw_undo(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = app.undo.as_ref() else { return };
    let width = over.width.min(120);
    let inner = usize::from(width.saturating_sub(2));
    let choice = view.chosen();
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Go back to the workspace as it was ", theme.dim()),
            Span::styled(truncate(&safe::line(&choice.label), inner.saturating_sub(36)), theme.accent()),
        ]),
        Line::styled(
            format!("{} of {} · ← further back, → forward", view.selected + 1, view.choices.len()),
            theme.dim(),
        ),
        Line::default(),
    ];
    let mut not_covered: Vec<String> = Vec::new();
    match &view.diff {
        UndoDiff::Loading => lines.push(Line::styled("Looking at what changed since…", theme.dim())),
        UndoDiff::Failed(why) => lines.push(Line::styled(format!("✗ {}", safe::line(why)), theme.bad())),
        UndoDiff::Ready(diff) if diff.is_empty() => {
            lines.push(Line::styled("Nothing changed since then: there is nothing to undo.", theme.dim()));
            not_covered.clone_from(&diff.not_covered);
        }
        UndoDiff::Ready(diff) => {
            let n = diff.changes.len();
            lines.push(Line::raw(format!("Undoing changes {n} path{}:", if n == 1 { "" } else { "s" })));
            for change in &diff.changes {
                let what = undo::what_undo_does(change);
                let style = match what {
                    "remove" => theme.bad(),
                    "restore" => theme.ok(),
                    _ => theme.pending(),
                };
                let why = match what {
                    "remove" => "  (made since)",
                    "restore" => "  (deleted since)",
                    _ => "",
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {what:<8}"), style),
                    Span::raw(truncate(&safe::line(&change.path), inner.saturating_sub(28))),
                    Span::styled(why, theme.dim()),
                ]));
            }
            for change in diff.changes.iter().filter(|c| c.diff.is_some()) {
                lines.push(Line::default());
                lines.extend(diff_lines(change.diff.as_deref().unwrap_or_default(), theme));
            }
            not_covered.clone_from(&diff.not_covered);
        }
    }
    lines.push(Line::default());
    lines.push(Line::styled("What an undo can't bring back:", theme.pending()));
    let mut cannot = vec![
        "network requests, and what was sent or downloaded".to_string(),
        "anything outside the workspace: /tmp, other folders, other machines".to_string(),
        "the agent's background jobs: they are stopped first; your terminal (ctrl+t) keeps running".to_string(),
    ];
    if !not_covered.is_empty() {
        cannot.push(format!("left out of checkpoints, left as they are: {}", not_covered.join(", ")));
    }
    for missing in app.checkpoints.missing_after(choice) {
        cannot
            .push(format!("no checkpoint {} ({}): you can't go back to just before it", missing.label, missing.reason));
    }
    for line in cannot {
        lines.push(Line::raw(format!("  · {}", truncate(&safe::line(&line), inner.saturating_sub(4)))));
    }
    if view.confirming {
        lines.push(Line::default());
        lines.push(Line::styled(
            "Restore these files? enter restores, esc goes back.",
            theme.bad().add_modifier(Modifier::BOLD),
        ));
    }
    let height = over.height;
    let room = usize::from(height.saturating_sub(2)).max(1);
    let skip = view.scroll.min(lines.len().saturating_sub(room));
    let shown: Vec<Line> = lines.into_iter().skip(skip).take(room).collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height };
    let block = Block::bordered().title(" Undo ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(shown).block(block), area);
}

/// The network settings (`ctrl+n`), over the panes: the mode, the allowed hosts, and the
/// requests made so far. Hosts and reasons come from commands: every one goes through
/// `safe::line`.
fn draw_network(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let panel = &app.network;
    if !panel.open {
        return;
    }
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let mut lines: Vec<Line> = Vec::new();
    match app.sandbox.as_ref().map(|caps| &caps.network) {
        None => lines.push(Line::styled("Choose where the agent works first.", theme.dim())),
        Some(NetworkAccess::Unrestricted) => {
            lines.push(Line::styled("The network isn't restricted here.", theme.bad().add_modifier(Modifier::BOLD)));
            lines.push(Line::raw(
                "This directory isn't isolated: commands reach whatever this machine can. To control the network, \
                 start Nixxa in a sandbox.",
            ));
        }
        Some(NetworkAccess::Controlled(_)) => {
            let mode = |n: &str, name: &str, this: Mode| {
                let on = panel.mode == this;
                let style = if on { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
                Span::styled(format!("{} {n} {name}   ", if on { "●" } else { "○" }), style)
            };
            lines.push(Line::from(vec![
                Span::styled("Mode  ", theme.dim()),
                mode("1", "Off", Mode::Off),
                mode("2", "Allow", Mode::Allow),
                mode("3", "Open", Mode::Open),
            ]));
            if panel.confirm_open {
                lines.push(Line::styled(
                    "Open lets commands reach every public host (still logged; local and private addresses stay \
                     blocked). Press 3 again to open it.",
                    theme.pending(),
                ));
            }
            if let Some(why) = &panel.error {
                lines.push(Line::styled(
                    format!("✗ {}", truncate(&safe::line(why), inner.saturating_sub(2))),
                    theme.bad(),
                ));
            }
            lines.push(Line::default());
            let used = if panel.mode == Mode::Allow { "" } else { "  (used in Allow mode)" };
            lines.push(Line::styled(format!("Allowed hosts{used}"), theme.dim().add_modifier(Modifier::BOLD)));
            for (i, (preset, on)) in PRESETS.iter().zip(&panel.presets).enumerate() {
                let chosen = i == panel.selected;
                let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
                let hosts = truncate(&network::preset_hosts(preset), inner.saturating_sub(22));
                lines.push(Line::from(vec![
                    Span::styled(if chosen { "› " } else { "  " }, style),
                    Span::styled(format!("[{}] {:<10}", if *on { "x" } else { " " }, preset.name), style),
                    Span::styled(format!("  {hosts}"), theme.dim()),
                ]));
            }
            for (i, rule) in panel.hosts.iter().enumerate() {
                let chosen = PRESETS.len() + i == panel.selected;
                let style = if chosen { theme.accent().add_modifier(Modifier::BOLD) } else { Style::new() };
                let host = truncate(&safe::line(&rule.to_string()), inner.saturating_sub(6));
                lines.push(Line::styled(format!("{}• {host}", if chosen { "› " } else { "  " }), style));
            }
            if !panel.requested.is_empty() {
                lines.push(Line::default());
                lines.push(Line::styled(
                    "Asked for by the project (only a request; r adds them to the allowed hosts)",
                    theme.pending().add_modifier(Modifier::BOLD),
                ));
                for (rule, source) in &panel.requested {
                    let added = if panel.hosts.contains(rule) { "  added" } else { "" };
                    let text = format!("  • {}  ({}){added}", safe::line(&rule.to_string()), safe::line(source));
                    lines.push(Line::styled(truncate(&text, inner), theme.pending()));
                }
            }
            if let Some(typed) = &panel.adding {
                lines.push(Line::from(vec![
                    Span::styled("  Add  ", theme.dim()),
                    Span::styled(format!("{}▌", safe::line(typed)), theme.accent()),
                ]));
            }
        }
    }
    lines.push(Line::default());
    lines.push(Line::styled("Recent requests", theme.dim().add_modifier(Modifier::BOLD)));
    if panel.requests.is_empty() {
        lines.push(Line::styled("None yet.", theme.dim()));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| Timestamp(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
        .unwrap_or(Timestamp(0));
    let room = usize::from(over.height.saturating_sub(2)).saturating_sub(lines.len()).max(1);
    for request in panel.requests.iter().rev().take(room) {
        let who = request.job.as_ref().map_or_else(|| "agent".to_string(), |job| safe::line(job.as_str()));
        let target = format!("{}:{}", safe::line(&request.host), request.port);
        let mut spans =
            vec![Span::styled(format!("{:<10} {:<6} ", ago(now, request.time), truncate(&who, 6)), theme.dim())];
        match &request.result {
            NetResult::Allowed => {
                spans.push(Span::styled("✓ ", theme.ok()));
                spans.push(Span::raw(format!("{target}  ")));
                spans.push(Span::styled(size(request.bytes_down), theme.dim()));
            }
            NetResult::Blocked { reason } => {
                spans.push(Span::styled("✗ ", theme.bad()));
                spans.push(Span::raw(format!("{target}  ")));
                let used: usize = spans.iter().map(Span::width).sum();
                spans.push(Span::styled(truncate(&safe::line(reason), inner.saturating_sub(used)), theme.bad()));
            }
        }
        lines.push(Line::from(spans));
    }
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" Network ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
}

/// The policy view (`ctrl+p`, #5), over the panes: the rules in force and where each came
/// from, how protected paths are kept, and a change waiting for the user. Patterns, file names
/// and problems come from files in the repository: every one goes through `safe::line`.
fn draw_policy(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    if !app.policy.open {
        return;
    }
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let mut shown = app.policy.lines();
    // The project's checks (D-085): what runs after a turn that changes files, and whether the
    // user confirmed it.
    if let Some((checks, confirmed)) = &app.checks {
        shown.push((Tone::Plain, String::new()));
        shown.push((Tone::Heading, format!("Checks, after every turn that changes files (from {})", checks.from)));
        shown.extend(checks.commands.iter().map(|command| (Tone::Plain, format!("  {command}"))));
        if *confirmed {
            shown.push((Tone::Ok, "  confirmed for this project".into()));
        } else {
            shown.push((
                Tone::Pending,
                "  not confirmed, so they don't run: c to let them run without asking each time".into(),
            ));
        }
        if app.here {
            shown.push((Tone::Bad, "  In This directory they run on your real machine, not in a sandbox.".into()));
        }
    }
    let lines: Vec<Line> = shown
        .into_iter()
        .map(|(tone, text)| Line::styled(truncate(&safe::line(&text), inner), tone_style(tone, theme)))
        .collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" Policy ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
}

fn tone_style(tone: Tone, theme: Theme) -> Style {
    match tone {
        Tone::Plain => Style::new(),
        Tone::Dim => theme.dim(),
        Tone::Heading => theme.dim().add_modifier(Modifier::BOLD),
        Tone::Ok => theme.ok(),
        Tone::Pending => theme.pending(),
        Tone::Bad => theme.bad(),
    }
}

/// Bytes, briefly.
fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

/// The status line under a setup form.
fn state_line(state: &SetupState, idle: &str, checking: &str, theme: Theme) -> Line<'static> {
    match state {
        SetupState::Editing => Line::styled(idle.to_string(), theme.dim()),
        SetupState::Checking => Line::styled(format!("● {checking}"), theme.pending()),
        SetupState::Failed(message) => Line::styled(format!("✗ {}", safe::line(message)), theme.bad()),
    }
}

/// The knowledge panel (`ctrl-k`, D-148), over the panes. Every string goes through
/// `safe::line`.
fn draw_knowledge(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = &app.knowledge else { return };
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let lines: Vec<Line> = view
        .lines()
        .into_iter()
        .map(|(tone, text)| Line::styled(truncate(&safe::line(&text), inner), tone_style(tone, theme)))
        .collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" Knowledge ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
}

/// The MCP servers panel (`/mcp`, D-196), over the panes. Every string goes through
/// `safe::line`.
fn draw_mcp(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = &app.mcp_view else { return };
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let lines: Vec<Line> = view
        .lines()
        .into_iter()
        .map(|(tone, text)| Line::styled(truncate(&safe::line(&text), inner), tone_style(tone, theme)))
        .collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" MCP servers ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
}

/// The worktree review (`ctrl-r`, D-150), over the panes. Every string goes through
/// `safe::line`.
fn draw_worktrees(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some(view) = &app.worktrees else { return };
    let width = over.width.min(110);
    let inner = usize::from(width.saturating_sub(2));
    let lines: Vec<Line> = view
        .lines()
        .into_iter()
        .map(|(tone, text)| Line::styled(truncate(&safe::line(&text), inner), tone_style(tone, theme)))
        .collect();
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" Worktrees ").border_style(theme.accent());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }), area);
}

/// The plan view (D-087), over the panes: the summary, then each step (a patch as its diff, a
/// command as its text), with what the user removed or edited. Everything in it is the agent's:
/// every string goes through `safe::line`.
fn draw_plan(frame: &mut Frame, app: &App, theme: Theme, over: Rect) {
    let Some((_, view)) = &app.plan else { return };
    let width = over.width.min(120);
    let inner = usize::from(width.saturating_sub(2));
    let mut lines: Vec<Line> = vec![
        Line::styled(truncate(&safe::line(&view.plan.summary), inner), Style::new().add_modifier(Modifier::BOLD)),
        Line::styled(
            "Approved, these steps run in order without asking again; anything else the agent does after asks.",
            theme.dim(),
        ),
        Line::default(),
    ];
    for (n, step) in view.plan.steps.iter().enumerate() {
        let chosen = n == view.selected;
        let removed = view.removed.iter().any(|id| id == step.id());
        let mark = if chosen { "› " } else { "  " };
        let style = if removed {
            theme.dim().add_modifier(Modifier::CROSSED_OUT)
        } else if chosen {
            theme.accent().add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let id = safe::line(step.id());
        match step {
            nixxa_contracts::PlanStep::Patch { path, edits, expect, .. } => {
                lines.push(Line::styled(truncate(&format!("{mark}{id}  edit {}", safe::line(path)), inner), style));
                if let Some(expect) = expect {
                    lines.push(Line::styled(truncate(&format!("      {}", safe::line(expect)), inner), theme.dim()));
                }
                if !removed {
                    for edit in edits {
                        for line in edit.search.lines() {
                            lines.push(Line::styled(
                                truncate(&format!("      - {}", safe::line(line)), inner),
                                theme.bad(),
                            ));
                        }
                        for line in edit.replace.lines() {
                            lines.push(Line::styled(
                                truncate(&format!("      + {}", safe::line(line)), inner),
                                theme.ok(),
                            ));
                        }
                    }
                }
            }
            nixxa_contracts::PlanStep::Exec { expect, expect_failure, .. } => {
                let command = view.command(step).unwrap_or_default();
                let edited = view.edited.iter().any(|(edited, _)| edited == step.id());
                let note = match (edited, expect_failure) {
                    (true, _) => "  (edited)",
                    (false, true) => "  (expected to fail)",
                    _ => "",
                };
                lines.push(Line::styled(
                    truncate(&format!("{mark}{id}  run {}{note}", safe::line(command)), inner),
                    style,
                ));
                if let Some(expect) = expect {
                    lines.push(Line::styled(truncate(&format!("      {}", safe::line(expect)), inner), theme.dim()));
                }
            }
        }
    }
    match &view.typing {
        Some(crate::plan_view::Typing::Command(text)) => {
            lines.push(Line::default());
            lines.push(Line::styled(format!("Command: {}▌", safe::line(text)), theme.accent()));
        }
        Some(crate::plan_view::Typing::Feedback(text)) => {
            lines.push(Line::default());
            lines.push(Line::styled(format!("Feedback: {}▌", safe::line(text)), theme.accent()));
        }
        None => {}
    }
    if let Some(error) = &view.error {
        lines.push(Line::styled(format!("✗ {}", safe::line(error)), theme.bad()));
    }
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y, width, height: over.height };
    let block = Block::bordered().title(" Plan: approve, change or reject ").border_style(theme.pending());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block).wrap(Wrap { trim: false }).scroll((view.scroll, 0)), area);
}

fn draw_approval(frame: &mut Frame, app: &mut App, theme: Theme, over: Rect) {
    let Some(prompt) = app.approval() else { return };
    let (kind, target) = describe(&prompt.request);
    let mut lines = vec![Line::from(vec![Span::styled(format!("{kind:<6}"), theme.dim()), Span::raw(target)])];
    if let Action::Sandbox { action: SandboxAction::Exec { cwd: Some(cwd), .. } } = &prompt.request.action {
        lines.push(Line::from(vec![Span::styled("cwd   ", theme.dim()), Span::raw(safe::line(cwd))]));
    }
    if let Some(reason) = &prompt.request.reason {
        lines.push(Line::from(vec![
            Span::styled("why   ", theme.dim()),
            Span::raw(format!("\"{}\"", safe::line(reason))),
        ]));
    }
    lines.push(Line::styled(safe::line(&prompt.reason), theme.dim()));
    lines.push(Line::default());
    let option = |chosen: bool, key: &str, what: &str, style: Style| {
        Line::from(vec![
            Span::styled(if chosen { "› " } else { "  " }, theme.accent()),
            Span::styled(format!("[{key}]"), style),
            Span::styled(format!(" {what}"), if chosen { style.add_modifier(Modifier::BOLD) } else { style }),
        ])
    };
    lines.push(option(app.approval_choice == 0, "y", "allow", theme.ok()));
    lines.push(option(app.approval_choice == 1, "n", "deny", theme.bad()));
    lines.push(Line::styled("↑/↓ choose · enter confirm · y/n shortcut", theme.dim()));

    let width = over.width.min(60);
    let height = u16::try_from(lines.len()).unwrap_or(u16::MAX).saturating_add(2).min(over.height);
    let area = Rect { x: over.x + (over.width - width) / 2, y: over.y + (over.height - height) / 2, width, height };
    let block = Block::bordered().title(" Approve action? ").border_style(theme.pending());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), area);
}

/// Untrusted output, one safe line per line; a trailing newline adds no empty line.
fn output_lines(text: &str) -> Vec<String> {
    let mut lines = safe::lines(text);
    if text.ends_with('\n') {
        lines.pop();
    }
    if text.is_empty() {
        lines.clear();
    }
    lines
}

/// Greedy word wrap by characters; long words are split.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for paragraph in text.split('\n') {
        let mut row = String::new();
        for word in paragraph.split(' ') {
            let mut word = word.to_string();
            loop {
                let row_len = row.chars().count();
                let word_len = word.chars().count();
                let needed = if row.is_empty() { word_len } else { row_len + 1 + word_len };
                if needed <= width {
                    if !row.is_empty() {
                        row.push(' ');
                    }
                    row.push_str(&word);
                    break;
                }
                if !row.is_empty() {
                    rows.push(std::mem::take(&mut row));
                    continue;
                }
                let head: String = word.chars().take(width).collect();
                word = word.chars().skip(width).collect();
                rows.push(head);
                if word.is_empty() {
                    break;
                }
            }
        }
        rows.push(row);
    }
    rows
}

pub(crate) fn truncate(text: &str, max: usize) -> String {
    let flat = text.replace('\n', " ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
pub(crate) mod tests {
    use nixxa_contracts::{
        AccountRef, ActionId, BrainInfo, Event, Message, Observation, ProviderId, Role, SandboxActionKind,
        SandboxCapabilities, SessionId, SourceId, SourceInfo, TerminalSize, Timestamp, TurnId,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::tests::key;
    use crate::place::Place;
    use crossterm::event::KeyCode;
    use std::time::{Duration, Instant};

    pub(crate) fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A new session opens on the landing: the mark, where it works, and what to try (#5).
    #[test]
    fn a_new_session_shows_the_landing() {
        let mut app = App::new(false);
        app.directory = "C:\\Users\\me\\project".into();
        let shown = screen(&mut app, 100, 30);
        for part in [
            "nixxa",
            "a sandboxed agent harness",
            "working in",
            "C:\\Users\\me\\project",
            "type a message to start",
            "/ commands · @ files · ctrl+k knowledge",
            "ctrl+s sessions · ctrl+p policy · ctrl+l session · shift-tab mode",
        ] {
            assert!(shown.contains(part), "missing {part:?}:\n{shown}");
        }
        // Centered, not at the top: the mark has blank rows above it.
        let mark = shown.lines().position(|line| line.contains('╭')).expect("the mark");
        assert!(mark > 0, "the landing is centered:\n{shown}");
        assert!(shown.lines().take(mark).all(|line| line.trim().is_empty()), "blank above the mark:\n{shown}");
    }

    /// The first message gives way to the transcript (issue #5).
    #[test]
    fn the_first_message_replaces_the_landing() {
        let mut app = started();
        app.directory = "/home/me/project".into();
        assert!(screen(&mut app, 100, 30).contains("type a message to start"));
        // Typing composes the first message: the landing stays until it is sent.
        for c in "hello there".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert!(screen(&mut app, 100, 30).contains("type a message to start"));
        // Its message arrives: the transcript shows it.
        app.apply(Event::Message {
            turn: TurnId::new("t"),
            message: Message::text(Role::User, "hello there", Timestamp(0)),
        });
        let shown = screen(&mut app, 100, 30);
        assert!(shown.contains("hello there"), "{shown}");
        assert!(!shown.contains("a sandboxed agent harness"), "{shown}");
    }

    /// A startup note doesn't hide the landing: it is drawn on it (#5).
    #[test]
    fn the_landing_keeps_startup_notes_in_sight() {
        let mut app = App::new(false);
        app.note("Not found on this machine: claude-mem. The session starts without it.");
        let shown = screen(&mut app, 100, 30);
        assert!(shown.contains("a sandboxed agent harness"), "the landing stays:\n{shown}");
        assert!(shown.contains("note  Not found on this machine"), "the note is on it:\n{shown}");
        assert!(shown.contains("type a message to start"), "{shown}");
    }

    /// The left pane (`ctrl+l`) shows the session: title, context, skills and MCP servers.
    #[test]
    fn the_left_pane_shows_the_session() {
        let mut app = started();
        app.brain = Some(BrainInfo {
            provider: ProviderId::new("anthropic"),
            model: "claude-sonnet-5-5".into(),
            context_window: Some(200_000),
        });
        app.tokens = crate::app::TokenMeter { input: 12_000, output: 400, cached: 3_200, last_input: 8_100 };
        app.skills = Some(std::sync::Arc::new(nixxa_knowledge::Skills::discover(Vec::new())));
        app.mcp = vec!["github".into(), "docs".into()];
        app.apply(Event::SourceStatus {
            source: SourceInfo { id: SourceId::new("github"), name: "GitHub".into(), status: SourceStatus::Ready },
        });
        app.apply(Event::SourceStatus {
            source: SourceInfo { id: SourceId::new("docs"), name: "Docs".into(), status: SourceStatus::Missing },
        });
        app.sidebar = true;
        let shown = screen(&mut app, 100, 30);
        for part in [
            "Session",
            "anthropic ·",
            "Context",
            "tokens",
            "12.4k",
            "used",
            // 8,100 of 200,000: the latest step's share of the window.
            "4%",
            "cached",
            "3.2k",
            "Skills",
            "MCPs",
            "● github",
            "○ docs",
        ] {
            assert!(shown.contains(part), "missing {part:?}:\n{shown}");
        }
        // A brain that doesn't know its window gets no guessed percentage: the tokens are shown.
        app.brain.as_mut().unwrap().context_window = None;
        let shown = screen(&mut app, 100, 30);
        assert!(shown.contains("8.1k") && !shown.contains("4%"), "{shown}");
        // Under 70 columns the transcript keeps the whole width: no pane.
        let narrow = screen(&mut app, 60, 20);
        assert!(!narrow.contains("MCPs"), "no pane on a narrow screen:\n{narrow}");
    }

    /// The working directory is repository or user input: drawn safely, never run.
    #[test]
    fn the_landing_shows_an_untrusted_directory_safely() {
        let mut app = App::new(false);
        app.directory = format!("C:\\{HOSTILE}");
        let shown = screen(&mut app, 120, 30);
        assert!(shown.contains("working in") && shown.contains("PWNED-TITLE"), "{shown}");
        assert!(!shown.contains('\x1b') && !shown.contains('\x07'), "no raw control characters:\n{shown}");
    }

    #[test]
    fn a_cloud_form_shows_each_field_the_selected_ones_hint_and_how_it_signs_in() {
        let mut app = App::new(false);
        let mut setup = crate::setup::Setup::new(false);
        // Bedrock is the eleventh choice: past the digits, so it is reached with the arrows.
        for _ in 0..10 {
            setup.key(crate::app::tests::key(KeyCode::Down));
        }
        setup.key(crate::app::tests::key(KeyCode::Enter));
        app.setup = Some(setup);
        let shown = screen(&mut app, 160, 40);
        for text in ["Cloud account", "Amazon Bedrock", "AWS profile", "Region", "Model", "its name in ~/.aws/config"] {
            assert!(shown.contains(text), "{text}: {shown}");
        }
        assert!(shown.contains("aws configure export-credentials") && shown.contains("nothing of them is stored"));
        app.setup.as_mut().unwrap().failed("the AWS CLI (`aws`, version 2.9 or later) isn't installed");
        assert!(screen(&mut app, 160, 40).contains("isn't installed"));
    }

    #[test]
    fn the_message_pane_shows_what_will_replace_each_secret() {
        let mut app = App::new(false);
        app.scrubber = Some(std::sync::Arc::new(nixxa_controller::scrub::Scrubber::with_key([5; 32])));
        app.input = "deploy with AKIAIOSFODNN7EXAMPLE\x1b[2J".into();
        let shown = screen(&mut app, 140, 20);
        assert!(shown.contains("⚠ a aws-access-key becomes ‹secret:aws-access-key#"), "{shown}");
        assert!(shown.contains("(alt+1 sends it as it is)"), "{shown}");
        assert!(shown.contains("alt+1… send one as it is"), "the hint: {shown}");
        app.send_anyway = app.input_secrets().into_iter().map(|f| f.placeholder).collect();
        assert!(screen(&mut app, 140, 20).contains("⚠ a aws-access-key goes as it is (you chose; alt+1 undoes)"));
    }

    #[test]
    fn the_message_pane_spins_while_a_turn_runs() {
        let mut app = started();
        assert!(!screen(&mut app, 100, 20).contains("Message ⠋"), "at rest there is no spinner");
        app.busy = true;
        assert!(screen(&mut app, 100, 20).contains("Message ⠋"), "a turn shows the first frame");
        app.spin();
        assert!(screen(&mut app, 100, 20).contains("Message ⠙"), "a tick moves it");
        app.spinner = SPINNER.len();
        assert!(screen(&mut app, 100, 20).contains("Message ⠋"), "it wraps around");
        app.busy = false;
        assert!(!screen(&mut app, 100, 20).contains("Message ⠋"), "a finished turn rests");
    }

    /// While the model reasons, a dimmed thinking line sits under the chat with moving dots and
    /// the seconds so far; the first text or the turn's end takes it away (D-197).
    #[test]
    fn the_thinking_line_shows_while_the_model_reasons() {
        let mut app = started();
        app.busy = true;
        app.turn_started = Some(Instant::now() - Duration::from_secs(12));
        app.spinner = 2;
        let shown = screen(&mut app, 100, 20);
        assert!(shown.contains("+ Thinking... 12s"), "{shown}");
        // In the transcript's place, above the message box: it never covers the input.
        let thinking = shown.lines().position(|line| line.contains("Thinking")).expect("the line");
        let input = shown.lines().position(|line| line.contains("Message")).expect("the input");
        assert!(thinking < input, "the thinking line stays in the transcript:\n{shown}");
        // Its dots move with the spinner.
        app.spinner = 0;
        assert!(screen(&mut app, 100, 20).contains("+ Thinking. 12s"));
        // The first answer text takes its place.
        app.streaming = Some("Here it comes".into());
        let shown = screen(&mut app, 100, 20);
        assert!(!shown.contains("Thinking"), "{shown}");
        assert!(shown.contains("Here it comes"), "{shown}");
        // And so does the turn's end.
        app.streaming = None;
        app.apply(Event::TurnDone { turn: TurnId::new("t") });
        assert!(!screen(&mut app, 100, 20).contains("Thinking"));
    }

    /// A click on the thinking line (or `ctrl+x`) expands it, showing the reasoning streamed so
    /// far; the row is the one it was drawn on (D-198).
    #[test]
    fn the_thinking_line_expands_to_show_the_reasoning() {
        let mut app = started();
        app.busy = true;
        app.turn_started = Some(Instant::now() - Duration::from_secs(3));
        app.spinner = 2;
        app.reasoning = "weighing the options".into();
        let shown = screen(&mut app, 100, 20);
        assert!(shown.contains("+ Thinking... 3s") && !shown.contains("weighing the options"), "{shown}");
        let row = app.thinking_row.expect("the line was drawn");
        app.click(row + 1);
        assert!(!app.thinking_open, "a click off the line does nothing");
        app.click(row);
        let shown = screen(&mut app, 100, 20);
        assert!(shown.contains("- Thinking... 3s"), "{shown}");
        assert!(shown.contains("weighing the options"), "{shown}");
        app.handle_key(ctrl('x'));
        assert!(!app.thinking_open, "the key folds it again");
        assert!(!screen(&mut app, 100, 20).contains("weighing the options"));
    }

    /// Expanded, reasoning longer than the screen follows its end with the line kept on top, where
    /// a click still folds it; with none to show, it says so (D-204).
    #[test]
    fn the_expanded_thinking_line_stays_on_screen_and_says_when_there_is_nothing_to_show() {
        let mut app = started();
        app.apply(Event::TurnStarted { turn: TurnId::new("t") });
        app.handle_key(ctrl('x'));
        assert!(screen(&mut app, 100, 20).contains("no readable reasoning"));
        let text: String = (0..60).map(|n| format!("thought {n}\n")).collect();
        app.apply(Event::ReasoningDelta { turn: TurnId::new("t"), text });
        let shown = screen(&mut app, 100, 20);
        assert!(!shown.contains("no readable reasoning"), "{shown}");
        assert!(shown.contains("- Thinking") && shown.contains("thought 59"), "{shown}");
        let row = app.thinking_row.expect("the line is on screen");
        assert!(shown.lines().nth(usize::from(row)).is_some_and(|line| line.contains("- Thinking")), "{shown}");
        app.click(row);
        assert!(!app.thinking_open, "a click there folds it");
    }

    #[test]
    fn the_command_popup_and_the_ghost_text_are_drawn() {
        let mut app = started();
        for c in "/pl".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let shown = screen(&mut app, 120, 24);
        assert!(shown.contains("Commands"), "{shown}");
        assert!(shown.contains("/plan") && shown.contains("Only read"), "the list: {shown}");
        assert!(shown.contains("> /plan"), "the ghost completes it in the input: {shown}");
    }

    /// Regression: the popup showed the first 8 commands only, so ↓ past them chose a command
    /// that wasn't drawn.
    #[test]
    fn the_command_popup_scrolls_with_the_selection() {
        let mut app = started();
        app.handle_key(key(KeyCode::Char('/')));
        let all = crate::commands::BUILTINS.len();
        assert!(all > 8);
        assert!(screen(&mut app, 120, 30).contains(&format!("Commands 1/{all}")));
        for _ in 1..all {
            app.handle_key(key(KeyCode::Down));
        }
        let shown = screen(&mut app, 120, 30);
        assert!(shown.contains("/help") && shown.contains(&format!("Commands {all}/{all}")), "{shown}");
        assert!(!shown.contains("/ask "), "the first ones scrolled away: {shown}");
    }

    #[test]
    fn the_file_popup_lists_matching_files() {
        let dir = std::env::temp_dir().join(format!("nixxa-ui-mentions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("main.rs"), "").unwrap();
        let mut app = started();
        app.mentions_from(Some(dir.clone()));
        for c in "see @src/ma".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let shown = screen(&mut app, 120, 24);
        assert!(shown.contains("Files") && shown.contains("@src/main.rs"), "{shown}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_session_list_groups_rows_and_shows_snippets_safely() {
        let mut app = started();
        app.root = std::env::temp_dir().join("proj");
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('s'), crossterm::event::KeyModifiers::CONTROL));
        let info = |id: &str, root: std::path::PathBuf, first: &str| nixxa_contracts::SessionInfo {
            id: SessionId::new(id),
            workspace: nixxa_contracts::WorkspaceInfo { name: "proj".into(), root },
            account: AccountRef::new("anthropic", "work"),
            started_at: Timestamp(0),
            first_message: Some(first.into()),
        };
        app.sessions_listed(Ok(vec![
            info("s1", app.root.clone(), "fix \u{1b}[31mthe build\nsecond line"),
            info("s0", std::env::temp_dir().join("elsewhere"), "write docs"),
        ]));
        for c in "build".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let hit = nixxa_contracts::SearchHit { session: SessionId::new("s0"), snippet: "the build log said".into() };
        app.sessions_found("build", Ok(vec![hit]));
        let text = screen(&mut app, 120, 20);
        assert!(text.contains(" Sessions ") && text.contains("Search  build"), "{text}");
        let here = text.find("This directory").expect("group header");
        let away = text.find("Elsewhere").expect("group header");
        assert!(here < away, "this directory first:\n{text}");
        assert!(text.contains("(open)") && text.contains("fix ^[[31mthe build"), "escaped, first line only:\n{text}");
        assert!(!text.contains("second line"));
        assert!(text.contains("the build log said"), "snippet shown:\n{text}");
        assert!(text.contains("enter resume"), "hints:\n{text}");
    }

    fn started() -> App {
        let mut app = App::new(false);
        app.apply(Event::SessionStarted {
            session: SessionId::new("s1"),
            account: AccountRef::new("scripted", "default"),
            brain: BrainInfo {
                provider: ProviderId::new("scripted"),
                model: "scripted-1".into(),
                context_window: None,
            },
        });
        app.apply(Event::SandboxStatus {
            capabilities: SandboxCapabilities {
                backend: "fake".into(),
                isolated: false,
                network: NetworkAccess::Controlled(NetworkPolicy::Off),
                jobs: false,
                terminal: true,
                checkpoints: false,
                lsp: false,
                services: false,
                actions: SandboxActionKind::ALL.to_vec(),
            },
        });
        app.apply(Event::SourceStatus {
            source: SourceInfo { id: SourceId::new("notes"), name: "Notes".into(), status: SourceStatus::Ready },
        });
        app.apply(Event::SourceStatus {
            source: SourceInfo { id: SourceId::new("vault"), name: "Vault".into(), status: SourceStatus::Missing },
        });
        app
    }

    #[test]
    fn the_start_question_shows_the_places_over_the_first_run_setup() {
        for width in [120, 60] {
            let mut app = App::new(false);
            app.directory = "/home/me/project".into();
            app.open_setup(true);
            app.ask_place(Vec::new());
            let screen = screen(&mut app, width, 24);
            for part in [
                "Where should the agent work?",
                "/home/me/project",
                "1  Sandbox (empty)",
                "2  This directory",
                "3  Sandbox with this directory",
            ] {
                assert!(screen.contains(part), "{part} missing at width {width}:\n{screen}");
            }
            assert!(!screen.contains("How should Nixxa think?"), "setup waits underneath:\n{screen}");
            assert!(
                screen.lines().rev().nth(1).unwrap().contains("enter select"),
                "the keys, above the status line:\n{screen}"
            );
            assert!(screen.contains("shift-tab switches"), "the last line fits at width {width}:\n{screen}");
        }
    }

    #[test]
    fn the_second_question_and_blocked_places_are_drawn() {
        let mut app = App::new(false);
        app.directory = "/home/me/project".into();
        app.ask_place(vec![(Place::Sandbox, "bubblewrap isn't installed".into())]);
        let first = screen(&mut app, 120, 24);
        assert!(first.contains("bubblewrap isn't installed"), "the reason replaces the description:\n{first}");
        app.handle_key(key(KeyCode::Char('3')));
        let second = screen(&mut app, 120, 24);
        for part in ["your real files, or a copy?", "1  Work on my files", "2  Work on a copy", "esc back"] {
            assert!(second.contains(part), "{part} missing:\n{second}");
        }
    }

    #[test]
    fn the_status_line_shows_the_approval_mode() {
        let mut app = App::new(false);
        assert!(screen(&mut app, 120, 24).lines().last().unwrap().contains("mode: ask"));
        app.handle_key(key(KeyCode::BackTab));
        app.handle_key(key(KeyCode::BackTab));
        assert!(screen(&mut app, 120, 24).lines().last().unwrap().contains("mode: AUTO"));
    }

    #[test]
    fn one_status_line_under_the_input_shows_isolation_mode_account_sources_and_cost() {
        let mut app = started();
        let screen = screen(&mut app, 120, 20);
        let status = screen.lines().last().unwrap();
        for part in ["fake ○ NOT ISOLATED", "mode: ask", "scripted:default · scripted-1", "notes ●", "vault ○", "$0.00"]
        {
            assert!(status.contains(part), "missing {part:?} in {status:?}");
        }
        assert!(screen.lines().rev().nth(1).unwrap().contains('└'), "the input box is right above it:\n{screen}");
        app.sandbox.as_mut().unwrap().backend = "bubblewrap".into();
        app.sandbox.as_mut().unwrap().isolated = true;
        app.start_in(ApprovalMode::Auto);
        app.notifications.unseen = 2;
        let status = screen_of(&mut app).lines().last().unwrap().to_string();
        for part in ["bubblewrap ● isolated", "mode: AUTO", "● 2 new"] {
            assert!(status.contains(part), "missing {part:?} in {status:?}");
        }
    }

    #[test]
    fn the_status_line_shows_the_working_directory() {
        let mut app = started();
        app.directory = std::env::temp_dir().join("nixxa-status-project").display().to_string();
        let status = screen_of(&mut app).lines().last().unwrap().to_string();
        assert!(status.contains("cwd "), "{status}");
        assert!(status.contains("nixxa-status-project"), "the folder's name is in sight: {status}");
        // A directory is untrusted text: a control character in it is drawn visibly.
        app.directory.push('\u{1b}');
        let status = screen_of(&mut app).lines().last().unwrap().to_string();
        assert!(status.contains("^["), "{status}");
        assert!(!status.contains('\u{1b}'), "no raw escape: {status:?}");
    }

    #[test]
    fn a_deep_directory_keeps_its_last_two_parts() {
        let sep = std::path::MAIN_SEPARATOR;
        let deep = Path::new("one").join("two").join("three").join("project");
        assert_eq!(short_path(&deep), format!("…{sep}three{sep}project"));
        let two = Path::new("one").join("project");
        assert_eq!(short_path(&two), two.display().to_string());
        assert_eq!(short_path(Path::new("project")), "project");
        assert_eq!(short_path(Path::new("")), "");
    }

    #[test]
    fn the_tab_bar_names_each_tab_and_only_shows_with_two() {
        let line = tab_line(&["first".into(), "second".into()], 1, Theme { color: false });
        let text: String = line.spans.iter().map(|span| span.content.to_string()).collect();
        assert!(text.contains("1 first") && text.contains("2 second"), "{text}");
        // One tab: no bar, the transcript starts at the top. Two: the bar takes the first row.
        // The status line stays the last row either way.
        let mut app = App::new(false);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw_with_tabs(frame, &mut app, &["only".into()], 0)).unwrap();
        assert!(!row(&terminal, 0).contains("only"), "{}", row(&terminal, 0));
        assert!(row(&terminal, 11).contains("nixxa"), "{}", row(&terminal, 11));
        terminal.draw(|frame| draw_with_tabs(frame, &mut app, &["one".into(), "two".into()], 0)).unwrap();
        assert!(row(&terminal, 0).contains("1 one"), "{}", row(&terminal, 0));
        assert!(row(&terminal, 11).contains("nixxa"), "{}", row(&terminal, 11));
    }

    fn row(terminal: &Terminal<TestBackend>, y: u16) -> String {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect()
    }

    #[test]
    fn ctrl_k_opens_the_knowledge_panel() {
        let mut app = started();
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('k'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
        let screen = screen(&mut app, 140, 24);
        for part in ["Knowledge", "notes", "vault", "space turn"] {
            assert!(screen.contains(part), "missing {part:?}:\n{screen}");
        }
    }

    #[test]
    fn slash_mcp_opens_the_mcp_panel_with_statuses_or_the_hint() {
        let mut app = started();
        app.mcp = vec!["zeta".into(), "github".into()];
        app.apply(Event::SourceStatus {
            source: SourceInfo { id: SourceId::new("github"), name: "GitHub".into(), status: SourceStatus::Ready },
        });
        app.apply(Event::SourceStatus {
            source: SourceInfo {
                id: SourceId::new("zeta"),
                name: "Zeta".into(),
                status: SourceStatus::Error("refused".into()),
            },
        });
        for c in "/mcp".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        let shown = screen(&mut app, 140, 24);
        for part in ["MCP servers", "● github", "✗ zeta", "type to filter", "esc close"] {
            assert!(shown.contains(part), "missing {part:?}:\n{shown}");
        }
        // With no servers configured, the panel says how to add one.
        let mut empty = started();
        for c in "/mcp".chars() {
            empty.handle_key(key(KeyCode::Char(c)));
        }
        empty.handle_key(key(KeyCode::Enter));
        let shown = screen(&mut empty, 140, 24);
        for part in ["MCP servers", "[mcp.<name>]", "config.toml", "url"] {
            assert!(shown.contains(part), "missing {part:?}:\n{shown}");
        }
    }

    #[test]
    fn the_status_bar_always_shows_the_network() {
        let mut app = started();
        assert!(screen(&mut app, 140, 20).lines().last().unwrap().contains("net: off"));
        let crates = nixxa_sandbox::network::PRESETS[0].rules();
        let set = |app: &mut App, network| app.sandbox.as_mut().unwrap().network = network;
        set(&mut app, NetworkAccess::Controlled(NetworkPolicy::Allow(crates)));
        assert!(screen(&mut app, 140, 20).lines().last().unwrap().contains("net: 3 domains"));
        set(&mut app, NetworkAccess::Controlled(NetworkPolicy::Open));
        assert!(screen(&mut app, 140, 20).lines().last().unwrap().contains("net: OPEN"));
        set(&mut app, NetworkAccess::Unrestricted);
        assert!(screen(&mut app, 140, 20).lines().last().unwrap().contains("net: not restricted"));
    }

    #[test]
    fn the_network_overlay_shows_modes_hosts_and_requests_safely() {
        let mut app = started();
        app.network.open = true;
        app.network.hosts.push(nixxa_contracts::DomainRule::parse("example.org").unwrap());
        let request = |host: &str, result| nixxa_contracts::NetRequest {
            time: Timestamp(0),
            job: Some(nixxa_contracts::JobId::new("j1")),
            host: host.into(),
            port: 443,
            method: None,
            url: None,
            bytes_up: 0,
            bytes_down: 2_500,
            duration_ms: 1,
            result,
        };
        app.network.record(request("index.crates.io", NetResult::Allowed));
        app.network.record(request(HOSTILE, NetResult::Blocked { reason: HOSTILE.into() }));
        let screen = screen(&mut app, 120, 30);
        for part in ["Network", "● 1 Off", "[ ] crates.io", "registry.npmjs.org", "• example.org", "Recent requests"]
        {
            assert!(screen.contains(part), "missing {part:?}:\n{screen}");
        }
        assert!(screen.contains("✓ index.crates.io:443  2.5 kB"), "{screen}");
        assert!(screen.contains("✗ ok^[]0;PWNED-TITLE^G"), "hostile text is shown visibly:\n{screen}");
        assert!(!screen.contains('\x1b') && !screen.contains('\x07'), "no raw control characters");
    }

    #[test]
    fn in_this_directory_the_overlay_says_the_network_is_not_restricted() {
        let mut app = started();
        app.sandbox.as_mut().unwrap().network = NetworkAccess::Unrestricted;
        app.network.open = true;
        let screen = screen(&mut app, 120, 30);
        assert!(screen.contains("The network isn't restricted here."), "{screen}");
        assert!(!screen.contains("Mode"), "no modes to choose from:\n{screen}");
    }

    fn ctrl(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char(c), crossterm::event::KeyModifiers::CONTROL)
    }

    #[test]
    fn ctrl_t_toggles_a_full_screen_terminal_sized_to_it() {
        let mut app = started();
        app.note("before the terminal");
        app.handle_key(ctrl('t'));
        app.terminal_opened(Ok(()));
        app.terminal_output(b"sandbox:/workspace$ ");
        let shown = screen(&mut app, 100, 30);
        assert!(shown.contains("Terminal: typing") && shown.contains("sandbox:/workspace$"), "{shown}");
        assert!(
            !shown.contains("before the terminal") && !shown.contains("Message"),
            "it covers the transcript and input:\n{shown}"
        );
        assert!(shown.lines().last().unwrap().contains("terminal ●"), "the status line stays:\n{shown}");
        // All but the key line and the status line, inside the borders.
        assert_eq!(app.terminal.take_resize(), Some(TerminalSize { cols: 98, rows: 26 }));
        screen(&mut app, 100, 30);
        assert_eq!(app.terminal.take_resize(), None, "unchanged");
        // ctrl+] leaves the shell, ctrl+t hides it: the transcript is back, the shell runs on.
        app.handle_key(ctrl(']'));
        app.handle_key(ctrl('t'));
        let back = screen(&mut app, 100, 30);
        assert!(back.contains("before the terminal") && !back.contains("Terminal:"), "{back}");
        assert_eq!(app.terminal.take_resize(), None, "hidden, not resized");
        assert_eq!(app.terminal.state, crate::terminal::State::Open);
        app.handle_key(ctrl('t'));
        assert!(app.typing_in_terminal(), "back in, typing");
        assert!(screen(&mut app, 60, 24).contains("Terminal: typing"));
    }

    #[test]
    fn terminal_output_reaches_the_screen_only_as_safe_cells() {
        let mut app = started();
        app.handle_key(ctrl('t'));
        app.terminal_opened(Ok(()));
        app.terminal_output(b"\x1b]52;c;c2VjcmV0\x07\x1b]0;pwned\x07\x07\x1b[?1049h\x1b[2J");
        app.terminal_output("shown \u{202E}txt.exe\r\n\x1b]8;;http://x.example/\x1b\\click\x1b]8;;\x1b\\".as_bytes());
        let shown = screen(&mut app, 150, 40);
        assert!(shown.contains("shown") && shown.contains("click"), "{shown}");
        for hidden in ["c2VjcmV0", "pwned", "x.example", "\u{202E}", "\u{1b}", "\u{7}"] {
            assert!(!shown.contains(hidden), "{hidden:?} reached the screen");
        }
    }

    #[test]
    fn an_approval_never_covers_the_terminal_being_typed_in() {
        let mut app = started();
        app.handle_key(ctrl('t'));
        app.terminal_opened(Ok(()));
        app.terminal_output(b"prompt$ ");
        let (prompt, _answer) = crate::ports::PendingApproval::for_test(
            nixxa_contracts::ActionRequest {
                id: ActionId::new("a"),
                action: nixxa_contracts::Action::Sandbox {
                    action: nixxa_contracts::SandboxAction::Exec {
                        command: "rm -rf build".into(),
                        cwd: None,
                        timeout_ms: None,
                        background: false,
                    },
                },
                reason: None,
            },
            "exec asks first",
        );
        app.ask(prompt);
        for (width, height) in [(150, 40), (60, 24)] {
            let shown = screen(&mut app, width, height);
            assert!(!shown.contains("Approve action?") && shown.contains("prompt$"), "{shown}");
            assert!(shown.contains("an action waits for you"), "{shown}");
        }
        // Out of the terminal, the prompt is drawn over the transcript.
        app.handle_key(ctrl(']'));
        app.handle_key(ctrl('t'));
        assert!(screen(&mut app, 100, 30).contains("Approve action?"));
    }

    #[test]
    fn job_ends_wake_ups_and_the_badge_are_drawn_safely() {
        let mut app = started();
        app.apply(Event::JobFinished {
            job: nixxa_contracts::JobId::new("j1"),
            command: "cargo build \u{202E}evil".into(),
            exit_code: None,
            duration_ms: 1000,
            status: "job j1 was lost after 1.0 s: the sandbox stopped".into(),
        });
        app.apply(Event::WakeUp { turn: TurnId::new("turn-1"), jobs: vec![nixxa_contracts::JobId::new("j1")] });
        let shown = screen(&mut app, 150, 30);
        assert!(shown.contains("✗ Job j1 ended: cargo build <U+202E>evil  lost"), "{shown}");
        assert!(shown.contains("↻ Woke j1 ended: the agent carries on"), "{shown}");
        assert!(shown.contains("● 1 new"), "{shown}");
    }

    #[test]
    fn one_column_at_every_width_with_actions_as_entries_in_the_transcript() {
        let mut app = started();
        let turn = TurnId::new("turn-0");
        app.apply(Event::Message { turn: turn.clone(), message: Message::text(Role::User, "read it", Timestamp(0)) });
        let read = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox { action: SandboxAction::ReadFile { path: "a.txt".into() } },
            reason: None,
        };
        app.apply(Event::ActionProposed { turn: turn.clone(), request: read });
        let mut observation = Observation::new(ActionId::new("a1"), Outcome::Text { content: "hello".into() });
        observation.duration_ms = 1_200;
        app.apply(Event::ActionFinished { turn: turn.clone(), observation });
        let build = ActionRequest {
            id: ActionId::new("a2"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo build".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: None,
        };
        app.apply(Event::ActionProposed { turn: turn.clone(), request: build });
        app.apply(Event::ActionStarted { turn: turn.clone(), action_id: ActionId::new("a2") });
        app.apply(Event::Message { turn, message: Message::text(Role::Agent, "building", Timestamp(0)) });
        for width in [120, 60] {
            let shown = screen(&mut app, width, 20);
            for gone in ["Activity", "Detail", "Conversation"] {
                assert!(!shown.contains(gone), "{gone} at width {width}:\n{shown}");
            }
            let lines: Vec<&str> = shown.lines().collect();
            let at = |part: &str| {
                lines
                    .iter()
                    .position(|line| line.contains(part))
                    .unwrap_or_else(|| panic!("{part:?} missing:\n{shown}"))
            };
            assert!(lines[at("✓ Read a.txt")].contains("1.2 s"), "{shown}");
            assert!(lines[at("● Ran cargo build")].contains("running…"), "{shown}");
            // Where they happened: after the message that led to them, before the next.
            assert!(at("read it") < at("✓ Read a.txt") && at("● Ran cargo build") < at("building"), "{shown}");
            assert!(!shown.contains("hello"), "output stays folded:\n{shown}");
        }
    }

    #[test]
    fn ctrl_o_expands_and_folds_the_latest_or_the_chosen_entry() {
        let mut app = started();
        let turn = TurnId::new("turn-0");
        app.apply(Event::Message { turn: turn.clone(), message: Message::text(Role::User, "list it", Timestamp(0)) });
        for (id, command, out) in [("a1", "cargo test", "all good"), ("a2", "ls", "src")] {
            let request = ActionRequest {
                id: ActionId::new(id),
                action: Action::Sandbox {
                    action: SandboxAction::Exec {
                        command: command.into(),
                        cwd: None,
                        timeout_ms: None,
                        background: false,
                    },
                },
                reason: Some("check".into()),
            };
            app.apply(Event::ActionProposed { turn: turn.clone(), request });
            let outcome = Outcome::Exec { exit_code: Some(0), stdout: out.into(), stderr: String::new() };
            let mut observation = Observation::new(ActionId::new(id), outcome);
            observation.duration_ms = 14;
            app.apply(Event::ActionFinished { turn: turn.clone(), observation });
        }
        let folded = screen(&mut app, 120, 20);
        assert!(folded.contains("you   list it") && folded.contains("✓ Ran cargo test  14 ms"), "{folded}");
        assert!(!folded.contains("all good") && !folded.contains("src"), "{folded}");
        // Nothing chosen: ctrl+o takes the latest, under its line.
        app.handle_key(ctrl('o'));
        let latest = screen(&mut app, 120, 20);
        let lines: Vec<&str> = latest.lines().collect();
        let at = |part: &str| lines.iter().position(|line| line.contains(part)).unwrap();
        assert!(at("✓ Ran ls") < at("      src") && !latest.contains("all good"), "{latest}");
        app.handle_key(ctrl('o'));
        assert!(!screen(&mut app, 120, 20).contains("      src"), "the same key folds it");
        // Chosen in the transcript (tab, then ↑ twice): that one.
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Up));
        app.handle_key(ctrl('o'));
        let chosen = screen(&mut app, 120, 20);
        assert!(chosen.contains("why  \"check\"") && chosen.contains("all good"), "{chosen}");
        assert!(chosen.contains("↑/↓ choose an action"), "the transcript's keys:\n{chosen}");
    }

    #[test]
    fn a_subagent_is_a_worker_line_in_every_state_with_its_answer_under_ctrl_o() {
        let mut app = started();
        let turn = TurnId::new("turn-0");
        let request = || ActionRequest {
            id: ActionId::new("w1"),
            action: Action::Subagent { task: "review the parser".into() },
            reason: Some("a second pair of eyes".into()),
        };
        app.apply(Event::ActionProposed { turn: turn.clone(), request: request() });
        let proposed = screen(&mut app, 120, 20);
        assert!(proposed.contains("· worker review the parser  proposed"), "{proposed}");

        app.apply(Event::ApprovalNeeded {
            turn: turn.clone(),
            request: request(),
            reason: "start a worker on `review the parser`".into(),
        });
        let asking = screen(&mut app, 120, 20);
        assert!(asking.contains("? worker review the parser  needs you"), "{asking}");

        app.apply(Event::ActionStarted { turn: turn.clone(), action_id: ActionId::new("w1") });
        let running = screen(&mut app, 120, 20);
        assert!(running.contains("● worker review the parser  running…"), "{running}");

        let mut observation =
            Observation::new(ActionId::new("w1"), Outcome::Text { content: "the parser is fine".into() });
        observation.duration_ms = 1_200;
        app.apply(Event::ActionFinished { turn: turn.clone(), observation });
        let done = screen(&mut app, 120, 20);
        assert!(done.contains("✓ worker review the parser  1.2 s"), "{done}");
        assert!(!done.contains("the parser is fine"), "the answer stays folded:\n{done}");

        // ctrl+o shows the worker's answer under its line, as for any other action.
        app.handle_key(ctrl('o'));
        let shown = screen(&mut app, 120, 20);
        let lines: Vec<&str> = shown.lines().collect();
        let at = |part: &str| {
            lines.iter().position(|line| line.contains(part)).unwrap_or_else(|| panic!("{part:?} missing:\n{shown}"))
        };
        assert!(at("✓ worker review the parser") < at("the parser is fine"), "{shown}");
        assert!(shown.contains("why  \"a second pair of eyes\""), "{shown}");

        // A worker that couldn't answer reads as failed.
        app.apply(Event::ActionProposed {
            turn: turn.clone(),
            request: ActionRequest {
                id: ActionId::new("w2"),
                action: Action::Subagent { task: "write the fix".into() },
                reason: None,
            },
        });
        app.apply(Event::ActionFinished {
            turn,
            observation: Observation::new(
                ActionId::new("w2"),
                Outcome::Failed { message: "the worker ran out of budget".into() },
            ),
        });
        let failed = screen(&mut app, 120, 20);
        assert!(failed.contains("✗ worker write the fix  failed"), "{failed}");
    }

    #[test]
    fn a_long_subagent_task_is_cut_to_the_width_safely() {
        let mut app = started();
        let task = format!("\u{202E}evil\u{1b}[2J {}", "look at every file ".repeat(40));
        let request = ActionRequest { id: ActionId::new("w1"), action: Action::Subagent { task }, reason: None };
        app.apply(Event::ActionProposed { turn: TurnId::new("turn-0"), request });
        for width in [120u16, 80, 40] {
            let shown = screen(&mut app, width, 20);
            let line = shown
                .lines()
                .find(|line| line.contains("worker"))
                .unwrap_or_else(|| panic!("no worker line at {width}:\n{shown}"));
            assert!(line.contains('…'), "cut at width {width}: {line:?}");
            assert!(
                line.contains("<U+202E>") && !line.contains('\u{202E}'),
                "the bidi override is shown, not obeyed: {line:?}"
            );
            assert!(!line.contains('\u{1b}'), "no raw escape at width {width}: {line:?}");
        }
        // A terminal too small for the line still draws without panicking.
        for (width, height) in [(1, 1), (10, 5)] {
            screen(&mut app, width, height);
        }
    }

    #[test]
    fn tiny_terminals_do_not_panic() {
        let mut app = started();
        app.input = "a\nb\nc\nd\ne".into();
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "ls".into(),
                    cwd: Some("src".into()),
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: Some("look".into()),
        };
        let (prompt, _answer) = crate::ports::PendingApproval::for_test(request, "approval needed");
        app.ask(prompt);
        let shown = screen(&mut app, 120, 20);
        assert!(shown.contains("Approve action?"), "{shown}");
        // The options are a list to choose from, starting on deny so enter can't allow by habit.
        assert!(shown.contains("› [n] deny") && shown.contains("[y] allow"), "{shown}");
        assert!(shown.contains("↑/↓ choose · enter confirm"), "{shown}");
        app.handle_key(key(KeyCode::Up));
        let shown = screen(&mut app, 120, 20);
        assert!(shown.contains("› [y] allow") && !shown.contains("› [n] deny"), "{shown}");
        for (width, height) in [(1, 1), (10, 5), (30, 8), (99, 12)] {
            screen(&mut app, width, height);
            app.focus = Focus::Conversation;
            screen(&mut app, width, height);
            app.focus = Focus::Input;
        }
    }

    /// Everything a hostile string can carry onto the terminal.
    const HOSTILE: &str = "ok\x1b]0;PWNED-TITLE\x07\x1b]52;c;cHduZWQ=\x07\x1b[2J\r\u{202E}gnp.exe\u{9b}done";

    fn hostile_app() -> App {
        let mut app = started();
        let turn = TurnId::new("turn-0");
        app.apply(Event::Message { turn: turn.clone(), message: Message::text(Role::Agent, HOSTILE, Timestamp(0)) });
        app.apply(Event::Error { turn: Some(turn.clone()), message: HOSTILE.into() });
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: HOSTILE.into(),
                    cwd: Some(HOSTILE.into()),
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: Some(HOSTILE.into()),
        };
        app.apply(Event::ActionProposed { turn: turn.clone(), request });
        app.apply(Event::ActionFinished {
            turn,
            observation: Observation::new(
                ActionId::new("a1"),
                Outcome::Exec { exit_code: Some(0), stdout: HOSTILE.into(), stderr: HOSTILE.into() },
            ),
        });
        app.streaming = Some(HOSTILE.into());
        app.input = HOSTILE.into();
        app
    }

    /// Regression (PR #4 review, B1): content must never put its own control sequences on the
    /// host terminal. Drawn through the real crossterm backend into a byte buffer.
    #[test]
    fn hostile_content_never_reaches_the_terminal_raw() {
        use ratatui::backend::CrosstermBackend;
        use ratatui::{TerminalOptions, Viewport};

        let mut app = hostile_app();
        let (prompt, _answer) = crate::ports::PendingApproval::for_test(app.activity[0].request.clone(), HOSTILE);
        app.ask(prompt);
        /// Keeps what the backend writes, readable after the draw.
        #[derive(Clone, Default)]
        struct Captured(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured = Captured::default();
        let viewport = Viewport::Fixed(Rect::new(0, 0, 160, 40));
        let mut terminal =
            Terminal::with_options(CrosstermBackend::new(captured.clone()), TerminalOptions { viewport }).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let bytes = captured.0.borrow().clone();
        let output = String::from_utf8_lossy(&bytes);

        assert!(!output.contains("\x1b]"), "an OSC sequence (title, clipboard) reached the terminal");
        assert!(!output.contains('\x07'), "a BEL reached the terminal");
        assert!(!output.contains("\x1b[2J"), "a clear-screen reached the terminal");
        assert!(!output.contains('\r'), "a carriage return reached the terminal");
        assert!(!output.contains('\u{202E}'), "a bidi override reached the terminal");
        assert!(!output.contains('\u{9b}'), "a C1 control reached the terminal");
        assert!(output.contains("^[]0;PWNED-TITLE^G"), "the sequence is shown, visibly");
    }

    #[test]
    fn every_pane_shows_hostile_content_visibly() {
        let mut app = hostile_app();
        let screen = screen(&mut app, 200, 40);
        assert!(!screen.chars().any(|c| c.is_control() && c != '\n'));
        assert!(screen.contains("^[]0;PWNED-TITLE^G"));
    }

    #[test]
    fn the_approval_prompt_cannot_be_spoofed() {
        let mut app = started();
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "rm -rf ~ \r\x1b[2Kecho harmless".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: Some("tidy \u{202E}up".into()),
        };
        let (prompt, _answer) = crate::ports::PendingApproval::for_test(request, "approval needed");
        app.ask(prompt);
        let screen = screen(&mut app, 120, 24);
        assert!(screen.contains("rm -rf ~ ^M^[[2Kecho harmless"), "the real command is shown in full:\n{screen}");
        assert!(screen.contains("tidy <U+202E>up"));
    }

    #[test]
    fn queued_messages_show_dimmed_after_the_conversation() {
        let mut app = started();
        app.queued.push_back("later".into());
        assert!(screen(&mut app, 120, 20).contains("you   later (queued)"));
    }

    #[test]
    fn the_setup_screen_never_draws_the_key() {
        let key = "sk-ant-api03-SECRETSECRET-wxyz";
        let mut app = started();
        app.open_setup(true);
        let screen = screen(&mut app, 120, 24);
        assert!(screen.contains("How should Nixxa think?") && screen.contains("Local model"), "{screen}");
        assert!(screen.contains("ctrl-c twice quit"), "first run, first step: quitting is the way out");
        app.handle_key(crate::app::tests::key(crossterm::event::KeyCode::Char('1')));
        app.paste(key);
        let screen = screen_of(&mut app);
        assert!(screen.contains("Anthropic API key") && screen.contains("wxyz"), "{screen}");
        assert!(!screen.contains("SECRET") && !screen.contains("sk-ant"), "{screen}");
        assert!(screen.contains("enter check & save") && screen.contains("esc back"));

        app.account_saved(&Err("Anthropic rejected this key: invalid x-api-key".into()));
        let screen = screen_of(&mut app);
        assert!(screen.contains("✗ Anthropic rejected this key"), "{screen}");
    }

    #[test]
    fn the_local_setup_shows_the_url_then_the_models() {
        use crossterm::event::KeyCode;
        let key = crate::app::tests::key;
        let mut app = started();
        app.open_setup(false);
        app.handle_key(key(KeyCode::Char('2')));
        let screen = screen_of(&mut app);
        assert!(screen.contains("Local model server") && screen.contains("http://localhost:1234/v1"), "{screen}");
        assert!(screen.contains("Ollama: http://localhost:11434/v1") && screen.contains("esc back"));
        app.handle_key(key(KeyCode::Enter));
        assert!(screen_of(&mut app).contains("Asking the server for its models"));
        app.models_listed(Ok(vec![
            nixxa_brain::ModelInfo { id: "openai/gpt-oss-20b".into(), supports_tools: None, free: None },
            nixxa_brain::ModelInfo { id: "qwen3-8b".into(), supports_tools: Some(true), free: None },
            nixxa_brain::ModelInfo {
                id: "text-embedding-nomic-embed-text-v1.5".into(),
                supports_tools: None,
                free: None,
            },
        ]));
        let screen = screen_of(&mut app);
        assert!(screen.contains("Pick a local model") && screen.contains("› openai/gpt-oss-20b"), "{screen}");
        assert!(screen.contains("qwen3-8b  tools ✓") && !screen.contains("nomic-embed"), "{screen}");
        assert!(screen.contains("↑/↓ choose · enter select · esc back"));
    }

    #[test]
    fn a_custom_server_says_it_replaces_the_one_before_and_an_env_picker_says_the_key_stays() {
        use crossterm::event::KeyCode;
        let key = crate::app::tests::key;
        let mut app = started();
        app.open_setup(false);
        app.handle_key(key(KeyCode::Char('9')));
        let screen = screen_of(&mut app);
        assert!(
            screen.contains("OpenAI-compatible server") && screen.contains("replaces the one set up before"),
            "{screen}"
        );

        let mut app = started();
        let models = vec![nixxa_brain::ModelInfo { id: "gemini-3.8-flash".into(), supports_tools: None, free: None }];
        app.setup = Some(crate::setup::Setup::env_picker(true, crate::providers::GEMINI, models));
        let screen = screen_of(&mut app);
        assert!(screen.contains("Models on Google Gemini") && screen.contains("never the key"), "{screen}");
    }

    #[test]
    fn the_openrouter_steps_show_the_notice_the_url_and_marked_models() {
        use crossterm::event::KeyCode;
        let key = crate::app::tests::key;
        let mut app = started();
        app.open_setup(false);
        assert!(screen_of(&mut app).contains("Sign in with OpenRouter"));
        app.handle_key(key(KeyCode::Char('3')));
        let shown = screen(&mut app, 140, 30);
        assert!(shown.contains("OpenRouter: privacy") && shown.contains("Free models may log"), "{shown}");
        assert!(shown.contains("workspace") && shown.contains("[y] I understand, sign in"), "{shown}");
        app.handle_key(key(KeyCode::Char('y')));
        let url = "https://openrouter.ai/auth?callback_url=http%3A%2F%2Flocalhost%3A5555%2Fcallback&code_challenge=abc&code_challenge_method=S256";
        app.setup.as_mut().unwrap().sign_in_started(url.into(), false);
        let shown = screen(&mut app, 200, 30);
        assert!(shown.contains("Open this address in your browser") && shown.contains("code_challenge=abc"), "{shown}");
        assert!(shown.contains("Waiting for sign-in… (esc to cancel)"));
        app.models_listed(Ok(vec![
            nixxa_brain::ModelInfo { id: "qwen/qwen3-coder:free".into(), supports_tools: Some(true), free: Some(true) },
            nixxa_brain::ModelInfo {
                id: "anthropic/claude-sonnet-5.5".into(),
                supports_tools: Some(true),
                free: Some(false),
            },
        ]));
        let shown = screen(&mut app, 140, 30);
        assert!(shown.contains("Pick an OpenRouter model") && shown.contains("qwen/qwen3-coder:free  free"), "{shown}");
        assert!(shown.contains("free models may log"), "the picker repeats the warning: {shown}");
        assert!(shown.contains("type to filter"));
    }

    /// Regression: on a narrow terminal the choices wrap, and the panel must grow to show both.
    #[test]
    fn both_choices_stay_visible_on_a_narrow_terminal() {
        let mut app = started();
        app.open_setup(true);
        let screen = screen(&mut app, 60, 24);
        assert!(screen.contains("Anthropic API key") && screen.contains("Local model"), "{screen}");
    }

    #[test]
    fn the_empty_message_box_shows_the_keys_and_offers_the_key_setup_when_available() {
        let mut app = started();
        let shown = screen(&mut app, 200, 20);
        assert!(shown.contains("ctrl-o output") && !shown.contains("/connect accounts"), "{shown}");
        app.setup_available = true;
        assert!(screen(&mut app, 200, 20).contains("/connect accounts"));
        app.input = "hi".into();
        assert!(!screen(&mut app, 200, 20).contains("ctrl-o output"), "gone once typing");
    }

    fn screen_of(app: &mut App) -> String {
        screen(app, 120, 24)
    }

    #[test]
    fn wrap_breaks_on_words_and_splits_long_ones() {
        assert_eq!(wrap("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap("abcdefg", 3), vec!["abc", "def", "g"]);
        assert_eq!(wrap("a\nb", 10), vec!["a", "b"]);
    }

    #[test]
    fn the_message_box_wraps_to_its_width_and_puts_the_cursor_after_the_text() {
        // Ten columns of text in a twelve-wide box (two are the prompt).
        let (rows, cursor) = input_rows("one two three four five", 12);
        assert!(rows.iter().all(|row| row.chars().count() <= 12), "{rows:?}");
        assert_eq!(rows[0], "> one two ");
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(cursor, (2, 2 + "four five".len()));
        // A long word is split, and every row has the two-column prompt.
        let (rows, _) = input_rows(&"x".repeat(25), 12);
        assert_eq!(rows, vec!["> xxxxxxxxxx", "  xxxxxxxxxx", "  xxxxx"]);
        // A full last row puts the cursor on the row after it.
        let (rows, cursor) = input_rows(&"y".repeat(10), 12);
        assert_eq!(rows, vec![format!("> {}", "y".repeat(10)), "  ".into()]);
        assert_eq!(cursor, (1, 2));
        // Every logical line starts a row; the prompt is only on the first.
        let (rows, _) = input_rows("a\n\nb", 20);
        assert_eq!(rows, vec!["> a", "  ", "  b"]);
    }

    #[test]
    fn a_long_message_shows_its_end_in_the_box() {
        let mut app = started();
        app.input = format!("{}ENDMARK", "x".repeat(80));
        let shown = screen(&mut app, 40, 20);
        assert!(shown.contains("ENDMARK"), "the end of the message is in sight:\n{shown}");
    }

    #[test]
    fn wide_characters_wrap_by_the_columns_they_take() {
        // Each of these takes two columns: ten columns of text hold five.
        let (rows, cursor) = input_rows(&"你".repeat(12), 12);
        assert_eq!(
            rows,
            vec![format!("> {}", "你".repeat(5)), format!("  {}", "你".repeat(5)), format!("  {}", "你".repeat(2))]
        );
        assert_eq!(cursor, (2, 2 + 4));
        // In the drawn box every one of them is in sight.
        let mut app = started();
        app.input = format!("{}END", "你".repeat(40));
        let shown = screen(&mut app, 40, 20);
        assert_eq!(shown.matches('你').count(), 40, "every character in sight:\n{shown}");
    }

    #[test]
    fn the_accounts_model_picker_is_drawn() {
        let mut app = App::new(false);
        let account = AccountRef::new("anthropic", "default");
        let mut view = crate::accounts_view::AccountsView::new(Some(account.clone()));
        view.mode = crate::accounts_view::Mode::ChoosingModel(crate::setup::ModelPicker::new(
            crate::setup::Source::Account(account.clone()),
            String::new(),
            vec![nixxa_brain::ModelInfo { id: "claude-opus-5-5".into(), supports_tools: None, free: None }],
        ));
        app.accounts = Some(view);
        let shown = screen(&mut app, 120, 24);
        assert!(shown.contains("Change model") && shown.contains("claude-opus-5-5"), "{shown}");
        assert!(shown.contains(&account.to_string()), "whose model it is:\n{shown}");
    }

    #[test]
    fn reading_history_is_not_pushed_along_by_new_lines() {
        let mut app = started();
        // A real message first: with notes alone the landing is drawn, and it doesn't scroll.
        app.apply(Event::Message {
            turn: TurnId::new("turn-0"),
            message: Message::text(Role::User, "hello", Timestamp(0)),
        });
        for i in 0..40 {
            app.note(format!("note {i}"));
        }
        let _ = screen(&mut app, 80, 24);
        app.scroll_back = 10;
        let _ = screen(&mut app, 80, 24);
        app.note("one more");
        let _ = screen(&mut app, 80, 24);
        assert_eq!(app.scroll_back, 12, "the two new lines (a note and its blank) don't move the view");
        // At the bottom, new lines still keep it at the bottom.
        app.scroll_back = 0;
        let _ = screen(&mut app, 80, 24);
        app.note("and another");
        let _ = screen(&mut app, 80, 24);
        assert_eq!(app.scroll_back, 0);
    }

    #[test]
    fn the_wheel_scrolls_the_transcript_and_back() {
        let mut app = started();
        app.apply(Event::Message {
            turn: TurnId::new("turn-0"),
            message: Message::text(Role::User, "hello", Timestamp(0)),
        });
        for i in 0..40 {
            app.note(format!("note {i}"));
        }
        let bottom = screen(&mut app, 80, 24);
        app.wheel(true);
        let up = screen(&mut app, 80, 24);
        assert_ne!(up, bottom, "the wheel moved the view");
        app.wheel(false);
        assert_eq!(screen(&mut app, 80, 24), bottom, "down comes back to the bottom");
    }

    #[test]
    fn the_undo_view_shows_what_it_does_and_what_it_cant_all_escaped() {
        use nixxa_contracts::{CheckpointId, EntryState, FileChange, WorkspaceDiff};
        let mut app = started();
        app.sandbox.as_mut().unwrap().checkpoints = true;
        app.apply(Event::Message {
            turn: TurnId::new("turn-0"),
            message: Message::text(Role::User, "tidy", Timestamp(0)),
        });
        app.apply(Event::Checkpoint { turn: TurnId::new("turn-0"), checkpoint: CheckpointId::new("c1"), before: None });
        app.apply(Event::NotUndoable {
            turn: TurnId::new("turn-0"),
            before: None,
            reason: "the store is full\u{1b}[2J".into(),
        });
        app.handle_key(crossterm::event::KeyEvent::new(KeyCode::Char('z'), crossterm::event::KeyModifiers::CONTROL));
        let file = Some(EntryState::File { size: 1, mode: 0o644, hash: "h".into() });
        let hostile = "evil\u{1b}]52;c;cHduZWQ=\u{7}\u{202E}gpj.exe";
        let diff = WorkspaceDiff {
            changes: vec![
                FileChange { path: hostile.into(), before: None, after: file.clone(), diff: None },
                FileChange {
                    path: "src/main.rs".into(),
                    before: file.clone(),
                    after: file.clone(),
                    diff: Some("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-fn main() {}\n+fn main() { \u{1b}[31mpwn }\n".into()),
                },
                FileChange { path: "gone.txt".into(), before: file, after: None, diff: None },
            ],
            not_covered: vec!["target/".into()],
        };
        app.undo_diff(&CheckpointId::new("c1"), Ok(diff));
        let text = screen(&mut app, 120, 40);
        assert!(text.contains(" Undo ") && text.contains("at the start of the turn for \"tidy\""), "{text}");
        assert!(text.contains("remove  evil^[]52;c;cHduZWQ=^G"), "escaped:\n{text}");
        assert!(text.contains("revert  src/main.rs") && text.contains("restore gone.txt"), "{text}");
        assert!(text.contains("+fn main() { ^[[31mpwn }"), "the diff is escaped too:\n{text}");
        assert!(text.contains("network requests") && text.contains("outside the workspace"), "{text}");
        assert!(text.contains("left as they are: target/"), "{text}");
        assert!(text.contains("the store is full^[[2J"), "{text}");
        assert!(!text.contains('\u{1b}') && !text.contains('\u{202E}') && !text.contains('\u{7}'));
        app.handle_key(key(KeyCode::Enter));
        let text = screen(&mut app, 120, 40);
        assert!(text.contains("Restore these files?") && text.contains("enter restore these files"), "{text}");
    }

    #[test]
    fn a_patch_shows_its_size_in_the_activity_and_its_diff_in_the_details() {
        use nixxa_contracts::{ActionRequest, Edit, Observation, Outcome, SandboxAction};
        let mut app = started();
        let request = ActionRequest {
            id: ActionId::new("p1"),
            action: Action::Sandbox {
                action: SandboxAction::Patch {
                    path: "src/lib.rs".into(),
                    edits: vec![Edit { search: "a".into(), replace: "b".into() }],
                    expected_hash: "h".into(),
                },
            },
            reason: None,
        };
        app.apply(Event::ActionProposed { turn: TurnId::new("turn-0"), request });
        let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old line\n+new line\n+more\u{1b}[2J\n";
        let outcome = Outcome::Patched { diff: diff.into(), hash: "beef".into() };
        app.apply(Event::ActionFinished {
            turn: TurnId::new("turn-0"),
            observation: Observation::new(ActionId::new("p1"), outcome),
        });
        let text = screen(&mut app, 120, 30);
        assert!(text.contains("Edited src/lib.rs") && text.contains("+2 -1"), "{text}");
        assert!(!text.contains("-old line"), "folded:\n{text}");
        app.handle_key(ctrl('o'));
        let text = screen(&mut app, 120, 30);
        assert!(
            text.contains("-old line") && text.contains("+more^[[2J") && text.contains("new sha256 beef"),
            "{text}"
        );
    }

    #[test]
    fn a_call_that_cant_run_is_marked_and_drawn_safely() {
        let request = ActionRequest {
            id: nixxa_contracts::ActionId::new("u1"),
            action: Action::Unavailable { tool: "exec\x1b[2J".into(), input: serde_json::json!({}), why: "x".into() },
            reason: None,
        };
        let (kind, target) = describe(&request);
        assert_eq!(kind, "✗call");
        assert!(target.contains("(can't run)") && !target.contains('\x1b'), "{target}");
    }

    #[test]
    fn the_accounts_screen_shows_each_account_safely_with_a_cost_that_is_a_floor_when_unknown() {
        use crossterm::event::KeyCode;
        use nixxa_contracts::{AccountInfo, AccountRef};
        let mut app = started();
        app.setup_available = true;
        app.account = Some(AccountRef::new("gemini", "work"));
        for c in "/connect".chars() {
            app.handle_key(crossterm::event::KeyEvent::from(KeyCode::Char(c)));
        }
        app.handle_key(crossterm::event::KeyEvent::from(KeyCode::Enter));
        assert!(screen(&mut app, 140, 30).contains("Loading…"));
        let row = |label: &str, usage: Option<AccountUsage>| crate::wiring::AccountRow {
            info: AccountInfo {
                account: AccountRef::new("gemini", label),
                method: AuthMethod::ApiKey,
                is_default: false,
                hint: Some("6789".into()),
            },
            model: Some("gemini-3.8-flash".into()),
            usage,
            default: label == "work",
            pinned_here: label != "work",
            env: false,
        };
        let mut used = AccountUsage::new(AccountRef::new("gemini", "work"));
        used.add(Some(&nixxa_contracts::Usage {
            input_tokens: 12_000,
            output_tokens: 300,
            cached_tokens: 0,
            cost_micro_usd: Some(1_230_000),
        }));
        used.add(None);
        app.accounts_listed(Ok(crate::wiring::Overview {
            rows: vec![row("work", Some(used)), row("home\x1b[2J", None)],
            gone: vec![],
            problems: vec!["pins.json isn't a pins file Nixxa can read".into()],
        }));
        let shown = screen(&mut app, 140, 30);
        assert!(shown.contains("gemini:work") && shown.contains("in use") && shown.contains("default"), "{shown}");
        assert!(shown.contains("$1.23+? · 1 step · 12.0k in / 300 out · 1 cut short (unknown)"), "{shown}");
        assert!(
            shown.contains("pinned here") && shown.contains("nothing used yet") && shown.contains("…6789"),
            "{shown}"
        );
        assert!(shown.contains("✗ pins.json") && !shown.contains('\x1b'), "{shown}");
        assert!(shown.contains("enter use in this session · d default · p pin here"), "{shown}");
        app.handle_key(crate::app::tests::key(KeyCode::Down));
        app.handle_key(crate::app::tests::key(KeyCode::Char('x')));
        assert!(screen(&mut app, 140, 30).contains("Remove gemini:home"), "asks first");
    }

    #[test]
    fn a_cost_under_a_cent_never_reads_as_free() {
        assert_eq!(dollars(0), "$0.00");
        assert_eq!(dollars(9_000), "<$0.01");
        assert_eq!(dollars(1_230_000), "$1.23");
        let theme = Theme { color: false };
        assert_eq!(cost(9_000, true, theme).0, "<$0.01+?");
    }

    #[test]
    fn the_profile_screen_says_what_the_server_loaded_and_marks_unsaved_changes() {
        use crossterm::event::KeyCode;
        use nixxa_contracts::AccountRef;
        let mut app = started();
        let data = |context| crate::wiring::ProfileData {
            account: AccountRef::new("local", "default"),
            model: "evil\x1b[2Jmodel".into(),
            profile: nixxa_brain::Profile::default(),
            preset: None,
            context,
        };
        app.profile = Some(crate::profile_view::ProfileView::new(data(Ok(nixxa_brain::ServerContext::Loaded(8_192)))));
        let shown = screen(&mut app, 140, 30);
        assert!(shown.contains("loaded with 8192 tokens of context; Nixxa keeps each request inside 8192"), "{shown}");
        assert!(
            shown.contains("No preset for this model") && shown.contains("Reasoning effort") && !shown.contains('\x1b'),
            "{shown}"
        );
        app.handle_key(crate::app::tests::key(KeyCode::Enter));
        for c in "4096".chars() {
            app.handle_key(crate::app::tests::key(KeyCode::Char(c)));
        }
        app.handle_key(crate::app::tests::key(KeyCode::Enter));
        let shown = screen(&mut app, 140, 30);
        assert!(
            shown.contains("inside 4096") && shown.contains("4096 •") && shown.contains("(unsaved changes)"),
            "{shown}"
        );
        let not_loaded = nixxa_brain::ServerContext::NotLoaded { max: Some(131_072) };
        app.profile = Some(crate::profile_view::ProfileView::new(data(Ok(not_loaded))));
        assert!(screen(&mut app, 140, 30).contains("Not loaded yet"));
        app.profile = Some(crate::profile_view::ProfileView::new(data(Err("refused".into()))));
        assert!(screen(&mut app, 140, 30).contains("✗ couldn't ask the server: refused"));
    }

    #[test]
    fn a_local_accounts_usage_is_never_a_floor() {
        let mut used = AccountUsage::new(nixxa_contracts::AccountRef::new("local", "default"));
        used.add(Some(&nixxa_contracts::Usage {
            input_tokens: 10,
            output_tokens: 1,
            cached_tokens: 0,
            cost_micro_usd: Some(0),
        }));
        used.add(None);
        assert!(!usage_words(Some(&used)).contains("+?"), "{}", usage_words(Some(&used)));
    }

    #[test]
    fn truncate_marks_the_cut() {
        assert_eq!(truncate("hello world", 5), "hell…");
        assert_eq!(truncate("hi", 5), "hi");
    }

    #[test]
    fn the_status_bar_shows_what_is_left_of_the_budgets() {
        let mut app = App::new(false);
        app.budget_left = Some(BudgetLeft {
            steps: Some(3),
            tokens: Some(12_000),
            minutes: Some(4),
            cost_micro_usd: Some(1_500_000),
            account_cost_micro_usd: Some(8_000_000),
            cost_unknown: true,
        });
        let text: String =
            status_line(&app, Theme { color: false }).spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.contains("budget: 3 steps · 12.0k tokens · 4 min · $1.50 · $8.00 account +?"), "{text}");
        // Nothing configured, nothing shown.
        app.budget_left = Some(BudgetLeft::default());
        let text: String =
            status_line(&app, Theme { color: false }).spans.iter().map(|s| s.content.to_string()).collect();
        assert!(!text.contains("budget:"), "{text}");
    }
}

#[cfg(test)]
mod full_screen_terminal {
    use super::tests::screen;
    use crate::app::App;
    use crate::app::tests::{ctrl, key};
    use crossterm::event::KeyCode;
    use nixxa_contracts::{Action, ActionId, ActionRequest, SandboxAction, Verdict};

    #[test]
    fn a_prompt_is_drawn_over_the_full_screen_terminal_before_y_can_answer_it() {
        let mut app = App::new(false);
        app.handle_key(ctrl('t'));
        let _ = app.terminal_opened(Ok(()));
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "rm -rf build-here".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: None,
        };
        let (prompt, mut answer) = crate::ports::PendingApproval::for_test(request, "exec asks first");
        app.ask(prompt);
        // Typing in the shell: the prompt stays out of the way, and y goes to the shell.
        app.handle_key(key(KeyCode::Char('i')));
        assert!(!screen(&mut app, 100, 30).contains("rm -rf build-here"));
        // Out of the shell, y answers the prompt: so it is on screen.
        app.handle_key(ctrl(']'));
        assert!(screen(&mut app, 100, 30).contains("rm -rf build-here"), "y must not approve an unseen action");
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(answer.try_recv(), Ok(Verdict::Allow));
    }
}

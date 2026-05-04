use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use crossterm::{
    event::{self, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
    Terminal,
};
use serde::Deserialize;
use std::{io, process::Command};

const AMBER: Color = Color::Rgb(0xff, 0xb0, 0x00);
const AMBER_BRIGHT: Color = Color::Rgb(0xff, 0xd0, 0x40);
const AMBER_DIM: Color = Color::Rgb(0xa0, 0x68, 0x00);
const AMBER_DIMMER: Color = Color::Rgb(0x5c, 0x3c, 0x00);
const RED: Color = Color::Rgb(0xff, 0x55, 0x00);
const GREEN: Color = Color::Rgb(0x90, 0xcc, 0x40);

#[derive(Debug, Deserialize, Clone)]
struct Pr {
    number: u64,
    title: String,
    body: Option<String>,
    author: Author,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<Check>,
    additions: u64,
    deletions: u64,
    #[serde(rename = "changedFiles", default)]
    changed_files: u64,
    #[serde(default)]
    comments: Vec<Comment>,
    #[serde(default, rename = "reviewRequests")]
    review_requests: Vec<ReviewRequest>,
    #[serde(default)]
    reviews: Vec<Review>,
    #[serde(default)]
    labels: Vec<Label>,
    mergeable: Option<String>,
    #[serde(rename = "updatedAt")]
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Clone)]
struct Author { login: String }

#[derive(Debug, Deserialize, Clone)]
struct Check {
    name: Option<String>,
    conclusion: Option<String>,
    status: String,
}

#[derive(Debug, Deserialize, Clone)]
struct Comment {}

#[derive(Debug, Deserialize, Clone)]
struct ReviewRequest { login: Option<String>, name: Option<String> }

#[derive(Debug, Deserialize, Clone)]
struct Review {
    author: Author,
    state: String,
}

#[derive(Debug, Deserialize, Clone)]
struct Label { name: String }

fn detect_repo() -> Result<String> {
    let out = Command::new("git").args(["remote", "get-url", "origin"]).output()
        .context("failed to run git")?;
    if !out.status.success() { anyhow::bail!("not in a git repo"); }
    let url = String::from_utf8(out.stdout)?.trim().to_string();
    parse_github_slug(&url).context("origin is not a github remote")
}

fn parse_github_slug(url: &str) -> Option<String> {
    let s = url.trim_end_matches(".git");
    if let Some((_, r)) = s.split_once("github.com:") { return Some(r.to_string()); }
    if let Some((_, r)) = s.split_once("github.com/") { return Some(r.to_string()); }
    None
}

fn fetch_prs(repo: &str) -> Result<Vec<Pr>> {
    let fields = "number,title,body,author,isDraft,statusCheckRollup,additions,deletions,\
        changedFiles,comments,reviewRequests,reviews,labels,mergeable,updatedAt";
    let out = Command::new("gh").args([
        "pr","list","--repo",repo,"--state","open","--limit","200","--json",fields,
    ]).output().context("failed to run gh")?;
    if !out.status.success() {
        anyhow::bail!("gh failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let prs: Vec<Pr> = serde_json::from_slice(&out.stdout)?;
    Ok(prs)
}

fn rollup_glyph(p: &Pr) -> (&'static str, Color) {
    if p.status_check_rollup.is_empty() { return (" ", AMBER_DIMMER); }
    let any_fail = p.status_check_rollup.iter().any(|c| matches!(
        c.conclusion.as_deref(), Some("FAILURE")|Some("TIMED_OUT")|Some("CANCELLED")));
    if any_fail { return ("x", RED); }
    let all_done = p.status_check_rollup.iter().all(|c| c.status == "COMPLETED");
    if all_done { ("+", GREEN) } else { ("·", AMBER) }
}

fn relative_age(t: DateTime<Utc>) -> String {
    let s = (Utc::now() - t).num_seconds().max(0);
    if s < 60 { format!("{}s", s) }
    else if s < 3600 { format!("{}m", s/60) }
    else if s < 86400 { format!("{}h", s/3600) }
    else if s < 86400*30 { format!("{}d", s/86400) }
    else { format!("{}mo", s/(86400*30)) }
}

fn age_color(t: DateTime<Utc>) -> Color {
    let days = (Utc::now() - t).num_days();
    if days < 1 { AMBER }
    else if days < 7 { AMBER_DIM }
    else { AMBER_DIMMER }
}

fn open_in_pager(repo: &str, num: u64) -> Result<()> {
    let pager = std::env::var("PAGER").unwrap_or_else(|_| "less -R".to_string());
    let cmd = format!("gh pr diff --repo {} {} | {}", repo, num, pager);
    Command::new("sh").args(["-c", &cmd]).status()?; Ok(())
}

fn open_in_browser(repo: &str, num: u64) -> Result<()> {
    Command::new("gh").args(["pr","view","--repo",repo,&num.to_string(),"--web"]).status()?; Ok(())
}

#[derive(PartialEq)]
enum Mode { Normal, Filter, Help }

struct App {
    repo: String,
    prs: Vec<Pr>,
    state: TableState,
    mode: Mode,
    filter: String,
    error: Option<String>,
}

impl App {
    fn new(repo: String, prs: Vec<Pr>) -> Self {
        let mut state = TableState::default();
        if !prs.is_empty() { state.select(Some(0)); }
        Self { repo, prs, state, mode: Mode::Normal, filter: String::new(), error: None }
    }

    fn visible<'a>(&'a self) -> Vec<&'a Pr> {
        if self.filter.is_empty() {
            self.prs.iter().collect()
        } else {
            let q = self.filter.to_lowercase();
            self.prs.iter().filter(|p| {
                p.title.to_lowercase().contains(&q)
                    || p.author.login.to_lowercase().contains(&q)
                    || p.number.to_string().contains(&q)
                    || p.labels.iter().any(|l| l.name.to_lowercase().contains(&q))
            }).collect()
        }
    }

    fn selected_pr(&self) -> Option<Pr> {
        let v = self.visible();
        let idx = self.state.selected()?;
        v.get(idx).map(|p| (*p).clone())
    }

    fn move_by(&mut self, delta: i32) {
        let n = self.visible().len();
        if n == 0 { return; }
        let i = self.state.selected().unwrap_or(0) as i32;
        let new = (i + delta).clamp(0, n as i32 - 1) as usize;
        self.state.select(Some(new));
    }

    fn refresh(&mut self) {
        match fetch_prs(&self.repo) {
            Ok(prs) => {
                self.prs = prs;
                let n = self.visible().len();
                if n == 0 { self.state.select(None); }
                else if self.state.selected().map(|i| i >= n).unwrap_or(true) {
                    self.state.select(Some(0));
                }
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }
}

fn render_list(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let visible = app.visible();
    let amber = Style::default().fg(AMBER);
    let dim = Style::default().fg(AMBER_DIM);

    let rows: Vec<Row> = visible.iter().map(|p| {
        let (glyph, gcol) = rollup_glyph(p);
        let draft = if p.is_draft { Span::styled("~", dim) } else { Span::styled(" ", dim) };
        let conflict = if p.mergeable.as_deref() == Some("CONFLICTING") {
            Span::styled("!", Style::default().fg(RED))
        } else { Span::styled(" ", dim) };
        let title_style = if p.is_draft {
            Style::default().fg(AMBER_DIM).add_modifier(Modifier::ITALIC)
        } else { amber };
        let comments = if p.comments.is_empty() { String::new() } else { format!("{}c", p.comments.len()) };
        Row::new(vec![
            Cell::from(format!("#{}", p.number)).style(dim),
            Cell::from(Span::styled(glyph, Style::default().fg(gcol))),
            Cell::from(draft),
            Cell::from(conflict),
            Cell::from(Span::styled(p.title.clone(), title_style)),
            Cell::from(p.author.login.clone()).style(dim),
            Cell::from(format!("+{} -{}", p.additions, p.deletions)).style(dim),
            Cell::from(comments).style(dim),
            Cell::from(relative_age(p.updated_at)).style(Style::default().fg(age_color(p.updated_at))),
        ])
    }).collect();

    let table = Table::new(rows, [
        Constraint::Length(6),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(20),
        Constraint::Length(15),
        Constraint::Length(12),
        Constraint::Length(4),
        Constraint::Length(5),
    ])
    .row_highlight_style(Style::default().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD))
    .highlight_symbol("▌ ");

    f.render_stateful_widget(table, area, &mut app.state);
}

fn render_detail(f: &mut ratatui::Frame, area: Rect, pr: Option<&Pr>) {
    let dim = Style::default().fg(AMBER_DIM);
    let dimmer = Style::default().fg(AMBER_DIMMER);
    let amber = Style::default().fg(AMBER);
    let bright = Style::default().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD);

    let Some(pr) = pr else {
        let p = Paragraph::new(Line::from("no selection").style(dimmer));
        f.render_widget(p, area);
        return;
    };

    let mut lines: Vec<Line> = vec![];

    let mut header = vec![
        Span::styled(format!("#{}  ", pr.number), dim),
        Span::styled(pr.title.clone(), bright),
    ];
    if pr.is_draft { header.push(Span::styled("  draft", dim)); }
    lines.push(Line::from(header));
    lines.push(Line::from(vec![
        Span::styled("by ", dimmer),
        Span::styled(pr.author.login.clone(), amber),
        Span::styled(format!("  ·  updated {} ago", relative_age(pr.updated_at)), dimmer),
    ]));

    if !pr.labels.is_empty() {
        let mut spans = vec![Span::styled("labels  ", dimmer)];
        for (i, l) in pr.labels.iter().enumerate() {
            if i > 0 { spans.push(Span::styled(" · ", dimmer)); }
            spans.push(Span::styled(l.name.clone(), dim));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));

    let mut checks_line = vec![Span::styled("checks  ", dimmer)];
    if pr.status_check_rollup.is_empty() {
        checks_line.push(Span::styled("none", dimmer));
    } else {
        for (i, c) in pr.status_check_rollup.iter().enumerate() {
            if i > 0 { checks_line.push(Span::styled("  ", dim)); }
            let (g, col) = match (c.status.as_str(), c.conclusion.as_deref()) {
                (_, Some("SUCCESS")) => ("+", GREEN),
                (_, Some("FAILURE")) | (_, Some("TIMED_OUT")) | (_, Some("CANCELLED")) => ("x", RED),
                ("COMPLETED", _) => ("·", AMBER_DIM),
                _ => ("·", AMBER),
            };
            checks_line.push(Span::styled(g.to_string(), Style::default().fg(col)));
            if let Some(n) = &c.name {
                checks_line.push(Span::styled(format!(" {}", n), dim));
            }
        }
    }
    lines.push(Line::from(checks_line));

    let mut rev_line = vec![Span::styled("review  ", dimmer)];
    if pr.reviews.is_empty() && pr.review_requests.is_empty() {
        rev_line.push(Span::styled("none", dimmer));
    } else {
        for (i, r) in pr.reviews.iter().enumerate() {
            if i > 0 { rev_line.push(Span::styled("  ", dim)); }
            let (g, col) = match r.state.as_str() {
                "APPROVED" => ("+", GREEN),
                "CHANGES_REQUESTED" => ("x", RED),
                "COMMENTED" => ("·", AMBER),
                _ => ("·", AMBER_DIM),
            };
            rev_line.push(Span::styled(g.to_string(), Style::default().fg(col)));
            rev_line.push(Span::styled(format!(" {}", r.author.login), dim));
        }
        for (i, rr) in pr.review_requests.iter().enumerate() {
            if i > 0 || !pr.reviews.is_empty() { rev_line.push(Span::styled("  ", dim)); }
            let who = rr.login.clone().or(rr.name.clone()).unwrap_or_default();
            rev_line.push(Span::styled("?", Style::default().fg(AMBER)));
            rev_line.push(Span::styled(format!(" {}", who), dimmer));
        }
    }
    lines.push(Line::from(rev_line));

    lines.push(Line::from(vec![
        Span::styled("files   ", dimmer),
        Span::styled(format!("{} changed", pr.changed_files), dim),
        Span::styled("    ", dim),
        Span::styled("comments  ", dimmer),
        Span::styled(format!("{}", pr.comments.len()), dim),
        Span::styled("    ", dim),
        Span::styled("merge  ", dimmer),
        Span::styled(pr.mergeable.clone().unwrap_or_else(|| "?".into()).to_lowercase(), dim),
    ]));
    lines.push(Line::from(""));

    if let Some(body) = &pr.body {
        let body = body.trim();
        if !body.is_empty() {
            for l in body.lines().take(20) {
                lines.push(Line::from(Span::styled(l.to_string(), dim)));
            }
        }
    }

    let p = Paragraph::new(lines).wrap(Wrap { trim: false });
    f.render_widget(p, area);
}

fn render_help(f: &mut ratatui::Frame, area: Rect) {
    let dim = Style::default().fg(AMBER_DIM);
    let bright = Style::default().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD);
    let h = 18u16; let w = 50u16;
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    let popup = Rect { x, y, width: w.min(area.width), height: h.min(area.height) };
    f.render_widget(Clear, popup);
    let lines = vec![
        Line::from(Span::styled(" sloth — keys ", bright)),
        Line::from(""),
        Line::from(Span::styled("  j/k        move cursor", dim)),
        Line::from(Span::styled("  g/G        top / bottom", dim)),
        Line::from(Span::styled("  ctrl-d/u   page down / up", dim)),
        Line::from(Span::styled("  enter / d  view diff in $PAGER", dim)),
        Line::from(Span::styled("  o          open in browser", dim)),
        Line::from(Span::styled("  /          filter (esc clears)", dim)),
        Line::from(Span::styled("  r          refresh", dim)),
        Line::from(Span::styled("  ?          this help", dim)),
        Line::from(Span::styled("  q / esc    quit", dim)),
        Line::from(""),
        Line::from(Span::styled(" filter matches title, author, #, label", dim)),
        Line::from(""),
        Line::from(Span::styled(" press any key to dismiss", Style::default().fg(AMBER_DIMMER))),
    ];
    f.render_widget(Paragraph::new(lines), popup);
}

fn run<B: ratatui::backend::Backend + std::io::Write>(
    terminal: &mut Terminal<B>, app: &mut App,
) -> Result<()> {
    let dim = Style::default().fg(AMBER_DIM);
    let dimmer = Style::default().fg(AMBER_DIMMER);
    let bright = Style::default().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD);

    loop {
        terminal.draw(|f| {
            let area = f.area();
            let layout = Layout::default().direction(Direction::Vertical).constraints([
                Constraint::Length(1),
                Constraint::Percentage(55),
                Constraint::Min(6),
                Constraint::Length(1),
            ]).split(area);

            let visible_count = app.visible().len();
            let mut header = vec![
                Span::styled(app.repo.clone(), bright),
                Span::styled("  ·  ", dimmer),
                Span::styled(format!("{} open", app.prs.len()), dim),
            ];
            if !app.filter.is_empty() {
                header.push(Span::styled(format!("  ·  {} match", visible_count), dim));
            }
            if let Some(e) = &app.error {
                header.push(Span::styled(format!("  ·  err: {}", e), Style::default().fg(RED)));
            }
            f.render_widget(Paragraph::new(Line::from(header)), layout[0]);

            render_list(f, layout[1], app);
            let pr = app.selected_pr();
            render_detail(f, layout[2], pr.as_ref());

            let footer_text = match app.mode {
                Mode::Filter => format!("/{}_", app.filter),
                _ => "j/k move  enter diff  o open  / filter  r refresh  ? help  q quit".into(),
            };
            f.render_widget(Paragraph::new(Line::from(footer_text).style(dimmer)), layout[3]);

            if app.mode == Mode::Help { render_help(f, area); }
        })?;

        let Event::Key(k) = event::read()? else { continue };

        if app.mode == Mode::Help {
            app.mode = Mode::Normal;
            continue;
        }

        if app.mode == Mode::Filter {
            match k.code {
                KeyCode::Esc => { app.filter.clear(); app.mode = Mode::Normal; app.state.select(if app.visible().is_empty() { None } else { Some(0) }); }
                KeyCode::Enter => { app.mode = Mode::Normal; }
                KeyCode::Backspace => { app.filter.pop(); app.state.select(if app.visible().is_empty() { None } else { Some(0) }); }
                KeyCode::Char(c) => { app.filter.push(c); app.state.select(if app.visible().is_empty() { None } else { Some(0) }); }
                _ => {}
            }
            continue;
        }

        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Char('j') | KeyCode::Down => app.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => app.move_by(-1),
            KeyCode::Char('d') if ctrl => app.move_by(10),
            KeyCode::Char('u') if ctrl => app.move_by(-10),
            KeyCode::Char('g') => app.state.select(if app.visible().is_empty() { None } else { Some(0) }),
            KeyCode::Char('G') => {
                let n = app.visible().len();
                app.state.select(if n == 0 { None } else { Some(n - 1) });
            }
            KeyCode::Char('/') => { app.mode = Mode::Filter; }
            KeyCode::Char('?') => { app.mode = Mode::Help; }
            KeyCode::Char('r') => app.refresh(),
            KeyCode::Char('o') => {
                if let Some(pr) = app.selected_pr() {
                    let _ = open_in_browser(&app.repo, pr.number);
                }
            }
            KeyCode::Enter | KeyCode::Char('d') => {
                if let Some(pr) = app.selected_pr() {
                    disable_raw_mode()?;
                    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
                    let _ = open_in_pager(&app.repo, pr.number);
                    enable_raw_mode()?;
                    execute!(terminal.backend_mut(), EnterAlternateScreen)?;
                    terminal.clear()?;
                }
            }
            _ => {}
        }
    }
}

fn main() -> Result<()> {
    let repo = detect_repo()?;
    let prs = fetch_prs(&repo).unwrap_or_else(|e| {
        eprintln!("warning: {}", e);
        vec![]
    });
    let mut app = App::new(repo, prs);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let result = run(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

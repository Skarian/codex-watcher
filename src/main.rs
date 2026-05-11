use std::{
    collections::{HashSet, VecDeque},
    io::{self, Write},
    process::Command,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend, TestBackend},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols,
    text::{Line, Span},
    widgets::{
        Axis, Block, Borders, Chart, Clear, Dataset, GraphType, Paragraph, Row, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Table, Wrap,
    },
    Frame, Terminal,
};

const CODEX_APP_BUNDLE_MARKER: &str = "/Codex.app/Contents/";
const CODEX_APP_MAIN_SUFFIX: &str = "/Codex.app/Contents/MacOS/Codex";
const MAX_HISTORY: Duration = Duration::from_secs(6 * 60 * 60);
const ZOOM_WINDOWS: &[Duration] = &[
    Duration::from_secs(60),
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
];

#[derive(Debug, Parser)]
#[command(about = "Live Energy Impact watcher for the macOS Codex desktop app")]
struct Args {
    #[arg(long, default_value = "1", help = "Sample interval in seconds")]
    interval: u64,

    #[arg(long, help = "Use synthetic data instead of reading macOS processes")]
    demo: bool,

    #[arg(long, help = "Render one frame to stdout and exit")]
    snapshot: bool,

    #[arg(long, help = "Show the help overlay in snapshot mode")]
    snapshot_help: bool,

    #[arg(long, value_parser = ["1m", "5m", "15m", "1h"], help = "Snapshot timeline window")]
    snapshot_window: Option<String>,

    #[arg(long, value_parser = ["total", "jobs", "app", "other"], help = "Render a detail scope in snapshot mode")]
    snapshot_scope: Option<String>,
}

#[derive(Clone, Debug)]
struct ProcessRow {
    pid: i32,
    ppid: i32,
    cpu_pct: f64,
    mem_pct: f64,
    rss_kb: u64,
    args: String,
    is_descendant: bool,
}

#[derive(Clone, Debug)]
struct ProcessStat {
    pid: i32,
    cpu_pct: f64,
    mem_pct: f64,
    rss_kb: u64,
    role: String,
    scope: Scope,
}

#[derive(Clone, Debug)]
struct Sample {
    at: SystemTime,
    score: f64,
    cpu_pct: f64,
    mem_pct: f64,
    rss_kb: u64,
    process_count: usize,
    processes: Vec<ProcessStat>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scope {
    App,
    Jobs,
    Other,
    Total,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Self::App => "App",
            Self::Jobs => "Jobs",
            Self::Other => "Other",
            Self::Total => "Total",
        }
    }

    fn includes(self, process: &ProcessStat) -> bool {
        self == Self::Total || self == process.scope
    }
}

#[derive(Debug)]
struct Rollup {
    score: f64,
    cpu_pct: f64,
    mem_pct: f64,
    rss_kb: u64,
    process_count: usize,
}

#[derive(Debug)]
struct App {
    samples: VecDeque<Sample>,
    zoom_index: usize,
    scope: Scope,
    dashboard: bool,
    process_scroll: usize,
    chart_y_max: f64,
    last_error: Option<String>,
    paused: bool,
    show_help: bool,
    demo_phase: f64,
}

impl App {
    fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            zoom_index: 0,
            scope: Scope::Total,
            dashboard: true,
            process_scroll: 0,
            chart_y_max: 20.0,
            last_error: None,
            paused: false,
            show_help: false,
            demo_phase: 0.0,
        }
    }

    fn push_sample(&mut self, sample: Sample) {
        self.samples.push_back(sample);
        let newest = self.samples.back().map(|sample| sample.at);
        if let Some(newest) = newest {
            while self
                .samples
                .front()
                .and_then(|sample| newest.duration_since(sample.at).ok())
                .is_some_and(|age| age > MAX_HISTORY)
            {
                self.samples.pop_front();
            }
        }
        self.update_chart_y_max(false);
    }

    fn visible_window(&self) -> Duration {
        ZOOM_WINDOWS[self.zoom_index]
    }

    fn zoom_in(&mut self) {
        self.zoom_index = self.zoom_index.saturating_sub(1);
        self.update_chart_y_max(true);
    }

    fn zoom_out(&mut self) {
        self.zoom_index = (self.zoom_index + 1).min(ZOOM_WINDOWS.len() - 1);
        self.update_chart_y_max(true);
    }

    fn set_zoom(&mut self, zoom_index: usize) {
        self.zoom_index = zoom_index.min(ZOOM_WINDOWS.len() - 1);
        self.update_chart_y_max(true);
    }

    fn select_scope(&mut self, scope: Scope) {
        self.scope = scope;
        self.dashboard = false;
        self.process_scroll = 0;
        self.update_chart_y_max(true);
    }

    fn show_dashboard(&mut self) {
        self.scope = Scope::Total;
        self.dashboard = true;
        self.process_scroll = 0;
        self.update_chart_y_max(true);
    }

    fn toggle_help(&mut self) {
        self.show_help = !self.show_help;
    }

    fn scroll_processes_down(&mut self) {
        self.process_scroll = self.process_scroll.saturating_add(3);
    }

    fn scroll_processes_up(&mut self) {
        self.process_scroll = self.process_scroll.saturating_sub(3);
    }

    fn latest(&self) -> Option<&Sample> {
        self.samples.back()
    }

    fn visible_samples(&self) -> Vec<&Sample> {
        let Some(latest) = self.latest() else {
            return Vec::new();
        };
        self.samples
            .iter()
            .filter(|sample| {
                latest.at.duration_since(sample.at).unwrap_or_default() <= self.visible_window()
            })
            .collect()
    }

    fn update_chart_y_max(&mut self, reset: bool) {
        let current = self
            .latest()
            .map(|sample| rollup_sample(sample, self.scope).score)
            .unwrap_or_default();
        let target = chart_y_target(&self.visible_scores(), current);
        if reset || self.chart_y_max <= 0.0 || target > self.chart_y_max {
            self.chart_y_max = target;
        } else {
            self.chart_y_max = (self.chart_y_max * 0.96).max(target).max(20.0);
        }
    }

    fn visible_scores(&self) -> Vec<f64> {
        self.visible_scores_for(self.scope)
    }

    fn visible_scores_for(&self, scope: Scope) -> Vec<f64> {
        self.visible_samples()
            .iter()
            .map(|sample| rollup_sample(sample, scope).score)
            .collect()
    }

    fn sample_demo(&mut self) -> Sample {
        self.demo_phase += 0.36;
        let wave = self.demo_phase.sin() * 9.0 + (self.demo_phase * 0.31).cos() * 4.0;
        let ui_cpu = (18.0 + wave).max(0.0);
        let tool_cpu = ((self.demo_phase * 0.7).sin() * 120.0).max(0.0);
        let rss_kb = 840_000 + ((self.demo_phase * 120_000.0).sin().abs() as u64);
        sample_from_totals(
            SystemTime::now(),
            ui_cpu + tool_cpu,
            5.3,
            rss_kb + 650_000,
            6,
            demo_processes(ui_cpu, tool_cpu, rss_kb),
        )
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let interval = Duration::from_secs(args.interval.max(1));
    let mut app = App::new();

    if args.snapshot {
        app.show_help = args.snapshot_help;
        if let Some(window) = args.snapshot_window.as_deref() {
            app.set_zoom(window_index(window));
        }
        if let Some(scope) = args.snapshot_scope.as_deref() {
            app.select_scope(scope_from_arg(scope));
        }
        let base = SystemTime::now();
        let sample_count = app.visible_window().as_secs().min(900) + 10;
        for index in 0..sample_count {
            let mut sample = if args.demo {
                app.sample_demo()
            } else {
                sample_codex().unwrap_or_else(error_sample)
            };
            if args.demo {
                sample.at = base
                    .checked_sub(Duration::from_secs(sample_count - 1 - index))
                    .unwrap_or(base);
            }
            app.push_sample(sample);
        }
        let rendered = render_snapshot(&app, 110, 32)?;
        print!("{rendered}");
        return Ok(());
    }

    run_tui(app, interval, args.demo)
}

fn run_tui(mut app: App, interval: Duration, demo: bool) -> Result<()> {
    enable_raw_mode().context("enable raw terminal mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture).context("enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("create terminal")?;
    let result = run_loop(&mut terminal, &mut app, interval, demo);
    disable_raw_mode().context("disable raw terminal mode")?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )
    .context("leave alternate screen")?;
    terminal.show_cursor().context("show cursor")?;
    result
}

fn run_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    interval: Duration,
    demo: bool,
) -> Result<()> {
    let mut last_sample = Instant::now() - interval;
    loop {
        if !app.paused && last_sample.elapsed() >= interval {
            match if demo {
                Ok(app.sample_demo())
            } else {
                sample_codex()
            } {
                Ok(sample) => {
                    app.last_error = None;
                    app.push_sample(sample);
                }
                Err(err) => app.last_error = Some(err.to_string()),
            }
            last_sample = Instant::now();
        }

        terminal.draw(|frame| render(frame, app))?;

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => match key.code {
                    KeyCode::Char('q') => break,
                    KeyCode::Esc if app.show_help => app.show_help = false,
                    KeyCode::Esc if !app.dashboard => app.show_dashboard(),
                    KeyCode::Char('+') | KeyCode::Char('=') | KeyCode::Up => app.zoom_in(),
                    KeyCode::Char('-') | KeyCode::Down => app.zoom_out(),
                    KeyCode::Char('1') if app.dashboard => app.select_scope(Scope::Total),
                    KeyCode::Char('2') if app.dashboard => app.select_scope(Scope::Jobs),
                    KeyCode::Char('3') if app.dashboard => app.select_scope(Scope::App),
                    KeyCode::Char('4') if app.dashboard => app.select_scope(Scope::Other),
                    KeyCode::Char('?') | KeyCode::Char('h') => app.toggle_help(),
                    KeyCode::Char(' ') => app.paused = !app.paused,
                    _ => {}
                },
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollDown => app.scroll_processes_down(),
                    MouseEventKind::ScrollUp => app.scroll_processes_up(),
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

fn render(frame: &mut Frame<'_>, app: &App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(12),
            Constraint::Length(8),
            Constraint::Length(3),
        ])
        .split(frame.area());

    render_header(frame, root[0], app);
    if app.dashboard {
        render_scope_grid(frame, root[1], app);
    } else {
        render_chart(frame, root[1], app);
    }
    render_process_table(frame, root[2], app);
    render_footer(frame, root[3], app);

    if app.show_help {
        render_help(frame, app);
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let rollup = app
        .latest()
        .map(|sample| rollup_sample(sample, app.scope))
        .unwrap_or_default();
    let score = rollup.score;
    let cpu = rollup.cpu_pct;
    let mem = rollup.mem_pct;
    let rss = rollup.rss_kb as f64 / 1024.0 / 1024.0;
    let count = rollup.process_count;
    let status = if app.paused { "paused" } else { "live" };

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(30),
            Constraint::Length(18),
            Constraint::Length(18),
            Constraint::Min(28),
        ])
        .split(area);

    render_impact_metric(frame, chunks[0], score, impact_level(score));
    render_metric(
        frame,
        chunks[1],
        "CPU",
        format!("{cpu:.1}%"),
        "usage",
        Color::Cyan,
    );
    render_metric(
        frame,
        chunks[2],
        "RAM",
        format!("{rss:.2} GiB"),
        &format!("{mem:.1}% of system"),
        Color::Magenta,
    );
    render_metric(
        frame,
        chunks[3],
        "Scope",
        app.scope.label().to_string(),
        &format!("{count} processes | {status}"),
        Color::Green,
    );
}

fn render_chart(frame: &mut Frame<'_>, area: Rect, app: &App) {
    render_scope_chart(frame, area, app, app.scope, "Energy Impact", None, true);
}

fn render_scope_grid(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);
    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[0]);
    let bottom = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(rows[1]);

    render_scope_chart(frame, top[0], app, Scope::Total, "Total", Some('1'), false);
    render_scope_chart(frame, top[1], app, Scope::Jobs, "Jobs", Some('2'), false);
    render_scope_chart(frame, bottom[0], app, Scope::App, "App", Some('3'), false);
    render_scope_chart(
        frame,
        bottom[1],
        app,
        Scope::Other,
        "Other",
        Some('4'),
        false,
    );
}

fn render_scope_chart(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    scope: Scope,
    title: &str,
    key: Option<char>,
    full_size: bool,
) {
    let visible = app.visible_samples();
    let latest_time = app
        .latest()
        .map(|sample| sample.at)
        .unwrap_or_else(SystemTime::now);
    let window = app.visible_window();
    let raw_points = chart_raw_points(&visible, latest_time, scope);
    let points = step_chart_points(&resample_chart_points(
        &raw_points,
        window,
        chart_point_budget(area),
    ));
    let current_score = app
        .latest()
        .map(|sample| rollup_sample(sample, scope).score)
        .unwrap_or_default();
    let y_max = if full_size {
        app.chart_y_max.max(current_score * 1.25).max(20.0)
    } else {
        chart_y_target(&app.visible_scores_for(scope), current_score)
    };
    let datasets = vec![Dataset::default()
        .marker(symbols::Marker::Braille)
        .style(Style::default().fg(Color::Cyan))
        .graph_type(GraphType::Line)
        .data(&points)];
    let x_axis = Axis::default()
        .style(Style::default().fg(Color::Gray))
        .bounds([-(window.as_secs_f64()), 0.0]);
    let y_labels = if full_size {
        vec![
            Span::raw("0"),
            Span::raw(format!("{:.0}", y_max / 2.0)),
            Span::raw(format!("{y_max:.0}")),
        ]
    } else {
        vec![Span::raw("0"), Span::raw(format!("{y_max:.0}"))]
    };
    let block = chart_block(title, key, current_score, full_size);
    let chart = Chart::new(datasets).block(block).x_axis(x_axis).y_axis(
        Axis::default()
            .style(Style::default().fg(Color::Gray))
            .bounds([0.0, y_max])
            .labels(y_labels),
    );
    frame.render_widget(chart, area);
}

fn chart_point_budget(area: Rect) -> usize {
    usize::from(area.width.saturating_sub(14)) * 4
}

fn step_chart_points(points: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let Some((&first, rest)) = points.split_first() else {
        return Vec::new();
    };
    let mut stepped = Vec::with_capacity(points.len().saturating_mul(2));
    stepped.push(first);
    for point in rest {
        let previous_y = stepped.last().map_or(point.1, |(_, y)| *y);
        stepped.push((point.0, previous_y));
        stepped.push(*point);
    }
    stepped
}

fn chart_block<'a>(
    title: &'a str,
    key: Option<char>,
    current_score: f64,
    full_size: bool,
) -> Block<'a> {
    let block = Block::default().borders(Borders::ALL);
    if full_size {
        return block.title(format!(" {title} "));
    }

    let left_title = Line::from(format!(" {title} ({current_score:.0}%) "));
    let Some(key) = key else {
        return block.title(left_title);
    };
    let right_title = Line::from(Span::styled(
        format!(" {key} "),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ))
    .right_aligned();

    block.title(left_title).title(right_title)
}

fn chart_raw_points(samples: &[&Sample], latest_time: SystemTime, scope: Scope) -> Vec<(f64, f64)> {
    samples
        .iter()
        .filter_map(|sample| {
            latest_time
                .duration_since(sample.at)
                .ok()
                .map(|age| (-(age.as_secs_f64()), rollup_sample(sample, scope).score))
        })
        .collect()
}

fn resample_chart_points(
    raw_points: &[(f64, f64)],
    window: Duration,
    target_points: usize,
) -> Vec<(f64, f64)> {
    if raw_points.len() <= 2 {
        return raw_points.to_vec();
    }

    let point_count = target_points.clamp(2, 960);
    let window_start = -window.as_secs_f64();
    let start_x = raw_points[0].0.max(window_start);
    let end_x = raw_points.last().map_or(0.0, |(x, _)| *x).min(0.0);
    if end_x <= start_x {
        return raw_points.to_vec();
    }

    let bucket_width = (end_x - start_x) / (point_count - 1) as f64;

    (0..point_count)
        .map(|index| {
            let x = start_x + index as f64 * bucket_width;
            let y = interpolate_value(raw_points, x);
            (x, y)
        })
        .collect()
}

fn interpolate_value(points: &[(f64, f64)], x: f64) -> f64 {
    if x <= points[0].0 {
        return points[0].1;
    }

    for pair in points.windows(2) {
        let (left_x, left_y) = pair[0];
        let (right_x, right_y) = pair[1];
        if x <= right_x {
            let width = right_x - left_x;
            if width <= f64::EPSILON {
                return right_y;
            }
            let t = (x - left_x) / width;
            return left_y + (right_y - left_y) * t;
        }
    }

    points.last().map_or(0.0, |(_, value)| *value)
}

fn render_impact_metric(frame: &mut Frame<'_>, area: Rect, score: f64, level: &'static str) {
    let color = score_color(score);
    let bar = impact_bar(score, area.width.saturating_sub(4) as usize);
    let metric = Paragraph::new(vec![
        Line::from(Span::styled(
            format!("{score:.1}"),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(level, Style::default().fg(Color::Gray))),
        Line::from(Span::styled(bar, Style::default().fg(color))),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Energy Impact "),
    );
    frame.render_widget(metric, area);
}

fn render_metric(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    value: String,
    detail: &str,
    color: Color,
) {
    let metric = Paragraph::new(vec![
        Line::from(Span::styled(
            value,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            detail.to_string(),
            Style::default().fg(Color::Gray),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" {title} ")),
    );
    frame.render_widget(metric, area);
}

fn chart_y_target(values: &[f64], current: f64) -> f64 {
    if values.is_empty() {
        return 20.0;
    }

    let mut values = values.to_vec();
    values.sort_by(f64::total_cmp);
    let percentile_index = ((values.len() - 1) as f64 * 0.95).round() as usize;
    let p95 = values[percentile_index];
    let readable_max = p95.max(current * 1.6).max(20.0) * 1.25;
    readable_max.ceil()
}

fn render_process_table(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let processes = app
        .latest()
        .map(|sample| {
            sample
                .processes
                .iter()
                .filter(|process| app.scope.includes(process))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let visible_rows = usize::from(area.height.saturating_sub(3)).max(1);
    let max_scroll = processes.len().saturating_sub(visible_rows);
    let scroll = app.process_scroll.min(max_scroll);
    let rows = processes
        .iter()
        .skip(scroll)
        .take(visible_rows)
        .map(|process| {
            Row::new(vec![
                process.pid.to_string(),
                format!("{:.1}", process_energy_score(process)),
                format!("{:.1}", process.cpu_pct),
                format!("{:.0} MiB", process.rss_kb as f64 / 1024.0),
                process.role.clone(),
            ])
        })
        .collect::<Vec<_>>();
    let table_area = if processes.len() > visible_rows {
        Rect {
            width: area.width.saturating_sub(1),
            ..area
        }
    } else {
        area
    };
    let table = Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Min(20),
        ],
    )
    .header(
        Row::new(vec!["PID", "Energy", "CPU %", "RAM", "name"]).style(
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(Block::default().borders(Borders::ALL).title(" Processes "));
    frame.render_widget(table, table_area);

    if processes.len() > visible_rows {
        let scrollbar_position = scrollbar_position(scroll, max_scroll, processes.len());
        let mut scrollbar_state = ScrollbarState::new(processes.len())
            .position(scrollbar_position)
            .viewport_content_length(visible_rows);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(Style::default().fg(Color::Yellow))
            .track_style(Style::default().fg(Color::DarkGray));
        frame.render_stateful_widget(
            scrollbar,
            Rect {
                x: area.right().saturating_sub(1),
                y: area.y.saturating_add(2),
                width: 1,
                height: visible_rows as u16,
            },
            &mut scrollbar_state,
        );
    }
}

fn process_energy_score(process: &ProcessStat) -> f64 {
    let rss_gib = process.rss_kb as f64 / 1024.0 / 1024.0;
    process.cpu_pct + rss_gib * 1.5
}

fn scrollbar_position(scroll: usize, max_scroll: usize, content_length: usize) -> usize {
    if max_scroll == 0 {
        return 0;
    }
    let max_position = content_length.saturating_sub(1);
    (scroll.saturating_mul(max_position) + max_scroll / 2) / max_scroll
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let zoom = format_duration(app.visible_window());
    let key_text = if app.dashboard {
        format!("q quit   +/- zoom ({zoom})   Space pause   ? help")
    } else {
        format!("q quit   Esc dashboard   +/- zoom ({zoom})   Space pause   ? help")
    };
    let mut lines = vec![Line::from(vec![
        Span::styled("keys ", Style::default().fg(Color::Yellow)),
        Span::raw(key_text),
    ])];
    if let Some(err) = &app.last_error {
        lines.push(Line::from(Span::styled(
            format!("sampler: {err}"),
            Style::default().fg(Color::Red),
        )));
    }
    let paragraph = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL))
        .wrap(Wrap { trim: true });
    frame.render_widget(paragraph, area);
}

fn render_help(frame: &mut Frame<'_>, app: &App) {
    let area = centered_rect(92, 20, frame.area());
    let lines = vec![
        Line::from(Span::styled(
            "Codex Watcher",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("Watch the macOS Codex desktop app and the work it launches."),
        Line::from(
            "Energy Impact is a relative score from CPU plus RAM pressure; it is not watts.",
        ),
        Line::from(""),
        Line::from("Views:"),
        Line::from("  Total  everything Codex Watcher is tracking"),
        Line::from("  App    Codex.app, renderers, GPU process, and app-server"),
        Line::from("  Jobs   shells, tools, MCP servers, and commands launched by Codex"),
        Line::from("  Other  Codex-related processes outside the active app tree"),
        Line::from(""),
        Line::from("Keys:"),
        Line::from("  1/2/3/4 inspect a dashboard panel    Esc returns to dashboard"),
        Line::from(format!(
            "  +/- zoom ({})                         mouse wheel scrolls processes",
            format_duration(app.visible_window())
        )),
        Line::from("  Space pause/resume                    ? or h toggle help    q quit"),
        Line::from(""),
        Line::from(format!(
            "Current view: scope {} | window {} | {}",
            app.scope.label(),
            format_duration(app.visible_window()),
            if app.paused { "paused" } else { "live" }
        )),
    ];
    let panel = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(" Help "))
        .wrap(Wrap { trim: true });
    frame.render_widget(Clear, area);
    frame.render_widget(panel, area);
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let width = width.min(area.width.saturating_sub(2));
    let height = height.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

fn sample_codex() -> Result<Sample> {
    let output = Command::new("ps")
        .args(["axww", "-o", "pid=,ppid=,pcpu=,pmem=,rss=,args="])
        .output()
        .context("run ps")?;
    if !output.status.success() {
        return Err(anyhow!("ps exited with {}", output.status));
    }
    let stdout = String::from_utf8(output.stdout).context("parse ps output as utf-8")?;
    let rows = parse_ps_rows(&stdout);
    let matched = select_codex_app_processes(&rows);
    if matched.is_empty() {
        return Err(anyhow!("no running Codex.app desktop processes found"));
    }

    let cpu = matched.iter().map(|row| row.cpu_pct).sum::<f64>();
    let mem = matched.iter().map(|row| row.mem_pct).sum::<f64>();
    let rss = matched.iter().map(|row| row.rss_kb).sum::<u64>();
    let mut processes = matched
        .iter()
        .map(|row| ProcessStat {
            pid: row.pid,
            cpu_pct: row.cpu_pct,
            mem_pct: row.mem_pct,
            rss_kb: row.rss_kb,
            role: classify_role(&row.args),
            scope: classify_scope(&row.args, row.is_descendant),
        })
        .collect::<Vec<_>>();
    processes.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct));

    Ok(sample_from_totals(
        SystemTime::now(),
        cpu,
        mem,
        rss,
        matched.len(),
        processes,
    ))
}

fn parse_ps_rows(output: &str) -> Vec<ProcessRow> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let ppid = parts.next()?.parse().ok()?;
            let cpu_pct = parts.next()?.parse().ok()?;
            let mem_pct = parts.next()?.parse().ok()?;
            let rss_kb = parts.next()?.parse().ok()?;
            let args = parts.collect::<Vec<_>>().join(" ");
            Some(ProcessRow {
                pid,
                ppid,
                cpu_pct,
                mem_pct,
                rss_kb,
                args,
                is_descendant: false,
            })
        })
        .collect()
}

fn select_codex_app_processes(rows: &[ProcessRow]) -> Vec<ProcessRow> {
    let mut selected_pids = rows
        .iter()
        .filter(|row| is_codex_app_main(&row.args))
        .map(|row| row.pid)
        .collect::<HashSet<_>>();
    let mut changed = true;
    while changed {
        changed = false;
        for row in rows {
            if selected_pids.contains(&row.ppid) && selected_pids.insert(row.pid) {
                changed = true;
            }
        }
    }

    rows.iter()
        .filter_map(|row| {
            let bundle_match = is_codex_bundle_process(&row.args);
            let is_descendant = selected_pids.contains(&row.pid);
            if is_descendant || bundle_match {
                let mut row = row.clone();
                row.is_descendant = is_descendant;
                Some(row)
            } else {
                None
            }
        })
        .collect()
}

fn is_codex_app_main(args: &str) -> bool {
    args.split_whitespace()
        .next()
        .is_some_and(|path| path.ends_with(CODEX_APP_MAIN_SUFFIX))
}

fn is_codex_bundle_process(args: &str) -> bool {
    args.contains(CODEX_APP_BUNDLE_MARKER) && !args.contains("chrome_crashpad_handler")
}

fn sample_from_totals(
    at: SystemTime,
    cpu_pct: f64,
    mem_pct: f64,
    rss_kb: u64,
    process_count: usize,
    processes: Vec<ProcessStat>,
) -> Sample {
    let rss_gib = rss_kb as f64 / 1024.0 / 1024.0;
    let score = cpu_pct + rss_gib * 1.5;
    Sample {
        at,
        score,
        cpu_pct,
        mem_pct,
        rss_kb,
        process_count,
        processes,
    }
}

fn rollup_sample(sample: &Sample, scope: Scope) -> Rollup {
    let included = sample
        .processes
        .iter()
        .filter(|process| scope.includes(process))
        .collect::<Vec<_>>();

    if included.is_empty() && scope == Scope::Total {
        return Rollup {
            score: sample.score,
            cpu_pct: sample.cpu_pct,
            mem_pct: sample.mem_pct,
            rss_kb: sample.rss_kb,
            process_count: sample.process_count,
        };
    }

    let cpu_pct = included.iter().map(|process| process.cpu_pct).sum::<f64>();
    let mem_pct = included.iter().map(|process| process.mem_pct).sum::<f64>();
    let rss_kb = included.iter().map(|process| process.rss_kb).sum::<u64>();
    let rss_gib = rss_kb as f64 / 1024.0 / 1024.0;
    Rollup {
        score: cpu_pct + rss_gib * 1.5,
        cpu_pct,
        mem_pct,
        rss_kb,
        process_count: included.len(),
    }
}

fn error_sample(err: anyhow::Error) -> Sample {
    Sample {
        at: SystemTime::now(),
        score: 0.0,
        cpu_pct: 0.0,
        mem_pct: 0.0,
        rss_kb: 0,
        process_count: 0,
        processes: vec![ProcessStat {
            pid: 0,
            cpu_pct: 0.0,
            mem_pct: 0.0,
            rss_kb: 0,
            role: err.to_string(),
            scope: Scope::App,
        }],
    }
}

fn demo_processes(ui_cpu: f64, tool_cpu: f64, rss_kb: u64) -> Vec<ProcessStat> {
    vec![
        ProcessStat {
            pid: 73277,
            cpu_pct: ui_cpu * 0.16,
            mem_pct: 0.5,
            rss_kb: rss_kb / 5,
            role: "main".to_string(),
            scope: Scope::App,
        },
        ProcessStat {
            pid: 73482,
            cpu_pct: ui_cpu * 0.52,
            mem_pct: 1.0,
            rss_kb: rss_kb / 3,
            role: "renderer".to_string(),
            scope: Scope::App,
        },
        ProcessStat {
            pid: 73387,
            cpu_pct: ui_cpu * 0.20,
            mem_pct: 0.8,
            rss_kb: rss_kb / 4,
            role: "app-server".to_string(),
            scope: Scope::App,
        },
        ProcessStat {
            pid: 34091,
            cpu_pct: tool_cpu,
            mem_pct: 3.0,
            rss_kb: 650_000,
            role: "qemu-system-aarch64-headless".to_string(),
            scope: Scope::Jobs,
        },
    ]
}

impl Default for Rollup {
    fn default() -> Self {
        Self {
            score: 0.0,
            cpu_pct: 0.0,
            mem_pct: 0.0,
            rss_kb: 0,
            process_count: 0,
        }
    }
}

fn classify_role(args: &str) -> String {
    if is_codex_app_main(args) {
        "main".to_string()
    } else if args.contains("app-server") {
        "app-server".to_string()
    } else if args.contains("--type=renderer") {
        "renderer".to_string()
    } else if args.contains("--type=gpu-process") {
        "gpu".to_string()
    } else if args.contains("--type=utility") {
        "utility".to_string()
    } else if args.contains("/Contents/Resources/node") {
        "node kernel".to_string()
    } else {
        args.split('/').next_back().unwrap_or("process").to_string()
    }
}

fn classify_scope(args: &str, is_descendant: bool) -> Scope {
    if is_codex_app_main(args)
        || args.contains("/Contents/Resources/codex app-server")
        || args.contains("/Contents/Frameworks/Codex Helper")
    {
        Scope::App
    } else if is_descendant {
        Scope::Jobs
    } else {
        Scope::Other
    }
}

fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn window_index(window: &str) -> usize {
    match window {
        "1m" => 0,
        "5m" => 1,
        "15m" => 2,
        "1h" => 3,
        _ => 0,
    }
}

fn scope_from_arg(scope: &str) -> Scope {
    match scope {
        "total" => Scope::Total,
        "jobs" => Scope::Jobs,
        "app" => Scope::App,
        "other" => Scope::Other,
        _ => Scope::Total,
    }
}

fn score_color(score: f64) -> Color {
    if score >= 60.0 {
        Color::Red
    } else if score >= 25.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn impact_level(score: f64) -> &'static str {
    if score >= 60.0 {
        "high"
    } else if score >= 25.0 {
        "elevated"
    } else {
        "normal"
    }
}

fn impact_bar(score: f64, width: usize) -> String {
    let width = width.clamp(8, 40);
    let filled = ((score / 100.0).clamp(0.0, 1.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn render_snapshot(app: &App, width: u16, height: u16) -> Result<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render(frame, app))?;
    let buffer = terminal.backend().buffer();
    let area = buffer.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    io::stdout().flush().ok();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_rows_with_args_containing_spaces() {
        let rows = parse_ps_rows(
            "73277 1 0.0 1.1 180000 /Applications/Codex.app/Contents/MacOS/Codex\n\
             73388 73277 2.5 1.2 220000 /Applications/Codex.app/Contents/Frameworks/Codex Helper (Renderer).app/Contents/MacOS/Codex Helper (Renderer) --type=renderer\n",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].pid, 73388);
        assert!(rows[1].args.contains("Codex Helper (Renderer)"));
    }

    #[test]
    fn selects_bundle_processes_but_not_homebrew_cli() {
        let rows = parse_ps_rows(
            "73277 1 0.0 1.1 180000 /Applications/Codex.app/Contents/MacOS/Codex\n\
             73388 73277 2.5 1.2 220000 /Applications/Codex.app/Contents/Frameworks/Codex Helper.app/Contents/MacOS/Codex Helper --type=renderer\n\
             8246 8245 1.0 0.8 120000 /opt/homebrew/lib/node_modules/@openai/codex/codex\n\
             45999 1 0.0 0.0 1000 /Applications/Codex.app/Contents/Frameworks/Electron Framework.framework/Helpers/chrome_crashpad_handler\n",
        );
        let selected = select_codex_app_processes(&rows);
        let pids = selected.iter().map(|row| row.pid).collect::<Vec<_>>();
        assert_eq!(pids, vec![73277, 73388]);
    }

    #[test]
    fn selects_codex_app_outside_applications() {
        let rows = parse_ps_rows(
            "900 1 0.0 1.1 180000 /Users/me/Downloads/Codex.app/Contents/MacOS/Codex\n\
             901 900 2.5 1.2 220000 /Users/me/Downloads/Codex.app/Contents/Frameworks/Codex Helper.app/Contents/MacOS/Codex Helper --type=gpu-process\n\
             902 901 1.0 0.8 120000 /bin/zsh -lc cargo test\n",
        );
        let selected = select_codex_app_processes(&rows);
        let pids = selected.iter().map(|row| row.pid).collect::<Vec<_>>();

        assert_eq!(pids, vec![900, 901, 902]);
        assert_eq!(classify_role(&rows[0].args), "main");
        assert_eq!(classify_scope(&rows[1].args, true), Scope::App);
        assert_eq!(classify_scope(&rows[2].args, true), Scope::Jobs);
    }

    #[test]
    fn zoom_controls_change_visible_window() {
        let mut app = App::new();
        assert_eq!(app.visible_window(), Duration::from_secs(60));
        app.zoom_out();
        assert_eq!(app.visible_window(), Duration::from_secs(300));
        app.zoom_in();
        assert_eq!(app.visible_window(), Duration::from_secs(60));
    }

    #[test]
    fn app_defaults_to_total_scope() {
        let app = App::new();
        assert_eq!(app.scope, Scope::Total);
        assert!(app.dashboard);
    }

    #[test]
    fn selecting_scope_leaves_dashboard_and_escape_target_restores_it() {
        let mut app = App::new();
        app.select_scope(Scope::Jobs);
        assert_eq!(app.scope, Scope::Jobs);
        assert!(!app.dashboard);

        app.show_dashboard();
        assert_eq!(app.scope, Scope::Total);
        assert!(app.dashboard);
    }

    #[test]
    fn scopes_split_app_from_jobs() {
        let sample = sample_from_totals(
            SystemTime::now(),
            120.0,
            4.0,
            1_000_000,
            2,
            vec![
                ProcessStat {
                    pid: 1,
                    cpu_pct: 20.0,
                    mem_pct: 1.0,
                    rss_kb: 200_000,
                    role: "renderer".to_string(),
                    scope: Scope::App,
                },
                ProcessStat {
                    pid: 2,
                    cpu_pct: 100.0,
                    mem_pct: 3.0,
                    rss_kb: 800_000,
                    role: "qemu".to_string(),
                    scope: Scope::Jobs,
                },
            ],
        );

        assert_eq!(rollup_sample(&sample, Scope::App).process_count, 1);
        assert_eq!(rollup_sample(&sample, Scope::App).cpu_pct, 20.0);
        assert_eq!(rollup_sample(&sample, Scope::Jobs).cpu_pct, 100.0);
        assert_eq!(rollup_sample(&sample, Scope::Total).process_count, 2);
    }

    #[test]
    fn classification_splits_app_jobs_and_other() {
        assert_eq!(
            classify_scope("/Applications/Codex.app/Contents/MacOS/Codex", true),
            Scope::App
        );
        assert_eq!(
            classify_scope(
                "/Applications/Codex.app/Contents/Resources/codex app-server",
                true
            ),
            Scope::App
        );
        assert_eq!(
            classify_scope(
                "/Applications/Codex.app/Contents/Resources/node --experimental-vm-modules kernel.js",
                true
            ),
            Scope::Jobs
        );
        assert_eq!(
            classify_scope(
                "/Applications/Codex.app/Contents/Resources/node --experimental-vm-modules kernel.js",
                false
            ),
            Scope::Other
        );
    }

    #[test]
    fn chart_y_axis_decays_instead_of_snapping_down() {
        let mut app = App::new();
        app.push_sample(sample_from_totals(
            SystemTime::now(),
            120.0,
            0.0,
            0,
            1,
            vec![ProcessStat {
                pid: 1,
                cpu_pct: 120.0,
                mem_pct: 0.0,
                rss_kb: 0,
                role: "renderer".to_string(),
                scope: Scope::App,
            }],
        ));
        let high_ceiling = app.chart_y_max;

        for _ in 0..30 {
            app.push_sample(sample_from_totals(
                SystemTime::now(),
                5.0,
                0.0,
                0,
                1,
                vec![ProcessStat {
                    pid: 1,
                    cpu_pct: 5.0,
                    mem_pct: 0.0,
                    rss_kb: 0,
                    role: "renderer".to_string(),
                    scope: Scope::App,
                }],
            ));
        }

        assert!(app.chart_y_max < high_ceiling);
        assert!(app.chart_y_max > 20.0);
    }

    #[test]
    fn chart_resampling_outputs_one_continuous_series() {
        let raw = vec![(-45.0, 0.0), (-30.0, 30.0), (-15.0, 0.0)];
        let sampled = resample_chart_points(&raw, Duration::from_secs(60), 7);

        assert_eq!(sampled.len(), 7);
        assert_eq!(sampled[0], (-45.0, 0.0));
        assert_eq!(sampled[3], (-30.0, 30.0));
        assert_eq!(sampled[6], (-15.0, 0.0));
        assert!(sampled.iter().all(|(_, value)| value.is_finite()));
    }

    #[test]
    fn chart_resampling_does_not_invent_data_before_collection_started() {
        let raw = vec![(-10.0, 4.0)];
        let sampled = resample_chart_points(&raw, Duration::from_secs(60), 4);

        assert_eq!(sampled, raw);
    }

    #[test]
    fn step_chart_points_hold_each_sample_until_next_poll() {
        let raw = vec![(-3.0, 2.0), (-2.0, 8.0), (-1.0, 4.0)];
        let stepped = step_chart_points(&raw);

        assert_eq!(
            stepped,
            vec![
                (-3.0, 2.0),
                (-2.0, 2.0),
                (-2.0, 8.0),
                (-1.0, 8.0),
                (-1.0, 4.0),
            ]
        );
    }

    #[test]
    fn scrollbar_position_maps_table_scroll_to_full_thumb_range() {
        assert_eq!(scrollbar_position(0, 31, 36), 0);
        assert_eq!(scrollbar_position(31, 31, 36), 35);
        assert_eq!(scrollbar_position(0, 0, 5), 0);
    }

    #[test]
    fn process_energy_score_matches_row_formula() {
        let process = ProcessStat {
            pid: 1,
            cpu_pct: 10.0,
            mem_pct: 0.0,
            rss_kb: 1024 * 1024,
            role: "renderer".to_string(),
            scope: Scope::App,
        };

        assert_eq!(process_energy_score(&process), 11.5);
    }
}

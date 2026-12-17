// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 spunwave

//! `gpuq top`: `/status` live in the terminal, with why, release, hold, procs and reload.
//!
//! The screen is drawn from the `/status` JSON alone, polled every `--interval`. Keys turn
//! into the same requests the other client commands send.
use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use serde_json::{json, Value};

use super::client::{self, ClientError};
use super::say;
use super::status::{
    age, arr, clock, explain, hold_line, immich_line, model_line, n, procs_text, s,
};

/// How long one request may take before the screen says gpuq does not answer.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The owner of holds taken from `gpuq top` when none is typed.
const HOLD_OWNER: &str = "gpuq-top";
/// What the hold prompt starts with.
const HOLD_DEFAULT: &str = "interactive all";
/// Rows shown at most in the lease and queue tables before they scroll.
const MAX_ROWS: usize = 8;

pub fn top(addr: &str, interval: f64) -> ExitCode {
    if !std::io::stdout().is_terminal() {
        say("top needs a terminal; use `gpuq status` (or `--json`) in scripts");
        return ExitCode::FAILURE;
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            say(&format!("cannot start the runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let every = Duration::from_secs_f64(interval.max(0.2));
    let mut term = match ratatui::try_init() {
        Ok(t) => t,
        Err(e) => {
            say(&format!("cannot set up the terminal: {e}"));
            return ExitCode::FAILURE;
        }
    };
    let res = run_loop(&rt, &mut term, App::new(addr), every);
    ratatui::restore();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            say(&format!("terminal: {e}"));
            ExitCode::FAILURE
        }
    }
}

fn run_loop(
    rt: &tokio::runtime::Runtime,
    term: &mut DefaultTerminal,
    mut app: App,
    every: Duration,
) -> std::io::Result<()> {
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            let r = rt.block_on(get(&app.addr, "/status"));
            app.update(r);
            next = Instant::now() + every;
        }
        term.draw(|f| app.draw(f))?;
        if !event::poll(next.saturating_duration_since(Instant::now()))? {
            continue;
        }
        if let Event::Key(k) = event::read()? {
            if k.kind != KeyEventKind::Press {
                continue;
            }
            match app.key(k) {
                Step::Quit => return Ok(()),
                Step::Send(req) => {
                    let r = rt.block_on(perform(&app.addr, &req));
                    app.done(r);
                    // Show the effect at once.
                    next = Instant::now();
                }
                Step::None => {}
            }
        }
    }
}

async fn get(addr: &str, path: &str) -> Result<Value, String> {
    match tokio::time::timeout(TIMEOUT, client::get_json(addr, path)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(ClientError::Down(_))) => Err(format!("gpuq is not running ({addr})")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!(
            "gpuq did not answer within {}s ({addr})",
            TIMEOUT.as_secs()
        )),
    }
}

/// POST and return gpuq's message, or its error.
async fn post(addr: &str, path: &str, body: &Value) -> Result<String, String> {
    match tokio::time::timeout(TIMEOUT, client::post_json(addr, path, body)).await {
        Ok(Ok((_, v))) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
            if let Some(m) = v.get("message").and_then(Value::as_str) {
                return Ok(m.to_owned());
            }
            // POST /hold says "granted", or "queued" and why.
            let state = v.get("state").and_then(Value::as_str).unwrap_or("ok");
            Ok(
                match v
                    .get("why")
                    .and_then(Value::as_str)
                    .filter(|w| !w.is_empty())
                {
                    Some(why) => format!("hold {state}: {why}"),
                    None => format!("hold {state}"),
                },
            )
        }
        Ok(Ok((_, v))) => Err(v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("refused")
            .to_owned()),
        Ok(Err(ClientError::Down(_))) => Err(format!("gpuq is not running ({addr})")),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("gpuq did not answer within {}s", TIMEOUT.as_secs())),
    }
}

async fn perform(addr: &str, req: &Req) -> Result<Done, String> {
    match req {
        Req::Procs => {
            let v = get(addr, "/procs").await?;
            let text = procs_text(&v);
            Ok(Done::Show(
                "Processes with VRAM".into(),
                if text.is_empty() {
                    "No process holds VRAM.\n".into()
                } else {
                    text
                },
            ))
        }
        Req::Release(body) => post(addr, "/release", body).await.map(Done::Note),
        Req::Hold(body) => post(addr, "/hold", body).await.map(Done::Note),
        Req::Reload => post(addr, "/reload", &json!({})).await.map(Done::Note),
    }
}

/// A request a key asks for.
#[derive(Clone, Debug, PartialEq)]
enum Req {
    /// `POST /release` with this body.
    Release(Value),
    /// `POST /hold` with this body.
    Hold(Value),
    Reload,
    Procs,
}

/// What a request gave back.
#[derive(Debug)]
enum Done {
    Note(String),
    Show(String, String),
}

#[derive(Debug, PartialEq)]
enum Step {
    None,
    Quit,
    Send(Req),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Leases,
    Queue,
    Holds,
}

impl Pane {
    const ALL: [Pane; 3] = [Pane::Leases, Pane::Queue, Pane::Holds];

    fn idx(self) -> usize {
        self as usize
    }

    /// The `/status` array the pane lists.
    fn key(self) -> &'static str {
        match self {
            Pane::Leases => "leases",
            Pane::Queue => "queue",
            Pane::Holds => "holds",
        }
    }
}

#[derive(Debug)]
enum Popup {
    Text {
        title: String,
        body: String,
        scroll: u16,
    },
    Confirm {
        prompt: String,
        req: Req,
    },
    /// The hold prompt: `CLASS [VRAM] [OWNER]`.
    Hold {
        buf: String,
    },
    Help,
}

struct App {
    addr: String,
    /// The last status read, kept while gpuq does not answer.
    st: Option<Value>,
    /// Why the last read failed.
    err: Option<String>,
    /// When the last read succeeded, as Unix time.
    at: Option<u64>,
    pane: Pane,
    sel: [usize; 3],
    popup: Option<Popup>,
    /// The answer to the last request, and whether it is an error.
    note: Option<(String, bool)>,
}

impl App {
    fn new(addr: &str) -> App {
        App {
            addr: addr.to_owned(),
            st: None,
            err: None,
            at: None,
            pane: Pane::Leases,
            sel: [0; 3],
            popup: None,
            note: None,
        }
    }

    fn update(&mut self, r: Result<Value, String>) {
        match r {
            Ok(st) => {
                for p in Pane::ALL {
                    let len = arr(&st, p.key()).len();
                    self.sel[p.idx()] = self.sel[p.idx()].min(len.saturating_sub(1));
                }
                self.st = Some(st);
                self.err = None;
                self.at = Some(unix_now());
            }
            Err(e) => self.err = Some(e),
        }
    }

    fn done(&mut self, r: Result<Done, String>) {
        match r {
            Ok(Done::Note(m)) => self.note = Some((m, false)),
            Ok(Done::Show(title, body)) => {
                self.popup = Some(Popup::Text {
                    title,
                    body,
                    scroll: 0,
                })
            }
            Err(e) => self.note = Some((e, true)),
        }
    }

    fn rows(&self, p: Pane) -> &[Value] {
        self.st.as_ref().map_or(&[], |st| arr(st, p.key()))
    }

    fn selected(&self) -> Option<&Value> {
        self.rows(self.pane).get(self.sel[self.pane.idx()])
    }

    fn key(&mut self, k: KeyEvent) -> Step {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return Step::Quit;
        }
        if let Some(p) = self.popup.take() {
            return self.popup_key(p, k);
        }
        self.note = None;
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => Step::Quit,
            KeyCode::Tab | KeyCode::Right => {
                self.pane = Pane::ALL[(self.pane.idx() + 1) % 3];
                Step::None
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.pane = Pane::ALL[(self.pane.idx() + 2) % 3];
                Step::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.rows(self.pane).len();
                let sel = &mut self.sel[self.pane.idx()];
                *sel = (*sel + 1).min(len.saturating_sub(1));
                Step::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let sel = &mut self.sel[self.pane.idx()];
                *sel = sel.saturating_sub(1);
                Step::None
            }
            KeyCode::Enter | KeyCode::Char('w') => {
                self.why();
                Step::None
            }
            KeyCode::Char('r') | KeyCode::Delete => {
                self.ask_release();
                Step::None
            }
            KeyCode::Char('h') => {
                self.popup = Some(Popup::Hold {
                    buf: HOLD_DEFAULT.into(),
                });
                Step::None
            }
            KeyCode::Char('p') => Step::Send(Req::Procs),
            KeyCode::Char('R') => {
                self.popup = Some(Popup::Confirm {
                    prompt: "Reload the config? Changes that need a restart are only named.".into(),
                    req: Req::Reload,
                });
                Step::None
            }
            KeyCode::Char('?') => {
                self.popup = Some(Popup::Help);
                Step::None
            }
            _ => Step::None,
        }
    }

    fn popup_key(&mut self, p: Popup, k: KeyEvent) -> Step {
        match p {
            Popup::Help => Step::None,
            Popup::Text {
                title,
                body,
                scroll,
            } => {
                let scroll = match k.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => return Step::None,
                    KeyCode::Down | KeyCode::Char('j') => scroll.saturating_add(1),
                    KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
                    KeyCode::PageDown | KeyCode::Char(' ') => scroll.saturating_add(10),
                    KeyCode::PageUp => scroll.saturating_sub(10),
                    _ => scroll,
                };
                let max = u16::try_from(body.lines().count()).unwrap_or(u16::MAX);
                self.popup = Some(Popup::Text {
                    title,
                    body,
                    scroll: scroll.min(max.saturating_sub(1)),
                });
                Step::None
            }
            Popup::Confirm { req, .. } => match k.code {
                KeyCode::Char('y' | 'Y') => Step::Send(req),
                _ => {
                    self.note = Some(("cancelled".into(), false));
                    Step::None
                }
            },
            Popup::Hold { mut buf } => match k.code {
                KeyCode::Esc => {
                    self.note = Some(("cancelled".into(), false));
                    Step::None
                }
                KeyCode::Enter => match hold_body(&buf) {
                    Some(body) => Step::Send(Req::Hold(body)),
                    None => {
                        self.note = Some(("a hold needs a class".into(), true));
                        Step::None
                    }
                },
                KeyCode::Backspace => {
                    buf.pop();
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
                KeyCode::Char(c) => {
                    buf.push(c);
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
                _ => {
                    self.popup = Some(Popup::Hold { buf });
                    Step::None
                }
            },
        }
    }

    /// The `why` text of the selected row.
    fn why(&mut self) {
        let (Some(st), Some(row)) = (&self.st, self.selected()) else {
            return;
        };
        let who = match self.pane {
            Pane::Leases => s(row, "id"),
            Pane::Queue => s(row, "name"),
            Pane::Holds => s(row, "owner"),
        };
        let mut body = explain(st, who);
        if body.is_empty() {
            body = format!("{who} is gone.\n");
        }
        self.popup = Some(Popup::Text {
            title: format!("Why: {who}"),
            body,
            scroll: 0,
        });
    }

    fn ask_release(&mut self) {
        let Some(row) = self.selected() else {
            return;
        };
        let (prompt, body) = match self.pane {
            Pane::Leases => (
                format!(
                    "End lease {} {}/{}? Its job is asked to stop.",
                    s(row, "id"),
                    s(row, "class"),
                    s(row, "name")
                ),
                json!({ "id": s(row, "id") }),
            ),
            Pane::Queue => (
                format!(
                    "Drop queued {}/{} from the queue?",
                    s(row, "class"),
                    s(row, "name")
                ),
                json!({ "id": s(row, "name") }),
            ),
            Pane::Holds => (
                format!("Release the hold of {}?", s(row, "owner")),
                json!({ "owner": s(row, "owner") }),
            ),
        };
        self.popup = Some(Popup::Confirm {
            prompt,
            req: Req::Release(body),
        });
    }

    fn draw(&self, f: &mut Frame) {
        let area = f.area();
        let Some(st) = &self.st else {
            let [head, foot] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(area);
            let msg = match &self.err {
                Some(e) => Line::from(vec!["✖ ".red().bold(), e.clone().red()]),
                None => Line::from("◷ connecting".yellow()),
            };
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(vec![
                        "gpuq top".bold(),
                        Span::from(format!("  {}", self.addr)).dark_gray(),
                    ]),
                    msg,
                    Line::from("Retrying every interval; q quits.".dark_gray()),
                ]),
                head,
            );
            self.draw_footer(f, foot);
            return;
        };
        let cards = arr(st, "cards");
        let holds = arr(st, "holds");
        let table_h = |rows: usize| (rows.clamp(1, MAX_ROWS) + 3) as u16;
        let [head, gauges, leases, queue, holds_a, bottom, foot] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(cards.len().max(1) as u16),
            Constraint::Length(table_h(arr(st, "leases").len())),
            Constraint::Length(table_h(arr(st, "queue").len())),
            Constraint::Length(if holds.is_empty() {
                0
            } else {
                table_h(holds.len())
            }),
            Constraint::Min(4),
            Constraint::Length(1),
        ])
        .areas(area);
        self.draw_header(f, head, st);
        draw_cards(f, gauges, st);
        self.draw_table(f, leases, Pane::Leases, st);
        self.draw_table(f, queue, Pane::Queue, st);
        if !holds.is_empty() {
            self.draw_table(f, holds_a, Pane::Holds, st);
        }
        match st.get("wait_stats").and_then(Value::as_object) {
            Some(ws) if !ws.is_empty() => {
                let [w, h] =
                    Layout::horizontal([Constraint::Length(62), Constraint::Min(20)]).areas(bottom);
                draw_waits(f, w, ws);
                draw_history(f, h, st);
            }
            _ => draw_history(f, bottom, st),
        }
        self.draw_footer(f, foot);
        self.draw_popup(f, area);
    }

    fn draw_header(&self, f: &mut Frame, area: Rect, st: &Value) {
        let at = self.at.map_or_else(String::new, clock);
        let mut first = match &self.err {
            Some(_) => vec![
                "✖ stale".red().bold(),
                Span::from(format!(" since {at}")).red(),
            ],
            None => vec![
                "● live".green().bold(),
                Span::from(format!(" {at}")).green(),
            ],
        };
        let (icon, color) = phase_look(s(st, "state"));
        first.extend([
            SEP.dark_gray(),
            Span::from(format!("gpuq {}", s(st, "version"))).bold(),
            Span::from(format!("  {}", self.addr)).dark_gray(),
            SEP.dark_gray(),
            Span::from(format!("{icon} {}", s(st, "state")))
                .fg(color)
                .bold(),
            SEP.dark_gray(),
            "◆ LLM ".magenta(),
            Span::from(format!("{} in flight", n(st, "inflight_llm"))),
            " · ".dark_gray(),
            Span::from(format!("idle {}", age(n(st, "llm_idle_s")))),
        ]);
        let mut second: Vec<Span> = Vec::new();
        if let Some(e) = &self.err {
            second.extend([e.clone().red(), SEP.dark_gray()]);
        }
        if let Some(models) = st
            .get("backend")
            .and_then(|b| b.get("models"))
            .and_then(Value::as_array)
        {
            second.push("▣ backend ".cyan());
            if models.is_empty() {
                second.push("empty".dark_gray());
            }
            for (i, m) in models.iter().enumerate() {
                if i > 0 {
                    second.push(", ".dark_gray());
                }
                let color = match m.get("state").and_then(Value::as_str) {
                    Some("ready" | "loaded" | "running") => Color::Green,
                    Some("loading" | "starting" | "unloading") => Color::Yellow,
                    Some("failed" | "error") => Color::Red,
                    _ => Color::Reset,
                };
                second.push(Span::from(model_line(m)).fg(color));
            }
        }
        if let Some(e) = st
            .get("backend")
            .and_then(|b| b.get("error"))
            .and_then(Value::as_str)
        {
            second.push(Span::from(format!(" {e}")).red());
        }
        if let Some(im) = st.get("immich").filter(|v| v.is_object()) {
            let color = if s(im, "state") == "idle" {
                Color::Green
            } else {
                Color::Yellow
            };
            second.extend([
                SEP.dark_gray(),
                "◎ immich ".blue(),
                Span::from(immich_line(im)).fg(color),
            ]);
        }
        if let Some(h) = st.get("model_hold").filter(|v| v.is_object()) {
            second.extend([
                SEP.dark_gray(),
                Span::from(format!("⚑ holding {}", hold_line(h))).yellow(),
            ]);
        }
        f.render_widget(
            Paragraph::new(vec![Line::from(first), Line::from(second)]),
            area,
        );
    }

    fn draw_table(&self, f: &mut Frame, area: Rect, pane: Pane, st: &Value) {
        let many = arr(st, "cards").len() > 1;
        let rows = arr(st, pane.key());
        let (header, widths, body): (Vec<&str>, Vec<Constraint>, Vec<Row>) = match pane {
            Pane::Leases => (
                vec!["ID", "CLASS", "NAME", "CARD", "VRAM", "AGE", "PID", ""],
                vec![
                    Constraint::Length(12),
                    Constraint::Length(14),
                    Constraint::Min(14),
                    Constraint::Length(if many { 10 } else { 0 }),
                    Constraint::Length(9),
                    Constraint::Length(7),
                    Constraint::Length(8),
                    Constraint::Length(17),
                ],
                rows.iter().map(lease_row).collect(),
            ),
            Pane::Queue => (
                vec!["KIND", "CLASS", "NAME", "CARD", "VRAM", "WAIT", "WHY"],
                vec![
                    Constraint::Length(5),
                    Constraint::Length(14),
                    Constraint::Length(18),
                    Constraint::Length(if many { 10 } else { 0 }),
                    Constraint::Length(9),
                    Constraint::Length(12),
                    Constraint::Min(20),
                ],
                rows.iter().map(queue_row).collect(),
            ),
            Pane::Holds => (
                vec!["OWNER", "CLASS", "STATE", "VRAM", "LIVES", "SINCE"],
                vec![
                    Constraint::Length(16),
                    Constraint::Length(14),
                    Constraint::Length(22),
                    Constraint::Length(9),
                    Constraint::Min(20),
                    Constraint::Length(9),
                ],
                rows.iter().map(hold_row).collect(),
            ),
        };
        let focused = pane == self.pane;
        let (icon, name) = match pane {
            Pane::Leases => ("■", "Leases"),
            Pane::Queue => ("◷", "Queue"),
            Pane::Holds => ("⚑", "Holds"),
        };
        let block = if focused {
            Block::bordered()
                .title(Line::from(vec![
                    " ▶ ".cyan().bold(),
                    Span::from(format!("{icon} {name} ")).cyan().bold(),
                    Span::from(format!("{} ", rows.len())).yellow().bold(),
                ]))
                .border_style(Style::new().cyan())
        } else {
            Block::bordered()
                .title(Line::from(vec![
                    Span::from(format!(" {icon} {name} ")).gray(),
                    Span::from(format!("{} ", rows.len())).dark_gray(),
                ]))
                .border_style(Style::new().dark_gray())
        };
        let table = Table::new(body, widths)
            .header(Row::new(header).style(HEADER))
            .block(block)
            .row_highlight_style(if focused {
                Style::new().bg(Color::Indexed(237)).bold()
            } else {
                Style::new()
            });
        let mut state = TableState::default();
        if !rows.is_empty() {
            state.select(Some(self.sel[pane.idx()]));
        }
        f.render_stateful_widget(table, area, &mut state);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let line = match &self.note {
            Some((m, true)) => Line::from(vec!["✖ ".red().bold(), m.clone().red().bold()]),
            Some((m, false)) => Line::from(vec!["✔ ".green().bold(), m.clone().green()]),
            None => Line::from(
                KEYS.iter()
                    .flat_map(|(k, what)| {
                        [
                            Span::from(format!(" {k} ")).black().on_cyan().bold(),
                            Span::from(format!(" {what}  ")).gray(),
                        ]
                    })
                    .collect::<Vec<_>>(),
            ),
        };
        f.render_widget(Paragraph::new(line), area);
    }

    fn draw_popup(&self, f: &mut Frame, area: Rect) {
        let Some(p) = &self.popup else {
            return;
        };
        match p {
            Popup::Text {
                title,
                body,
                scroll,
            } => {
                let inner = usize::from((area.width * 90 / 100).saturating_sub(2)).max(1);
                let rows: usize = body
                    .lines()
                    .map(|l| l.chars().count().div_ceil(inner).max(1))
                    .sum();
                let r = centered(area, 90, u16::try_from(rows + 2).unwrap_or(u16::MAX));
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(body.as_str())
                        .wrap(Wrap { trim: false })
                        .scroll((*scroll, 0))
                        .block(
                            Block::bordered()
                                .title(format!(" {title} "))
                                .title_bottom(" esc close  ↑↓ scroll ".dim())
                                .border_style(Style::new().cyan()),
                        ),
                    r,
                );
            }
            Popup::Confirm { prompt, .. } => {
                let r = centered(area, 70, 4);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(prompt.as_str())
                        .wrap(Wrap { trim: true })
                        .block(
                            Block::bordered()
                                .title(" Confirm ")
                                .title_bottom(" y yes   any other key cancels ".dim())
                                .border_style(Style::new().yellow()),
                        ),
                    r,
                );
            }
            Popup::Hold { buf } => {
                let r = centered(area, 70, 5);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(vec![
                        Line::from(
                            format!(
                                "CLASS [VRAM] [OWNER]; VRAM defaults to all, OWNER to {HOLD_OWNER}"
                            )
                            .dim(),
                        ),
                        Line::from(vec![
                            Span::from("> "),
                            Span::from(buf.as_str()).bold(),
                            "█".into(),
                        ]),
                    ])
                    .block(
                        Block::bordered()
                            .title(" Hold the card until released ")
                            .title_bottom(" enter hold   esc cancel ".dim())
                            .border_style(Style::new().cyan()),
                    ),
                    r,
                );
            }
            Popup::Help => {
                let text = Text::from(HELP);
                let r = centered(area, 70, text.lines.len() as u16 + 2);
                f.render_widget(Clear, r);
                f.render_widget(
                    Paragraph::new(text).block(
                        Block::bordered()
                            .title(" Keys ")
                            .border_style(Style::new().cyan()),
                    ),
                    r,
                );
            }
        }
    }
}

const HELP: &str = "\
q, esc        quit
tab, ← →      switch between leases, queue and holds
↑ ↓, j k      select a row
w, enter      why: what the selected row holds or waits for
r, del        end the selected lease, drop the queued job, or release the hold
h             hold the card until released (CLASS [VRAM] [OWNER])
p             processes with VRAM on each card, and their leases
R             reload the config
?             this help";

/// Between the parts of the header lines.
const SEP: &str = "  │  ";
/// The keys listed in the footer.
const KEYS: [(&str, &str); 9] = [
    ("q", "quit"),
    ("⇥", "pane"),
    ("↑↓", "select"),
    ("w", "why"),
    ("r", "release"),
    ("h", "hold"),
    ("p", "procs"),
    ("R", "reload"),
    ("?", "help"),
];
/// Column headers.
const HEADER: Style = Style::new()
    .fg(Color::LightBlue)
    .add_modifier(Modifier::BOLD);
/// Class names get a color each, the same in every table and run.
const CLASS_COLORS: [Color; 8] = [
    Color::Cyan,
    Color::Magenta,
    Color::Yellow,
    Color::LightBlue,
    Color::LightGreen,
    Color::LightRed,
    Color::LightMagenta,
    Color::LightCyan,
];

fn class_color(class: &str) -> Color {
    let h = class.bytes().fold(0usize, |h, b| {
        h.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    CLASS_COLORS[h % CLASS_COLORS.len()]
}

fn class_cell(class: &str) -> Cell<'static> {
    Cell::from(format!("● {class}")).fg(class_color(class))
}

/// The icon and color of an arbiter state.
fn phase_look(state: &str) -> (&'static str, Color) {
    match state {
        "llm" => ("◆", Color::Magenta),
        "jobs" => ("■", Color::LightBlue),
        "unloading" => ("▼", Color::Yellow),
        "restoring" => ("▲", Color::Cyan),
        _ => ("●", Color::Gray),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `8192MiB` -> 8192; `all` -> the card's total.
fn lease_mib(vram: &str, total: u64) -> u64 {
    if vram == "all" {
        return total;
    }
    vram.strip_suffix("MiB")
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

/// One line per card: name, state, a bar of used (and leased but unused) VRAM, the numbers.
/// The text never sits on the bar, so it stays readable whatever the colors.
fn draw_cards(f: &mut Frame, area: Rect, st: &Value) {
    let cards = arr(st, "cards");
    let rows = Layout::vertical(vec![Constraint::Length(1); cards.len().max(1)]).split(area);
    for (c, row) in cards.iter().zip(rows.iter()) {
        let name = s(c, "name");
        let (icon, pcolor) = phase_look(s(c, "state"));
        let mut head = vec![
            "▣ ".cyan(),
            Span::from(name.to_owned()).bold(),
            Span::from(format!(" {} ", s(c, "device"))).dark_gray(),
            Span::from(format!("{icon} {}", s(c, "state"))).fg(pcolor),
        ];
        if c.get("llm").and_then(Value::as_bool) == Some(true) {
            head.push(" ◆ llm".magenta());
        }
        head.push(Span::from("  "));
        let Some(v) = c.get("vram").filter(|v| v.is_object()) else {
            let e = c.get("vram_error").and_then(Value::as_str).unwrap_or("?");
            head.push(Span::from(format!("✖ VRAM unreadable: {e}")).red());
            f.render_widget(Paragraph::new(Line::from(head)), *row);
            continue;
        };
        let (used, total) = (n(v, "used_mib"), n(v, "total_mib"));
        let leased: u64 = arr(st, "leases")
            .iter()
            .filter(|l| arr(l, "cards").iter().any(|x| x.as_str() == Some(name)))
            .map(|l| lease_mib(s(l, "vram"), total))
            .sum();
        let ratio = if total == 0 {
            0.0
        } else {
            (used as f64 / total as f64).clamp(0.0, 1.0)
        };
        let color = match ratio {
            r if r >= 0.9 => Color::Red,
            r if r >= 0.7 => Color::Yellow,
            _ => Color::Green,
        };
        let tail = vec![
            Span::from(format!("  {used}/{total} MiB "))
                .fg(color)
                .bold(),
            Span::from(format!("{:.0}%", ratio * 100.0)).fg(color),
            "   ▒ ".blue(),
            Span::from(format!("leased {leased} MiB")).light_blue(),
        ];
        let fixed = Line::from(head.clone()).width() + Line::from(tail.clone()).width();
        let bar_w = usize::from(row.width).saturating_sub(fixed).min(60);
        let mut line = head;
        if bar_w >= 10 {
            line.extend(bar(bar_w, used, leased, total, color));
        }
        line.extend(tail);
        f.render_widget(Paragraph::new(Line::from(line)), *row);
    }
}

/// `width` cells: `█` for VRAM in use, `▒` for VRAM leased but not in use yet, `░` free.
fn bar(width: usize, used: u64, leased: u64, total: u64, color: Color) -> Vec<Span<'static>> {
    let mut spans: Vec<Span> = Vec::new();
    let mut run = (' ', 0usize);
    let flush = |spans: &mut Vec<Span<'static>>, (ch, len): (char, usize)| {
        if len == 0 {
            return;
        }
        let text: String = std::iter::repeat(ch).take(len).collect();
        spans.push(match ch {
            '█' => Span::from(text).fg(color),
            '▒' => Span::from(text).blue(),
            _ => Span::from(text).dark_gray(),
        });
    };
    for i in 0..width {
        let at = (i as f64 + 0.5) / width as f64 * total.max(1) as f64;
        let ch = if at < used as f64 {
            '█'
        } else if at < leased as f64 {
            '▒'
        } else {
            '░'
        };
        if ch == run.0 {
            run.1 += 1;
        } else {
            flush(&mut spans, run);
            run = (ch, 1);
        }
    }
    flush(&mut spans, run);
    spans
}

fn lease_row(l: &Value) -> Row<'static> {
    let flag = if l.get("yield_requested").and_then(Value::as_bool) == Some(true) {
        Cell::from("⚑ yield requested").yellow().bold()
    } else if l.get("yieldable").and_then(Value::as_bool) == Some(true) {
        Cell::from("↻ yieldable").green()
    } else {
        Cell::from("■ not yieldable").dark_gray()
    };
    let pid = l
        .get("pid")
        .and_then(Value::as_u64)
        .map_or("-".to_owned(), |p| p.to_string());
    Row::new(vec![
        Cell::from(s(l, "id").to_owned()).dark_gray(),
        class_cell(s(l, "class")),
        Cell::from(s(l, "name").to_owned()).bold(),
        Cell::from(s(l, "card").to_owned()).cyan(),
        Cell::from(s(l, "vram").to_owned()).light_blue(),
        Cell::from(age(n(l, "age_s"))),
        Cell::from(pid).dark_gray(),
        flag,
    ])
}

fn queue_row(w: &Value) -> Row<'static> {
    let overdue = w.get("overdue").and_then(Value::as_bool) == Some(true);
    let wait = if overdue {
        Cell::from(format!("◷ {} !", age(n(w, "wait_s"))))
            .red()
            .bold()
    } else {
        Cell::from(format!("◷ {}", age(n(w, "wait_s")))).yellow()
    };
    let kind = match s(w, "kind") {
        "llm" => Cell::from("◆ llm").magenta(),
        "job" => Cell::from("■ job").light_blue(),
        k => Cell::from(k.to_owned()),
    };
    Row::new(vec![
        kind,
        class_cell(s(w, "class")),
        Cell::from(s(w, "name").to_owned()).bold(),
        Cell::from(s(w, "card").to_owned()).cyan(),
        Cell::from(
            w.get("vram")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_owned(),
        )
        .light_blue(),
        wait,
        Cell::from(s(w, "why").to_owned()).gray().italic(),
    ])
}

fn hold_row(h: &Value) -> Row<'static> {
    let state = match h.get("lease").and_then(Value::as_str) {
        Some(l) => Cell::from(format!("✔ granted {l}")).green(),
        None => Cell::from("◷ queued").yellow(),
    };
    let lives = match h.get("pid").and_then(Value::as_u64) {
        Some(pid) => Cell::from(format!(
            "▸ pid {pid} {}",
            h.get("cmd").and_then(Value::as_str).unwrap_or("")
        )),
        None => Cell::from("∞ until released").magenta(),
    };
    Row::new(vec![
        Cell::from(s(h, "owner").to_owned()).bold(),
        class_cell(s(h, "class")),
        state,
        Cell::from(s(h, "vram").to_owned()).light_blue(),
        lives,
        Cell::from(clock(n(h, "since"))).dark_gray(),
    ])
}

fn draw_waits(f: &mut Frame, area: Rect, ws: &serde_json::Map<String, Value>) {
    let rows = ws.iter().map(|(class, v)| {
        let x = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let mean = x("total_s") / n(v, "count").max(1) as f64;
        let over = n(v, "over_max_wait");
        let over = if over > 0 {
            Cell::from(format!("✖ {over}")).red().bold()
        } else {
            Cell::from("✔ 0").green()
        };
        Row::new(vec![
            class_cell(class),
            Cell::from(n(v, "count").to_string()).light_blue(),
            Cell::from(age(mean.round() as u64)),
            Cell::from(age(x("max_s").round() as u64)).yellow(),
            Cell::from(age(x("last_s").round() as u64)),
            over,
        ])
    });
    let widths = [
        Constraint::Length(14),
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(9),
    ];
    f.render_widget(
        Table::new(rows, widths)
            .header(Row::new(["CLASS", "SERVED", "MEAN", "MAX", "LAST", "PAST MAX"]).style(HEADER))
            .block(
                Block::bordered()
                    .title(" Σ Queue waits ".gray())
                    .border_style(Style::new().dark_gray()),
            ),
        area,
    );
}

fn draw_history(f: &mut Frame, area: Rect, st: &Value) {
    let history = arr(st, "history");
    let fit = usize::from(area.height.saturating_sub(2));
    let lines: Vec<Line> = history[history.len().saturating_sub(fit)..]
        .iter()
        .map(|h| {
            let msg = s(h, "msg");
            let (icon, color) = event_look(msg);
            Line::from(vec![
                Span::from(format!("{} ", clock(n(h, "t")))).dark_gray(),
                Span::from(format!("{icon} ")).fg(color).bold(),
                Span::from(msg.to_owned()).fg(color),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" ≡ Recent ".gray())
                .border_style(Style::new().dark_gray()),
        ),
        area,
    );
}

/// The icon and color of a history line, from its first words.
fn event_look(msg: &str) -> (&'static str, Color) {
    let lower = msg.to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    if ["error", "fail", "warn", "cannot", "refused"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return ("✖", Color::Red);
    }
    if lower.contains("max_wait") {
        return ("◷", Color::LightRed);
    }
    match first {
        "grant" | "granted" => ("✔", Color::Green),
        "release" | "released" | "revoked" => ("↩", Color::LightBlue),
        "queue" | "queued" => ("◷", Color::Yellow),
        "ask" | "yield" => ("⚑", Color::Yellow),
        "resume" | "resumed" => ("↻", Color::Cyan),
        "hold" | "held" => ("⚑", Color::Magenta),
        "unload" | "unloaded" | "unloading" => ("▼", Color::Magenta),
        "load" | "loaded" | "reload" | "reloaded" | "restore" | "restored" => ("▲", Color::Magenta),
        _ => ("·", Color::Reset),
    }
}

/// A box `pct` percent wide and `h` rows high (at most the area's) in the middle of `area`.
fn centered(area: Rect, pct: u16, h: u16) -> Rect {
    let w = area.width * pct / 100;
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// The `POST /hold` body for `CLASS [VRAM] [OWNER]`; None without a class.
fn hold_body(input: &str) -> Option<Value> {
    let mut words = input.split_whitespace();
    let class = words.next()?;
    let vram = words.next().unwrap_or("all");
    let owner = words.next().unwrap_or(HOLD_OWNER);
    Some(json!({ "class": class, "vram": vram, "name": owner }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn status() -> Value {
        json!({
            "version": "0.4.1", "state": "jobs", "inflight_llm": 0, "llm_idle_s": 65,
            "cards": [{"name": "gpu0", "device": "amd:0000:03:00.0", "state": "jobs", "llm": true,
                       "vram": {"used_mib": 20000, "total_mib": 24560, "gtt_mib": 0}}],
            "leases": [
                {"id": "L1-1", "class": "voice", "name": "gpu-tts", "card": "gpu0",
                 "cards": ["gpu0"], "vram": "8192MiB", "age_s": 902, "pid": 42,
                 "yieldable": true, "yield_requested": false},
                {"id": "L1-2", "class": "realtime", "name": "promo", "card": "gpu0",
                 "cards": ["gpu0"], "vram": "12288MiB", "age_s": 30, "pid": 43,
                 "yieldable": false, "yield_requested": false}
            ],
            "queue": [{"kind": "job", "class": "batch", "name": "render", "card": "gpu0",
                       "vram": "4096MiB", "wait_s": 400, "why": "needs 4096 MiB, 3000 free",
                       "max_wait_s": 300, "overdue": true}],
            "holds": [{"owner": "steam", "class": "game", "pid": null, "since": 0,
                       "lease": null, "vram": "all"}],
            "wait_stats": {"voice": {"count": 4, "total_s": 400.0, "max_s": 300.0,
                                     "last_s": 10.0, "over_max_wait": 1}},
            "history": [{"t": 0, "msg": "grant L1-2 realtime/promo"}],
        })
    }

    fn app() -> App {
        let mut a = App::new("127.0.0.1:9390");
        a.update(Ok(status()));
        a
    }

    fn press(a: &mut App, code: KeyCode) -> Step {
        a.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn screen(a: &App) -> String {
        let (w, h) = (140, 40);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend()
            .buffer()
            .content
            .chunks(usize::from(w))
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn shows_cards_leases_queue_holds_and_waits() {
        let out = screen(&app());
        assert!(out.contains("20000/24560 MiB 81%"), "{out}");
        assert!(out.contains("● live"), "{out}");
        assert!(out.contains("✔ grant L1-2"), "{out}");
        // Both leases are on gpu0: 8192 + 12288.
        assert!(out.contains("leased 20480 MiB"), "{out}");
        assert!(out.contains("L1-1") && out.contains("gpu-tts"), "{out}");
        assert!(out.contains("6m40s !"), "overdue wait is marked: {out}");
        assert!(out.contains("needs 4096 MiB, 3000 free"), "{out}");
        assert!(out.contains("steam") && out.contains("queued"), "{out}");
        assert!(out.contains("PAST MAX"), "{out}");
        assert!(out.contains("grant L1-2 realtime/promo"), "{out}");
    }

    #[test]
    fn down_daemon_is_said_and_old_status_kept() {
        let mut a = App::new("127.0.0.1:9");
        a.update(Err("gpuq is not running (127.0.0.1:9)".into()));
        assert!(screen(&a).contains("gpuq is not running (127.0.0.1:9)"));
        let mut a = app();
        a.update(Err("gpuq did not answer within 3s".into()));
        let out = screen(&a);
        assert!(out.contains("✖ stale since"), "{out}");
        assert!(out.contains("gpuq did not answer within 3s"), "{out}");
        assert!(out.contains("L1-2"), "last status stays on screen: {out}");
    }

    #[test]
    fn card_text_is_not_drawn_over_the_bar() {
        let (w, h) = (140, 40);
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| app().draw(f)).unwrap();
        let buf = t.backend().buffer();
        // The card is the third line: name, bar, then the numbers on the default background.
        let row: Vec<_> = buf.content[usize::from(w) * 2..usize::from(w) * 3].to_vec();
        let text: String = row.iter().map(|c| c.symbol()).collect();
        let start = text.find("20000/24560").expect(&text);
        let start = text[..start].chars().count();
        assert!(
            row[start..start + 11].iter().all(|c| c.bg == Color::Reset),
            "{text}"
        );
        // 20000 of 24560 used, 20480 leased: a used part, a leased part, a free part.
        assert!(
            text.contains('█') && text.contains('▒') && text.contains('░'),
            "{text}"
        );
    }

    #[test]
    fn release_asks_first_and_targets_the_selected_row() {
        let mut a = app();
        press(&mut a, KeyCode::Down);
        assert_eq!(press(&mut a, KeyCode::Char('r')), Step::None);
        assert!(matches!(&a.popup, Some(Popup::Confirm { prompt, .. }) if prompt.contains("L1-2")));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"id": "L1-2"})))
        );
        // Queued jobs are dropped by name, holds released by owner.
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"id": "render"})))
        );
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"owner": "steam"})))
        );
    }

    #[test]
    fn release_cancelled_sends_nothing() {
        let mut a = app();
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(press(&mut a, KeyCode::Char('n')), Step::None);
        assert!(a.popup.is_none());
        // Esc closes the confirmation, it does not quit.
        press(&mut a, KeyCode::Char('R'));
        assert_eq!(press(&mut a, KeyCode::Esc), Step::None);
        assert_eq!(press(&mut a, KeyCode::Esc), Step::Quit);
    }

    #[test]
    fn selection_follows_a_shrinking_list() {
        let mut a = app();
        press(&mut a, KeyCode::Down);
        let mut st = status();
        st["leases"].as_array_mut().unwrap().remove(1);
        a.update(Ok(st));
        press(&mut a, KeyCode::Char('r'));
        assert_eq!(
            press(&mut a, KeyCode::Char('y')),
            Step::Send(Req::Release(json!({"id": "L1-1"})))
        );
        // Nothing to release in an empty list.
        let mut st = status();
        st["leases"] = json!([]);
        a.update(Ok(st));
        press(&mut a, KeyCode::Char('r'));
        assert!(a.popup.is_none());
    }

    #[test]
    fn hold_prompt_builds_the_request() {
        let mut a = app();
        press(&mut a, KeyCode::Char('h'));
        assert_eq!(
            press(&mut a, KeyCode::Enter),
            Step::Send(Req::Hold(
                json!({"class": "interactive", "vram": "all", "name": "gpuq-top"})
            ))
        );
        press(&mut a, KeyCode::Char('h'));
        for _ in 0..HOLD_DEFAULT.len() {
            press(&mut a, KeyCode::Backspace);
        }
        for c in "game 8G steam".chars() {
            press(&mut a, KeyCode::Char(c));
        }
        assert_eq!(
            press(&mut a, KeyCode::Enter),
            Step::Send(Req::Hold(
                json!({"class": "game", "vram": "8G", "name": "steam"})
            ))
        );
        press(&mut a, KeyCode::Char('h'));
        for _ in 0..HOLD_DEFAULT.len() {
            press(&mut a, KeyCode::Backspace);
        }
        assert_eq!(press(&mut a, KeyCode::Enter), Step::None);
        assert!(matches!(&a.note, Some((_, true))));
    }

    #[test]
    fn why_explains_the_selected_row() {
        let mut a = app();
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('w'));
        match &a.popup {
            Some(Popup::Text { body, .. }) => {
                assert!(body.contains("queued job batch/render"), "{body}");
                assert!(body.contains("max_wait 300s, passed"), "{body}");
            }
            p => panic!("expected the why popup, got {p:?}"),
        }
    }
}

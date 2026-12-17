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
use ratatui::widgets::{Block, Cell, Clear, Gauge, Paragraph, Row, Table, TableState, Wrap};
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
    /// When the last read succeeded.
    at: Option<Instant>,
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
                self.at = Some(Instant::now());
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
            let msg = self.err.as_deref().unwrap_or("connecting");
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(format!("gpuq top   {}", self.addr).bold()),
                    Line::from(msg.to_owned().red()),
                    Line::from("Retrying every interval; q quits.".dim()),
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
        let models = st
            .get("backend")
            .and_then(|b| b.get("models"))
            .and_then(Value::as_array)
            .map(|m| {
                if m.is_empty() {
                    "empty".to_owned()
                } else {
                    m.iter().map(model_line).collect::<Vec<_>>().join(", ")
                }
            });
        let mut first = vec![
            Span::from(format!("gpuq {}", s(st, "version"))).bold(),
            Span::from(format!("  {}   ", self.addr)).dim(),
            Span::from("state "),
            Span::from(s(st, "state").to_owned()).bold().cyan(),
            Span::from(format!(
                "   LLM in flight {}, idle {}",
                n(st, "inflight_llm"),
                age(n(st, "llm_idle_s"))
            )),
        ];
        if let Some(m) = models {
            first.push(Span::from(format!("   backend {m}")));
        }
        let mut second: Vec<Span> = Vec::new();
        if let Some(e) = &self.err {
            second.push(Span::from(format!("stale: {e}")).red().bold());
        } else if let Some(at) = self.at {
            second
                .push(Span::from(format!("updated {:.1}s ago", at.elapsed().as_secs_f64())).dim());
        }
        if let Some(im) = st.get("immich").filter(|v| v.is_object()) {
            second.push(Span::from(format!("   immich {}", immich_line(im))));
        }
        if let Some(h) = st.get("model_hold").filter(|v| v.is_object()) {
            second.push(Span::from(format!("   holding {}", hold_line(h))).yellow());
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
                    Constraint::Length(12),
                    Constraint::Min(14),
                    Constraint::Length(if many { 10 } else { 0 }),
                    Constraint::Length(9),
                    Constraint::Length(7),
                    Constraint::Length(8),
                    Constraint::Length(15),
                ],
                rows.iter().map(lease_row).collect(),
            ),
            Pane::Queue => (
                vec!["KIND", "CLASS", "NAME", "CARD", "VRAM", "WAIT", "WHY"],
                vec![
                    Constraint::Length(4),
                    Constraint::Length(12),
                    Constraint::Length(18),
                    Constraint::Length(if many { 10 } else { 0 }),
                    Constraint::Length(9),
                    Constraint::Length(9),
                    Constraint::Min(20),
                ],
                rows.iter().map(queue_row).collect(),
            ),
            Pane::Holds => (
                vec!["OWNER", "CLASS", "STATE", "VRAM", "LIVES", "SINCE"],
                vec![
                    Constraint::Length(16),
                    Constraint::Length(12),
                    Constraint::Length(20),
                    Constraint::Length(9),
                    Constraint::Min(20),
                    Constraint::Length(9),
                ],
                rows.iter().map(hold_row).collect(),
            ),
        };
        let focused = pane == self.pane;
        let name = match pane {
            Pane::Leases => "Leases",
            Pane::Queue => "Queue",
            Pane::Holds => "Holds",
        };
        let title = format!(" {name} ({}) ", rows.len());
        let block = if focused {
            Block::bordered()
                .title(title.bold())
                .border_style(Style::new().cyan())
        } else {
            Block::bordered()
                .title(title)
                .border_style(Style::new().dim())
        };
        let table = Table::new(body, widths)
            .header(
                Row::new(header).style(Style::new().add_modifier(Modifier::BOLD | Modifier::DIM)),
            )
            .block(block)
            .row_highlight_style(if focused {
                Style::new().reversed()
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
            Some((m, true)) => Line::from(m.clone().red().bold()),
            Some((m, false)) => Line::from(m.clone().green()),
            None => Line::from(
                "q quit  ⇥ pane  ↑↓ select  w why  r release  h hold  p procs  R reload  ? help"
                    .dim(),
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

/// `8192MiB` -> 8192; `all` -> the card's total.
fn lease_mib(vram: &str, total: u64) -> u64 {
    if vram == "all" {
        return total;
    }
    vram.strip_suffix("MiB")
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

fn draw_cards(f: &mut Frame, area: Rect, st: &Value) {
    let cards = arr(st, "cards");
    let rows = Layout::vertical(vec![Constraint::Length(1); cards.len().max(1)]).split(area);
    for (c, row) in cards.iter().zip(rows.iter()) {
        let name = s(c, "name");
        let llm = if c.get("llm").and_then(Value::as_bool) == Some(true) {
            " llm"
        } else {
            ""
        };
        let head = format!("{name} {} {}{llm}", s(c, "device"), s(c, "state"));
        let Some(v) = c.get("vram").filter(|v| v.is_object()) else {
            let e = c.get("vram_error").and_then(Value::as_str).unwrap_or("?");
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::from(head),
                    Span::from(format!("  VRAM unreadable: {e}")).red(),
                ])),
                *row,
            );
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
        f.render_widget(
            Gauge::default()
                .ratio(ratio)
                .gauge_style(Style::new().fg(color).bg(Color::DarkGray))
                .label(format!(
                    "{head}   {used}/{total} MiB ({:.0}%)   leased {leased} MiB",
                    ratio * 100.0
                )),
            *row,
        );
    }
}

fn lease_row(l: &Value) -> Row<'static> {
    let flag = if l.get("yield_requested").and_then(Value::as_bool) == Some(true) {
        Cell::from("yield requested").yellow()
    } else if l.get("yieldable").and_then(Value::as_bool) == Some(true) {
        Cell::from("yieldable").dim()
    } else {
        Cell::from("")
    };
    let pid = l
        .get("pid")
        .and_then(Value::as_u64)
        .map_or("-".to_owned(), |p| p.to_string());
    Row::new(vec![
        Cell::from(s(l, "id").to_owned()),
        Cell::from(s(l, "class").to_owned()),
        Cell::from(s(l, "name").to_owned()),
        Cell::from(s(l, "card").to_owned()),
        Cell::from(s(l, "vram").to_owned()),
        Cell::from(age(n(l, "age_s"))),
        Cell::from(pid),
        flag,
    ])
}

fn queue_row(w: &Value) -> Row<'static> {
    let overdue = w.get("overdue").and_then(Value::as_bool) == Some(true);
    let wait = if overdue {
        Cell::from(format!("{} !", age(n(w, "wait_s"))))
            .red()
            .bold()
    } else {
        Cell::from(age(n(w, "wait_s")))
    };
    Row::new(vec![
        Cell::from(s(w, "kind").to_owned()),
        Cell::from(s(w, "class").to_owned()),
        Cell::from(s(w, "name").to_owned()),
        Cell::from(s(w, "card").to_owned()),
        Cell::from(
            w.get("vram")
                .and_then(Value::as_str)
                .unwrap_or("-")
                .to_owned(),
        ),
        wait,
        Cell::from(s(w, "why").to_owned()),
    ])
}

fn hold_row(h: &Value) -> Row<'static> {
    let state = match h.get("lease").and_then(Value::as_str) {
        Some(l) => Cell::from(format!("granted {l}")).green(),
        None => Cell::from("queued").yellow(),
    };
    let lives = match h.get("pid").and_then(Value::as_u64) {
        Some(pid) => format!(
            "pid {pid} {}",
            h.get("cmd").and_then(Value::as_str).unwrap_or("")
        ),
        None => "until released".to_owned(),
    };
    Row::new(vec![
        Cell::from(s(h, "owner").to_owned()),
        Cell::from(s(h, "class").to_owned()),
        state,
        Cell::from(s(h, "vram").to_owned()),
        Cell::from(lives),
        Cell::from(clock(n(h, "since"))),
    ])
}

fn draw_waits(f: &mut Frame, area: Rect, ws: &serde_json::Map<String, Value>) {
    let rows = ws.iter().map(|(class, v)| {
        let x = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let mean = x("total_s") / n(v, "count").max(1) as f64;
        let over = n(v, "over_max_wait");
        let over = if over > 0 {
            Cell::from(over.to_string()).red()
        } else {
            Cell::from("0").dim()
        };
        Row::new(vec![
            Cell::from(class.clone()),
            Cell::from(n(v, "count").to_string()),
            Cell::from(age(mean.round() as u64)),
            Cell::from(age(x("max_s").round() as u64)),
            Cell::from(age(x("last_s").round() as u64)),
            over,
        ])
    });
    let widths = [
        Constraint::Length(12),
        Constraint::Length(7),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(9),
    ];
    f.render_widget(
        Table::new(rows, widths)
            .header(
                Row::new(["CLASS", "SERVED", "MEAN", "MAX", "LAST", "PAST MAX"])
                    .style(Style::new().add_modifier(Modifier::BOLD | Modifier::DIM)),
            )
            .block(
                Block::bordered()
                    .title(" Queue waits ")
                    .border_style(Style::new().dim()),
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
            Line::from(vec![
                Span::from(format!("{} ", clock(n(h, "t")))).dim(),
                Span::from(s(h, "msg").to_owned()),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" Recent ")
                .border_style(Style::new().dim()),
        ),
        area,
    );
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
        assert!(out.contains("20000/24560 MiB (81%)"), "{out}");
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
        assert!(out.contains("stale: gpuq did not answer"), "{out}");
        assert!(out.contains("L1-2"), "last status stays on screen: {out}");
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

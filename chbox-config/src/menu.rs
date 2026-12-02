//! The settings menu. Edits the directory's own settings; each row shows the
//! effective value and, if it isn't set for this directory, where it comes from.

use std::path::Path;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Clear, Padding, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::{DefaultTerminal, Frame};

use crate::config::{Config, SETTINGS, Setting, Source};

pub enum Outcome {
    Boot,
    Quit,
}

enum Mode {
    List,
    /// Editing the selected setting; the text typed so far.
    Edit(String),
    ConfirmQuit,
}

struct App {
    cfg: Config,
    table: TableState,
    mode: Mode,
    dirty: bool,
    status: Option<(String, Color)>,
}

pub fn run(cfg: Config) -> Result<Outcome, String> {
    let mut app = App::new(cfg);
    let mut terminal = ratatui::try_init().map_err(|e| format!("terminal: {e}"))?;
    // ratatui only draws cells that differ from its last frame, which it
    // assumes blank: whatever is on the screen must really be gone, even if
    // the alternate screen arrives with leftovers (e.g. after nix build output).
    let result = terminal
        .clear()
        .map_err(|e| format!("terminal: {e}"))
        .and_then(|()| app.event_loop(&mut terminal));
    ratatui::restore();
    result
}

fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty());
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

fn key_hints(hints: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (key, what) in hints {
        spans.push(key.to_string().bold().cyan());
        spans.push(format!(" {what}   ").dim());
    }
    Line::from(spans)
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(area);
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    area
}

impl App {
    fn new(cfg: Config) -> Self {
        // The full paths would push the message itself off the line.
        let short = |w: &String| {
            w.replace(
                &cfg.dir_path.display().to_string(),
                "this directory's config",
            )
            .replace(&cfg.global_path.display().to_string(), "defaults.conf")
        };
        let status = match cfg.warnings.as_slice() {
            [] => None,
            [w] => Some((format!("warning: {}", short(w)), Color::Yellow)),
            [w, rest @ ..] => Some((
                format!("warning: {} (+{} more)", short(w), rest.len()),
                Color::Yellow,
            )),
        };
        App {
            cfg,
            table: TableState::default().with_selected(0),
            mode: Mode::List,
            dirty: false,
            status,
        }
    }

    fn selected(&self) -> &'static Setting {
        &SETTINGS[self.table.selected().unwrap_or(0).min(SETTINGS.len() - 1)]
    }

    fn event_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<Outcome, String> {
        loop {
            terminal.draw(|f| self.draw(f)).map_err(|e| e.to_string())?;
            if let Event::Key(key) = event::read().map_err(|e| e.to_string())?
                && key.kind == KeyEventKind::Press
                && let Some(outcome) = self.on_key(key)
            {
                return Ok(outcome);
            }
        }
    }

    fn save(&mut self) -> bool {
        match self.cfg.save() {
            Ok(()) => {
                self.dirty = false;
                self.status = Some((
                    format!("Saved to {}", tilde(&self.cfg.dir_path)),
                    Color::Green,
                ));
                true
            }
            Err(e) => {
                self.status = Some((format!("Could not save: {e}"), Color::Red));
                false
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent) -> Option<Outcome> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Outcome::Quit);
        }
        match self.mode {
            Mode::List => self.on_list_key(key.code),
            Mode::Edit(_) => {
                self.on_edit_key(key);
                None
            }
            Mode::ConfirmQuit => self.on_confirm_key(key.code),
        }
    }

    fn on_list_key(&mut self, code: KeyCode) -> Option<Outcome> {
        let i = self.table.selected().unwrap_or(0);
        let key = self.selected().key;
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.table.select(Some(i.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => {
                self.table.select(Some((i + 1).min(SETTINGS.len() - 1)))
            }
            KeyCode::Home | KeyCode::Char('g') => self.table.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => self.table.select(Some(SETTINGS.len() - 1)),
            KeyCode::Enter | KeyCode::Char('e') => {
                self.mode = Mode::Edit(self.cfg.dircfg.get(key).cloned().unwrap_or_default());
                self.status = None;
            }
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('r') => {
                if self.cfg.dircfg.remove(key).is_some() {
                    self.dirty = true;
                    self.status = Some((
                        format!("{} reset to the default", self.selected().label),
                        Color::Reset,
                    ));
                }
            }
            KeyCode::Char('s') => {
                self.save();
            }
            KeyCode::Char('b') if self.save() => return Some(Outcome::Boot),
            KeyCode::Char('q') | KeyCode::Esc => {
                if !self.dirty {
                    return Some(Outcome::Quit);
                }
                self.mode = Mode::ConfirmQuit;
            }
            _ => {}
        }
        None
    }

    fn on_edit_key(&mut self, key: KeyEvent) {
        let Mode::Edit(buf) = &mut self.mode else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('u') if ctrl => buf.clear(),
            KeyCode::Char(c) if !ctrl && !c.is_whitespace() => buf.push(c),
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Esc => {
                self.mode = Mode::List;
                self.status = None;
            }
            KeyCode::Enter => {
                let value = buf.clone();
                let s = self.selected();
                if value.is_empty() {
                    self.dirty |= self.cfg.dircfg.remove(s.key).is_some();
                } else if !s.kind.valid(&value) {
                    self.status =
                        Some((format!("\"{value}\" is not valid: {}", s.help), Color::Red));
                    return;
                } else if self.cfg.dircfg.get(s.key) != Some(&value) {
                    self.cfg.dircfg.insert(s.key.to_string(), value);
                    self.dirty = true;
                }
                self.mode = Mode::List;
                self.status = None;
            }
            _ => {}
        }
    }

    fn on_confirm_key(&mut self, code: KeyCode) -> Option<Outcome> {
        match code {
            KeyCode::Char('y' | 's') if self.save() => return Some(Outcome::Quit),
            KeyCode::Char('n' | 'd') => return Some(Outcome::Quit),
            _ => self.mode = Mode::List,
        }
        None
    }

    fn row(&self, index: usize, s: &Setting) -> Row<'static> {
        let (value, source) = self.cfg.effective(s.key);
        let editing = match &self.mode {
            Mode::Edit(buf) if self.table.selected() == Some(index) => Some(buf),
            _ => None,
        };
        let value = match editing {
            Some(buf) if buf.is_empty() => Line::from(vec![
                "▏".yellow(),
                format!("default {}", self.cfg.inherited(s.key).0)
                    .dim()
                    .italic(),
            ]),
            Some(buf) => Line::from(vec![buf.clone().yellow().bold(), "▏".yellow()]),
            None => match source {
                Source::Dir => Line::from(value.bold()),
                Source::Env(_) => Line::from(value.yellow()),
                _ => Line::from(value.dim()),
            },
        };
        let source = match source {
            Source::Dir => Span::raw(""),
            Source::Default => "default".dim(),
            Source::Global => "defaults.conf".dim(),
            Source::Env(var) => format!("${var} overrides").yellow(),
        };
        let sudo = if s.sudo {
            " sudo ".black().on_yellow()
        } else {
            Span::raw("")
        };
        Row::new(vec![
            Line::from(s.label),
            value,
            Line::from(source),
            Line::from(sudo),
        ])
    }

    fn help(&self) -> Text<'static> {
        let s = self.selected();
        let (default, from) = self.cfg.inherited(s.key);
        let from = if from == Source::Global {
            "from defaults.conf"
        } else {
            "built in"
        };
        let mut lines = vec![
            Line::from(format!("{}.", capitalized(s.help))),
            Line::from(format!("Default: {default} ({from}).").dim()),
        ];
        if let Mode::Edit(_) = self.mode {
            lines.push(Line::from("Leave empty to use the default.".dim()));
        }
        if let (value, Source::Env(var)) = self.cfg.effective(s.key) {
            lines.push(Line::from(
                format!("${var}={value} is set and overrides this.").yellow(),
            ));
        }
        if s.sudo {
            lines.push(Line::from(
                "Enabling this makes chbox ask for sudo at boot.".yellow(),
            ));
        }
        Text::from(lines)
    }

    fn draw(&mut self, f: &mut Frame) {
        let rows = SETTINGS.len() as u16;
        let [table_area, help_area, _, status_area, keys_area] = Layout::vertical([
            Constraint::Length(rows + 2),
            Constraint::Length(6),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(Line::from(vec![
                " chbox ".bold(),
                format!("{} ", tilde(&self.cfg.dir)).into(),
            ]))
            .title_bottom(
                Line::from(format!(
                    " {} ",
                    shorten(
                        &tilde(&self.cfg.dir_path),
                        table_area.width.saturating_sub(6)
                    )
                ))
                .dim(),
            );
        let table = Table::new(
            SETTINGS.iter().enumerate().map(|(i, s)| self.row(i, s)),
            [
                Constraint::Length(18),
                Constraint::Length(14),
                Constraint::Fill(1),
                Constraint::Length(6),
            ],
        )
        .block(block)
        .row_highlight_style(Style::new().bold())
        .highlight_symbol(" ▸ ");
        f.render_stateful_widget(table, table_area, &mut self.table);

        let help = Paragraph::new(self.help())
            .wrap(Wrap { trim: false })
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .title(" Help ")
                    .border_style(Style::new().dim())
                    .padding(Padding::horizontal(1)),
            );
        f.render_widget(help, help_area);

        if let Some((text, color)) = &self.status {
            f.render_widget(Line::from(format!(" {text}")).fg(*color), status_area);
        }

        let hints: &[(&str, &str)] = match self.mode {
            Mode::List => &[
                ("↑↓", "move"),
                ("⏎", "edit"),
                ("⌫", "reset"),
                ("s", "save"),
                ("b", "save & boot"),
                ("q", "quit"),
            ],
            Mode::Edit(_) => &[("⏎", "confirm"), ("esc", "cancel"), ("^U", "clear")],
            Mode::ConfirmQuit => &[],
        };
        f.render_widget(key_hints(hints), keys_area);

        if let Mode::ConfirmQuit = self.mode {
            let area = centered(f.area(), 44, 5);
            f.render_widget(Clear, area);
            let text = Text::from(vec![
                Line::from("Save the changes before quitting?"),
                Line::from(""),
                key_hints(&[("y", "save"), ("n", "discard"), ("esc", "back")]),
            ]);
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .title(" Unsaved changes ")
                .border_style(Style::new().yellow());
            f.render_widget(Paragraph::new(text).block(block), area);
        }
    }
}

/// Keeps the end of `s`, the part that differs between directories.
fn shorten(s: &str, max: u16) -> String {
    let max = usize::from(max).max(2);
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

//! The settings menu. Edits the directory's own settings; each row shows the
//! effective value and, if it isn't set for this directory, where it comes from.
//! List settings (port forwards) open a submenu.

use std::net::Ipv4Addr;
use std::path::Path;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Clear, Padding, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::{DefaultTerminal, Frame};

use chbox_config::config::{
    Config, Dir, Forward, Kind, SETTINGS, Setting, Source, check_forwards, join_forwards,
    parse_forwards,
};

pub enum Outcome {
    Boot,
    Quit,
}

enum Mode {
    List,
    /// Editing the selected setting; the text typed so far.
    Edit(String),
    /// The submenu of a list setting.
    Sub(Sub),
    ConfirmQuit,
}

struct Sub {
    setting: &'static Setting,
    dir: Dir,
    entries: Vec<Forward>,
    table: TableState,
    /// Editing an entry (None: a new one), and the text typed so far.
    edit: Option<(Option<usize>, String)>,
    changed: bool,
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

/// The text being edited, with a cursor, or a placeholder if it's empty.
fn editor(buf: &str, placeholder: String) -> Line<'static> {
    if buf.is_empty() {
        Line::from(vec!["▏".yellow(), placeholder.dim().italic()])
    } else {
        Line::from(vec![buf.to_string().yellow().bold(), "▏".yellow()])
    }
}

enum EditKey {
    Typing,
    Confirm,
    Cancel,
}

fn edit_key(buf: &mut String, key: KeyEvent) -> EditKey {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('u') if ctrl => buf.clear(),
        KeyCode::Char(c) if !ctrl && !c.is_whitespace() => buf.push(c),
        KeyCode::Backspace => {
            buf.pop();
        }
        KeyCode::Esc => return EditKey::Cancel,
        KeyCode::Enter => return EditKey::Confirm,
        _ => {}
    }
    EditKey::Typing
}

/// Moves a table selection for up/down/home/end; false for other keys.
fn navigate(table: &mut TableState, len: usize, code: KeyCode) -> bool {
    let i = table.selected().unwrap_or(0);
    let last = len.saturating_sub(1);
    let to = match code {
        KeyCode::Up | KeyCode::Char('k') => i.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => (i + 1).min(last),
        KeyCode::Home | KeyCode::Char('g') => 0,
        KeyCode::End | KeyCode::Char('G') => last,
        _ => return false,
    };
    table.select(Some(to));
    true
}

impl Sub {
    fn on_key(&mut self, key: KeyEvent, status: &mut Option<(String, Color)>) -> bool {
        if let Some((index, buf)) = &mut self.edit {
            match edit_key(buf, key) {
                EditKey::Typing => {}
                EditKey::Cancel => {
                    self.edit = None;
                    *status = None;
                }
                EditKey::Confirm if buf.is_empty() => self.edit = None,
                EditKey::Confirm => {
                    let index = *index;
                    let mut entries = self.entries.clone();
                    let result = Forward::parse(buf, self.dir).and_then(|f| {
                        match index {
                            Some(i) => entries[i] = f,
                            None => entries.push(f),
                        }
                        check_forwards(&entries, self.dir)
                    });
                    match result {
                        Err(e) => *status = Some((e, Color::Red)),
                        Ok(()) => {
                            self.entries = entries;
                            if index.is_none() {
                                self.table.select(Some(self.entries.len() - 1));
                            }
                            self.changed = true;
                            self.edit = None;
                            *status = None;
                        }
                    }
                }
            }
            return true;
        }
        let selected = self.table.selected().filter(|&i| i < self.entries.len());
        match key.code {
            code if navigate(&mut self.table, self.entries.len(), code) => {}
            KeyCode::Char('a' | '+') | KeyCode::Insert => {
                self.edit = Some((None, String::new()));
                *status = None;
            }
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(i) = selected {
                    self.edit = Some((Some(i), self.entries[i].short()));
                    *status = None;
                }
            }
            KeyCode::Char('d' | '-') | KeyCode::Delete | KeyCode::Backspace => {
                if let Some(i) = selected {
                    self.entries.remove(i);
                    self.changed = true;
                    self.table
                        .select(Some(i.min(self.entries.len().saturating_sub(1))));
                }
            }
            KeyCode::Esc | KeyCode::Char('q' | 'h') | KeyCode::Left => return false,
            _ => {}
        }
        true
    }

    fn rows(&self) -> Vec<Row<'static>> {
        // The row being edited stays blank here: draw() puts the input over
        // the whole row, the columns are too narrow for it.
        let editing = |i: Option<usize>| match &self.edit {
            Some((index, _)) if *index == i => Some(Row::new(vec![Line::from("")])),
            _ => None,
        };
        let mut rows: Vec<Row> = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, f)| {
                editing(Some(i)).unwrap_or_else(|| {
                    // The listening side first, then where it leads.
                    let (listen, from, to) = match self.dir {
                        Dir::ToHost => ("VM localhost".dim(), f.guest, f.host),
                        Dir::ToVm if f.addr == Ipv4Addr::LOCALHOST => {
                            ("localhost".dim(), f.host, f.guest)
                        }
                        Dir::ToVm if f.addr.is_unspecified() => {
                            ("all interfaces".yellow(), f.host, f.guest)
                        }
                        Dir::ToVm => (f.addr.to_string().yellow(), f.host, f.guest),
                    };
                    Row::new(vec![
                        Line::from(listen),
                        Line::from(from.to_string().bold()),
                        Line::from("→".dim()),
                        Line::from(to.to_string().bold()),
                    ])
                })
            })
            .collect();
        rows.extend(editing(None));
        if rows.is_empty() {
            rows.push(Row::new(vec![
                Line::from(""),
                Line::from("none, a to add".dim()),
            ]));
        }
        rows
    }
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
                self.status = Some(match self.cfg.check_combination() {
                    Ok(()) => (
                        format!("Saved to {}", tilde(&self.cfg.dir_path)),
                        Color::Green,
                    ),
                    Err(e) => (format!("Saved, but {e}"), Color::Yellow),
                });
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
        match &mut self.mode {
            Mode::List => return self.on_list_key(key.code),
            Mode::Edit(_) => self.on_edit_key(key),
            Mode::Sub(sub) => {
                if !sub.on_key(key, &mut self.status) {
                    self.close_sub();
                }
            }
            Mode::ConfirmQuit => return self.on_confirm_key(key.code),
        }
        None
    }

    fn open_sub(&mut self, setting: &'static Setting, dir: Dir) {
        // Starts from what the directory has now, set there or inherited.
        let value = match self.cfg.dircfg.get(setting.key) {
            Some(v) => v.clone(),
            None => self.cfg.inherited(setting.key).0,
        };
        self.mode = Mode::Sub(Sub {
            setting,
            dir,
            entries: parse_forwards(&value, dir).unwrap_or_default(),
            table: TableState::default().with_selected(0),
            edit: None,
            changed: false,
        });
        self.status = None;
    }

    fn close_sub(&mut self) {
        if let Mode::Sub(sub) = std::mem::replace(&mut self.mode, Mode::List)
            && sub.changed
        {
            let value = join_forwards(&sub.entries, false);
            self.cfg.dircfg.insert(sub.setting.key.to_string(), value);
            self.dirty = true;
        }
        self.status = None;
    }

    fn on_list_key(&mut self, code: KeyCode) -> Option<Outcome> {
        let s = self.selected();
        match code {
            code if navigate(&mut self.table, SETTINGS.len(), code) => {}
            KeyCode::Enter | KeyCode::Char('e') | KeyCode::Right | KeyCode::Char('l') => {
                if let Kind::Forwards(dir) = s.kind {
                    self.open_sub(s, dir);
                } else {
                    self.mode = Mode::Edit(self.cfg.dircfg.get(s.key).cloned().unwrap_or_default());
                    self.status = None;
                }
            }
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('r') => {
                if self.cfg.dircfg.remove(s.key).is_some() {
                    self.dirty = true;
                    self.status = Some((format!("{} reset to the default", s.label), Color::Reset));
                }
            }
            KeyCode::Char('s') => {
                self.save();
            }
            KeyCode::Char('b') => {
                // Booting would fail on it; saving is still fine.
                if let Err(e) = self.cfg.check_combination() {
                    self.status = Some((format!("Can't boot: {e}"), Color::Red));
                } else if self.save() {
                    return Some(Outcome::Boot);
                }
            }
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
        match edit_key(buf, key) {
            EditKey::Typing => return,
            EditKey::Cancel => {}
            EditKey::Confirm => {
                let value = buf.clone();
                let s = self.selected();
                if value.is_empty() {
                    self.dirty |= self.cfg.dircfg.remove(s.key).is_some();
                } else if let Err(why) = s.check(&value) {
                    self.status = Some((format!("\"{value}\" is not valid: {why}"), Color::Red));
                    return;
                } else if self.cfg.dircfg.get(s.key) != Some(&value) {
                    self.cfg.dircfg.insert(s.key.to_string(), value);
                    self.dirty = true;
                }
            }
        }
        self.mode = Mode::List;
        self.status = None;
    }

    fn on_confirm_key(&mut self, code: KeyCode) -> Option<Outcome> {
        match code {
            KeyCode::Char('y' | 's') if self.save() => return Some(Outcome::Quit),
            KeyCode::Char('n' | 'd') => return Some(Outcome::Quit),
            _ => self.mode = Mode::List,
        }
        None
    }

    fn source_text(&self, s: &Setting) -> Span<'static> {
        match self.cfg.effective(s.key).1 {
            Source::Dir => Span::raw(""),
            Source::Default => "default".dim(),
            Source::Global => "defaults.conf".dim(),
            Source::Env(var) => format!("${var} overrides").yellow(),
        }
    }

    /// The value column, at most `max` wide (lists are shortened with …).
    fn value_line(&self, index: usize, s: &Setting, max: usize) -> Line<'static> {
        let (value, source) = self.cfg.effective(s.key);
        match &self.mode {
            Mode::Edit(buf) if self.table.selected() == Some(index) => editor(
                buf,
                format!("default {}", s.display(&self.cfg.inherited(s.key).0)),
            ),
            _ => {
                let mut shown = s.display(&value);
                let more = if matches!(s.kind, Kind::Forwards(_)) {
                    " ▸"
                } else {
                    ""
                };
                let room = max.saturating_sub(more.chars().count());
                if shown.chars().count() > room {
                    shown = shown
                        .chars()
                        .take(room.saturating_sub(1))
                        .collect::<String>()
                        + "…";
                }
                shown += more;
                match source {
                    Source::Dir => Line::from(shown.bold()),
                    Source::Env(_) => Line::from(shown.yellow()),
                    _ => Line::from(shown.dim()),
                }
            }
        }
    }

    fn row(&self, s: &Setting, value: Line<'static>) -> Row<'static> {
        let sudo = if s.sudo {
            " sudo ".black().on_yellow()
        } else {
            Span::raw("")
        };
        Row::new(vec![
            Line::from(s.label),
            value,
            Line::from(self.source_text(s)),
            Line::from(sudo),
        ])
    }

    fn help(&self) -> Text<'static> {
        let s = match &self.mode {
            Mode::Sub(sub) => sub.setting,
            _ => self.selected(),
        };
        let (default, from) = self.cfg.inherited(s.key);
        let from = if from == Source::Global {
            "from defaults.conf"
        } else {
            "built in"
        };
        let mut lines = vec![Line::from(format!("{}.", capitalized(s.help)))];
        let note = match s.kind {
            Kind::Forwards(Dir::ToVm) => Some(
                "In the VM, connections arrive from 127.0.0.1, so servers listening on \
                 localhost there are reachable.",
            ),
            Kind::Forwards(Dir::ToHost) => {
                Some("On the host, connections arrive from 127.0.0.1, as if made there.")
            }
            _ => None,
        };
        lines.extend(note.map(|n| Line::from(n.dim())));
        lines.push(Line::from(
            format!("Default: {} ({from}).", s.display(&default)).dim(),
        ));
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
        let help = self.help();
        let rows = match &self.mode {
            Mode::Sub(sub) => sub.entries.len().max(1) + usize::from(sub.edit.is_some()) + 1,
            _ => SETTINGS.len(),
        } as u16;
        let [table_area, help_area, _, status_area, keys_area] = Layout::vertical([
            Constraint::Length(rows + 2),
            Constraint::Length(help.lines.len() as u16 + 3),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let mut title = vec![
            " chbox ".bold(),
            format!("{} ", tilde(&self.cfg.dir)).into(),
        ];
        if let Mode::Sub(sub) = &self.mode {
            title.push(format!("› {} ", sub.setting.label).bold());
        }
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(Line::from(title))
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

        if let Mode::Sub(sub) = &mut self.mode {
            let table = Table::new(
                sub.rows(),
                [
                    Constraint::Length(16),
                    Constraint::Length(10),
                    Constraint::Length(2),
                    Constraint::Fill(1),
                ],
            )
            .header(
                Row::new(match sub.dir {
                    Dir::ToVm => ["Listen on", "Host port", "", "VM port"],
                    Dir::ToHost => ["Listen on", "VM port", "", "Host port"],
                })
                .dim(),
            )
            .block(block)
            .row_highlight_style(Style::new().bold())
            .highlight_symbol(" ▸ ");
            f.render_stateful_widget(table, table_area, &mut sub.table);
            if let Some((index, buf)) = &sub.edit {
                // Below the top border and the header, after the highlight symbol.
                let row = index.unwrap_or(sub.entries.len());
                let y = (row.checked_sub(sub.table.offset()))
                    .map(|r| table_area.y + 2 + r as u16)
                    .filter(|&y| y + 1 < table_area.bottom());
                if let Some(y) = y {
                    let area =
                        Rect::new(table_area.x + 4, y, table_area.width.saturating_sub(5), 1);
                    let placeholder = match sub.dir {
                        Dir::ToVm => "e.g. 8080, 8080:3000 or 0.0.0.0/8080:3000 (host:VM)",
                        Dir::ToHost => "e.g. 5432 or 5432:15432 (host:VM)",
                    };
                    f.render_widget(editor(buf, placeholder.to_string()), area);
                }
            }
        } else {
            let source_width = SETTINGS
                .iter()
                .map(|s| self.source_text(s).width())
                .max()
                .unwrap_or(0) as u16;
            // Borders, highlight symbol, label and sudo columns, column gaps.
            let room = table_area
                .width
                .saturating_sub(2 + 3 + 18 + 6 + 3 + source_width);
            let values: Vec<Line> = (0..SETTINGS.len())
                .map(|i| self.value_line(i, &SETTINGS[i], usize::from(room).min(48)))
                .collect();
            // Values as wide as needed (within reason), sources right after.
            let value_width = values
                .iter()
                .map(Line::width)
                .max()
                .unwrap_or(0)
                .clamp(12, 48);
            let rows: Vec<Row> = values
                .into_iter()
                .enumerate()
                .map(|(i, v)| self.row(&SETTINGS[i], v))
                .collect();
            let table = Table::new(
                rows,
                [
                    Constraint::Length(18),
                    // Values shrink before sources do.
                    Constraint::Max(value_width as u16 + 2),
                    Constraint::Min(source_width),
                    Constraint::Length(6),
                ],
            )
            .block(block)
            .row_highlight_style(Style::new().bold())
            .highlight_symbol(" ▸ ");
            f.render_stateful_widget(table, table_area, &mut self.table);
        }

        let help = Paragraph::new(help).wrap(Wrap { trim: false }).block(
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

        let hints: &[(&str, &str)] = match &self.mode {
            Mode::List => &[
                ("↑↓", "move"),
                ("⏎", "edit"),
                ("⌫", "reset"),
                ("s", "save"),
                ("b", "save & boot"),
                ("q", "quit"),
            ],
            Mode::Edit(_) => &[("⏎", "confirm"), ("esc", "cancel"), ("^U", "clear")],
            Mode::Sub(sub) if sub.edit.is_some() => {
                &[("⏎", "confirm"), ("esc", "cancel"), ("^U", "clear")]
            }
            Mode::Sub(_) => &[
                ("↑↓", "move"),
                ("a", "add"),
                ("⏎", "edit"),
                ("d", "delete"),
                ("esc", "back"),
            ],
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

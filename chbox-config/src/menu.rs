//! The settings menu. Edits the directory's own settings; each row shows the
//! effective value and, if it isn't set for this directory, where it comes from.
//! List settings (port forwards, PCI devices) open a submenu.

use std::collections::BTreeSet;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::{Command, Stdio};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Clear, Padding, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::{DefaultTerminal, Frame};

use chbox_config::config::{
    Config, Dir, Forward, Kind, NO_ACCOUNT, SETTINGS, SUBMENUS, Secret, Setting, Source, Submenu,
    account_dir, account_name, accounts, check_forwards, create_account, join_forwards,
    parse_forwards,
};
use chbox_config::pci::{self, Device, Names, UsbDevice};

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
    /// The submenu of PCI devices.
    Pci(Box<PciSub>),
    /// What booting would run.
    Commands(Commands),
    ConfirmQuit,
}

/// The launcher's output in a dry run: the commands it would run, and its
/// messages.
struct Commands {
    lines: Vec<String>,
    /// The first line shown, of the lines as wrapped to the screen.
    scroll: usize,
}

impl Commands {
    /// Runs the launcher (run.sh, which passes its path) with CHBOX_DRY_RUN
    /// and `settings` as CHBOX_<KEY> variables, from `dir`.
    fn load(dir: &Path, settings: &[(String, String)]) -> Result<Self, String> {
        let launcher = std::env::var_os("CHBOX_LAUNCHER")
            .ok_or("Only when started by chbox: it knows what it would run")?;
        let mut cmd = Command::new(launcher);
        cmd.current_dir(dir)
            .env("CHBOX_DRY_RUN", "1")
            .stdin(Stdio::null());
        for (key, value) in settings {
            cmd.env(format!("CHBOX_{key}"), value);
        }
        // Messages where they happen, between the commands.
        let (mut reader, writer) = io::pipe().map_err(|e| e.to_string())?;
        cmd.stdout(writer.try_clone().map_err(|e| e.to_string())?)
            .stderr(writer);
        let mut child = cmd.spawn().map_err(|e| format!("chbox: {e}"))?;
        drop(cmd); // its copies of the pipe: reading ends when the launcher's do
        let mut out = String::new();
        let read = reader.read_to_string(&mut out);
        let status = child.wait().map_err(|e| e.to_string())?;
        read.map_err(|e| e.to_string())?;
        let mut lines: Vec<String> = out.lines().map(String::from).collect();
        if !status.success() {
            lines.push(String::new());
            lines.push("chbox would stop here, without booting.".into());
        }
        Ok(Commands { lines, scroll: 0 })
    }

    /// The lines as they fit `width`, styled: comments dim, messages yellow
    /// (errors red).
    fn wrapped(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(10);
        let mut out = Vec::new();
        for line in &self.lines {
            let style = if line.starts_with('#') {
                Style::new().dim()
            } else if line.contains("error:") || line.starts_with("chbox would stop") {
                Style::new().red()
            } else if line.starts_with("chbox:") || line.starts_with("       ") {
                Style::new().yellow()
            } else {
                Style::new()
            };
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                out.push(Line::from(""));
            }
            // Continued lines are indented a bit further.
            let mut rest = &chars[..];
            let mut first = true;
            while !rest.is_empty() {
                let room = if first { width } else { width - 6 };
                let (now, later) = rest.split_at(room.min(rest.len()));
                let indent = if first { "" } else { "      " };
                out.push(Line::styled(
                    format!("{indent}{}", now.iter().collect::<String>()),
                    style,
                ));
                rest = later;
                first = false;
            }
        }
        out
    }

    fn on_key(&mut self, code: KeyCode, page: usize) -> bool {
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll += 1,
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll += page,
            KeyCode::Home | KeyCode::Char('g') => self.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => self.scroll = usize::MAX,
            KeyCode::Esc | KeyCode::Char('q' | 'c' | 'h') | KeyCode::Left => return false,
            _ => {}
        }
        // draw() keeps it within the text.
        true
    }
}

/// A row of the PCI submenu.
enum Item {
    /// Index into `PciSub::all`.
    Host(usize),
    /// A configured address that isn't a device the VM can get here.
    Absent(String),
}

struct PciSub {
    setting: &'static Setting,
    /// All of the host's devices, bridges too.
    all: Vec<Device>,
    items: Vec<Item>,
    selected: BTreeSet<String>,
    names: Names,
    /// The USB devices on each of `all` (USB controllers have some).
    usb: Vec<Vec<UsbDevice>>,
    usb_names: Names,
    table: TableState,
    changed: bool,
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

impl PciSub {
    fn new(setting: &'static Setting, value: &str) -> Self {
        let sys = Path::new("/sys");
        let all = pci::devices(sys);
        let usb = all.iter().map(|d| pci::usb_devices(sys, &d.addr)).collect();
        let selected: BTreeSet<String> = pci::parse_addrs(value)
            .unwrap_or_default()
            .into_iter()
            .collect();
        // Bridges stay with the host: they aren't offered.
        let mut items: Vec<Item> = (0..all.len())
            .filter(|&i| !all[i].is_bridge())
            .map(Item::Host)
            .collect();
        for addr in &selected {
            if !all.iter().any(|d| &d.addr == addr && !d.is_bridge()) {
                items.push(Item::Absent(addr.clone()));
            }
        }
        PciSub {
            setting,
            all,
            items,
            selected,
            names: Names::pci(),
            usb,
            usb_names: Names::usb(),
            table: TableState::default().with_selected(0),
            changed: false,
        }
    }

    fn current(&self) -> Option<&Item> {
        self.items.get(self.table.selected()?)
    }

    /// Selects or unselects the device and the rest of its IOMMU group: they
    /// only go to the VM together.
    fn toggle(&mut self) {
        let addrs: Vec<String> = match self.current() {
            // Outside the IOMMU's reach: it can't go to the VM (the help
            // says so). Only taking it out of the list is allowed.
            Some(Item::Host(i))
                if self.all[*i].group.is_none() && !self.selected.contains(&self.all[*i].addr) =>
            {
                return;
            }
            Some(Item::Host(i)) => pci::group_of(&self.all[*i], &self.all)
                .iter()
                .map(|d| d.addr.clone())
                .collect(),
            Some(Item::Absent(addr)) => vec![addr.clone()],
            None => return,
        };
        let on = !self.selected.contains(&addrs[0]);
        for addr in addrs {
            if on {
                self.selected.insert(addr);
            } else {
                self.selected.remove(&addr);
            }
        }
        self.changed = true;
    }

    fn on_key(&mut self, code: KeyCode) -> bool {
        match code {
            code if navigate(&mut self.table, self.items.len(), code) => {}
            KeyCode::Char(' ' | 'x') | KeyCode::Enter => self.toggle(),
            KeyCode::Esc | KeyCode::Char('q' | 'h') | KeyCode::Left => return false,
            _ => {}
        }
        true
    }

    fn rows(&self) -> Vec<Row<'static>> {
        if self.items.is_empty() {
            return vec![Row::new(vec![
                Line::from(""),
                Line::from(""),
                Line::from(""),
                Line::from("no PCI devices found".dim()),
            ])];
        }
        self.items
            .iter()
            .map(|item| {
                let (addr, group, device, driver) = match item {
                    Item::Host(i) => {
                        let d = &self.all[*i];
                        let mut device = vec![
                            format!("{}: ", self.names.class(d)).dim(),
                            self.names.name(d).into(),
                        ];
                        if d.boot_vga {
                            device.push(" (host display)".red());
                        }
                        let driver = match d.driver.as_deref() {
                            Some("vfio-pci") => "vfio-pci".green(),
                            Some(drv) => drv.to_string().into(),
                            None => "none".dim(),
                        };
                        let group = d.group.map_or("—".to_string(), |g| g.to_string());
                        (&d.addr, group, Line::from(device), driver)
                    }
                    Item::Absent(addr) => {
                        let why = if self.all.iter().any(|d| &d.addr == addr) {
                            "a bridge, stays with the host"
                        } else {
                            "not on this host"
                        };
                        (addr, String::new(), Line::from(why.red()), "".into())
                    }
                };
                let mark = if self.selected.contains(addr.as_str()) {
                    "[x]".bold().green()
                } else {
                    "[ ]".dim()
                };
                Row::new(vec![
                    Line::from(mark),
                    Line::from(pci::short_addr(addr).to_string()),
                    Line::from(group.dim()),
                    device,
                    Line::from(driver),
                ])
            })
            .collect()
    }

    /// What to know about the selected device.
    fn help(&self) -> Vec<Line<'static>> {
        let Some(Item::Host(i)) = self.current() else {
            return Vec::new();
        };
        let d = &self.all[*i];
        let mut lines = vec![Line::from(format!(
            "{} {}: {}",
            pci::short_addr(&d.addr),
            self.names.class(d),
            self.names.name(d)
        ))];
        let others: Vec<String> = pci::group_of(d, &self.all)
            .iter()
            .filter(|o| o.addr != d.addr)
            .map(|o| format!("{} ({})", pci::short_addr(&o.addr), self.names.class(o)))
            .collect();
        if !others.is_empty() {
            lines.push(Line::from(format!(
                "Shares IOMMU group {} with {}: they go to the VM together.",
                d.group.unwrap_or_default(),
                others.join(", ")
            )));
        }
        if d.group.is_none() {
            lines.push(Line::from(
                "In no IOMMU group: it can't be passed through.".red(),
            ));
            return lines;
        }
        lines.push(Line::from(match d.driver.as_deref() {
            Some("vfio-pci") => "Bound to vfio-pci already: the host doesn't use it.".dim(),
            Some(drv) => {
                format!("The host uses it now (driver {drv}): it can't while the VM runs.").yellow()
            }
            None => "No host driver uses it.".dim(),
        }));
        if d.boot_vga {
            lines.push(Line::from(
                "The host's display runs on it: the screen goes dark while the VM runs.".red(),
            ));
        }
        // What the VM gets along with a USB controller, and the host loses.
        if !self.usb[*i].is_empty() {
            lines.push(Line::from("USB devices on it:"));
            for u in &self.usb[*i] {
                lines.push(Line::from(
                    format!("  {}", self.usb_names.usb_line(u)).bold(),
                ));
            }
        }
        lines
    }
}

/// A row of the main list or of a submenu.
#[derive(Clone, Copy)]
enum Entry {
    Setting(&'static Setting),
    /// Opens a submenu.
    Menu(&'static Submenu),
    Secret(&'static Secret),
}

struct App {
    iommu: bool,
    cfg: Config,
    /// The submenu shown instead of the main list.
    menu: Option<&'static Submenu>,
    /// The main list's selected row, while a submenu is open.
    main_row: usize,
    table: TableState,
    mode: Mode,
    dirty: bool,
    status: Option<(String, Color)>,
    /// Lines to scroll by a page in the commands view, as last drawn.
    page: usize,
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
            iommu: pci::iommu_available(Path::new("/sys")),
            cfg,
            menu: None,
            main_row: 0,
            table: TableState::default().with_selected(0),
            mode: Mode::List,
            dirty: false,
            page: 10,
            status,
        }
    }

    /// The rows shown: the main list (the submenus after the agent
    /// setting), or the open submenu's keys and settings.
    fn entries(&self) -> Vec<Entry> {
        let mut entries = Vec::new();
        match self.menu {
            None => {
                for s in SETTINGS.iter().filter(|s| s.menu.is_none()) {
                    entries.push(Entry::Setting(s));
                    if s.key == "AGENT" {
                        entries.extend(SUBMENUS.iter().map(Entry::Menu));
                    }
                }
            }
            Some(menu) => {
                entries.extend(menu.secrets.iter().map(|s| Entry::Secret(s)));
                entries.extend(
                    SETTINGS
                        .iter()
                        .filter(|s| s.menu == Some(menu.id))
                        .map(Entry::Setting),
                );
            }
        }
        entries
    }

    fn selected(&self) -> Entry {
        let entries = self.entries();
        entries[self.table.selected().unwrap_or(0).min(entries.len() - 1)]
    }

    fn open_menu(&mut self, menu: &'static Submenu) {
        self.main_row = self.table.selected().unwrap_or(0);
        self.menu = Some(menu);
        self.table = TableState::default().with_selected(0);
        self.status = None;
    }

    fn close_menu(&mut self) {
        self.menu = None;
        self.table = TableState::default().with_selected(self.main_row);
        self.status = None;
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
            Mode::Pci(sub) => {
                if !sub.on_key(key.code) {
                    self.close_sub();
                }
            }
            Mode::Commands(c) => {
                if !c.on_key(key.code, self.page) {
                    self.mode = Mode::List;
                }
            }
            Mode::ConfirmQuit => return self.on_confirm_key(key.code),
        }
        None
    }

    /// Shows what booting would run, with the settings as they are in the
    /// menu, saved or not.
    fn show_commands(&mut self) {
        let settings: Vec<(String, String)> = SETTINGS
            .iter()
            .filter_map(|s| {
                let value = self.cfg.effective(s.key).0;
                // An empty variable counts as unset; "," is an empty list too.
                // Other settings are only empty when nothing sets them.
                let value = match s.kind {
                    _ if !value.is_empty() => value,
                    Kind::Forwards(_) | Kind::Devices => ",".into(),
                    _ => return None,
                };
                Some((s.key.to_string(), value))
            })
            .collect();
        match Commands::load(&self.cfg.dir, &settings) {
            Ok(c) => {
                self.mode = Mode::Commands(c);
                self.status = None;
            }
            Err(e) => self.status = Some((e, Color::Red)),
        }
    }

    fn open_sub(&mut self, setting: &'static Setting) {
        // Starts from what the directory has now, set there or inherited.
        let value = match self.cfg.dircfg.get(setting.key) {
            Some(v) => v.clone(),
            None => self.cfg.inherited(setting.key).0,
        };
        self.mode = match setting.kind {
            Kind::Forwards(dir) => Mode::Sub(Sub {
                setting,
                dir,
                entries: parse_forwards(&value, dir).unwrap_or_default(),
                table: TableState::default().with_selected(0),
                edit: None,
                changed: false,
            }),
            _ => Mode::Pci(Box::new(PciSub::new(setting, &value))),
        };
        self.status = None;
    }

    fn close_sub(&mut self) {
        let (key, value) = match std::mem::replace(&mut self.mode, Mode::List) {
            Mode::Sub(sub) if sub.changed => (sub.setting.key, join_forwards(&sub.entries, false)),
            Mode::Pci(sub) if sub.changed => {
                let short: Vec<&str> = sub.selected.iter().map(|a| pci::short_addr(a)).collect();
                (sub.setting.key, short.join(", "))
            }
            _ => {
                self.status = None;
                return;
            }
        };
        self.cfg.dircfg.insert(key.to_string(), value);
        self.dirty = true;
        self.status = None;
    }

    fn on_list_key(&mut self, code: KeyCode) -> Option<Outcome> {
        let len = self.entries().len();
        if navigate(&mut self.table, len, code) {
            return None;
        }
        let open = matches!(
            code,
            KeyCode::Enter | KeyCode::Char('e' | 'l') | KeyCode::Right
        );
        let reset = matches!(
            code,
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Char('r')
        );
        let key_dir = self.cfg.key_dir();
        match self.selected() {
            Entry::Menu(menu) if open => self.open_menu(menu),
            Entry::Secret(_) if (open || reset) && key_dir.is_none() => {
                self.status = Some((
                    "The account is none: choose one in the main list first".into(),
                    Color::Red,
                ));
            }
            Entry::Secret(_) if open => {
                self.mode = Mode::Edit(String::new());
                self.status = None;
            }
            // Gone right away: the keys aren't part of the directory's settings.
            Entry::Secret(secret) if reset => {
                let dir = key_dir.unwrap_or_default();
                match secret.remove(&dir) {
                    Ok(()) => {
                        let msg = format!("Removed {}", tilde(&secret.path(&dir)));
                        self.status = Some((msg, Color::Reset));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => self.status = Some((format!("Could not remove it: {e}"), Color::Red)),
                }
            }
            Entry::Setting(s) if s.kind == Kind::Account && code == KeyCode::Char('n') => {
                self.mode = Mode::Edit(String::new());
                self.status = None;
            }
            Entry::Setting(s) if open => self.open_setting(s),
            Entry::Setting(s) if reset => {
                if self.cfg.dircfg.remove(s.key).is_some() {
                    self.dirty = true;
                    self.status = Some((format!("{} reset to the default", s.label), Color::Reset));
                }
            }
            _ => return self.on_global_key(code),
        }
        None
    }

    /// Enter on a setting: edit it, cycle through its words, or open its
    /// submenu.
    fn open_setting(&mut self, s: &'static Setting) {
        if s.kind == Kind::Devices && !self.iommu && self.cfg.effective(s.key).0.is_empty() {
            self.status = Some((
                "PCI passthrough needs an IOMMU, and this host has none enabled".into(),
                Color::Red,
            ));
        } else if matches!(s.kind, Kind::Forwards(_) | Kind::Devices) {
            self.open_sub(s);
        } else if let Kind::Choice(values) = s.kind {
            let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
            self.cycle(s, &values);
        } else if s.kind == Kind::Account {
            let mut values = accounts(&self.cfg.home);
            values.push(NO_ACCOUNT.into());
            self.cycle(s, &values);
        } else {
            self.mode = Mode::Edit(self.cfg.dircfg.get(s.key).cloned().unwrap_or_default());
            self.status = None;
        }
    }

    /// Moves on from what the directory has to the next of `values`; back at
    /// the inherited value, the directory just inherits it again.
    fn cycle(&mut self, s: &'static Setting, values: &[String]) {
        let inherited = self.cfg.inherited(s.key).0;
        let now = self.cfg.dircfg.get(s.key).unwrap_or(&inherited);
        let next = match values.iter().position(|v| v == now) {
            Some(i) => &values[(i + 1) % values.len()],
            None => &values[0],
        };
        self.set(s, next.clone());
        self.status = None;
    }

    /// Sets the directory's value, or removes it if it's what's inherited.
    fn set(&mut self, s: &'static Setting, value: String) {
        if value == self.cfg.inherited(s.key).0 {
            self.cfg.dircfg.remove(s.key);
        } else {
            self.cfg.dircfg.insert(s.key.to_string(), value);
        }
        self.dirty = true;
    }

    /// Keys that work on any row.
    fn on_global_key(&mut self, code: KeyCode) -> Option<Outcome> {
        match code {
            KeyCode::Char('s') => {
                self.save();
            }
            KeyCode::Char('c') => self.show_commands(),
            KeyCode::Char('b') => {
                // Booting would fail on it; saving is still fine.
                let check = self.cfg.check_combination();
                if let Err(e) = check.and_then(|()| self.cfg.check_account()) {
                    self.status = Some((format!("Can't boot: {e}"), Color::Red));
                } else if self.save() {
                    return Some(Outcome::Boot);
                }
            }
            KeyCode::Char('q' | 'h') | KeyCode::Esc | KeyCode::Left if self.menu.is_some() => {
                self.close_menu();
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
        let entry = self.selected();
        let Mode::Edit(buf) = &mut self.mode else {
            return;
        };
        match edit_key(buf, key) {
            EditKey::Typing => return,
            EditKey::Cancel => {}
            EditKey::Confirm => {
                let typed = buf.clone();
                let value = typed.trim().to_string();
                let s = match entry {
                    Entry::Setting(s) if s.kind == Kind::Account => {
                        self.new_account(s, &value);
                        return;
                    }
                    Entry::Setting(s) => s,
                    // Saved right away; empty keeps what's there.
                    Entry::Secret(secret) => {
                        let dir = self.cfg.key_dir().unwrap_or_default();
                        self.status = if value.is_empty() {
                            None
                        } else if value.contains(char::is_whitespace) {
                            let msg = "That's not a key: it has spaces in it".to_string();
                            Some((msg, Color::Red))
                        } else {
                            Some(match secret.save(&dir, &value) {
                                Ok(()) => {
                                    let msg = format!("Saved to {}", tilde(&secret.path(&dir)));
                                    (msg, Color::Green)
                                }
                                Err(e) => (format!("Could not save it: {e}"), Color::Red),
                            })
                        };
                        self.mode = Mode::List;
                        return;
                    }
                    Entry::Menu(_) => return,
                };
                let value = typed;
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

    /// Creates the account typed in (right away, like the keys) and selects
    /// it. Empty cancels; an existing account is just selected.
    fn new_account(&mut self, s: &'static Setting, name: &str) {
        self.mode = Mode::List;
        self.status = None;
        if name.is_empty() {
            return;
        }
        if !account_name(name) {
            self.status = Some((
                format!("\"{name}\" can't name an account: use letters, digits, - and _"),
                Color::Red,
            ));
            return;
        }
        let dir = account_dir(&self.cfg.home, name).unwrap_or_default();
        let existed = dir.is_dir();
        match create_account(&dir) {
            Ok(()) => {
                self.set(s, name.to_string());
                if !existed {
                    let msg = format!(
                        "Created {}: add its keys in the agents' submenus",
                        tilde(&dir)
                    );
                    self.status = Some((msg, Color::Green));
                }
            }
            Err(e) => self.status = Some((format!("Could not create it: {e}"), Color::Red)),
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

    fn source_text(&self, entry: Entry) -> Span<'static> {
        let s = match entry {
            Entry::Setting(s) => s,
            Entry::Secret(_) => {
                return format!("account {}", self.cfg.effective("ACCOUNT").0).dim();
            }
            Entry::Menu(_) => return Span::raw(""),
        };
        match self.cfg.effective(s.key).1 {
            Source::Dir => Span::raw(""),
            Source::Default => "default".dim(),
            Source::Global => "defaults.conf".dim(),
            Source::Env(var) => format!("${var} overrides").yellow(),
            Source::Git(which) => which.dim(),
        }
    }

    /// The value column, at most `max` wide (lists are shortened with …).
    fn value_line(&self, index: usize, entry: Entry, max: usize) -> Line<'static> {
        let editing = match &self.mode {
            Mode::Edit(buf) if self.table.selected() == Some(index) => Some(buf),
            _ => None,
        };
        let key_dir = self.cfg.key_dir();
        let is_set = |secret: &Secret| key_dir.as_ref().is_some_and(|d| secret.is_set(d));
        let s = match entry {
            Entry::Setting(s) if s.kind == Kind::Account && editing.is_some() => {
                return editor(editing.unwrap(), "name of the new account".into());
            }
            Entry::Setting(s) => s,
            // Not shown while typed.
            Entry::Secret(_) if editing.is_some() => {
                let dots = "•".repeat(editing.unwrap().chars().count().min(max));
                return editor(&dots, "paste it, empty keeps it as it is".into());
            }
            Entry::Secret(_) if key_dir.is_none() => return Line::from("no account".dim()),
            Entry::Secret(secret) if is_set(secret) => return Line::from("set".bold()),
            Entry::Secret(_) => return Line::from("not set".dim()),
            Entry::Menu(menu) if menu.secrets.is_empty() => {
                // The values of its settings, e.g. "Name <email>" for git.
                let values: Vec<String> = SETTINGS
                    .iter()
                    .filter(|s| s.menu == Some(menu.id))
                    .map(|s| self.cfg.effective(s.key).0)
                    .collect();
                let text = match values.as_slice() {
                    [name, email] if menu.id == "git" && !email.is_empty() => {
                        format!("{name} <{email}>").trim().to_string()
                    }
                    _ => values.join(" ").trim().to_string(),
                };
                let text = if text.is_empty() { "none".into() } else { text };
                let room = max.saturating_sub(2);
                let text = if text.chars().count() > room {
                    text.chars()
                        .take(room.saturating_sub(1))
                        .collect::<String>()
                        + "…"
                } else {
                    text
                };
                return Line::from(format!("{text} ▸").dim());
            }
            Entry::Menu(menu) => {
                let set: Vec<&str> = menu
                    .secrets
                    .iter()
                    .filter(|s| is_set(s))
                    .map(|s| s.short)
                    .collect();
                return Line::from(if key_dir.is_none() {
                    "no account ▸".dim()
                } else if set.is_empty() {
                    "no key ▸".dim()
                } else {
                    format!("{} ▸", set.join(", ")).dim()
                });
            }
        };
        let (value, source) = self.cfg.effective(s.key);
        if let Some(buf) = editing {
            return editor(
                buf,
                format!("default {}", s.display(&self.cfg.inherited(s.key).0)),
            );
        }
        if s.kind == Kind::Devices && !self.iommu && value.is_empty() {
            return Line::from("unavailable (no IOMMU)".dim());
        }
        let mut shown = s.display(&value);
        let more = if matches!(s.kind, Kind::Forwards(_) | Kind::Devices) {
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

    fn row(&self, entry: Entry, value: Line<'static>) -> Row<'static> {
        let (label, sudo) = match entry {
            Entry::Setting(s) => (s.label, s.sudo),
            Entry::Menu(menu) => (menu.label, false),
            Entry::Secret(secret) => (secret.label, false),
        };
        let sudo = if sudo {
            " sudo ".black().on_yellow()
        } else {
            Span::raw("")
        };
        Row::new(vec![
            Line::from(label),
            value,
            Line::from(self.source_text(entry)),
            Line::from(sudo),
        ])
    }

    fn help(&self) -> Text<'static> {
        let s = match &self.mode {
            Mode::Sub(sub) => sub.setting,
            Mode::Pci(sub) => {
                let mut lines = sub.help();
                lines.push(Line::from(
                    "All of the VM's memory is allocated and locked at boot.".dim(),
                ));
                return Text::from(lines);
            }
            _ => match self.selected() {
                Entry::Setting(s) => s,
                Entry::Menu(menu) => {
                    let mut first = format!("{}: {}", menu.label, menu.help);
                    if !menu.secrets.is_empty() {
                        let keys: Vec<&str> = menu.secrets.iter().map(|s| s.label).collect();
                        first += &format!(" (keys: {})", keys.join(", "));
                    }
                    return Text::from(vec![Line::from(first + ".")]);
                }
                Entry::Secret(secret) => {
                    let mut lines = vec![Line::from(format!("{}.", capitalized(secret.help)))];
                    let account = self.cfg.effective("ACCOUNT").0;
                    let Some(dir) = self.cfg.key_dir() else {
                        lines.push(Line::from(
                            "This directory's account is none: the VM gets no keys.".yellow(),
                        ));
                        return Text::from(lines);
                    };
                    let path = tilde(&secret.path(&dir));
                    lines.push(Line::from(
                        format!(
                            "Part of the account {account}, for every directory using it: \
                             kept in {path}, only readable by you. Changes are saved right \
                             away."
                        )
                        .dim(),
                    ));
                    if secret.is_set(&dir) {
                        lines.push(Line::from("⌫ removes it.".dim()));
                    }
                    return Text::from(lines);
                }
            },
        };
        let (default, from) = self.cfg.inherited(s.key);
        let from = match from {
            Source::Global => "from defaults.conf".to_string(),
            Source::Git(which) => format!("from your {which}"),
            _ => "built in".to_string(),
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
            Kind::Devices => Some(
                "The devices access the VM's memory directly, so all of it is allocated \
                 and locked at boot.",
            ),
            _ => None,
        };
        lines.extend(note.map(|n| Line::from(n.dim())));
        if s.kind == Kind::Account {
            let list = accounts(&self.cfg.home).join(", ");
            lines.push(Line::from(
                format!(
                    "Accounts: {list}. ⏎ switches, n creates a new one. Delete one with \
                     rm -r {}/<name>.",
                    tilde(&self.cfg.home.join("accounts"))
                )
                .dim(),
            ));
        }
        if s.kind == Kind::Devices && !self.iommu {
            lines.push(Line::from(
                "Unavailable: this host has no IOMMU enabled (VT-d or AMD-Vi in the \
                 firmware, intel_iommu=on on Intel's kernel command line)."
                    .yellow(),
            ));
        }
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
                "Enabling this makes chbox ask for sudo at boot, unless the host is set up \
                 for it already (devices bound to vfio-pci, their /dev/vfio nodes yours, \
                 a high enough locked-memory limit)."
                    .yellow(),
            ));
        }
        Text::from(lines)
    }

    fn draw(&mut self, f: &mut Frame) {
        if let Mode::Commands(c) = &mut self.mode {
            let [area, keys_area] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .title(Line::from(vec![
                    " chbox ".bold(),
                    format!("{} ", tilde(&self.cfg.dir)).into(),
                    "› what booting would run ".bold(),
                ]))
                .padding(Padding::horizontal(1));
            let inner = block.inner(area);
            let lines = c.wrapped(usize::from(inner.width));
            let height = usize::from(inner.height);
            self.page = height.saturating_sub(1).max(1);
            c.scroll = c.scroll.min(lines.len().saturating_sub(height));
            let shown: Vec<Line> = lines.into_iter().skip(c.scroll).take(height).collect();
            f.render_widget(Paragraph::new(shown).block(block), area);
            let hints = [("↑↓", "scroll"), ("space", "page"), ("esc", "back")];
            f.render_widget(key_hints(&hints), keys_area);
            return;
        }
        let help = self.help();
        let rows = match &self.mode {
            Mode::Sub(sub) => sub.entries.len().max(1) + usize::from(sub.edit.is_some()) + 1,
            Mode::Pci(sub) => sub.items.len().max(1) + 1,
            _ => self.entries().len(),
        } as u16;
        // Lines as wrapped inside the borders and padding (roughly: words wrap
        // early, hence one line to spare).
        let inner = usize::from(f.area().width.saturating_sub(4)).max(1);
        let wrapped: usize = help
            .lines
            .iter()
            .map(|l| l.width().max(1).div_ceil(inner))
            .sum();
        let help_height = wrapped as u16 + 3;
        // Long lists scroll rather than push the rest off the screen.
        let rows = rows.min(f.area().height.saturating_sub(help_height + 4).max(2));
        let [table_area, help_area, _, status_area, keys_area] = Layout::vertical([
            Constraint::Length(rows + 2),
            Constraint::Length(help_height),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let mut title = vec![
            " chbox ".bold(),
            format!("{} ", tilde(&self.cfg.dir)).into(),
        ];
        let sub_setting = match &self.mode {
            Mode::Sub(sub) => Some(sub.setting),
            Mode::Pci(sub) => Some(sub.setting),
            _ => None,
        };
        if let Some(setting) = sub_setting {
            title.push(format!("› {} ", setting.label).bold());
        } else if let Some(menu) = self.menu {
            title.push(format!("› {} ", menu.label).bold());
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
        } else if let Mode::Pci(sub) = &mut self.mode {
            let table = Table::new(
                sub.rows(),
                [
                    Constraint::Length(3),
                    Constraint::Length(12),
                    Constraint::Length(5),
                    Constraint::Fill(1),
                    Constraint::Length(14),
                ],
            )
            .header(Row::new(["", "Address", "Group", "Device", "Host driver"]).dim())
            .block(block)
            .row_highlight_style(Style::new().bold())
            .highlight_symbol(" ▸ ");
            f.render_stateful_widget(table, table_area, &mut sub.table);
        } else {
            let entries = self.entries();
            let source_width = entries
                .iter()
                .map(|&e| self.source_text(e).width())
                .max()
                .unwrap_or(0) as u16;
            // Borders, highlight symbol, label and sudo columns, column gaps.
            let room = table_area
                .width
                .saturating_sub(2 + 3 + 18 + 6 + 3 + source_width);
            let values: Vec<Line> = (0..entries.len())
                .map(|i| self.value_line(i, entries[i], usize::from(room).min(48)))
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
                .map(|(i, v)| self.row(entries[i], v))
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
            Mode::List if self.menu.is_some() => &[
                ("↑↓", "move"),
                ("⏎", "edit"),
                ("⌫", "reset"),
                ("s", "save"),
                ("b", "save & boot"),
                ("c", "commands"),
                ("esc", "back"),
            ],
            Mode::List => &[
                ("↑↓", "move"),
                ("⏎", "edit"),
                ("⌫", "reset"),
                ("s", "save"),
                ("b", "save & boot"),
                ("c", "commands"),
                ("q", "quit"),
            ],
            Mode::Commands(_) => &[], // drawn on its own, see the start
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
            Mode::Pci(_) => &[("↑↓", "move"), ("space", "select"), ("esc", "back")],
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

//! The full-screen mode: look through playlists and choose what to do with them.
//!
//! Only looking happens here. An action leaves the screen, runs like the normal
//! command, and then comes back.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use inquire::InquireError;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{execute, terminal};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Padding, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};

use crate::lang::{find, tr};
use crate::history::count;
use crate::model::{Playlist, Service, Track};
use crate::net::Stop;
use crate::provider::Provider;
use crate::setup;
use crate::store::Store;

/// How long the cursor rests on a playlist before its songs are loaded.
const REST: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
pub enum What {
    Login,
    Convert(Vec<Service>),
    Export,
    Dedupe,
    Check,
    Sort,
    Split,
    Merge,
}

/// What the user chose to do.
#[derive(Debug)]
pub struct Action {
    pub what: What,
    pub service: Service,
    pub playlists: Vec<Playlist>,
}

type Open<'s> = (Arc<dyn Provider + 's>, Vec<Playlist>);

enum Loaded<'s> {
    /// `None` when not signed in.
    Service(Service, Result<Option<Open<'s>>>),
    Tracks(Service, String, Result<Vec<Track>>),
}

type Loading<'s> = Pin<Box<dyn Future<Output = Loaded<'s>> + 's>>;

/// One service and what is known about it.
#[derive(Default)]
struct Shelf<'s> {
    provider: Option<Arc<dyn Provider + 's>>,
    playlists: Option<Vec<Playlist>>,
    problem: Option<String>,
    signed_out: bool,
    tracks: HashMap<String, Result<Vec<Track>, String>>,
    picked: HashSet<String>,
    list: ListState,
}

pub struct Browser<'s> {
    store: &'s Store,
    current: usize,
    shelves: HashMap<Service, Shelf<'s>>,
    search: String,
    searching: bool,
    /// The songs, rather than the playlists, react to the arrow keys.
    in_tracks: bool,
    table: TableState,
    /// Choosing where to convert to: the row, and the chosen ones.
    targets: Option<(usize, Vec<Service>)>,
    moved: Instant,
    asked: HashSet<(Service, String)>,
}

impl<'s> Browser<'s> {
    pub fn new(store: &'s Store) -> Self {
        Browser {
            store,
            current: 0,
            shelves: HashMap::new(),
            search: String::new(),
            searching: false,
            in_tracks: false,
            table: TableState::default(),
            targets: None,
            moved: Instant::now(),
            asked: HashSet::new(),
        }
    }

    /// The signed-in provider, if this service was opened.
    pub fn provider(&self, service: Service) -> Option<Arc<dyn Provider + 's>> {
        self.shelves.get(&service)?.provider.clone()
    }

    /// Look again next time: something may have changed.
    pub fn forget(&mut self, service: Service) {
        self.shelves.remove(&service);
        self.asked.retain(|(s, _)| *s != service);
    }

    fn service(&self) -> Service {
        Service::ALL[self.current]
    }

    fn shelf(&mut self) -> &mut Shelf<'s> {
        self.shelves.entry(self.service()).or_default()
    }

    /// The playlists that fit the search, in order.
    fn visible(&self) -> Vec<&Playlist> {
        let wanted = self.search.to_lowercase();
        let all = self.shelves.get(&self.service()).and_then(|s| s.playlists.as_ref());
        all.into_iter().flatten().filter(|p| p.name.to_lowercase().contains(&wanted)).collect()
    }

    fn highlighted(&self) -> Option<Playlist> {
        let at = self.shelves.get(&self.service())?.list.selected()?;
        self.visible().get(at).map(|p| (*p).clone())
    }

    /// Run until the user chooses something. `None` means they're done.
    pub async fn choose(&mut self) -> Result<Option<Action>> {
        let mut terminal = ratatui::try_init()?;
        let result = match clear() {
            Ok(()) => self.run(&mut terminal).await,
            Err(e) => Err(e.into()),
        };
        ratatui::restore();
        result
    }

    async fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<Option<Action>> {
        let mut loading: FuturesUnordered<Loading<'s>> = FuturesUnordered::new();
        // Whatever was still loading when the screen closed has to be asked again.
        self.asked.clear();
        loop {
            loading.extend(self.ask());
            terminal.draw(|frame| self.draw(frame))?;
            tokio::select! {
                Some(loaded) = loading.next(), if !loading.is_empty() => self.take(loaded),
                () = tokio::time::sleep(Duration::from_millis(30)) => {}
            }
            while event::poll(Duration::ZERO)? {
                let Event::Key(key) = event::read()? else { continue };
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Err(InquireError::OperationInterrupted.into());
                }
                match self.key(key) {
                    Next::Stay => {}
                    Next::Quit => return Ok(None),
                    Next::Do(what) => {
                        if let Some(action) = self.action(what) {
                            return Ok(Some(action));
                        }
                    }
                }
            }
        }
    }

    /// Start loading what's on screen and not known yet.
    fn ask(&mut self) -> Option<Loading<'s>> {
        let service = self.service();
        let store = self.store;
        let shelf = self.shelf();
        if shelf.playlists.is_none() && shelf.problem.is_none() && !shelf.signed_out {
            return self.asked.insert((service, String::new())).then(|| open(service, store).boxed_local());
        }
        let playlist = self.highlighted()?;
        let shelf = self.shelf();
        let provider = shelf.provider.clone()?;
        if shelf.tracks.contains_key(&playlist.id) || self.moved.elapsed() < REST {
            return None;
        }
        self.asked.insert((service, playlist.id.clone())).then(|| {
            async move {
                let read = provider.tracks(&playlist).await.map(|t| t.tracks);
                Loaded::Tracks(service, playlist.id, read)
            }
            .boxed_local()
        })
    }

    fn take(&mut self, loaded: Loaded<'s>) {
        match loaded {
            Loaded::Service(service, result) => {
                let shelf = self.shelves.entry(service).or_default();
                match result {
                    Ok(Some((provider, mine))) => {
                        shelf.provider = Some(provider);
                        let mut all = vec![Playlist::liked()];
                        all.extend(mine);
                        shelf.playlists = Some(all);
                        shelf.list.select(Some(0));
                    }
                    Ok(None) => shelf.signed_out = true,
                    Err(e) => {
                        shelf.signed_out = matches!(e.downcast_ref(), Some(Stop::Auth(_)));
                        shelf.problem = Some(format!("{e:#}"));
                    }
                }
            }
            Loaded::Tracks(service, id, result) => {
                let result = result.map_err(|e| format!("{e:#}"));
                self.shelves.entry(service).or_default().tracks.insert(id, result);
            }
        }
    }

    fn turn(&mut self, by: isize) {
        self.current = (self.current as isize + by).rem_euclid(Service::ALL.len() as isize) as usize;
        self.search.clear();
        self.in_tracks = false;
        self.rest();
    }

    /// The cursor is somewhere new.
    fn rest(&mut self) {
        self.moved = Instant::now();
        self.table = TableState::default().with_selected(0);
    }

    fn step(&mut self, by: isize) {
        if self.in_tracks {
            let id = self.highlighted().map(|p| p.id).unwrap_or_default();
            let len = self.shelf().tracks.get(&id).and_then(|t| t.as_ref().ok()).map_or(0, Vec::len);
            self.table.select(moved(self.table.selected(), by, len));
        } else {
            let len = self.visible().len();
            let list = &mut self.shelf().list;
            list.select(moved(list.selected(), by, len));
            self.rest();
        }
    }

    fn key(&mut self, key: KeyEvent) -> Next {
        if self.targets.is_some() {
            return self.key_in_targets(key);
        }
        if self.searching {
            match key.code {
                KeyCode::Enter => self.searching = false,
                KeyCode::Esc => {
                    self.searching = false;
                    self.search.clear();
                }
                KeyCode::Backspace => {
                    self.search.pop();
                }
                KeyCode::Char(c) => self.search.push(c),
                _ => return Next::Stay,
            }
            self.shelf().list.select(Some(0));
            self.rest();
            return Next::Stay;
        }
        match key.code {
            KeyCode::Char('q') => return Next::Quit,
            KeyCode::Esc if self.in_tracks => self.in_tracks = false,
            KeyCode::Esc if !self.search.is_empty() => {
                self.search.clear();
                self.rest();
            }
            KeyCode::Esc => return Next::Quit,
            KeyCode::Tab => self.turn(1),
            KeyCode::BackTab => self.turn(-1),
            KeyCode::Char(c @ '1'..='6') => self.turn(c as isize - '1' as isize - self.current as isize),
            KeyCode::Right => self.in_tracks = self.highlighted().is_some(),
            KeyCode::Left => self.in_tracks = false,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home => self.step(-1_000_000),
            KeyCode::End => self.step(1_000_000),
            KeyCode::Char('/') => {
                self.in_tracks = false;
                self.searching = true;
            }
            KeyCode::Char(' ') => {
                if let Some(playlist) = self.highlighted() {
                    let picked = &mut self.shelf().picked;
                    if !picked.remove(&playlist.id) {
                        picked.insert(playlist.id);
                    }
                    self.in_tracks = false;
                    self.step(1);
                }
            }
            KeyCode::Char('a') => {
                let all: HashSet<String> = self.visible().into_iter().map(|p| p.id.clone()).collect();
                let picked = &mut self.shelf().picked;
                *picked = if all.is_subset(picked) { HashSet::new() } else { all };
            }
            KeyCode::Char('r') => self.forget(self.service()),
            KeyCode::Enter | KeyCode::Char('l') if self.shelf().signed_out => return Next::Do(What::Login),
            KeyCode::Enter | KeyCode::Char('c') if self.highlighted().is_some() => self.targets = Some((0, Vec::new())),
            KeyCode::Char('e') => return Next::Do(What::Export),
            KeyCode::Char('d') => return Next::Do(What::Dedupe),
            KeyCode::Char('g') => return Next::Do(What::Check),
            KeyCode::Char('s') => return Next::Do(What::Sort),
            KeyCode::Char('p') => return Next::Do(What::Split),
            KeyCode::Char('m') => return Next::Do(What::Merge),
            _ => {}
        }
        Next::Stay
    }

    fn others(&self) -> Vec<Service> {
        Service::ALL.into_iter().filter(|s| *s != self.service()).collect()
    }

    fn key_in_targets(&mut self, key: KeyEvent) -> Next {
        let others = self.others();
        let Some((at, chosen)) = &mut self.targets else { return Next::Stay };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.targets = None,
            KeyCode::Up | KeyCode::Char('k') => *at = at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *at = (*at + 1).min(others.len() - 1),
            KeyCode::Char(' ') => {
                let service = others[*at];
                match chosen.iter().position(|s| *s == service) {
                    Some(i) => {
                        chosen.remove(i);
                    }
                    None => chosen.push(service),
                }
            }
            KeyCode::Enter => {
                let to = if chosen.is_empty() { vec![others[*at]] } else { chosen.clone() };
                self.targets = None;
                return Next::Do(What::Convert(to));
            }
            _ => {}
        }
        Next::Stay
    }

    /// The picked playlists, or else the highlighted one.
    fn action(&mut self, what: What) -> Option<Action> {
        let service = self.service();
        if what == What::Login {
            return Some(Action { what, service, playlists: Vec::new() });
        }
        let shelf = self.shelves.get(&service)?;
        let mut playlists: Vec<Playlist> =
            shelf.playlists.iter().flatten().filter(|p| shelf.picked.contains(&p.id)).cloned().collect();
        if playlists.is_empty() {
            playlists.extend(self.highlighted());
        }
        (!playlists.is_empty()).then_some(Action { what, service, playlists })
    }

    fn draw(&mut self, frame: &mut Frame) {
        let [top, middle, bottom] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(3), Constraint::Length(2)]).areas(frame.area());
        let accent = color(self.service());

        let mut tabs = vec![Span::from(" nullconvert  ").bold()];
        for (i, service) in Service::ALL.into_iter().enumerate() {
            let style = if i == self.current {
                Style::new().fg(Color::Black).bg(color(service)).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(color(service))
            };
            tabs.push(Span::styled(format!(" {} {service} ", i + 1), style));
            tabs.push(" ".into());
        }
        frame.render_widget(Line::from(tabs), top);

        let shelf = self.shelves.entry(Service::ALL[self.current]).or_default();
        let message = if shelf.signed_out {
            let why = shelf.problem.clone().unwrap_or(t!("You're not signed in to {} yet.", Service::ALL[self.current]));
            Some(t!("{}\n\nPress enter to sign in.", why))
        } else if let Some(problem) = &shelf.problem {
            Some(t!("{}\n\nPress r to try again.", problem))
        } else if shelf.playlists.is_none() {
            Some(tr("Loading your playlists…").into())
        } else {
            None
        };
        if let Some(message) = message {
            let block = panel(String::new(), accent, true);
            frame.render_widget(Paragraph::new(message).wrap(ratatui::widgets::Wrap { trim: true }).block(block), middle);
        } else {
            let [left, right] = Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(middle);
            self.draw_playlists(frame, left, accent);
            self.draw_tracks(frame, right, accent);
        }

        let picked = self.shelf().picked.len();
        let first = if self.searching {
            Line::from(vec![tr(" search: ").into(), Span::from(self.search.clone()).bold(), "▏".fg(accent)])
        } else {
            keys(&[("↑↓", "move"), ("space", "pick"), ("a", "all"), ("/", "search"), ("→", "songs"), ("tab", "service"), ("r", "reload"), ("q", "quit")])
        };
        let mut second = keys(&[("c", "convert"), ("e", "export"), ("d", "duplicates"), ("g", "gone songs"), ("s", "sort"), ("p", "split"), ("m", "merge")]);
        if picked > 0 {
            second.push_span(Span::from(t!("  {} picked", picked)).fg(accent).bold());
        }
        frame.render_widget(Paragraph::new(vec![first, second]), bottom);
        self.draw_targets(frame);
    }

    fn draw_playlists(&mut self, frame: &mut Frame, area: Rect, accent: Color) {
        let title = if self.search.is_empty() { tr("Playlists").to_string() } else { t!("Playlists with \"{}\"", self.search) };
        let picked = self.shelf().picked.clone();
        let rows: Vec<ListItem> = self
            .visible()
            .into_iter()
            .map(|p| {
                let mark = if picked.contains(&p.id) { "● ".fg(accent) } else { "  ".into() };
                let mut line = vec![mark, Span::from(if p.liked { format!("♥ {}", p.name) } else { p.name.clone() })];
                if p.count > 0 {
                    line.push(format!("  {}", p.count).dark_gray());
                }
                if !p.owned && !p.liked {
                    line.push(tr("  followed").dark_gray());
                }
                ListItem::new(Line::from(line))
            })
            .collect();
        let list = List::new(rows).block(panel(title, accent, !self.in_tracks)).highlight_style(marker(accent, !self.in_tracks));
        frame.render_stateful_widget(list, area, &mut self.shelf().list);
    }

    fn draw_tracks(&mut self, frame: &mut Frame, area: Rect, accent: Color) {
        let Some(playlist) = self.highlighted() else {
            frame.render_widget(panel(String::new(), accent, false), area);
            return;
        };
        let in_tracks = self.in_tracks;
        let shelf = self.shelves.entry(Service::ALL[self.current]).or_default();
        let tracks = match shelf.tracks.get(&playlist.id) {
            Some(Ok(tracks)) => tracks,
            other => {
                let text = other.and_then(|r| r.as_ref().err()).map_or(tr("Loading…"), String::as_str);
                let text = Paragraph::new(text).wrap(ratatui::widgets::Wrap { trim: true });
                frame.render_widget(text.block(panel(playlist.name, accent, in_tracks)), area);
                return;
            }
        };
        let minutes = tracks.iter().map(|t| t.duration_ms).sum::<u64>() / 60_000;
        let time = if minutes >= 60 { t!("{} h {} min", minutes / 60, minutes % 60) } else { t!("{} min", minutes) };
        let title = format!("{} · {} · {time}", playlist.name, count(tracks.len(), "song"));
        // Only what fits on screen is turned into text.
        let height = area.height.saturating_sub(2) as usize;
        let at = self.table.selected().unwrap_or(0).min(tracks.len().saturating_sub(1));
        let from = at.saturating_sub(height.saturating_sub(1).min(height / 2)).min(tracks.len().saturating_sub(height));
        let rows = tracks.iter().enumerate().skip(from).take(height).map(|(i, t)| {
            let length = if t.duration_ms > 0 { t.length() } else { String::new() };
            let row = Row::new([format!("{:>4}", i + 1), t.title.clone(), t.artists.join(", "), length]);
            if t.gone { row.style(Style::new().fg(Color::DarkGray).add_modifier(Modifier::CROSSED_OUT)) } else { row }
        });
        let widths = [Constraint::Length(4), Constraint::Fill(5), Constraint::Fill(4), Constraint::Length(6)];
        let table = Table::new(rows, widths).block(panel(title, accent, in_tracks)).row_highlight_style(marker(accent, in_tracks));
        let mut state = TableState::default().with_selected(in_tracks.then_some(at - from.min(at)));
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn draw_targets(&self, frame: &mut Frame) {
        let Some((at, chosen)) = &self.targets else { return };
        let others = self.others();
        let help = keys(&[("space", "several"), ("enter", "start"), ("esc", "back")]);
        let width = (help.width() as u16 + 2).max(44);
        let [area] = Layout::horizontal([Constraint::Length(width)]).flex(ratatui::layout::Flex::Center).areas(frame.area());
        let [area] = Layout::vertical([Constraint::Length(others.len() as u16 + 4)]).flex(ratatui::layout::Flex::Center).areas(area);
        let mut lines: Vec<Line> = others
            .iter()
            .enumerate()
            .map(|(i, service)| {
                let mark = if chosen.contains(service) { "● " } else { "  " };
                // The line's style, not the text's own: that would hide the selected one.
                Line::from(format!("{mark}{service}")).style(if i == *at { marker(color(*service), true) } else { color(*service).into() })
            })
            .collect();
        lines.push(Line::default());
        lines.push(help);
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines).block(panel(tr("Convert to").into(), Color::White, true)), area);
    }
}

#[derive(Debug, PartialEq)]
enum Next {
    Stay,
    Quit,
    Do(What),
}

async fn open(service: Service, store: &Store) -> Loaded<'_> {
    let look = async {
        let Some(provider) = setup::try_saved(service, store).await? else { return Ok(None) };
        let provider: Arc<dyn Provider + '_> = Arc::from(provider);
        let mine = provider.playlists().await?;
        Ok(Some((provider, mine)))
    };
    Loaded::Service(service, look.await)
}

/// The library's own way first asks where the cursor is, which not every terminal answers.
fn clear() -> std::io::Result<()> {
    execute!(std::io::stdout(), terminal::Clear(terminal::ClearType::All))
}

fn moved(from: Option<usize>, by: isize, len: usize) -> Option<usize> {
    let last = len.checked_sub(1)?;
    Some((from.unwrap_or(0) as isize).saturating_add(by).clamp(0, last as isize) as usize)
}

fn color(service: Service) -> Color {
    let (r, g, b) = service.color();
    Color::Rgb(r, g, b)
}

fn panel(title: String, accent: Color, active: bool) -> Block<'static> {
    let edge = if active { Style::new().fg(accent) } else { Style::new().fg(Color::DarkGray) };
    let title = if title.is_empty() { String::new() } else { format!(" {title} ") };
    Block::bordered().border_type(BorderType::Rounded).border_style(edge).title(title).padding(Padding::horizontal(1))
}

fn marker(accent: Color, active: bool) -> Style {
    if active { Style::new().fg(Color::Black).bg(accent) } else { Style::new().fg(accent).add_modifier(Modifier::BOLD) }
}

fn keys(keys: &[(&str, &str)]) -> Line<'static> {
    let mut line = vec![Span::from(" ")];
    for (key, what) in keys {
        line.push(Span::from(find(key).unwrap_or(key).to_string()).bold());
        line.push(format!(" {}   ", find(what).unwrap_or(what)).dark_gray());
    }
    Line::from(line)
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    fn screen(browser: &mut Browser) -> String {
        let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
        terminal.draw(|f| browser.draw(f)).unwrap();
        terminal.backend().to_string()
    }

    fn press(browser: &mut Browser, keys: &str) -> Next {
        let mut last = Next::Stay;
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '^' => KeyCode::Esc,
                '>' => KeyCode::Right,
                c => KeyCode::Char(c),
            };
            last = browser.key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        last
    }

    #[test]
    fn looking_and_choosing() {
        let dir = std::env::temp_dir().join(format!("nullconvert-test-browse-{}", rand::random::<u64>()));
        let store = Store::at(dir.clone()).unwrap();
        let mut b = Browser::new(&store);
        assert!(screen(&mut b).contains("Loading your playlists"));
        assert_eq!(press(&mut b, "e"), Next::Do(What::Export));
        assert!(b.action(What::Export).is_none()); // nothing there yet

        let named = |id: &str, name: &str| Playlist { name: name.into(), owned: true, count: 3, ..Playlist::with_id(id) };
        let shelf = b.shelf();
        shelf.playlists = Some(vec![Playlist::liked(), named("a", "Road trip"), named("b", "Gym"), named("c", "Rainy road")]);
        shelf.list.select(Some(0));
        let song = |title: &str, gone| Track { title: title.into(), artists: vec!["Anna".into()], duration_ms: 65_000, gone, ..Track::default() };
        shelf.tracks.insert("a".into(), Ok((0..300).map(|i| song(&format!("Song {i}"), i == 1)).collect()));

        press(&mut b, "j");
        let seen = screen(&mut b);
        assert!(seen.contains("♥ Liked songs") && seen.contains("Road trip · 300 songs · 5 h 25 min"), "{seen}");
        assert!(seen.contains("Song 0") && seen.contains("1:05"));
        // Scrolling the songs keeps the cursor on screen.
        press(&mut b, ">");
        b.step(250);
        assert!(screen(&mut b).contains("Song 250"));
        press(&mut b, "^");

        // Search, pick both, and convert to two services.
        press(&mut b, "/road\na");
        let seen = screen(&mut b);
        assert!(!seen.contains("Gym") && seen.contains("2 picked"), "{seen}");
        press(&mut b, "c");
        assert!(screen(&mut b).contains("Convert to"));
        let Next::Do(what) = press(&mut b, " jj \n") else { panic!() };
        assert_eq!(what, What::Convert(vec![b.others()[0], b.others()[2]]));
        let action = b.action(what).unwrap();
        assert_eq!(action.playlists.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["a", "c"]);

        // Escape first clears the search, then quits.
        assert_eq!(press(&mut b, "^"), Next::Stay);
        assert_eq!(press(&mut b, "^"), Next::Quit);
        // Another service starts empty; a missing login offers to sign in.
        press(&mut b, "2");
        b.shelf().signed_out = true;
        assert!(screen(&mut b).contains("not signed in"));
        assert_eq!(press(&mut b, "\n"), Next::Do(What::Login));
        // Tiny windows don't crash.
        press(&mut b, "1");
        for (w, h) in [(1, 1), (12, 4), (30, 7)] {
            Terminal::new(TestBackend::new(w, h)).unwrap().draw(|f| b.draw(f)).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

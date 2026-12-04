//! Interactive view of the repository's local event log.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::cursor::{SetCursorStyle, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event as TerminalEvent, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use time::{Date, OffsetDateTime, UtcOffset};
use tokio::sync::Notify;

use crate::github::{GhCli, GithubClient, ResolvedRepository};
use crate::model::Event;
use crate::sqlite::{ListenerInfo, ListenerRegistration, Store};
use crate::{Error, STORE_READ_INTERVAL, now_millis};

const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const MAX_AUTHOR_WIDTH: u16 = 18;
const PREFIX_WIDTH: u16 = 10;
const ACTIVE_MILLIS: u64 = 300_000;
const BACKFILL_MILLIS: u64 = 24 * 60 * 60 * 1_000;
const NOTICE_DURATION: Duration = Duration::from_secs(4);
const PRESENCE_INTERVAL: Duration = Duration::from_millis(80);

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn terminal_active() -> bool {
    TERMINAL_ACTIVE.load(Ordering::Relaxed)
}

struct TerminalActivity;

impl TerminalActivity {
    fn enter() -> Self {
        TERMINAL_ACTIVE.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for TerminalActivity {
    fn drop(&mut self) {
        TERMINAL_ACTIVE.store(false, Ordering::Relaxed);
    }
}

struct TerminalGuard(Terminal<CrosstermBackend<Stdout>>);

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        let mut guard = Self(Terminal::new(CrosstermBackend::new(io::stdout()))?);
        enable_raw_mode()?;
        execute!(
            guard.0.backend_mut(),
            EnterAlternateScreen,
            EnableMouseCapture,
            SetCursorStyle::SteadyBlock
        )?;
        guard.0.clear()?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.0.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            SetCursorStyle::DefaultUserShape,
            Show
        );
    }
}

type Notice = RefCell<Option<(Instant, String)>>;

fn show_notice(notice: &Notice, message: impl Into<String>) {
    *notice.borrow_mut() = Some((Instant::now(), message.into()));
}

pub async fn run(poll_interval: Option<u64>, handle: Option<String>) -> Result<(), Error> {
    let _activity = TerminalActivity::enter();
    let root = crate::require_checkout().await?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("cg chat requires an interactive terminal on stdin and stdout".into());
    }
    let (repository, _) = GhCli::new().current_repository(None).await?;
    let store = crate::open_store().await?;
    let current_branch = crate::git::current_branch(&root).await;
    let branch = crate::git::branch_status(&root).await?;
    let channel = repository
        .name_with_owner
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let footer = format!(" · {} · github · {branch}", root.display());
    let mut handle =
        handle.unwrap_or_else(|| crate::nick::resolve(repository.viewer_login.as_deref()));
    let started_at = now_millis()?;
    let registration = store.register_listener(&repository.id, |reserved| {
        handle =
            crate::nick::disambiguate(&handle, None, current_branch.as_deref(), false, reserved);
        chat_listener(&handle, started_at)
    })?;
    let mut chat = Chat {
        repository: &repository,
        channel,
        footer: clean(&footer),
        author_width: author_width(&handle),
        handle,
        registration,
        started_at,
        events: Vec::new(),
        recent_agents: BTreeMap::new(),
        peers: Vec::new(),
        nicks: Vec::new(),
        composer: Composer::default(),
        ordinal: 0,
        scroll: 0,
        shown_scroll: 0,
        page: 1,
        timeline: Timeline::default(),
        top: None,
    };
    chat.append(store.recent_events(&repository.id, u64::MAX).await?);
    let first_seen = now_millis()? / 1_000 * 1_000;
    let request = Notify::new();
    let notice = Notice::default();
    let mut terminal = TerminalGuard::enter()?;
    tokio::select! {
        result = chat.interact(&mut terminal.0, &store, &request, &notice) => result,
        () = sync(&store, &repository, first_seen, poll_interval, &request, &notice) => Ok(()),
    }
}

fn chat_listener(handle: &str, started_at: u64) -> ListenerInfo {
    ListenerInfo {
        handle: Some(handle.to_owned()),
        kind: Some("chat".to_owned()),
        pull_request_id: None,
        pull_request_number: None,
        started_at,
    }
}

async fn sync(
    store: &Store,
    repository: &ResolvedRepository,
    first_seen: u64,
    poll_interval: Option<u64>,
    request: &Notify,
    notice: &Notice,
) {
    let github = GithubClient::new();
    let ready = Instant::now();
    let mut tick = tokio::time::interval(STORE_READ_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let manual = tokio::select! {
            biased;
            () = request.notified() => true,
            _ = tick.tick() => false,
        };
        // A manual sync bypasses the interval and still takes the shared import lock.
        let interval = if manual {
            0
        } else {
            crate::github_poll_interval(poll_interval, ready)
        };
        match crate::synchronize_github(
            store,
            &github,
            repository,
            first_seen,
            interval,
            BACKFILL_MILLIS,
        )
        .await
        {
            Ok(true) if manual => show_notice(notice, "Provider activity synchronized"),
            Ok(false) if manual => {
                show_notice(notice, "Provider synchronization already in progress")
            }
            Err(error) => show_notice(notice, format!("GitHub sync: {error}")),
            Ok(_) => {}
        }
    }
}

struct Chat<'a> {
    repository: &'a ResolvedRepository,
    channel: &'a str,
    footer: String,
    handle: String,
    registration: ListenerRegistration,
    started_at: u64,
    author_width: u16,
    events: Vec<ChatEntry>,
    recent_agents: BTreeMap<String, u64>,
    peers: Vec<String>,
    nicks: Vec<(String, bool)>,
    composer: Composer,
    ordinal: i64,
    scroll: usize,
    shown_scroll: usize,
    page: usize,
    timeline: Timeline,
    top: Option<(usize, Option<usize>)>,
}

fn event_order(event: &Event) -> (u64, uuid::Uuid) {
    (event.input.occurred_at, event.id)
}

enum ChatEntry {
    Event(Event),
    System {
        after: Option<(u64, uuid::Uuid)>,
        line: Line<'static>,
    },
}

impl ChatEntry {
    fn order(&self) -> Option<(u64, uuid::Uuid)> {
        match self {
            Self::Event(event) => Some(event_order(event)),
            Self::System { after, .. } => *after,
        }
    }

    fn time(&self) -> Option<OffsetDateTime> {
        match self {
            Self::Event(event) => timestamp(event),
            Self::System { .. } => None,
        }
    }
}

impl Chat<'_> {
    fn append(&mut self, mut events: Vec<(i64, Event)>) {
        events.sort_unstable_by_key(|(_, event)| event_order(event));
        for (ordinal, event) in events {
            if event.input.event.kind == "message.created"
                && event.input.actor["kind"] == "agent"
                && let Some(handle) = event.input.actor["handle"].as_str()
            {
                let last = self.recent_agents.entry(handle.to_owned()).or_default();
                *last = (*last).max(event.input.occurred_at);
            }
            self.ordinal = self.ordinal.max(ordinal);
            self.author_width = self.author_width.max(author_width(event_author(&event)));
            let order = Some(event_order(&event));
            let index = self.events.partition_point(|entry| entry.order() <= order);
            self.events.insert(index, ChatEntry::Event(event));
            self.timeline.entries.truncate(index);
            if let Some((top, _)) = &mut self.top
                && index <= *top
            {
                *top += 1;
            }
        }
    }

    fn refresh_nicks(&mut self, store: &Store) -> Result<bool, Error> {
        let now = now_millis()?;
        self.recent_agents
            .retain(|_, time| now.saturating_sub(*time) <= ACTIVE_MILLIS);
        let (chats, listeners): (Vec<_>, Vec<_>) = store
            .active_listeners(&self.repository.id)?
            .into_iter()
            .filter(|(id, _)| *id != self.registration.id())
            .map(|(_, info)| info)
            .partition(|info| info.kind.as_deref() == Some("chat"));
        let mut peers: Vec<_> = chats.into_iter().filter_map(|info| info.handle).collect();
        peers.sort_unstable();
        let mut reserved: BTreeSet<_> = listeners
            .iter()
            .filter_map(|listener| listener.handle.clone())
            .chain(std::iter::once(self.handle.clone()))
            .chain(peers.iter().cloned())
            .chain(self.recent_agents.keys().cloned())
            .collect();
        let mut active = BTreeSet::from([self.handle.clone()]);
        let mut display_handle = |handle: String| {
            if active.insert(handle.clone()) {
                handle
            } else {
                let display = crate::nick::numbered(&handle, &reserved);
                reserved.insert(display.clone());
                display
            }
        };
        let peers: Vec<_> = peers.into_iter().map(&mut display_handle).collect();
        let listener_count = listeners.len();
        let mut nicks = Vec::with_capacity(listener_count);
        for handle in listeners.into_iter().filter_map(|listener| listener.handle) {
            nicks.push((display_handle(handle), true));
        }
        for _ in nicks.len()..listener_count {
            let display = if reserved.contains("listener") {
                crate::nick::numbered("listener", &reserved)
            } else {
                "listener".to_owned()
            };
            reserved.insert(display.clone());
            nicks.push((display, true));
        }
        let recent: Vec<_> = self
            .recent_agents
            .keys()
            .filter(|handle| **handle != self.handle && !active.contains(handle.as_str()))
            .map(|handle| (handle.clone(), false))
            .collect();
        nicks.extend(recent);
        nicks.sort_unstable();
        let changed = peers != self.peers || nicks != self.nicks;
        self.peers = peers;
        self.nicks = nicks;
        Ok(changed)
    }

    fn members(&self) -> impl Iterator<Item = (&str, bool)> {
        std::iter::once((self.handle.as_str(), true))
            .chain(self.peers.iter().map(|handle| (handle.as_str(), true)))
            .chain(
                self.nicks
                    .iter()
                    .map(|(name, active)| (name.as_str(), *active)),
            )
    }

    async fn show_names(&mut self, store: &Store) -> Result<(), Error> {
        self.append(
            store
                .list_after(&self.repository.id, self.ordinal, i64::MAX as u64)
                .await?,
        );
        self.refresh_nicks(store)?;
        let count = 1 + self.peers.len() + self.nicks.len();
        let mut spans = vec![Span::styled(
            format!("Members (#{}, {count}): ", clean(self.channel)),
            DIM,
        )];
        for (index, (name, active)) in self.members().enumerate() {
            if index > 0 {
                spans.push(Span::raw(", "));
            }
            spans.push(nick_span(name, active));
        }
        self.events.push(ChatEntry::System {
            after: self.events.last().and_then(ChatEntry::order),
            line: Line::from(spans),
        });
        self.scroll = 0;
        Ok(())
    }

    async fn interact(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
        store: &Store,
        request: &Notify,
        notice: &Notice,
    ) -> Result<(), Error> {
        let mut read_store = Instant::now() - STORE_READ_INTERVAL;
        let mut read_presence = Instant::now() - PRESENCE_INTERVAL;
        let mut redraw = true;
        let mut shown_notice = None;
        loop {
            if read_store.elapsed() >= STORE_READ_INTERVAL {
                read_store = Instant::now();
                match store
                    .list_after(&self.repository.id, self.ordinal, 500)
                    .await
                {
                    Ok(events) => {
                        redraw |= !events.is_empty();
                        self.append(events);
                    }
                    Err(error) => show_notice(notice, error.to_string()),
                }
            }
            if read_presence.elapsed() >= PRESENCE_INTERVAL {
                read_presence = Instant::now();
                match self.refresh_nicks(store) {
                    Ok(changed) => redraw |= changed,
                    Err(error) => show_notice(notice, error.to_string()),
                }
            }
            {
                let current = notice.borrow();
                let visible = current
                    .as_ref()
                    .filter(|(when, _)| when.elapsed() < NOTICE_DURATION);
                if visible != shown_notice.as_ref() {
                    shown_notice = visible.cloned();
                    redraw = true;
                }
            }
            if redraw {
                let message = shown_notice.as_ref().map(|(_, message)| message.as_str());
                terminal.draw(|frame| self.draw(frame, message))?;
                redraw = false;
            }
            let delay = Duration::from_millis(16);
            if !event::poll(Duration::ZERO)? {
                tokio::time::sleep(delay).await;
                continue;
            }
            let key = match event::read()? {
                TerminalEvent::Key(key) => key,
                TerminalEvent::Mouse(mouse) => {
                    self.scroll = match mouse.kind {
                        MouseEventKind::ScrollUp => self.shown_scroll.saturating_add(3),
                        MouseEventKind::ScrollDown => self.shown_scroll.saturating_sub(3),
                        _ => continue,
                    };
                    redraw = true;
                    tokio::task::yield_now().await;
                    continue;
                }
                TerminalEvent::Resize(_, _) => {
                    redraw = true;
                    continue;
                }
                _ => continue,
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            redraw = true;
            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Up if !self.composer.menu() => {
                    self.scroll = self.shown_scroll.saturating_add(1);
                }
                KeyCode::Down if !self.composer.menu() => {
                    self.scroll = self.shown_scroll.saturating_sub(1);
                }
                KeyCode::PageUp => self.scroll = self.shown_scroll.saturating_add(self.page),
                KeyCode::PageDown => self.scroll = self.shown_scroll.saturating_sub(self.page),
                _ => match self.composer.key(key) {
                    ComposerAction::Names => {
                        if let Err(error) = self.show_names(store).await {
                            show_notice(notice, error.to_string());
                        }
                    }
                    ComposerAction::Sync => {
                        show_notice(notice, "Synchronizing provider activity…");
                        request.notify_one();
                    }
                    ComposerAction::Nick(handle) => {
                        if handle.is_empty() {
                            show_notice(notice, "Usage: /nick <handle>");
                        } else if let Err(error) = self.change_handle(store, handle) {
                            show_notice(notice, error.to_string());
                        } else {
                            self.composer = Composer::default();
                            match self.refresh_nicks(store) {
                                Ok(_) => {
                                    show_notice(notice, format!("Handle set to {}", self.handle))
                                }
                                Err(error) => show_notice(notice, error.to_string()),
                            }
                        }
                    }
                    ComposerAction::Send => {
                        let message = self.composer.text.clone();
                        let result = crate::append_message(
                            store,
                            &self.repository.id,
                            message,
                            None,
                            crate::local_actor(&self.handle),
                        )
                        .await;
                        match result {
                            Ok(_) => {
                                self.composer = Composer::default();
                                self.scroll = 0;
                            }
                            Err(error) => show_notice(notice, error.to_string()),
                        }
                    }
                    ComposerAction::None => {}
                },
            }
            tokio::task::yield_now().await;
        }
    }

    fn change_handle(&mut self, store: &Store, handle: String) -> Result<(), Error> {
        store.replace_listener(
            &self.repository.id,
            &mut self.registration,
            &chat_listener(&handle, self.started_at),
            || crate::nick::save(&handle),
        )?;
        self.author_width = self.author_width.max(author_width(&handle));
        self.handle = handle;
        Ok(())
    }

    fn draw(&mut self, frame: &mut Frame<'_>, notice: Option<&str>) {
        let area = frame.area();
        let [header, middle, notice_area, composer, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("corigin.dev", BOLD),
                Span::raw(format!(
                    " #{} · {}",
                    clean(self.channel),
                    clean(&self.repository.name_with_owner)
                )),
            ]))
            .style(Style::new().fg(Color::White).bg(Color::Blue)),
            header,
        );
        let timeline = if middle.width >= 80 {
            let [timeline, divider, nicklist] = Layout::horizontal([
                Constraint::Min(0),
                Constraint::Length(1),
                Constraint::Length(18),
            ])
            .areas(middle);
            let rule = vec![Line::styled("│", DIM); usize::from(divider.height)];
            frame.render_widget(Paragraph::new(rule), divider);
            let nicks: Vec<_> = self
                .members()
                .take(usize::from(nicklist.height))
                .map(|(name, active)| Line::from(vec![Span::raw(" "), nick_span(name, active)]))
                .collect();
            frame.render_widget(Paragraph::new(nicks), nicklist);
            timeline
        } else {
            middle
        };
        self.draw_timeline(frame, timeline);
        if let Some(message) = notice {
            frame.render_widget(Paragraph::new(clean(message)).style(DIM), notice_area);
        }
        self.composer.draw(frame, composer, self.channel);
        let commands = self.composer.commands();
        let menu_height = commands.clone().count() as u16;
        if menu_height > 0 && composer.y.saturating_sub(header.bottom()) >= menu_height {
            let menu = Rect::new(
                composer.x,
                composer.y - menu_height,
                composer.width.min(40),
                menu_height,
            );
            let lines: Vec<_> = commands
                .enumerate()
                .map(|(index, (name, description))| {
                    let style = if index == self.composer.selected {
                        Style::new().add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    Line::from(vec![
                        Span::styled(format!(" {name}"), BOLD),
                        Span::raw(format!("  {description}")),
                    ])
                    .style(style)
                })
                .collect();
            frame.render_widget(Clear, menu);
            frame.render_widget(Paragraph::new(lines), menu);
        }
        let count = self.nicks.len();
        let agents = format!("{count} {}", if count == 1 { "agent" } else { "agents" });
        let [location, status] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(agents.len() as u16)])
                .areas(footer);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("Local", BOLD),
                Span::styled(self.footer.as_str(), DIM),
            ])),
            location,
        );
        frame.render_widget(Paragraph::new(agents).style(DIM).right_aligned(), status);
    }

    fn draw_timeline(&mut self, frame: &mut Frame<'_>, area: Rect) {
        self.page = usize::from(area.height).max(1);
        if area.is_empty() {
            return;
        }
        if self.events.is_empty() {
            self.scroll = 0;
            self.shown_scroll = 0;
            frame.render_widget(
                Paragraph::new("No messages").style(DIM).centered(),
                Rect::new(area.x, area.y + area.height / 2, area.width, 1),
            );
            return;
        }
        let changed = self.timeline.update(area, self.author_width, &self.events);
        let rows = self.timeline.rows();
        let max_scroll = rows.saturating_sub(self.page);
        if changed
            && self.scroll > 0
            && let Some((index, offset)) = self.top
        {
            let top = if let Some(offset) = offset {
                let entry = &self.timeline.entries[index].1;
                self.timeline.start(index)
                    + usize::from(entry.date.is_some())
                    + offset.min(usize::from(entry.content_height) - 1)
            } else {
                // A backfilled event can take over the visible day's divider.
                let divider = self.timeline.entries[..=index]
                    .iter()
                    .rposition(|(_, entry)| entry.date.is_some())
                    .unwrap_or(index);
                self.timeline.start(divider)
            };
            let anchored_scroll = max_scroll.saturating_sub(top);
            self.scroll = if self.scroll >= self.shown_scroll {
                anchored_scroll.saturating_add(self.scroll - self.shown_scroll)
            } else {
                anchored_scroll.saturating_sub(self.shown_scroll - self.scroll)
            };
        }
        self.scroll = self.scroll.min(max_scroll);
        self.shown_scroll = self.scroll;
        let top = max_scroll - self.scroll;
        let first = self
            .timeline
            .entries
            .partition_point(|(end, _)| *end <= top);
        let offset = top - self.timeline.start(first);
        let divider_rows = usize::from(self.timeline.entries[first].1.date.is_some());
        self.top = Some((first, offset.checked_sub(divider_rows)));

        let mut y = area.y + self.page.saturating_sub(rows) as u16;
        let mut offset = offset as u16;
        for (_, entry) in &self.timeline.entries[first..] {
            let height = (entry.height() - offset).min(area.bottom() - y);
            entry.draw(
                frame,
                Rect::new(area.x, y, self.timeline.width, height),
                offset,
            );
            y += height;
            if y == area.bottom() {
                break;
            }
            offset = 0;
        }
        if self.timeline.width < area.width {
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .thumb_symbol("┃")
                .track_style(DIM)
                .thumb_style(DIM);
            let mut state = ScrollbarState::new(max_scroll + 1)
                .position(top)
                .viewport_content_length(self.page);
            frame.render_stateful_widget(scrollbar, area, &mut state);
        }
    }
}

#[derive(Default)]
struct Timeline {
    geometry: (u16, u16, u16),
    width: u16,
    entries: Vec<(usize, TimelineEntry)>,
}

impl Timeline {
    fn update(&mut self, area: Rect, author_width: u16, events: &[ChatEntry]) -> bool {
        let geometry = (area.width, area.height, author_width);
        if self.geometry != geometry {
            self.geometry = geometry;
            self.width = area.width;
            self.entries.clear();
        }
        if self.entries.len() == events.len() {
            return false;
        }
        self.extend(author_width, events);
        if self.width == area.width && self.width > 1 && self.rows() > usize::from(area.height) {
            self.width -= 1;
            self.entries.clear();
            self.extend(author_width, events);
        }
        true
    }

    fn extend(&mut self, author_width: u16, events: &[ChatEntry]) {
        let indent = (PREFIX_WIDTH + author_width).min(self.width / 2 + self.width / 4);
        let mut previous_date = events[..self.entries.len()]
            .iter()
            .rev()
            .find_map(ChatEntry::time)
            .map(OffsetDateTime::date);
        for event in &events[self.entries.len()..] {
            let entry = match event {
                ChatEntry::Event(event) => {
                    let time = timestamp(event);
                    let date = time.map(OffsetDateTime::date);
                    let divider = date.filter(|_| date != previous_date);
                    previous_date = date;
                    TimelineEntry::new(event, time, divider, indent, self.width - indent)
                }
                ChatEntry::System { line, .. } => TimelineEntry::system(line.clone(), self.width),
            };
            self.entries
                .push((self.rows() + usize::from(entry.height()), entry));
        }
    }

    fn rows(&self) -> usize {
        self.entries.last().map_or(0, |(end, _)| *end)
    }

    fn start(&self, index: usize) -> usize {
        index
            .checked_sub(1)
            .map_or(0, |previous| self.entries[previous].0)
    }
}

fn nick_span(name: &str, active: bool) -> Span<'static> {
    let (marker, color) = if active {
        ("●", Color::Green)
    } else {
        ("◐", Color::Yellow)
    };
    Span::styled(format!("{marker} {}", clean(name)), Style::new().fg(color))
}

#[derive(Default)]
struct Composer {
    text: String,
    cursor: usize,
    dismissed: bool,
    selected: usize,
}

const COMMANDS: [(&str, &str); 3] = [
    ("/names", "List active channel members"),
    ("/nick", "Change your display handle"),
    ("/sync", "Synchronize provider activity"),
];

enum ComposerAction {
    None,
    Send,
    Names,
    Sync,
    Nick(String),
}

impl Composer {
    fn commands(&self) -> impl Iterator<Item = (&'static str, &'static str)> + Clone + '_ {
        COMMANDS.into_iter().filter(|(name, _)| {
            !self.dismissed && self.text.starts_with('/') && name.starts_with(&self.text)
        })
    }

    fn menu(&self) -> bool {
        self.commands().next().is_some()
    }

    fn key(&mut self, key: KeyEvent) -> ComposerAction {
        let previous = self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        match key.code {
            KeyCode::Esc => self.dismissed = true,
            KeyCode::Tab | KeyCode::Enter => {
                let selection = self.commands().nth(self.selected);
                let immediate = selection
                    .map(|(name, _)| name)
                    .or_else(|| (key.code == KeyCode::Enter).then_some(self.text.as_str()));
                let action = match immediate {
                    Some("/names") => Some(ComposerAction::Names),
                    Some("/sync") => Some(ComposerAction::Sync),
                    _ => None,
                };
                if let Some(action) = action {
                    *self = Self::default();
                    return action;
                }
                match selection {
                    Some(("/nick", _)) => {
                        self.text = "/nick ".to_owned();
                        self.cursor = self.text.len();
                        self.selected = 0;
                    }
                    _ if key.code == KeyCode::Enter => {
                        let (command, argument) = self
                            .text
                            .split_once(char::is_whitespace)
                            .unwrap_or((&self.text, ""));
                        if command == "/nick" {
                            return ComposerAction::Nick(argument.trim().to_owned());
                        }
                        if !self.text.trim().is_empty() {
                            return ComposerAction::Send;
                        }
                    }
                    _ => {}
                }
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                let count = self.commands().count();
                self.selected = (self.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Left => self.cursor = previous,
            KeyCode::Right => {
                if let Some(next) = self.text[self.cursor..].chars().next() {
                    self.cursor += next.len_utf8();
                }
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.text.drain(previous..self.cursor);
                self.cursor = previous;
                self.dismissed = false;
                self.selected = 0;
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !character.is_control() =>
            {
                self.text.insert(self.cursor, character);
                self.cursor += character.len_utf8();
                self.dismissed = false;
                self.selected = 0;
            }
            _ => {}
        }
        ComposerAction::None
    }

    fn draw(&self, frame: &mut Frame<'_>, area: Rect, channel: &str) {
        if area.is_empty() {
            return;
        }
        let y = area.y + (area.height / 2);
        let width = usize::from(area.width);
        let style = Style::new().add_modifier(Modifier::REVERSED);
        frame.render_widget(Paragraph::new("").style(style), area);
        let before = &self.text[..self.cursor];
        let mut start = 0;
        let room = width.saturating_sub(3);
        while Span::raw(&before[start..]).width() > room {
            if let Some(character) = before[start..].chars().next() {
                start += character.len_utf8();
            }
        }
        let text = if self.text.is_empty() {
            Span::styled(format!("Message #{} · / commands", clean(channel)), DIM)
        } else {
            Span::raw(&self.text[start..])
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![Span::raw("› "), text])).style(style),
            Rect::new(area.x, y, area.width, 1),
        );
        let column = (2 + Span::raw(&before[start..]).width()).min(width - 1);
        frame.set_cursor_position((area.x + column as u16, y));
    }
}

struct TimelineEntry {
    date: Option<Line<'static>>,
    prefix: Line<'static>,
    content: Paragraph<'static>,
    content_width: u16,
    content_height: u16,
}

impl TimelineEntry {
    fn new(
        event: &Event,
        time: Option<OffsetDateTime>,
        date: Option<Date>,
        indent: u16,
        content_width: u16,
    ) -> Self {
        let clock = time.map_or_else(
            || "     ".to_owned(),
            |time| format!("{:02}:{:02}", time.hour(), time.minute()),
        );
        let author = clean(event_author(event));
        let author_style = match event.input.actor["kind"].as_str() {
            Some("member" | "local_user") => BOLD.fg(Color::Magenta),
            Some("agent") => BOLD.fg(Color::Cyan),
            _ => DIM,
        };
        let author_width = usize::from(indent.saturating_sub(PREFIX_WIDTH));
        let mut author = author.as_str();
        while Span::raw(author).width() > author_width {
            author = &author[..author
                .char_indices()
                .next_back()
                .map_or(0, |(index, _)| index)];
        }
        let padding = " ".repeat(author_width.saturating_sub(Span::raw(author).width()));
        let prefix = Line::from(vec![
            Span::styled(format!("{clock} {padding}<"), DIM),
            Span::styled(author.to_owned(), author_style),
            Span::styled(">  ", DIM),
        ]);
        let kind = event.input.event.kind.as_str();
        let payload = &event.input.event.payload;
        let mut lines = Vec::new();
        let body_text = if kind == "message.created" {
            payload["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["kind"] == "text")
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            let (description, style) = activity(kind, payload);
            lines.push(Line::styled(clean(&description), style));
            if kind.starts_with("repository.comment.") || kind.starts_with("repository.review.") {
                payload["body"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                String::new()
            }
        };
        if lines.is_empty() || !body_text.is_empty() {
            lines.extend(body_text.split('\n').map(|line| Line::raw(clean(line))));
        }
        Self::wrapped(
            date.map(|day| {
                Line::styled(
                    format!(
                        "{}, {} {}, {}",
                        day.weekday(),
                        day.month(),
                        day.day(),
                        day.year()
                    ),
                    DIM,
                )
                .centered()
            }),
            prefix,
            Paragraph::new(lines),
            content_width,
        )
    }

    fn system(line: Line<'static>, width: u16) -> Self {
        Self::wrapped(None, Line::default(), Paragraph::new(line), width)
    }

    fn wrapped(
        date: Option<Line<'static>>,
        prefix: Line<'static>,
        content: Paragraph<'static>,
        content_width: u16,
    ) -> Self {
        let content = content.wrap(Wrap { trim: true });
        let content_height = content
            .line_count(content_width.max(1))
            .clamp(1, usize::from(u16::MAX - 1)) as u16;
        Self {
            date,
            prefix,
            content,
            content_width,
            content_height,
        }
    }

    fn height(&self) -> u16 {
        u16::from(self.date.is_some()) + self.content_height
    }

    fn draw(&self, frame: &mut Frame<'_>, mut area: Rect, mut offset: u16) {
        if let Some(date) = &self.date {
            if offset == 0 {
                frame.render_widget(Paragraph::new(date.clone()), Rect { height: 1, ..area });
                area.y += 1;
                area.height -= 1;
            } else {
                offset -= 1;
            }
        }
        if area.height == 0 {
            return;
        }
        if offset == 0 {
            frame.render_widget(
                Paragraph::new(self.prefix.clone()),
                Rect {
                    width: area.width - self.content_width,
                    height: 1,
                    ..area
                },
            );
        }
        frame.render_widget(
            self.content.clone().scroll((offset, 0)),
            Rect {
                x: area.right() - self.content_width,
                width: self.content_width,
                ..area
            },
        );
    }
}

fn event_author(event: &Event) -> &str {
    ["handle", "login", "name", "id"]
        .into_iter()
        .find_map(|key| event.input.actor[key].as_str())
        .unwrap_or_default()
}

fn author_width(author: &str) -> u16 {
    Span::raw(clean(author))
        .width()
        .min(usize::from(MAX_AUTHOR_WIDTH)) as u16
}

fn timestamp(event: &Event) -> Option<OffsetDateTime> {
    let utc =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(event.input.occurred_at) * 1_000_000)
            .ok()?;
    let local = UtcOffset::local_offset_at(utc)
        .ok()
        .and_then(|offset| utc.checked_to_offset(offset));
    Some(local.unwrap_or(utc))
}

fn activity(kind: &str, payload: &Value) -> (String, Style) {
    let proposal = [
        &payload["change_proposal"],
        &payload["target"]["change_proposal"],
        &payload["target"]["review_thread"]["change_proposal"],
    ]
    .into_iter()
    .find(|proposal| !proposal.is_null());
    let pr = proposal
        .and_then(|proposal| proposal["number"].as_u64())
        .map_or_else(String::new, |number| format!(" #{number}"));
    let title = proposal
        .and_then(|proposal| proposal["title"].as_str())
        .unwrap_or_default();
    let (description, color) = match kind {
        "repository.change_proposal.updated" => {
            if let (Some(previous), Some(head)) = (
                payload["previous_head_oid"].as_str(),
                payload["head"]["oid"].as_str(),
            ) {
                let previous: String = previous.chars().take(7).collect();
                let head: String = head.chars().take(7).collect();
                (
                    format!("* updated PR{pr} · {previous} -> {head}"),
                    Color::Yellow,
                )
            } else {
                (format!("* updated PR{pr} · {title}"), Color::Reset)
            }
        }
        "repository.change_proposal.created" => {
            (format!("* opened PR{pr} · {title}"), Color::Green)
        }
        "repository.change_proposal.reopened" => {
            (format!("* reopened PR{pr} · {title}"), Color::Green)
        }
        "repository.change_proposal.closed" => (format!("* closed PR{pr} · {title}"), Color::Red),
        "repository.change_proposal.merged" => (format!("* merged PR{pr} · {title}"), Color::Green),
        "repository.comment.created" | "repository.comment.edited" => {
            let mut location = payload["location"]["path"]
                .as_str()
                .map_or_else(String::new, |path| format!(" · {path}"));
            if !location.is_empty()
                && let Some(line) = payload["location"]["line"].as_i64()
            {
                location.push(':');
                location.push_str(&line.to_string());
            }
            let verb = if kind.ends_with(".edited") {
                "edited a comment on"
            } else {
                "commented on"
            };
            (format!("* {verb} PR{pr}{location}"), Color::Reset)
        }
        "repository.review.submitted"
        | "repository.review.edited"
        | "repository.review.dismissed" => {
            let (verb, color) = match (kind, payload["decision"].as_str()) {
                ("repository.review.edited", _) => ("edited a review on", Color::Reset),
                ("repository.review.dismissed", _) | (_, Some("dismissed")) => {
                    ("dismissed a review on", Color::Reset)
                }
                (_, Some("approved")) => ("approved", Color::Green),
                (_, Some("changes_requested")) => ("requested changes on", Color::Yellow),
                _ => ("reviewed", Color::Reset),
            };
            (format!("* {verb} PR{pr}"), color)
        }
        "repository.check.started" | "repository.check.completed" => {
            let result = payload["result"].as_str();
            let (marker, color) = match result {
                Some("success") => ("✓", Color::Green),
                Some("failure" | "startup_failure" | "timed_out" | "error") => ("✕", Color::Red),
                Some("action_required" | "cancelled" | "stale") => ("!", Color::Yellow),
                _ => ("*", Color::Reset),
            };
            let name = payload["name"].as_str().unwrap_or_default();
            let status = result.unwrap_or(if kind.ends_with(".started") {
                "started"
            } else {
                "completed"
            });
            (format!("{marker} {name} · {status} · PR{pr}"), color)
        }
        _ => (kind.to_owned(), Color::Reset),
    };
    (
        description,
        if color == Color::Reset {
            DIM
        } else {
            Style::new().fg(color)
        },
    )
}

fn clean(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

//! Startup and runtime terminal-background queries using the crossterm reader.
//!
//! Never run colorsaurus once an event reader exists: two stdin readers race
//! and a color report can become composer input. Crossterm 0.29 decodes OSC
//! reports as Alt+] / ordinary characters / Alt+\\ (or Ctrl+G). Intercept them
//! before *any* picker, shortcut, or composer sees them. The async reader and
//! synchronous burst drains share this filter, just like crossterm's reader.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use futures::Stream;
use jcode_tui_style::ThemeMode;
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

const QUERY_INTERVAL: Duration = Duration::from_secs(5);
/// Query cadence once the terminal reported FocusLost. Regaining focus queries
/// immediately, so a background pane only needs an occasional refresh. Dozens
/// of parked clients each asking the terminal every five seconds also woke the
/// terminal emulator for every one of them.
const UNFOCUSED_QUERY_INTERVAL: Duration = Duration::from_secs(60);
/// A client with no user input for this long is treated like a background
/// pane for query cadence. Focus reports alone are not enough: a terminal may
/// not send them, and a client that missed FocusLost believes it is focused
/// forever. Each query also costs a reply that wakes the input thread and the
/// event loop, which measured about one wakeup a second per parked client.
const INPUT_IDLE_AFTER: Duration = Duration::from_secs(60);
/// How often to re-check whether runtime queries became enabled (config
/// change) when nothing else needs the timer.
const DISABLED_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const PREFIX_TIMEOUT: Duration = Duration::from_millis(250);
const REPORT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPORT_LEN: usize = 40;
const MAX_PROGRAM_STATUS_REPORT_LEN: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Background,
    ProgramStatus,
}

fn report_kind(body: &str) -> Option<ReportKind> {
    if body.starts_with("11;rgb:") || body.starts_with("11;rgba:") {
        Some(ReportKind::Background)
    } else if super::program_status::is_reply_body(body) {
        Some(ReportKind::ProgramStatus)
    } else {
        None
    }
}

fn report_prefix_matches(body: &str) -> bool {
    "11;rgb:".starts_with(body) || "11;rgba:".starts_with(body) || "7501;?".starts_with(body)
}

static THEME_REDRAW_PENDING: AtomicBool = AtomicBool::new(false);

pub(super) fn theme_redraw_pending() -> bool {
    THEME_REDRAW_PENDING.load(Ordering::Relaxed)
}

pub(super) fn take_theme_redraw() -> bool {
    THEME_REDRAW_PENDING.swap(false, Ordering::Relaxed)
}

#[derive(Default)]
struct ColorReports {
    held: Vec<Event>,
    body: String,
    started: Option<Instant>,
    ready: VecDeque<Event>,
    mode: Option<ThemeMode>,
    program_status_reply: bool,
    expecting_until: Option<Instant>,
    program_status_expect_until: Option<Instant>,
    split_escape: bool,
}

impl ColorReports {
    fn recognized(&self) -> bool {
        report_kind(&self.body).is_some()
    }

    fn take_program_status_reply(&mut self) -> bool {
        std::mem::take(&mut self.program_status_reply)
    }

    fn finish_report(&mut self) {
        match report_kind(&self.body) {
            Some(ReportKind::Background) => {
                self.mode = parse_background_report(&self.body);
                self.expecting_until = None;
            }
            Some(ReportKind::ProgramStatus) => {
                self.program_status_reply = true;
                self.program_status_expect_until = None;
            }
            None => {}
        }
        self.reset(false);
    }

    fn expect_program_status_reply_at(&mut self, now: Instant) {
        self.program_status_expect_until = Some(now + REPORT_TIMEOUT);
    }

    fn reply_expected(&self, now: Instant) -> bool {
        self.expecting_until.is_some_and(|until| now < until)
            || self
                .program_status_expect_until
                .is_some_and(|until| now < until)
    }

    fn reset(&mut self, replay: bool) {
        if replay {
            self.ready.extend(self.held.drain(..));
        } else {
            self.held.clear();
        }
        self.body.clear();
        self.started = None;
        self.split_escape = false;
    }

    /// When the in-flight report (if any) must be expired.
    fn deadline(&self) -> Option<Instant> {
        let timeout = if self.recognized() {
            REPORT_TIMEOUT
        } else {
            PREFIX_TIMEOUT
        };
        self.started.map(|started| started + timeout)
    }

    fn expire(&mut self, now: Instant) {
        if self
            .program_status_expect_until
            .is_some_and(|until| now >= until)
        {
            self.program_status_expect_until = None;
        }
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            // Replay an ordinary Alt+] chord, but never replay half a report.
            self.reset(!self.recognized());
        }
    }

    fn push(&mut self, event: Event, now: Instant) {
        self.expire(now);
        let Event::Key(key) = &event else {
            if !self.recognized() {
                self.reset(true);
            }
            self.ready.push_back(event);
            return;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            self.ready.push_back(event);
            return;
        }
        // A read ending exactly after ESC makes crossterm emit a bare Escape
        // key rather than an Alt chord. Reassemble only an expected query's
        // introducer, or the terminator of a report already being consumed.
        if self.split_escape {
            let plain = key.modifiers.is_empty();
            if self.body.is_empty() && key.code == KeyCode::Char(']') && plain {
                self.split_escape = false;
                self.held.push(event);
                return;
            }
            if self.recognized() && key.code == KeyCode::Char('\\') && plain {
                self.finish_report();
                return;
            }
            if self.recognized() {
                let escape = self.held.pop();
                self.reset(false);
                if let Some(escape) = escape {
                    self.ready.push_back(escape);
                }
            } else {
                self.reset(true);
            }
        }
        if key.code == KeyCode::Esc
            && key.modifiers.is_empty()
            && (self.recognized() || (self.started.is_none() && self.reply_expected(now)))
        {
            self.started.get_or_insert(now);
            self.split_escape = true;
            self.held.push(event);
            return;
        }
        if key.code == KeyCode::Char(']') && key.modifiers == KeyModifiers::ALT {
            self.reset(!self.recognized());
            self.started = Some(now);
            self.held.push(event);
            return;
        }
        if self.started.is_none() {
            self.ready.push_back(event);
            return;
        }
        let terminator = (key.code == KeyCode::Char('\\') && key.modifiers == KeyModifiers::ALT)
            || (key.code == KeyCode::Char('g') && key.modifiers == KeyModifiers::CONTROL);
        if terminator && self.recognized() {
            self.finish_report();
            return;
        }
        if let KeyCode::Char(ch) = key.code
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
            && ch.is_ascii()
        {
            self.body.push(ch);
            self.held.push(event);
            let kind = report_kind(&self.body);
            let prefix = report_prefix_matches(&self.body);
            let limit = if kind == Some(ReportKind::ProgramStatus) {
                MAX_PROGRAM_STATUS_REPORT_LEN
            } else {
                MAX_REPORT_LEN
            };
            if self.body.len() > limit || (kind.is_none() && !prefix) {
                self.reset(kind.is_none());
            }
        } else {
            self.reset(!self.recognized());
            self.ready.push_back(event);
        }
    }
}

fn parse_background_report(body: &str) -> Option<ThemeMode> {
    let (rgb, count) = if let Some(rgb) = body.strip_prefix("11;rgb:") {
        (rgb, 3)
    } else {
        (body.strip_prefix("11;rgba:")?, 4)
    };
    let components: Vec<_> = rgb.split('/').collect();
    if components.len() != count {
        return None;
    }
    let mut channels = Vec::with_capacity(count);
    for component in components {
        if !(1..=4).contains(&component.len()) || !component.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let value = match u32::from_str_radix(component, 16) {
            Ok(value) => value,
            Err(error) => {
                crate::logging::debug(&format!("Invalid terminal color component: {error}"));
                return None;
            }
        };
        let max = (1u32 << (component.len() * 4)) - 1;
        channels.push((value * u32::from(u16::MAX) / max) as u16);
    }
    let background = terminal_colorsaurus::Color::rgb(channels[0], channels[1], channels[2]);
    Some(if background.perceived_lightness() > 0.5 {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    })
}

#[derive(Default)]
struct RuntimeTheme {
    reports: ColorReports,
    last_query: Option<Instant>,
    cache_query_at: Option<Instant>,
    /// Result of the last `runtime_queries_enabled` check, so computing the
    /// next wake does not repeat its isatty/env probes on every poll.
    queries_enabled: bool,
    /// True once the terminal reported FocusLost. Terminals without focus
    /// reporting never send it, so they keep the focused cadence.
    unfocused: bool,
    /// When the last user event was delivered. Color reports never count.
    last_input: Option<Instant>,
}

impl RuntimeTheme {
    fn push_event(&mut self, event: Event) {
        let now = Instant::now();
        self.note_focus(&event);
        if event == Event::FocusGained {
            query_if_due(self, now, true);
        }
        self.reports.push(event, now);
        if self.reports.take_program_status_reply() {
            super::program_status::mark_supported();
        }
    }

    /// Stop at the first input or complete reply. Neither is removed from
    /// the filter here, so priming the first frame never consumes a key.
    fn read_available(&mut self) -> io::Result<()> {
        for _ in 0..64 {
            if !self.reports.ready.is_empty()
                || self.reports.mode.is_some()
                || !crossterm::event::poll(Duration::ZERO)?
            {
                break;
            }
            self.push_event(crossterm::event::read()?);
        }
        Ok(())
    }

    fn apply_background(&mut self) -> bool {
        if let Some(mode) = self.reports.mode.take()
            && super::theme_detect::auto_theme_enabled()
            && mode != jcode_tui_style::theme_mode()
        {
            jcode_tui_style::set_theme_mode(mode);
            return true;
        }
        false
    }

    fn note_focus(&mut self, event: &Event) {
        match event {
            Event::FocusGained => self.unfocused = false,
            Event::FocusLost => self.unfocused = true,
            _ => {}
        }
    }

    fn note_input(&mut self, event: &Event, now: Instant) {
        if *event != Event::FocusLost {
            self.last_input = Some(now);
        }
    }

    fn timer_query_interval(&self, now: Instant) -> Duration {
        let input_idle = self
            .last_input
            .is_none_or(|at| now.saturating_duration_since(at) >= INPUT_IDLE_AFTER);
        if self.unfocused || input_idle {
            UNFOCUSED_QUERY_INTERVAL
        } else {
            QUERY_INTERVAL
        }
    }

    /// Earliest instant the timer has work to do: expire a held report, read
    /// the tmux cache, or send the next periodic query. An idle client used to
    /// tick every 250ms forever just in case one of these was pending.
    fn next_wake(&self, now: Instant) -> Instant {
        let mut at = now + DISABLED_RECHECK_INTERVAL;
        if let Some(deadline) = self.reports.deadline() {
            at = at.min(deadline);
        }
        if let Some(cache_query_at) = self.cache_query_at {
            at = at.min(cache_query_at);
        }
        if self.queries_enabled {
            at = at.min(
                self.last_query
                    .map_or(now, |last| last + self.timer_query_interval(now)),
            );
        }
        at
    }
}

fn runtime() -> &'static Mutex<RuntimeTheme> {
    static RUNTIME: OnceLock<Mutex<RuntimeTheme>> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Mutex::new(RuntimeTheme {
            // A re-executed background client stays on the slow query cadence.
            unfocused: !crate::tui::focus_carryover::initial_focus(),
            ..RuntimeTheme::default()
        })
    })
}

fn background_query(passthrough: bool) -> &'static [u8] {
    if passthrough {
        // tmux caches ordinary OSC 11 replies at attachment. Ask the outer
        // terminal directly, doubling ESC bytes inside its DCS envelope.
        b"\x1bPtmux;\x1b\x1b]11;?\x1b\x1b\\\x1b\\"
    } else {
        b"\x1b]11;?\x1b\\"
    }
}

fn tmux_passthrough_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let term = jcode_env::var_os("TERM")
            .map_or_else(String::new, |value| value.to_string_lossy().into_owned());
        if jcode_env::var_os("TMUX").is_none()
            || !(term.starts_with("tmux") || term.starts_with("screen"))
        {
            return false;
        }
        use std::process::Stdio;
        let Ok(mut child) = jcode_env::command("tmux")
            .args(["show-options", "-Apv", "allow-passthrough"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        // Only once per TUI, bounded so a broken/missing mux cannot stall input.
        let deadline = Instant::now() + Duration::from_millis(150);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    return child
                        .wait_with_output()
                        .is_ok_and(|output| matches!(output.stdout.trim_ascii(), b"on" | b"all"));
                }
                Ok(Some(_)) => return false,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => {
                    if let Err(error) = child.kill() {
                        crate::logging::debug(&format!("Failed to stop tmux probe: {error}"));
                    }
                    if let Err(error) = child.wait() {
                        crate::logging::debug(&format!("Failed to reap tmux probe: {error}"));
                    }
                    return false;
                }
            }
        }
    })
}

pub(super) fn expect_program_status_reply() {
    let now = Instant::now();
    runtime()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .reports
        .expect_program_status_reply_at(now);
}

/// Overlap the OSC round trip with app setup, never a separate stdin reader.
pub(super) fn request_initial_theme() {
    if !super::theme_detect::runtime_queries_enabled() {
        return;
    }
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    let now = Instant::now();
    // Ask tmux for its cached color now. Leave the live passthrough check
    // (which may launch a subprocess) to the regular event loop.
    if !super::inside_tmux() {
        state.last_query = Some(now);
    }
    write_background_query(&mut state, now, false);
}

fn query_if_due(state: &mut RuntimeTheme, now: Instant, focused: bool) {
    state.queries_enabled = super::theme_detect::runtime_queries_enabled();
    if !state.queries_enabled {
        return;
    }
    if state.cache_query_at.is_some_and(|at| now >= at) {
        state.cache_query_at = None;
        // tmux consumes outer-terminal color replies to update its cache.
        // Read that refreshed cache on the next timer tick, without blocking
        // the input stream or competing for stdin.
        write_background_query(state, now, false);
        return;
    }
    let interval = if focused {
        Duration::from_secs(1)
    } else {
        state.timer_query_interval(now)
    };
    if state
        .last_query
        .is_some_and(|last| now.duration_since(last) < interval)
    {
        return;
    }
    state.last_query = Some(now);
    let passthrough = tmux_passthrough_enabled();
    if passthrough {
        state.cache_query_at = Some(now + PREFIX_TIMEOUT);
    }
    write_background_query(state, now, passthrough);
}

fn write_background_query(state: &mut RuntimeTheme, now: Instant, passthrough: bool) {
    // Query only the background. No stdin read and no blocking response wait.
    let query = background_query(passthrough);
    let mut stdout = io::stdout().lock();
    if stdout
        .write_all(query)
        .and_then(|()| stdout.flush())
        .is_ok()
    {
        state.reports.expecting_until = Some(now + REPORT_TIMEOUT);
    }
}

fn take_event(state: &mut RuntimeTheme) -> Option<Event> {
    if state.apply_background() {
        THEME_REDRAW_PENDING.store(true, Ordering::Relaxed);
        // Reuse the existing resize invalidation/redraw path without inventing
        // a keypress or changing focus state. The actual dimensions stay intact.
        if let Ok((width, height)) = crossterm::terminal::size() {
            return Some(Event::Resize(width, height));
        }
    }
    let event = state.reports.ready.pop_front()?;
    state.note_input(&event, Instant::now());
    Some(event)
}

/// Nonblocking burst drain with the same report filter as [`EventStream`].
/// Returning None means there is currently no user event, even if report bytes
/// were consumed. The async reader will deliver any remaining report/replay.
pub(super) fn try_read() -> io::Result<Option<Event>> {
    let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
    state.read_available()?;
    Ok(take_event(&mut state))
}

/// Crossterm's event stream, with nonblocking periodic OSC 11 queries and report
/// filtering. The timer is polled even during LLM output and tool execution.
pub(super) struct EventStream {
    inner: crossterm::event::EventStream,
    tick: Pin<Box<tokio::time::Sleep>>,
    /// Deadline `tick` is currently armed for.
    armed: Instant,
}

impl EventStream {
    pub(super) fn new() -> Self {
        // Use a prompt reply for the first frame without delaying a silent
        // terminal. A partial reply or queued paste stays in the same filter.
        let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        if state.reports.expecting_until.is_some()
            || state
                .reports
                .program_status_expect_until
                .is_some_and(|until| now < until)
        {
            if let Err(error) = state.read_available() {
                crate::logging::debug(&format!("Initial terminal event poll failed: {error}"));
            }
            state.apply_background();
        }
        drop(state);
        Self {
            inner: crossterm::event::EventStream::new(),
            tick: Box::pin(tokio::time::sleep(Duration::ZERO)),
            armed: Instant::now(),
        }
    }

    /// Arm the timer for the next instant it has work. `fired` re-arms
    /// unconditionally. Otherwise the timer only moves earlier (a report just
    /// started being held), so an armed deadline is not reset on every poll.
    fn rearm(&mut self, state: &RuntimeTheme, fired: bool, cx: &mut Context<'_>) {
        let now = Instant::now();
        let want = state.next_wake(now);
        if !fired && want >= self.armed {
            return;
        }
        self.armed = want;
        self.tick
            .as_mut()
            .reset(tokio::time::Instant::from_std(want));
        if self.tick.as_mut().poll(cx).is_ready() {
            cx.waker().wake_by_ref();
        }
    }

    fn poll_events(
        &mut self,
        state: &mut RuntimeTheme,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Event>>> {
        if let Some(event) = take_event(state) {
            return Poll::Ready(Some(Ok(event)));
        }
        // Bound the work per poll while draining the key-shaped color report.
        for _ in 0..64 {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(event))) => {
                    state.push_event(event);
                    if let Some(event) = take_event(state) {
                        return Poll::Ready(Some(Ok(event)));
                    }
                }
                other => return other,
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

impl Stream for EventStream {
    type Item = io::Result<Event>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        let mut state = runtime().lock().unwrap_or_else(|error| error.into_inner());
        // Poll the timer first so a continuously-ready stream of input cannot
        // starve a theme refresh. It only writes a tiny query every five seconds.
        let fired = this.tick.as_mut().poll(cx).is_ready();
        if fired {
            let now = Instant::now();
            state.reports.expire(now);
            query_if_due(&mut state, now, false);
        }
        let result = this.poll_events(&mut state, cx);
        // Arm after draining input: a report that just started being held needs
        // its expiry timer, and a query just sent moves the next one out.
        this.rearm(&state, fired, cx);
        result
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn background_queries_bypass_tmux_cache_only_with_passthrough() {
        assert_eq!(super::background_query(false), b"\x1b]11;?\x1b\\");
        assert_eq!(
            super::background_query(true),
            b"\x1bPtmux;\x1b\x1b]11;?\x1b\x1b\\\x1b\\"
        );
    }
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn idle_timer_sleeps_until_the_next_query_instead_of_polling() {
        let now = Instant::now();
        let mut state = RuntimeTheme::default();
        // Queries disabled and nothing held: only the slow enablement recheck.
        assert_eq!(state.next_wake(now), now + DISABLED_RECHECK_INTERVAL);

        state.queries_enabled = true;
        assert_eq!(state.next_wake(now), now, "first query is due at once");
        state.last_query = Some(now);
        // No user input yet: a parked client keeps the slow cadence even if it
        // believes it is focused.
        assert_eq!(state.next_wake(now), now + UNFOCUSED_QUERY_INTERVAL);
        state.note_input(&key('x', KeyModifiers::NONE), now);
        assert_eq!(state.next_wake(now), now + QUERY_INTERVAL);
        assert!(QUERY_INTERVAL > PREFIX_TIMEOUT * 4);
        // Input went quiet: back to the slow cadence. Typing again makes the
        // overdue query due at once.
        let later = now + INPUT_IDLE_AFTER;
        assert_eq!(state.next_wake(later), now + UNFOCUSED_QUERY_INTERVAL);
        state.note_input(&key('x', KeyModifiers::NONE), later);
        assert_eq!(state.next_wake(later), now + QUERY_INTERVAL);
        state.note_input(&Event::FocusLost, later + INPUT_IDLE_AFTER);
        assert_eq!(state.last_input, Some(later), "losing focus is not input");
        state.note_input(&key('x', KeyModifiers::NONE), now);

        state.note_focus(&Event::FocusLost);
        assert_eq!(state.next_wake(now), now + UNFOCUSED_QUERY_INTERVAL);
        state.note_focus(&Event::FocusGained);
        assert_eq!(state.next_wake(now), now + QUERY_INTERVAL);
    }

    #[test]
    fn held_report_and_tmux_cache_read_pull_the_timer_in() {
        let now = Instant::now();
        let mut state = RuntimeTheme {
            queries_enabled: true,
            last_query: Some(now),
            last_input: Some(now),
            ..RuntimeTheme::default()
        };
        // An Alt+] chord is held as a possible report prefix and must be
        // replayed after PREFIX_TIMEOUT even if no further input arrives.
        state.reports.push(key(']', KeyModifiers::ALT), now);
        assert_eq!(state.next_wake(now), now + PREFIX_TIMEOUT);
        state.reports.expire(now + PREFIX_TIMEOUT);
        assert_eq!(state.reports.ready.len(), 1);
        assert_eq!(state.next_wake(now), now + QUERY_INTERVAL);

        state.cache_query_at = Some(now + Duration::from_millis(100));
        assert_eq!(state.next_wake(now), now + Duration::from_millis(100));
    }

    fn key(ch: char, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(ch), modifiers))
    }

    fn report(filter: &mut ColorReports, body: &str, bel: bool, now: Instant) {
        filter.push(key(']', KeyModifiers::ALT), now);
        for ch in body.chars() {
            filter.push(key(ch, KeyModifiers::NONE), now);
        }
        filter.push(
            if bel {
                key('g', KeyModifiers::CONTROL)
            } else {
                key('\\', KeyModifiers::ALT)
            },
            now,
        );
    }

    #[test]
    fn osc_reports_switch_both_directions_without_becoming_input() {
        let mut filter = ColorReports::default();
        let now = Instant::now();
        report(&mut filter, "11;rgb:ffff/ffff/ffff", false, now);
        assert_eq!(filter.mode.take(), Some(ThemeMode::Light));
        assert!(filter.ready.is_empty());
        report(&mut filter, "11;rgb:00/00/00", true, now);
        assert_eq!(filter.mode.take(), Some(ThemeMode::Dark));
        assert!(filter.ready.is_empty());
    }

    #[test]
    fn ordinary_alt_chords_and_pastes_survive() {
        let mut filter = ColorReports::default();
        let now = Instant::now();
        let events = [
            key(']', KeyModifiers::ALT),
            key('x', KeyModifiers::NONE),
            Event::Paste("11;rgb:ff/ff/ff".into()),
        ];
        for event in &events {
            filter.push(event.clone(), now);
        }
        assert_eq!(filter.ready.into_iter().collect::<Vec<_>>(), events);
        assert_eq!(filter.mode, None);
    }

    #[test]
    fn missing_split_escape_recovers_without_losing_next_key() {
        let now = Instant::now();
        let mut filter = ColorReports {
            body: "11;rgb:".into(),
            started: Some(now),
            split_escape: true,
            ..ColorReports::default()
        };
        let input = key('x', KeyModifiers::NONE);
        filter.push(input.clone(), now);
        assert_eq!(filter.ready.into_iter().collect::<Vec<_>>(), vec![input]);
        assert_eq!(filter.mode, None);
    }

    #[test]
    fn fragmented_report_is_held_until_terminator() {
        let mut filter = ColorReports::default();
        let now = Instant::now();
        filter.push(key(']', KeyModifiers::ALT), now);
        for (i, ch) in "11;rgb:ffff/ffff/ffff".chars().enumerate() {
            filter.push(
                key(ch, KeyModifiers::NONE),
                now + Duration::from_millis(i as u64 * 10),
            );
            assert!(filter.ready.is_empty());
            assert_eq!(filter.mode, None);
        }
        filter.push(
            key('\\', KeyModifiers::ALT),
            now + Duration::from_millis(230),
        );
        assert_eq!(filter.mode, Some(ThemeMode::Light));
    }

    #[test]
    fn reassembles_split_escape_introducer_and_terminator() {
        let now = Instant::now();
        let mut filter = ColorReports {
            expecting_until: Some(now + REPORT_TIMEOUT),
            ..ColorReports::default()
        };
        let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        filter.push(escape.clone(), now);
        filter.push(
            key(']', KeyModifiers::NONE),
            now + Duration::from_millis(20),
        );
        for ch in "11;rgb:ffff/ffff/ffff".chars() {
            filter.push(key(ch, KeyModifiers::NONE), now + Duration::from_millis(40));
        }
        filter.push(escape, now + Duration::from_millis(60));
        filter.push(
            key('\\', KeyModifiers::NONE),
            now + Duration::from_millis(80),
        );
        assert_eq!(filter.mode, Some(ThemeMode::Light));
        assert!(filter.ready.is_empty());
        assert!(filter.expecting_until.is_none());
    }

    #[test]
    fn genuine_escape_is_replayed_and_is_not_delayed_outside_a_query() {
        let now = Instant::now();
        let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let mut filter = ColorReports::default();
        filter.push(escape.clone(), now);
        assert_eq!(filter.ready.pop_front(), Some(escape.clone()));
        filter.expecting_until = Some(now + REPORT_TIMEOUT);
        filter.push(escape.clone(), now);
        filter.expire(now + PREFIX_TIMEOUT);
        assert_eq!(filter.ready.pop_front(), Some(escape.clone()));
        filter.push(escape.clone(), now);
        filter.push(
            key('x', KeyModifiers::NONE),
            now + Duration::from_millis(20),
        );
        assert_eq!(filter.ready.pop_front(), Some(escape));
        assert_eq!(filter.ready.pop_front(), Some(key('x', KeyModifiers::NONE)));
    }

    #[test]
    fn timeout_replays_unrecognized_chord_but_drops_partial_report() {
        let now = Instant::now();
        let mut filter = ColorReports::default();
        filter.push(key(']', KeyModifiers::ALT), now);
        filter.expire(now + PREFIX_TIMEOUT);
        assert_eq!(filter.ready.pop_front(), Some(key(']', KeyModifiers::ALT)));
        filter.push(key(']', KeyModifiers::ALT), now);
        for ch in "11;rgb:ff/".chars() {
            filter.push(key(ch, KeyModifiers::NONE), now);
        }
        filter.expire(now + REPORT_TIMEOUT);
        assert!(filter.ready.is_empty());
        filter.push(key('x', KeyModifiers::NONE), now + REPORT_TIMEOUT);
        assert_eq!(filter.ready.pop_front(), Some(key('x', KeyModifiers::NONE)));
    }

    #[test]
    fn program_status_expectation_survives_background_reply_and_consumes_split_escape() {
        let now = Instant::now();
        let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let push_split = |filter: &mut ColorReports, body: &str| {
            filter.push(escape.clone(), now);
            filter.push(key(']', KeyModifiers::NONE), now);
            for ch in body.chars() {
                filter.push(key(ch, KeyModifiers::NONE), now);
            }
            filter.push(escape.clone(), now);
            filter.push(key('\\', KeyModifiers::NONE), now);
        };

        let mut filter = ColorReports::default();
        filter.expecting_until = Some(now + REPORT_TIMEOUT);
        filter.expect_program_status_reply_at(now);
        report(&mut filter, "11;rgb:0000/0000/0000", false, now);
        assert!(filter.expecting_until.is_none());
        assert!(filter.program_status_expect_until.is_some());
        push_split(&mut filter, "7501;?");
        assert!(filter.take_program_status_reply());
        assert!(filter.ready.is_empty());
        assert!(filter.program_status_expect_until.is_none());

        let mut filter = ColorReports::default();
        filter.expecting_until = Some(now + REPORT_TIMEOUT);
        filter.expect_program_status_reply_at(now);
        push_split(&mut filter, "7501;?");
        assert!(filter.take_program_status_reply());
        assert!(filter.expecting_until.is_some());
        push_split(&mut filter, "11;rgb:0000/0000/0000");
        assert_eq!(filter.mode.take(), Some(ThemeMode::Dark));
        assert!(filter.ready.is_empty());
    }

    #[test]
    fn program_status_reply_is_consumed_without_becoming_input() {
        let mut filter = ColorReports::default();
        let now = Instant::now();
        report(
            &mut filter,
            "7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth",
            false,
            now,
        );
        assert!(filter.take_program_status_reply());
        assert!(filter.ready.is_empty());
        assert_eq!(filter.mode, None);
        assert!(!filter.take_program_status_reply());

        report(&mut filter, "7501;?", true, now);
        assert!(filter.take_program_status_reply());
        assert!(filter.ready.is_empty());
    }

    struct FuzzRng(u64);

    impl FuzzRng {
        fn new(seed: u64) -> Self {
            Self(seed | 1)
        }

        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % n as u64) as usize
        }
    }

    fn fuzz_iters() -> u64 {
        std::env::var("JCODE_REX_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(600)
    }

    fn fuzz_seed() -> u64 {
        std::env::var("JCODE_REX_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0x7E4D_1A15_0000_0001)
    }

    #[test]
    fn fuzz_program_status_reply_consumed_with_surrounding_keys() {
        let body_chars: Vec<char> =
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789;:,=_-?."
                .chars()
                .collect();
        for i in 0..fuzz_iters() {
            let mut rng = FuzzRng::new(fuzz_seed().wrapping_add(i.wrapping_mul(0x100000001B3)));
            let extra_len = rng.below(250);
            let mut body = String::from("7501;?");
            for _ in 0..extra_len {
                body.push(body_chars[rng.below(body_chars.len())]);
            }
            let before = key('a', KeyModifiers::NONE);
            let after = key('b', KeyModifiers::NONE);
            let now = Instant::now();
            let mut filter = ColorReports::default();
            filter.push(before.clone(), now);
            let terminator = rng.below(3);
            let armed = rng.below(3);
            if armed != 1 {
                filter.expecting_until = Some(now + REPORT_TIMEOUT);
            }
            if armed != 0 {
                filter.expect_program_status_reply_at(now);
            }
            if terminator == 2 {
                let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                filter.push(escape.clone(), now);
                filter.push(key(']', KeyModifiers::NONE), now);
                for ch in body.chars() {
                    filter.push(key(ch, KeyModifiers::NONE), now);
                }
                filter.push(escape, now);
                filter.push(key('\\', KeyModifiers::NONE), now);
            } else {
                filter.push(key(']', KeyModifiers::ALT), now);
                for ch in body.chars() {
                    filter.push(key(ch, KeyModifiers::NONE), now);
                }
                filter.push(
                    if terminator == 0 {
                        key('\\', KeyModifiers::ALT)
                    } else {
                        key('g', KeyModifiers::CONTROL)
                    },
                    now,
                );
            }
            filter.push(after.clone(), now);
            assert!(filter.take_program_status_reply(), "body={body:?}");
            assert!(filter.ready.into_iter().collect::<Vec<_>>() == vec![before, after]);
            assert!(filter.body.is_empty());
            assert!(filter.held.is_empty());
            if armed != 0 {
                assert!(filter.program_status_expect_until.is_none());
            }
            if armed != 1 {
                assert!(filter.expecting_until.is_some());
            }
        }
    }

    #[test]
    fn fuzz_malformed_report_fragments_expire_without_panics_or_input_leaks() {
        let prefixes = ["11;rgb:", "11;rgba:", "7501;?", "7501;state=", "11;r"];
        let alphabet: Vec<char> = "abcxyz0123456789;:,.?+/=_ -\t".chars().collect();
        for i in 0..fuzz_iters() {
            let mut rng = FuzzRng::new(fuzz_seed().wrapping_add(i.wrapping_mul(0x100000001B3)));
            let prefix = prefixes[rng.below(prefixes.len())];
            let mut body = String::from(prefix);
            let len = rng.below(120);
            for _ in 0..len {
                body.push(alphabet[rng.below(alphabet.len())]);
            }
            let mut filter = ColorReports::default();
            let now = Instant::now();
            filter.push(key(']', KeyModifiers::ALT), now);
            for ch in body.chars() {
                filter.push(key(ch, KeyModifiers::NONE), now);
            }
            filter.expire(now + REPORT_TIMEOUT + Duration::from_secs(1));
            assert!(!filter.take_program_status_reply());
            assert!(filter.body.is_empty());
            assert!(filter.held.is_empty());
        }
    }

    #[test]
    fn fuzz_unmatched_alt_chords_and_plain_keys_are_replayed_once_in_order() {
        for i in 0..fuzz_iters() {
            let mut rng = FuzzRng::new(fuzz_seed().wrapping_add(i.wrapping_mul(0x100000001B3)));
            let mut filter = ColorReports::default();
            let mut input = Vec::new();
            let mut now = Instant::now();
            let steps = 1 + rng.below(30);
            for _ in 0..steps {
                match rng.below(6) {
                    0 => {
                        let ev = key(']', KeyModifiers::ALT);
                        filter.push(ev.clone(), now);
                        input.push(ev);
                    }
                    1 => match rng.below(2) {
                        0 => {
                            let ev = key('q', KeyModifiers::NONE);
                            filter.push(ev.clone(), now);
                            input.push(ev);
                        }
                        _ => {
                            let ev = key('z', KeyModifiers::SHIFT);
                            filter.push(ev.clone(), now);
                            input.push(ev);
                        }
                    },
                    2 => {
                        let ev = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                        filter.push(ev.clone(), now);
                        input.push(ev);
                    }
                    3 => {
                        let ev = Event::Paste("11;rgb:ff/ff/ff".into());
                        filter.push(ev.clone(), now);
                        input.push(ev);
                    }
                    4 => {
                        let ev = key('x', KeyModifiers::ALT);
                        filter.push(ev.clone(), now);
                        input.push(ev);
                    }
                    _ => {
                        let ev = key('1', KeyModifiers::NONE);
                        filter.push(ev.clone(), now);
                        input.push(ev);
                    }
                }
                now += Duration::from_millis(1);
                if rng.below(10) == 0 {
                    filter.expire(now + REPORT_TIMEOUT);
                }
            }
            filter.expire(now + REPORT_TIMEOUT);
            assert!(!filter.take_program_status_reply());
            assert_eq!(
                filter.ready.into_iter().collect::<Vec<_>>(),
                input,
                "iter {i}"
            );
            assert!(filter.body.is_empty());
            assert!(filter.held.is_empty());
        }
    }

    #[test]
    fn validates_color_components_and_ignores_alpha() {
        assert_eq!(
            parse_background_report("11;rgba:ffff/ffff/ffff/0000"),
            Some(ThemeMode::Light)
        );
        assert_eq!(
            parse_background_report("11;rgb:f/f/f"),
            Some(ThemeMode::Light)
        );
        for body in [
            "10;rgb:ff/ff/ff",
            "11;rgb:/ff/ff",
            "11;rgb:fffff/ff/ff",
            "11;rgb:gg/ff/ff",
            "11;rgb:ff/ff",
            "11;rgb:ff/ff/ff/ff",
        ] {
            assert_eq!(parse_background_report(body), None, "{body}");
        }
    }
}

#[cfg(all(test, unix))]
#[path = "terminal_events_pty_tests.rs"]
mod pty_tests;

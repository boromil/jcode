//! OSC 7501 program status for terminals such as Rex.
//! <https://www.superlogical.com/rex/docs/build/program-status>

use base64::Engine;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

/// Feature query; supporting terminals reply with the same body.
pub const QUERY: &str = "\x1b]7501;?\x1b\\";
/// Program id sent in reports for tab icons.
const APP: &str = "jcode";
/// Decoded msg limit; base64 stays under the protocol cap.
const MAX_MESSAGE_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatus {
    pub state: State,
    pub kind: Option<BlockedKind>,
    pub msg: Option<String>,
}

impl Default for ProgramStatus {
    fn default() -> Self {
        Self::idle()
    }
}

impl ProgramStatus {
    pub fn idle() -> Self {
        Self {
            state: State::Idle,
            kind: None,
            msg: None,
        }
    }

    pub fn working(msg: Option<String>) -> Self {
        Self {
            state: State::Working,
            kind: None,
            msg,
        }
    }

    pub fn done(msg: Option<String>) -> Self {
        Self {
            state: State::Done,
            kind: None,
            msg,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            state: State::Error,
            kind: None,
            msg: Some(msg.into()),
        }
    }

    pub fn blocked(kind: BlockedKind, msg: Option<String>) -> Self {
        Self {
            state: State::Blocked,
            kind: Some(kind),
            msg,
        }
    }
}

/// Resting state; Working while a queued continuation is pending.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RestingStatus {
    #[default]
    Idle,
    Working,
    Done,
    Error(String),
}

impl RestingStatus {
    pub fn program_status(&self, session_name: Option<String>) -> ProgramStatus {
        match self {
            Self::Idle => ProgramStatus::idle(),
            Self::Working => ProgramStatus::working(session_name),
            Self::Done => ProgramStatus::done(session_name),
            Self::Error(message) => ProgramStatus::error(message.clone()),
        }
    }
}

/// True for the body of a reply to our OSC 7501 query.
pub fn is_reply_body(body: &str) -> bool {
    body.starts_with("7501;?")
}

fn replace_control_characters(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Encode one report; clear carries no app or message.
pub fn format_status(status: &ProgramStatus) -> String {
    if status.state == State::Clear {
        return "\x1b]7501;state=clear\x1b\\".to_string();
    }
    let mut pairs = vec![format!("state={}", status.state.as_str())];
    pairs.push(format!("app={APP}"));
    if status.state == State::Blocked
        && let Some(kind) = status.kind
    {
        pairs.push(format!("kind={}", kind.as_str()));
    }
    if let Some(message) = status.msg.as_deref() {
        let cleaned = replace_control_characters(message);
        let trimmed = cleaned.trim();
        let limited = truncate_utf8(trimmed, MAX_MESSAGE_BYTES);
        if !limited.is_empty() {
            pairs.push(format!(
                "msg={}",
                base64::engine::general_purpose::STANDARD.encode(limited.as_bytes())
            ));
        }
    }
    format!("\x1b]7501;{}\x1b\\", pairs.join(":"))
}

struct Runtime {
    active: bool,
    supported: bool,
    current: ProgramStatus,
    last_sent: Option<ProgramStatus>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            active: false,
            supported: false,
            current: ProgramStatus::idle(),
            last_sent: None,
        }
    }
}

impl Runtime {
    fn mark_supported(&mut self) -> Option<String> {
        if !self.active || self.supported {
            return None;
        }
        self.supported = true;
        let current = self.current.clone();
        let sequence = format_status(&current);
        self.last_sent = Some(current);
        Some(sequence)
    }

    fn sync(&mut self, status: ProgramStatus) -> Option<String> {
        if !self.active || self.current == status {
            return None;
        }
        self.current = status;
        if !self.supported {
            return None;
        }
        if self.last_sent.as_ref() == Some(&self.current) {
            return None;
        }
        let current = self.current.clone();
        let sequence = format_status(&current);
        self.last_sent = Some(current);
        Some(sequence)
    }

    fn shutdown(&mut self) -> Option<String> {
        if !self.active {
            return None;
        }
        let sequence = (self.supported && self.last_sent.is_some()).then(|| {
            format_status(&ProgramStatus {
                state: State::Clear,
                kind: None,
                msg: None,
            })
        });
        self.active = false;
        self.supported = false;
        self.last_sent = None;
        sequence
    }
}

static RUNTIME: OnceLock<Mutex<Runtime>> = OnceLock::new();

fn runtime() -> &'static Mutex<Runtime> {
    RUNTIME.get_or_init(|| Mutex::new(Runtime::default()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn write_sequence(sequence: &str) {
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
    {
        crate::logging::debug(&format!("program status write failed: {error}"));
    }
}

fn init_with(
    override_value: Option<&str>,
    mut write: impl FnMut(&str),
    expect_reply: impl FnOnce(),
) {
    if override_value == Some("0") {
        let mut state = lock(runtime());
        state.active = false;
        state.supported = false;
        return;
    }
    let assume_supported = override_value == Some("1");
    let initial = {
        let mut state = lock(runtime());
        state.active = true;
        state.supported = assume_supported;
        state.current = ProgramStatus::idle();
        state.last_sent = None;
        assume_supported.then(|| {
            let sequence = format_status(&state.current);
            state.last_sent = Some(state.current.clone());
            sequence
        })
    };

    if let Some(sequence) = initial {
        write(&sequence);
    } else {
        write(QUERY);
        expect_reply();
    }
}

/// Start reporting unless JCODE_PROGRAM_STATUS=0; 1 skips the query.
pub fn init() {
    let override_value = jcode_env::var("JCODE_PROGRAM_STATUS")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase());
    init_with(
        override_value.as_deref(),
        write_sequence,
        super::terminal_events::expect_program_status_reply,
    );
}

/// True once the terminal confirmed OSC 7501 support.
pub fn is_supported() -> bool {
    lock(runtime()).supported
}

/// Mark support after the terminal answers our query.
pub fn mark_supported() {
    let sequence = lock(runtime()).mark_supported();
    if let Some(sequence) = sequence {
        write_sequence(&sequence);
    }
}

/// Write status when changed and terminal support was confirmed.
pub fn sync(status: ProgramStatus) {
    let sequence = lock(runtime()).sync(status);
    if let Some(sequence) = sequence {
        write_sequence(&sequence);
    }
}

/// Clear the record on teardown; exec handoffs skip it.
pub fn shutdown() {
    let sequence = lock(runtime()).shutdown();
    if let Some(sequence) = sequence {
        write_sequence(&sequence);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_msg(sequence: &str) -> String {
        let marker = "msg=";
        let start = sequence.find(marker).expect("msg pair") + marker.len();
        let rest = &sequence[start..];
        let encoded = rest.split([':', '\x1b']).next().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn encodes_working_done_and_idle_with_app() {
        let working = format_status(&ProgramStatus::working(Some("friendly otter".into())));
        assert!(working.starts_with("\x1b]7501;state=working:app=jcode:msg="));
        assert!(working.ends_with("\x1b\\"));
        assert_eq!(decode_msg(&working), "friendly otter");
        assert_eq!(
            format_status(&ProgramStatus::idle()),
            "\x1b]7501;state=idle:app=jcode\x1b\\"
        );
        assert_eq!(
            format_status(&ProgramStatus::done(Some("fix login".into()))),
            "\x1b]7501;state=done:app=jcode:msg=Zml4IGxvZ2lu\x1b\\"
        );
    }

    #[test]
    fn encodes_blocked_kind_only_for_blocked() {
        let blocked = format_status(&ProgramStatus::blocked(
            BlockedKind::Auth,
            Some("Waiting for login".into()),
        ));
        assert!(blocked.contains(":kind=auth:"));
        let working = ProgramStatus {
            state: State::Working,
            kind: Some(BlockedKind::Auth),
            msg: None,
        };
        assert!(!format_status(&working).contains("kind="));
        assert_eq!(
            format_status(&ProgramStatus {
                state: State::Clear,
                kind: None,
                msg: None,
            }),
            "\x1b]7501;state=clear\x1b\\"
        );
    }

    #[test]
    fn strips_control_characters_and_truncates_message() {
        let status = ProgramStatus::working(Some("line1\nline2\x07".into()));
        assert_eq!(decode_msg(&format_status(&status)), "line1 line2");
        let long = "é".repeat(2000);
        let encoded = format_status(&ProgramStatus::working(Some(long)));
        let decoded = decode_msg(&encoded);
        assert!(decoded.len() <= MAX_MESSAGE_BYTES);
        assert!(encoded.len() <= 4096);
    }

    #[test]
    fn recognizes_protocol_replies() {
        assert!(is_reply_body("7501;?"));
        assert!(is_reply_body(
            "7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth"
        ));
        assert!(!is_reply_body("7501;state=idle"));
        assert!(!is_reply_body("11;rgb:0/0/0"));
    }

    #[test]
    fn runtime_buffers_until_supported_and_dedupes_reports() {
        let mut state = Runtime {
            active: true,
            ..Default::default()
        };
        let working = ProgramStatus::working(Some("otter".into()));
        assert_eq!(state.sync(working.clone()), None);
        assert_eq!(state.current, working);
        assert!(state.mark_supported().unwrap().contains("state=working"));
        assert_eq!(state.mark_supported(), None);
        assert_eq!(state.sync(working), None);

        let done = ProgramStatus::done(Some("otter".into()));
        assert!(state.sync(done.clone()).unwrap().contains("state=done"));
        assert_eq!(state.sync(done), None);
    }

    #[test]
    fn init_arms_reply_expectation_only_when_querying() {
        let mut written = Vec::new();
        let mut expectations = 0usize;
        init_with(
            None,
            |sequence| written.push(sequence.to_string()),
            || expectations += 1,
        );
        assert_eq!(written, vec![QUERY.to_string()]);
        assert_eq!(expectations, 1);

        written.clear();
        expectations = 0;
        init_with(
            Some("1"),
            |sequence| written.push(sequence.to_string()),
            || expectations += 1,
        );
        assert_eq!(written.len(), 1);
        assert!(written[0].starts_with("\x1b]7501;state=idle:app=jcode"));
        assert_eq!(expectations, 0);

        written.clear();
        expectations = 0;
        init_with(
            Some("0"),
            |sequence| written.push(sequence.to_string()),
            || expectations += 1,
        );
        assert!(written.is_empty());
        assert_eq!(expectations, 0);
        *lock(runtime()) = Runtime::default();
    }

    #[test]
    fn runtime_shutdown_clears_once_only_after_support_and_ignores_inactive() {
        let mut state = Runtime {
            active: true,
            ..Default::default()
        };
        assert_eq!(state.shutdown(), None);
        assert!(!state.active);

        let mut state = Runtime {
            active: true,
            ..Default::default()
        };
        state.sync(ProgramStatus::done(Some("s".into())));
        state.mark_supported();
        assert_eq!(
            state.shutdown(),
            Some("\x1b]7501;state=clear\x1b\\".to_string())
        );
        assert_eq!(state.shutdown(), None);

        let mut inactive = Runtime::default();
        assert_eq!(inactive.mark_supported(), None);
        assert_eq!(inactive.sync(ProgramStatus::working(None)), None);
        assert_eq!(inactive.shutdown(), None);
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

        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
            &items[self.below(items.len())]
        }
    }

    const FUZZ_CHARS: &[char] = &[
        'a', 'Z', '0', ' ', '\n', '\r', '\t', '\x07', '\x1b', '\u{7f}', '\u{85}', 'é', '中', '😀',
        '\u{202e}', ';', ':', '=', '+', '/', '=',
    ];

    fn fuzz_string(rng: &mut FuzzRng, max_chars: usize) -> String {
        let len = rng.below(max_chars + 1);
        (0..len).map(|_| *rng.pick(FUZZ_CHARS)).collect()
    }

    #[test]
    fn fuzz_status_reports_are_protocol_safe() {
        let iters: u64 = jcode_env::var("JCODE_REX_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1500);
        let base_seed: u64 = jcode_env::var("JCODE_REX_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0x51A7_7571_0000_0001);
        let states = [
            State::Idle,
            State::Working,
            State::Done,
            State::Blocked,
            State::Error,
            State::Clear,
        ];
        let kinds = [
            BlockedKind::Permission,
            BlockedKind::Question,
            BlockedKind::Auth,
        ];
        for i in 0..iters {
            let mut rng = FuzzRng::new(base_seed.wrapping_add(i.wrapping_mul(0x100000001B3)));
            let state = *rng.pick(&states);
            let kind = (rng.below(2) == 0).then(|| *rng.pick(&kinds));
            let max_chars = *rng.pick(&[8usize, 64, 1200, 1600]);
            let msg = if rng.below(4) != 0 {
                Some(fuzz_string(&mut rng, max_chars))
            } else {
                None
            };
            let status = ProgramStatus {
                state,
                kind,
                msg: msg.clone(),
            };
            let sequence = format_status(&status);
            assert!(sequence.starts_with("\x1b]7501;"), "{sequence:?}");
            assert!(sequence.ends_with("\x1b\\"), "{sequence:?}");
            assert!(
                sequence.len() <= 4096,
                "sequence too large: {}",
                sequence.len()
            );
            if state == State::Clear {
                assert_eq!(sequence, "\x1b]7501;state=clear\x1b\\");
                continue;
            }
            let body = &sequence["\x1b]7501;".len()..sequence.len() - 2];
            assert!(
                !body.chars().any(char::is_control),
                "control in body: {body:?}"
            );
            let pairs: Vec<&str> = body.split(':').collect();
            assert_eq!(pairs[0], format!("state={}", state.as_str()));
            assert_eq!(pairs[1], "app=jcode");
            let mut rest = &pairs[2..];
            if state == State::Blocked {
                if let Some(expected_kind) = kind {
                    assert_eq!(rest[0], format!("kind={}", expected_kind.as_str()));
                    rest = &rest[1..];
                } else {
                    assert!(!body.contains("kind="), "{body:?}");
                }
            } else {
                assert!(!body.contains("kind="), "{body:?}");
            }
            if let Some(input) = msg {
                let cleaned: String = input
                    .chars()
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .collect();
                let trimmed = cleaned.trim();
                let mut end = trimmed.len().min(MAX_MESSAGE_BYTES);
                while end > 0 && !trimmed.is_char_boundary(end) {
                    end -= 1;
                }
                let expected = &trimmed[..end];
                if expected.is_empty() {
                    assert!(rest.is_empty(), "{body:?}");
                } else {
                    assert_eq!(rest.len(), 1, "{body:?}");
                    assert!(rest[0].starts_with("msg="), "{body:?}");
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(&rest[0][4..])
                        .unwrap();
                    let text = String::from_utf8(bytes).unwrap();
                    assert!(!text.chars().any(char::is_control), "{text:?}");
                    assert_eq!(text, expected);
                }
            } else {
                assert!(rest.is_empty(), "{body:?}");
            }
        }
    }

    #[test]
    fn fuzz_reply_predicate_is_total() {
        let mut rng = FuzzRng::new(0x7501_F022_0000_0001);
        let chars = [
            '7', '5', '0', '1', ';', '?', ':', ';', '=', ',', 'a', ' ', '\n', 't', '\x1b',
        ];
        for _ in 0..2000 {
            let len = rng.below(160);
            let body: String = (0..len).map(|_| *rng.pick(&chars)).collect();
            let _ = is_reply_body(&body);
            if body.starts_with("7501;?") {
                assert!(is_reply_body(&body));
            } else {
                assert!(!is_reply_body(&body));
            }
        }
        for i in 0..1500u64 {
            let mut rng = FuzzRng::new(i.wrapping_mul(0x9E37_79B9));
            let extra = fuzz_string(&mut rng, 80);
            assert!(is_reply_body(&format!("7501;?{extra}")));
        }
    }

    #[test]
    fn resting_states_map_to_reports() {
        assert_eq!(
            RestingStatus::Idle.program_status(Some("s".into())),
            ProgramStatus::idle()
        );
        assert_eq!(
            RestingStatus::Done.program_status(Some("s".into())),
            ProgramStatus::done(Some("s".into()))
        );
        assert_eq!(
            RestingStatus::Error("boom".into()).program_status(Some("s".into())),
            ProgramStatus::error("boom")
        );
        assert_eq!(
            RestingStatus::Working.program_status(Some("s".into())),
            ProgramStatus::working(Some("s".into()))
        );
    }
}

//! OSC 7577 program resume for terminals such as Rex.
//! <https://www.superlogical.com/rex/docs/build/program-resume>

use base64::Engine;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Env var set by the terminal on the pty's first process.
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
/// Protocol minimums; terminals may ignore larger reports.
const MAX_SEQUENCE_BYTES: usize = 2048;
const MAX_ARGV_ELEMENTS: usize = 64;
const MIN_TOKEN_BYTES: usize = 22;
const MAX_TOKEN_BYTES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeCommand {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

struct Runtime {
    active: bool,
    reported: Option<ResumeCommand>,
    last_input: Option<ResumeCommand>,
    synced_once: bool,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            active: false,
            reported: None,
            last_input: None,
            synced_once: false,
        }
    }
}

impl Runtime {
    fn sync(
        &mut self,
        command: Option<ResumeCommand>,
        token: Option<&str>,
        pid: u32,
        time: u64,
    ) -> Option<String> {
        if !self.active {
            return None;
        }
        if self.synced_once && self.last_input == command {
            return None;
        }
        self.synced_once = true;
        self.last_input = command.clone();
        let token = token?;
        match command.as_ref() {
            Some(requested) => {
                if let Some(sequence) = format_resume_sequence(requested, token, pid, time) {
                    self.reported = Some(requested.clone());
                    Some(sequence)
                } else {
                    self.reported = None;
                    Some(format_clear_sequence(token, pid, time))
                }
            }
            None => {
                if self.reported.is_none() {
                    return None;
                }
                self.reported = None;
                Some(format_clear_sequence(token, pid, time))
            }
        }
    }

    fn clear(&mut self, token: Option<&str>, pid: u32, time: u64) -> Option<String> {
        if !self.active || self.reported.is_none() {
            self.active = false;
            return None;
        }
        let token = match token {
            Some(token) => token,
            None => {
                self.reported = None;
                self.active = false;
                return None;
            }
        };
        self.reported = None;
        self.active = false;
        Some(format_clear_sequence(token, pid, time))
    }
}

static RUNTIME: OnceLock<Mutex<Runtime>> = OnceLock::new();

fn runtime() -> &'static Mutex<Runtime> {
    RUNTIME.get_or_init(|| Mutex::new(Runtime::default()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_valid_token(token: &str) -> bool {
    (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Take the terminal token, then scrub it from env and children.
pub fn install_startup_token() {
    let token = std::env::var(TOKEN_ENV)
        .ok()
        .filter(|value| is_valid_token(value));
    // SAFETY: main runs before other threads can read the environment.
    unsafe {
        std::env::remove_var(TOKEN_ENV);
    }
    jcode_env::remove_var(TOKEN_ENV);
    jcode_env::set_program_resume_token(token);
}

/// Re-add the token only to jcode self-exec commands.
pub fn preserve_token_for_jcode_exec(cmd: &mut std::process::Command) {
    jcode_env::preserve_program_resume_token(cmd);
}

/// True when reporting is enabled and a token is present.
pub fn is_active() -> bool {
    lock(runtime()).active
}

/// Enable reporting when a token was captured.
pub fn activate() {
    let mut state = lock(runtime());
    state.active = jcode_env::program_resume_token().is_some();
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn report_sequence(pairs: &[String], token: &str, pid: u32, time: u64) -> String {
    let body = format!("pid={pid}:time={time}:{}", pairs.join(":"));
    // Plain SHA-256 with the token last, as the spec requires.
    let mac = Sha256::digest(format!("{body}:{token}").as_bytes());
    format!("\x1b]7577;{body}:mac={mac:x}\x1b\\")
}

fn is_reportable_text(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

fn is_reportable_program(program: &str) -> bool {
    if program.is_empty() || program.starts_with('-') || !is_reportable_text(program) {
        return false;
    }
    let bare_name = !program.contains('/') && !program.contains('\\');
    let drive_prefixed =
        cfg!(windows) && program.as_bytes().get(1).is_some_and(|byte| *byte == b':');
    if bare_name && !drive_prefixed {
        return true;
    }
    Path::new(program).is_absolute()
}

/// Encode a report, or None if the command breaks protocol limits.
pub fn format_resume_sequence(
    command: &ResumeCommand,
    token: &str,
    pid: u32,
    time: u64,
) -> Option<String> {
    let program = command.argv.first()?;
    if command.argv.len() > MAX_ARGV_ELEMENTS || !is_reportable_program(program) {
        return None;
    }
    if !command.argv.iter().all(|arg| is_reportable_text(arg)) {
        return None;
    }
    if let Some(cwd) = command.cwd.as_deref()
        && (!Path::new(cwd).is_absolute() || !is_reportable_text(cwd))
    {
        return None;
    }
    let encoder = base64::engine::general_purpose::STANDARD;
    let argv = command
        .argv
        .iter()
        .map(|arg| encoder.encode(arg.as_bytes()))
        .collect::<Vec<_>>()
        .join(",");
    let mut pairs = vec![format!("argv={argv}")];
    if let Some(cwd) = command.cwd.as_deref() {
        pairs.push(format!("cwd={}", encoder.encode(cwd.as_bytes())));
    }
    let sequence = report_sequence(&pairs, token, pid, time);
    (sequence.len() <= MAX_SEQUENCE_BYTES).then_some(sequence)
}

pub fn format_clear_sequence(token: &str, pid: u32, time: u64) -> String {
    report_sequence(&["clear=1".to_string()], token, pid, time)
}

fn write_sequence(sequence: &str) {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout
        .write_all(sequence.as_bytes())
        .and_then(|()| stdout.flush())
    {
        crate::logging::debug(&format!("program resume write failed: {error}"));
    }
}

/// Report changed commands; invalid commands clear the old record.
pub fn sync(command: Option<ResumeCommand>) {
    let sequence = {
        let token = jcode_env::program_resume_token();
        lock(runtime()).sync(command, token.as_deref(), std::process::id(), now_secs())
    };
    if let Some(sequence) = sequence {
        write_sequence(&sequence);
    }
}

/// Remove the record on an intentional user quit.
pub fn clear() {
    let sequence = {
        let token = jcode_env::program_resume_token();
        lock(runtime()).clear(token.as_deref(), std::process::id(), now_secs())
    };
    if let Some(sequence) = sequence {
        write_sequence(&sequence);
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Reopen session_id with the same SSH, socket, and self-dev context.
pub fn resume_command_for_session(
    session_id: &str,
    cwd: Option<&str>,
    get: impl Fn(&str) -> Option<String>,
) -> Option<ResumeCommand> {
    if session_id.is_empty() || !is_reportable_text(session_id) {
        return None;
    }
    let mut argv = vec![
        "jcode".to_string(),
        "--resume".to_string(),
        session_id.to_string(),
    ];
    let ssh = non_empty(get("JCODE_SSH_REMOTE"));
    if let Some(host) = ssh {
        argv.extend(["--ssh".to_string(), host]);
        for (flag, key) in [
            ("--ssh-binary", "JCODE_SSH_BINARY"),
            ("--ssh-server-socket", "JCODE_SSH_SERVER_SOCKET"),
            ("--remote-working-dir", "JCODE_SSH_WORKING_DIR"),
        ] {
            if let Some(value) = non_empty(get(key)) {
                argv.extend([flag.to_string(), value]);
            }
        }
    } else if let Some(socket) = non_empty(get("JCODE_SOCKET")) {
        argv.extend(["--socket".to_string(), socket]);
    }
    if get(jcode_selfdev_types::CLIENT_SELFDEV_ENV).is_some() {
        argv.push("self-dev".to_string());
    }
    let cwd = cwd
        .filter(|value| {
            !value.is_empty() && Path::new(value).is_absolute() && is_reportable_text(value)
        })
        .map(str::to_string);
    Some(ResumeCommand { argv, cwd })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(argv: &[&str], cwd: Option<&str>) -> ResumeCommand {
        ResumeCommand {
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: cwd.map(str::to_string),
        }
    }

    #[test]
    fn matches_protocol_examples_exactly() {
        let token = "dummy-token-replace-me";
        let neovim = command(
            &[
                "nvim",
                "-S",
                "/home/user/.local/state/nvim/sessions/8f2c1d.vim",
            ],
            None,
        );
        assert_eq!(
            format_resume_sequence(&neovim, token, 74877, 1795543200).unwrap(),
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
        assert_eq!(
            format_clear_sequence(token, 74877, 1795543200),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        let lazygit = command(&["lazygit"], Some("/home/user/src/project"));
        assert_eq!(
            format_resume_sequence(&lazygit, token, 74877, 1795543200).unwrap(),
            "\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\"
        );
    }

    #[test]
    fn rejects_commands_the_protocol_cannot_carry() {
        let token = "dummy-token-replace-me";
        assert!(format_resume_sequence(&command(&["./run.sh"], None), token, 1, 1).is_none());
        assert!(format_resume_sequence(&command(&["-x"], None), token, 1, 1).is_none());
        assert!(format_resume_sequence(&command(&["sh", "a\nb"], None), token, 1, 1).is_none());
        assert!(format_resume_sequence(&command(&["sh"], Some("relative")), token, 1, 1).is_none());
        let many = vec!["x"; MAX_ARGV_ELEMENTS + 1];
        assert!(format_resume_sequence(&command(&many, None), token, 1, 1).is_none());
        let long_arg = "a".repeat(MAX_SEQUENCE_BYTES);
        let long = command(&["sh", &long_arg], None);
        assert!(format_resume_sequence(&long, token, 1, 1).is_none());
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

    fn fuzz_text(rng: &mut FuzzRng) -> String {
        let choices = [
            "",
            "a",
            "hello",
            "é",
            "中",
            "😀",
            "a\nb",
            "a\tb",
            "\u{7f}",
            "\u{85}",
            "--flag",
            "session_x",
            "/abs/path",
            "relative",
        ];
        let n = 1 + rng.below(3);
        (0..n).map(|_| *rng.pick(&choices)).collect()
    }

    fn reportable_text(text: &str) -> bool {
        !text.chars().any(char::is_control)
    }

    fn independently_valid_command(command: &ResumeCommand) -> bool {
        let Some(program) = command.argv.first() else {
            return false;
        };
        if command.argv.len() > MAX_ARGV_ELEMENTS || !reportable_text(program) {
            return false;
        }
        if program.is_empty() || program.starts_with('-') {
            return false;
        }
        let bare = !program.contains('/') && !program.contains('\\');
        let drive_prefixed =
            cfg!(windows) && program.as_bytes().get(1).is_some_and(|byte| *byte == b':');
        if !(bare && !drive_prefixed) && !Path::new(program).is_absolute() {
            return false;
        }
        if !command.argv.iter().all(|arg| reportable_text(arg)) {
            return false;
        }
        if let Some(cwd) = command.cwd.as_deref()
            && (!Path::new(cwd).is_absolute() || !reportable_text(cwd))
        {
            return false;
        }
        true
    }

    fn expected_sequence_len(command: &ResumeCommand, pid: u32, time: u64) -> usize {
        let encoder = base64::engine::general_purpose::STANDARD;
        let argv = command
            .argv
            .iter()
            .map(|arg| encoder.encode(arg.as_bytes()))
            .collect::<Vec<_>>()
            .join(",");
        let mut body = format!("pid={pid}:time={time}:argv={argv}");
        if let Some(cwd) = command.cwd.as_deref() {
            body.push_str(&format!(":cwd={}", encoder.encode(cwd.as_bytes())));
        }
        "\x1b]7577;".len() + body.len() + ":mac=".len() + 64 + "\x1b\\".len()
    }

    #[test]
    fn validates_protocol_token_shape() {
        let valid = [
            "a".repeat(MIN_TOKEN_BYTES),
            "A0_-".repeat(16),
            "a".repeat(MAX_TOKEN_BYTES),
        ];
        for token in valid {
            assert!(is_valid_token(&token), "{token:?}");
        }
        for token in [
            String::new(),
            "a".repeat(MIN_TOKEN_BYTES - 1),
            "a".repeat(MAX_TOKEN_BYTES + 1),
            format!("{} ", "a".repeat(MIN_TOKEN_BYTES)),
            format!("{}.", "a".repeat(MIN_TOKEN_BYTES)),
            format!("{}é", "a".repeat(MIN_TOKEN_BYTES)),
            "a\nb".repeat(10),
        ] {
            assert!(!is_valid_token(&token), "{token:?}");
        }
    }

    #[test]
    fn fuzz_token_validation_matches_protocol_alphabet() {
        let mut rng = FuzzRng::new(0x7577_70CE_0000_0001);
        let allowed = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
        let bad = b". /:\n\t\x7f";
        for _ in 0..2500 {
            let len = rng.below(80);
            let mut token = String::with_capacity(len);
            for _ in 0..len {
                let alphabet: &[u8] = if rng.below(10) == 0 {
                    bad.as_slice()
                } else {
                    allowed.as_slice()
                };
                token.push(alphabet[rng.below(alphabet.len())] as char);
            }
            let expected = (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES).contains(&token.len())
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
            assert_eq!(is_valid_token(&token), expected, "{token:?}");
        }
    }

    #[test]
    fn runtime_sync_dedupes_clears_invalid_and_clears_on_quit() {
        let token = "abcdefghijklmnopqrstuv";
        let valid = command(&["jcode", "--resume", "session_x"], Some("/work"));
        let mut state = Runtime {
            active: true,
            ..Default::default()
        };
        let first = state
            .sync(Some(valid.clone()), Some(token), 11, 100)
            .unwrap();
        assert!(first.contains("pid=11:time=100:argv="), "{first:?}");
        assert_eq!(state.sync(Some(valid.clone()), Some(token), 11, 100), None);

        let invalid = command(&["./run.sh"], None);
        let clear = state
            .sync(Some(invalid.clone()), Some(token), 11, 100)
            .unwrap();
        assert!(clear.contains(":clear=1:"), "{clear:?}");
        assert_eq!(state.sync(Some(invalid), Some(token), 11, 100), None);

        let again = state
            .sync(Some(valid.clone()), Some(token), 12, 200)
            .unwrap();
        assert!(again.contains("pid=12:time=200:argv="), "{again:?}");
        let quit = state.clear(Some(token), 12, 201).unwrap();
        assert!(quit.contains(":clear=1:"), "{quit:?}");
        assert!(!state.active);
        assert_eq!(state.clear(Some(token), 12, 202), None);
    }

    #[test]
    fn runtime_none_clears_only_after_a_report_and_inactive_is_silent() {
        let token = "abcdefghijklmnopqrstuv";
        let valid = command(&["jcode", "--resume", "session_x"], None);
        let mut state = Runtime {
            active: true,
            ..Default::default()
        };
        assert_eq!(state.sync(None, Some(token), 1, 1), None);
        assert!(state.sync(Some(valid.clone()), Some(token), 1, 2).is_some());
        assert!(
            state
                .sync(None, Some(token), 1, 3)
                .unwrap()
                .contains(":clear=1:")
        );
        assert_eq!(state.sync(None, Some(token), 1, 4), None);

        let mut inactive = Runtime::default();
        assert_eq!(inactive.sync(Some(valid.clone()), Some(token), 1, 1), None);
        assert_eq!(inactive.clear(Some(token), 1, 1), None);

        let mut missing = Runtime {
            active: true,
            ..Default::default()
        };
        assert_eq!(missing.sync(Some(valid), None, 1, 1), None);
        assert_eq!(missing.clear(None, 1, 2), None);
        assert!(!missing.active);
    }

    #[test]
    fn fuzz_resume_reports_follow_the_wire_format() {
        let iters: u64 = jcode_env::var("JCODE_REX_FUZZ_ITERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1200);
        let base_seed: u64 = jcode_env::var("JCODE_REX_FUZZ_SEED")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0x7577_F022_0000_0001);
        let token_chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
        let programs = [
            "jcode",
            "/usr/bin/jcode",
            "./jcode",
            "-bad",
            "",
            "C:/x",
            "my tool",
            "é",
            "a\nb",
            "a\\b",
        ];
        let mut accepted = 0u64;
        let mut rejected = 0u64;
        for i in 0..iters {
            let mut rng = FuzzRng::new(base_seed.wrapping_add(i.wrapping_mul(0x100000001B3)));
            let token_len = 22 + rng.below(43);
            let token: String = (0..token_len)
                .map(|_| token_chars[rng.below(token_chars.len())] as char)
                .collect();
            let pid = 1 + (rng.next_u64() % u32::MAX as u64) as u32;
            let time = 1 + rng.next_u64() % 2_000_000_000;
            let mode = rng.below(4);
            let argv_len = match mode {
                0 | 1 => 1 + rng.below(8),
                _ => rng.below(72),
            };
            let valid_programs = ["jcode", "/usr/bin/jcode", "my tool", "/tmp/é/jcode"];
            let valid_args = ["--resume", "session_x", "hello", "", "é", "😀", "/abs/path"];
            let mut argv = Vec::with_capacity(argv_len);
            if argv_len > 0 {
                let program = if mode == 0 || mode == 1 {
                    *rng.pick(&valid_programs)
                } else if mode == 2 {
                    *rng.pick(&programs)
                } else {
                    *rng.pick(&valid_programs)
                };
                argv.push(program.to_string());
            }
            for _ in 1..argv_len {
                if mode == 0 || mode == 1 {
                    argv.push((*rng.pick(&valid_args)).to_string());
                } else if mode == 2 {
                    argv.push((*rng.pick(&valid_args)).to_string());
                } else {
                    argv.push(fuzz_text(&mut rng));
                }
            }
            if rng.below(12) == 0 {
                argv.push("x".repeat(1900));
            }
            let cwd = if mode == 0 || mode == 1 {
                match rng.below(4) {
                    0 => None,
                    1 | 2 => Some("/work/project".to_string()),
                    _ => Some("/tmp/é".to_string()),
                }
            } else if mode == 2 {
                match rng.below(5) {
                    0 => None,
                    _ => Some("/work/project".to_string()),
                }
            } else {
                match rng.below(5) {
                    0 => None,
                    1 | 2 => Some("/work/project".to_string()),
                    3 => Some(fuzz_text(&mut rng)),
                    _ => Some("/tmp/é".to_string()),
                }
            };
            let command = ResumeCommand { argv, cwd };
            let result = format_resume_sequence(&command, &token, pid, time);
            let valid = independently_valid_command(&command);
            let fits = valid && expected_sequence_len(&command, pid, time) <= MAX_SEQUENCE_BYTES;
            if fits {
                accepted += 1;
                let sequence = result.expect("valid command must encode");
                assert!(sequence.starts_with("\x1b]7577;"), "{sequence:?}");
                assert!(sequence.ends_with("\x1b\\"), "{sequence:?}");
                assert!(sequence.len() <= MAX_SEQUENCE_BYTES);
                let body = &sequence["\x1b]7577;".len()..sequence.len() - 2];
                assert!(!body.chars().any(char::is_control), "{body:?}");
                let (signed, mac) = body.rsplit_once(":mac=").expect("mac suffix");
                assert_eq!(mac.len(), 64);
                assert!(
                    mac.bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                );
                let expected_mac = format!(
                    "{:x}",
                    Sha256::digest(format!("{signed}:{token}").as_bytes())
                );
                assert_eq!(mac, expected_mac);
                let prefix = format!("pid={pid}:time={time}:argv=");
                let rest = signed.strip_prefix(&prefix).expect("pid/time/argv prefix");
                let (argv_part, cwd_part) = match rest.split_once(":cwd=") {
                    Some((argv_part, cwd_part)) => (argv_part, Some(cwd_part)),
                    None => (rest, None),
                };
                let encoder = base64::engine::general_purpose::STANDARD;
                let decoded_argv: Vec<String> = argv_part
                    .split(',')
                    .map(|part| {
                        String::from_utf8(encoder.decode(part).expect("base64 argv"))
                            .expect("utf8 argv")
                    })
                    .collect();
                assert_eq!(decoded_argv, command.argv);
                let decoded_cwd = cwd_part.map(|part| {
                    String::from_utf8(encoder.decode(part).expect("base64 cwd")).expect("utf8 cwd")
                });
                assert_eq!(decoded_cwd, command.cwd);
            } else {
                rejected += 1;
                assert!(
                    result.is_none(),
                    "unreportable command encoded: {command:?}"
                );
            }
            let clear = format_clear_sequence(&token, pid, time);
            let body = &clear["\x1b]7577;".len()..clear.len() - 2];
            let (signed, mac) = body.rsplit_once(":mac=").unwrap();
            assert_eq!(signed, format!("pid={pid}:time={time}:clear=1"));
            let expected_mac = format!(
                "{:x}",
                Sha256::digest(format!("{signed}:{token}").as_bytes())
            );
            assert_eq!(mac, expected_mac);
        }
        assert!(accepted > 200, "valid coverage too low: {accepted}");
        assert!(rejected > 100, "invalid coverage too low: {rejected}");
    }

    #[test]
    fn session_command_keeps_ssh_socket_and_selfdev_context() {
        let env = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect();
            move |key: &str| map.get(key).cloned()
        };
        let local = resume_command_for_session(
            "session_otter_123",
            Some("/work/project"),
            env(&[
                ("JCODE_SOCKET", "/tmp/jcode.sock"),
                (jcode_selfdev_types::CLIENT_SELFDEV_ENV, "1"),
            ]),
        )
        .unwrap();
        assert_eq!(
            local.argv,
            [
                "jcode",
                "--resume",
                "session_otter_123",
                "--socket",
                "/tmp/jcode.sock",
                "self-dev"
            ]
        );
        assert_eq!(local.cwd.as_deref(), Some("/work/project"));

        let remote = resume_command_for_session(
            "session_otter_123",
            None,
            env(&[
                ("JCODE_SSH_REMOTE", "devbox"),
                ("JCODE_SSH_BINARY", "/usr/local/bin/jcode"),
                ("JCODE_SSH_SERVER_SOCKET", "/run/jcode.sock"),
                ("JCODE_SSH_WORKING_DIR", "/srv/app"),
                ("JCODE_SOCKET", "/tmp/ignored.sock"),
            ]),
        )
        .unwrap();
        assert_eq!(
            remote.argv,
            [
                "jcode",
                "--resume",
                "session_otter_123",
                "--ssh",
                "devbox",
                "--ssh-binary",
                "/usr/local/bin/jcode",
                "--ssh-server-socket",
                "/run/jcode.sock",
                "--remote-working-dir",
                "/srv/app"
            ]
        );
    }
}

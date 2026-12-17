//! Map App state to OSC 7501 status and OSC 7577 resume reports.

use super::*;
use crate::tui::program_resume;
use crate::tui::program_status::{self, BlockedKind, ProgramStatus, RestingStatus};

impl App {
    pub(super) fn sync_terminal_protocols(&mut self) {
        self.sync_program_status();
        self.sync_program_resume();
    }

    pub(super) fn sync_program_status(&mut self) {
        if self.is_replay || self.suppress_terminal_title_updates || !program_status::is_supported()
        {
            return;
        }
        let session_id = self.active_client_session_id().map(str::to_owned);
        if self.program_status_session != session_id {
            self.program_status_session = session_id;
            self.program_status_resting = RestingStatus::Idle;
            self.program_status_turn_interrupted = false;
        }
        program_status::sync(self.program_status_report());
    }

    pub(super) fn sync_program_resume(&self) {
        if self.is_replay || self.suppress_terminal_title_updates || !program_resume::is_active() {
            return;
        }
        let Some(session_id) = self
            .active_client_session_id()
            .or(self.resume_session_id.as_deref())
        else {
            program_resume::sync(None);
            return;
        };
        let cwd = self.program_resume_cwd();
        let custom_socket = || {
            jcode_env::var("JCODE_SOCKET")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(|| {
                    crate::server::socket_path_is_custom()
                        .then(|| crate::server::socket_path().display().to_string())
                })
        };
        let command = program_resume::resume_command_for_session(
            session_id,
            cwd.as_deref(),
            |key| match key {
                "JCODE_SOCKET" => custom_socket(),
                other => jcode_env::var(other).ok(),
            },
        );
        program_resume::sync(command);
    }

    pub(super) fn program_status_report(&self) -> ProgramStatus {
        let session_name = self.program_status_session_name();
        if let Some((kind, message)) = self.program_status_blocked() {
            return ProgramStatus::blocked(kind, Some(message));
        }
        if self.is_processing() {
            return ProgramStatus::working(session_name);
        }
        self.program_status_resting.program_status(session_name)
    }

    fn program_status_session_name(&self) -> Option<String> {
        for candidate in [
            self.session.custom_title.as_deref(),
            self.session.title.as_deref(),
            self.session.short_name.as_deref(),
        ] {
            if let Some(value) = candidate.map(str::trim).filter(|value| !value.is_empty()) {
                return Some(value.to_string());
            }
        }
        let id = self
            .active_client_session_id()
            .or(self.resume_session_id.as_deref())
            .unwrap_or(&self.session.id);
        Some(
            crate::id::extract_session_name(id)
                .unwrap_or(id)
                .to_string(),
        )
    }

    fn program_status_blocked(&self) -> Option<(BlockedKind, String)> {
        let notice = || {
            self.status_notice
                .as_ref()
                .map(|(text, _)| first_status_line(text))
                .filter(|text| !text.is_empty())
        };
        let login_picker = self
            .inline_interactive_state
            .as_ref()
            .is_some_and(|picker| picker.kind == crate::tui::PickerKind::Login);
        if self.pending_login.is_some() || self.remote_login.is_some() || login_picker {
            return Some((
                BlockedKind::Auth,
                notice().unwrap_or_else(|| "Waiting for login".to_string()),
            ));
        }
        if self.pending_account_input.is_some() || self.pending_ssh_remote_name.is_some() {
            return Some((
                BlockedKind::Question,
                notice().unwrap_or_else(|| "Waiting for input".to_string()),
            ));
        }
        None
    }

    fn program_resume_cwd(&self) -> Option<String> {
        let current_dir = std::env::current_dir()
            .ok()
            .and_then(|path| path.to_str().map(str::to_string));
        let ssh_local_dir = jcode_env::var("JCODE_SSH_LOCAL_WORKING_DIR").ok();
        program_resume_cwd_for(
            crate::tui::is_ssh_remote(),
            self.session.working_dir.as_deref(),
            ssh_local_dir.as_deref(),
            current_dir.as_deref(),
        )
    }

    pub(super) fn note_program_status_error(&mut self, message: &str) {
        self.program_status_resting = RestingStatus::Error(first_status_line(message));
    }

    pub(super) fn note_program_status_working(&mut self) {
        self.program_status_resting = RestingStatus::Working;
    }

    /// Keep working when a continuation is queued, else report done.
    pub(super) fn note_program_status_done(&mut self, continuation_pending: bool) {
        if continuation_pending {
            self.note_program_status_working();
        } else {
            self.program_status_resting = RestingStatus::Done;
        }
    }
}

fn program_resume_cwd_for(
    is_ssh_remote: bool,
    session_dir: Option<&str>,
    ssh_local_dir: Option<&str>,
    current_dir: Option<&str>,
) -> Option<String> {
    let candidate = if is_ssh_remote {
        ssh_local_dir
    } else {
        session_dir
    };
    if let Some(dir) =
        candidate.filter(|dir| !dir.is_empty() && std::path::Path::new(dir).is_absolute())
    {
        return Some(dir.to_string());
    }
    current_dir
        .filter(|dir| !dir.is_empty() && std::path::Path::new(dir).is_absolute())
        .map(str::to_string)
}

fn first_status_line(text: &str) -> String {
    let line = text
        .split(['\r', '\n'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if line.is_empty() {
        "Error".to_string()
    } else {
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::tests::create_test_app;

    #[test]
    fn reports_working_done_error_and_idle() {
        let mut app = create_test_app();
        app.suppress_terminal_title_updates = true;
        assert_eq!(
            app.program_status_report().state,
            program_status::State::Idle
        );

        app.is_processing = true;
        assert_eq!(
            app.program_status_report().state,
            program_status::State::Working
        );

        app.is_processing = false;
        app.note_program_status_done(false);
        assert_eq!(
            app.program_status_report().state,
            program_status::State::Done
        );

        app.note_program_status_error("boom\nsecond line");
        assert_eq!(
            app.program_status_report().state,
            program_status::State::Error
        );
        assert_eq!(app.program_status_report().msg.as_deref(), Some("boom"));

        app.is_processing = true;
        assert_eq!(
            app.program_status_report().state,
            program_status::State::Working
        );
    }

    #[test]
    fn ssh_resume_cwd_uses_local_dir_not_remote_session_dir() {
        assert_eq!(
            program_resume_cwd_for(
                true,
                Some("/srv/remote"),
                Some("/Users/me/project"),
                Some("/fallback")
            ),
            Some("/Users/me/project".to_string())
        );
        assert_eq!(
            program_resume_cwd_for(false, Some("/work"), Some("/ignored"), Some("/fallback")),
            Some("/work".to_string())
        );
        assert_eq!(
            program_resume_cwd_for(true, Some("/srv/remote"), None, Some("/fallback")),
            Some("/fallback".to_string())
        );
    }

    #[test]
    fn login_and_prompts_report_blocked_kinds() {
        let mut app = create_test_app();
        app.pending_login = Some(crate::tui::app::auth::PendingLogin::AutoApiKey);
        app.status_notice = Some(("Login: paste any API key...".to_string(), Instant::now()));
        let blocked = app.program_status_report();
        assert_eq!(blocked.state, program_status::State::Blocked);
        assert_eq!(blocked.kind, Some(BlockedKind::Auth));
        assert_eq!(blocked.msg.as_deref(), Some("Login: paste any API key..."));

        app.pending_login = None;
        app.status_notice = None;
        app.pending_account_input =
            Some(crate::tui::app::auth::PendingAccountInput::CommandValue {
                prompt: "Label".into(),
                command_prefix: "/accounts".into(),
                empty_value: None,
                status_notice: "Accounts: label".into(),
            });
        let blocked = app.program_status_report();
        assert_eq!(blocked.kind, Some(BlockedKind::Question));
        assert_eq!(blocked.msg.as_deref(), Some("Waiting for input"));
    }
}

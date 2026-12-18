# Rex integration

Jcode speaks the two Rex terminal protocols:

- OSC 7501 for tab icons, the session picker, and completion notifications.
- OSC 7577 for restoring the current Jcode session after a terminal restart.

## Program status (OSC 7501)

At startup Jcode sends the OSC 7501 feature query.
By default it reports state only after the terminal answers.
Terminals without the protocol, including tmux and screen, get no reports.
Set `JCODE_PROGRAM_STATUS=1` to skip detection, or `0` to disable reports.

Reports use `app=jcode` and never include prompts or model output.

| State | When |
| --- | --- |
| `idle` | Startup, or after a cancelled turn. |
| `working` | A turn, retry, or queued continuation is active. |
| `blocked` | A login (`kind=auth`) or account/SSH input prompt (`kind=question`) waits for you. |
| `done` | A turn finished with no continuation pending. |
| `error` | A turn failed for good. |
| `clear` | Normal TUI teardown. |

The message is the session name for `working` and `done`.
For `blocked` and `error` it is the first line of the status notice or error.
Switching sessions resets the resting state to `idle`.
Reload, restart, update, and rebuild execs leave the status for the new process.

## Program resume (OSC 7577)

Rex sets `OSC7577_TOKEN` in each new pane's environment.
Jcode takes the token at startup and removes it from the process environment.
It keeps the token in memory only, for signing reports.
Children such as the server, hooks, tools, and shells do not inherit it.

The reported command looks like this:

```
jcode --resume <session-id> [--socket <path>] [--ssh <host> ...] [self-dev]
```

The `cwd` field is the session working directory, or the client's directory.
The record updates when the session or command context changes.
It is removed on intentional quit, for example `/quit` or Ctrl+D twice.
Termination signals, terminal loss, and panics keep the record for a later restore.

Jcode re-adds the token only when it execs itself.
This covers reload, update, rebuild, restart, hibernation, cloud handoff,
and SSH reload. The new process removes the token again at startup.

Rex restores only commands trusted by a rule in `init.lua`.
The common local command needs one rule:

```lua
rex.set("resume.trust.jcode", {
  command = { "jcode", "--resume", rex.match.name },
})
```

A launch with extra options reports those too.
Add a `flags` rule to keep them on restore:

```lua
rex.set("resume.trust.jcode", {
  command = { "jcode", "--resume", rex.match.name },
  flags = {
    ["--socket"] = { "keep", values = 1 },
    ["--ssh"] = { "keep", values = 1 },
    ["--ssh-binary"] = { "keep", values = 1 },
    ["--ssh-server-socket"] = { "keep", values = 1 },
    ["--remote-working-dir"] = { "keep", values = 1 },
  },
})
```

A self-dev launch needs its own rule variant with `self-dev`
when the command has no other extra options.

## Terminal capabilities

Rex sets `TERM_PROGRAM=rex`.
Jcode treats it as truecolor and Kitty-graphics capable, like Pi does.
The client terminal environment snapshot also carries `REX_BLOCK`,
`REX_SERVER`, `REX_BIN_DIR`, and `REX_CLIENT`.
Spawned sessions such as `/btw`, `/fork`, and `/split` open as a split
beside the requesting block through `rex split -b "$REX_BLOCK"`.

## Limits

Only the root status record is reported.
Per-task `id`, `title`, and `progress` records are not reported.
Blocked states cover login and account/SSH input prompts.
Jcode does not map permission review to `kind=permission`.

## References

- <https://www.superlogical.com/rex/docs/build/program-status>
- <https://www.superlogical.com/rex/docs/build/program-resume>
- <https://www.superlogical.com/rex/docs/customize/resume-rules>

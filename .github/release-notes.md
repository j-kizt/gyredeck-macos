Gyredeck is a local macOS menu-bar companion for AI coding agents — live agent sessions, provider usage, listening ports, and GitHub/GitLab repo/CI/PR monitoring, in a window from the menu bar.

## One paste of a session's password is enough again after an update — (v1.43.1)

### Fixes

- **A one-time password pasted into a session Gyredeck had not yet seen since it restarted could
  be thrown away.** An update restarts the app, and with it everything Gyredeck knew about which
  process each session runs in. A session that had not spoken to Gyredeck since then made its
  first contact in the same step that presents the password you pasted. The bridge read that
  first contact as the session reopening in a new process and dropped the password waiting for
  it, so nothing happened and you had to copy and paste a second one. Now, when the bridge knows
  of no earlier process for the session, that first contact leaves a valid, unexpired password
  in place, and one paste lets the session in. Once the bridge knows a session's process, a
  newer process taking the session over still loses any password not yet pasted and is shut out
  until it is given a fresh one, as before; a session that founded its room while the bridge
  knew no process for it is still asked for a password on that first contact. A password that
  was never pasted, whose process quit before the bridge knew of it, may still be used by the
  next process for the session for up to one minute after it was made. (#332)

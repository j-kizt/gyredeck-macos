Gyredeck is a local macOS menu-bar companion for AI coding agents — live agent sessions, provider usage, listening ports, and GitHub/GitLab repo/CI/PR monitoring, in a window from the menu bar.

## One paste of a session's password is enough again after an update — (v1.43.1)

### Fixes

- **The first one-time password pasted after Gyredeck restarted was thrown away.** When an
  update (or any restart of the app) had restarted the bridge, a session that had not yet spoken
  to Gyredeck since then made its first contact in the same step that presents the password you
  pasted. The bridge read that first contact as the session reopening in a new process and
  dropped the password waiting for it, so nothing happened and you had to copy and paste a
  second one. A password now survives the first contact the bridge sees from its session, and
  one paste lets the session in. Once the bridge has seen a session's process, a different
  process taking the session over still loses any password not yet pasted and is shut out until
  it is given a fresh one, as before; a session that founded its room while the bridge had not
  seen it is still asked for a password on that first contact. A password that was never pasted,
  whose process quit before it was ever seen, can still be used by the next process for the
  session until it expires, one minute after it was made. (#332)

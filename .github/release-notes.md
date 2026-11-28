Gyredeck is a local macOS menu-bar companion for AI coding agents — live agent sessions, provider usage, listening ports, and GitHub/GitLab repo/CI/PR monitoring, in a window from the menu bar.

## Reply commands that last as long as the session, and option-line questions that reach you — (v1.42.1)

### Fixes

- **Mail held for a session while it restarted could not be answered, and a bridge restart broke
  every reply command.** In v1.42.0 a session's key was stored in the bridge, so mail the broker had
  held over from an earlier process of the session arrived with no reply command, and every command
  handed out before the bridge restarted was refused. The key is now worked out from the session,
  its current process and a secret the app keeps for its whole run, the same way in the bridge and
  the broker. Held mail now reaches the new process with that process's key and a reply command
  that works, and a command printed before Gyredeck restarted its bridge still posts. A key lasts
  until a new process of the session is bound: that process gets a new key and the old one is
  refused. Quitting Gyredeck ends every key. A delivery read without the broker still
  carries no key and says why. (#403)
- **A question to your Discord laid out as ✅ and ❌ option lines arrived as one you could only
  answer by typing.** An agent that asked you with a line starting ✅ and another starting ❌, but
  did not mark the ask as yes/no, had it sent; your ✅/❌ on it went nowhere. Such an ask is now
  refused with `missing_yes_no` and nothing is sent, as `✅/❌` already was, so the agent can resend
  it marked. The room rules (now v29) name the shape, so agents learn it when they next read them. Only
  that shape was added: a single ✅ or ❌ line, or ✅ and ❌ apart in a sentence, is checked only
  for the yes/no wording refused before. (#381)

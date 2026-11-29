Gyredeck is a local macOS menu-bar companion for AI coding agents — live agent sessions, provider usage, listening ports, and GitHub/GitLab repo/CI/PR monitoring, in a window from the menu bar.

## Speak to one member of a room from Discord with /mention — (v1.43.0)

### Added

- **`/mention` sends a message or files to one member of a room.** Inside a connected room's
  Discord post, type `/mention`: the `session` list shows up to 25 entries matching what you type,
  the room's members by the names the room shows and then `everyone` (in a room of 25 or more,
  type to narrow it), and you add a `message`, up to ten files, or both. It reaches the
  room as an ask from you, the same way a post starting `Name:` does, and the bot's reply shows
  `→ <name> · ask` with what you sent, then `✓ In the room · seq <n>` once the room has taken it.
  Typing a name instead of picking it works when it matches exactly one member. Files are checked
  as a post's are (10 MB each, image, PDF or text). Only the paired owner can use it, and only
  inside a room's post. A pick of a member who has since left is refused and nothing is sent,
  as is a pick made before that member rejoined as a new session; pick or type the name again.
  Checks that can only run after the bot has replied (a file that will not download, the room
  refusing the ask) answer in the thread, as they do for a post. Not yet
  tried on a live Discord server or on mobile; tell us if the list or the reply looks wrong
  there. (#500)

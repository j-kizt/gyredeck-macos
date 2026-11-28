import { randomBytes } from "node:crypto";
import { closeSync, constants, fstatSync, lstatSync, mkdirSync, openSync, readdirSync, readSync, unlinkSync, writeSync } from "node:fs";
import { basename, dirname, join, sep } from "node:path";
import { readState, saveState } from "./state.mjs";

export const PROTOCOL = 1;
export const MESSAGE_LIMIT = 2000;
export const DELAYED_MS = 60_000;
export const RETENTION_MS = 30 * 24 * 60 * 60_000;
export const SWEEP_MS = 24 * 60 * 60_000;
export const PAIR_MS = 10 * 60_000;
export const BACKOFF_MAX_MS = 60_000;
/** What the app grants a child between its stdin's end and a kill. */
export const CLOSE_GRACE_MS = 1_800;
/** Tries before content Discord refuses is replaced by a line saying so. */
export const REJECT_TRIES = 3;
export const PAIR_MAX_MISSES = 5;
/** Pages of 100 read back after the last message known to be ours before a post is said to be unknowable. */
export const READBACK_PAGES = 5;
/** How long a ✅ on a disconnect or quiet prompt still counts (#205). */
export const PROMPT_MS = 10 * 60_000;
/** At most this many /disconnect prompts are kept armed; quiet ones are one per room. */
const PROMPTS_MAX = 20;
const SETTLE_MIN_MS = 5_000;
const SETTLE_MAX_MS = 60_000;
/** The bridge's MAIL_MAX_TEXT: a longer say is refused here, never cut. */
export const SAY_MAX_TEXT = 4_096;
/** Relayed messages remembered per room, so a Reply or a reaction can name what it answers. */
export const RELAYED_MAX = 500;
/** Sleep and wake notices remembered as posted, per room, so one handed again is not (#318). */
export const POWERED_MAX = 64;
export const SLEEP_TEXT = "💤 Mac is going to sleep";
const SPOKEN_MAX = 500;
/** Names of members an instance has shown, kept for a refusal's wording (#500). Bounded: past
 * it the oldest name goes, and a pick of that member is refused as "that member" — never an id. */
export const SEEN_MAX = 500;
export const EDIT_NOTE = "Edits are not sent to the room; send a new message.";
export const OWNER_VOICE = "gyredeck-owner-discord";
// A room's heavy-run notice, as the app hands it over (#436): accounted for, never posted.
export const HEAVY_KIND = "heavy";
export const YES = "✅";
export const NO = "❌";
export const SENT = "📨";
const NEEDS_YOU = "needs you";
const TAGS = ["open", "closed", NEEDS_YOU];
export const COMMANDS = [
  {
    name: "disconnect",
    description: "Stop following this room in Discord (the room stays open)",
  },
  // Usable in a DM to the bot too: the listing of every connected room (#206).
  { name: "status", description: "Who is in this room and how far they have got; outside a post, every room", dm: true },
  // Only the owner sees the answer, anywhere they ask (#396).
  { name: "usage", description: "Your providers' usage, refreshed now by Gyredeck (only you see it)", dm: true },
  // One member of the room the post follows, picked from its roster (#500). Last, so the
  // commands before it keep their places.
  {
    name: "mention",
    description: "Send a message or files to one member of this room",
    options: [
      { type: 3, name: "session", description: "Who it is for — pick from the room's members", required: true, autocomplete: true },
      { type: 3, name: "message", description: "What to say", max_length: 4096 },
      ...Array.from({ length: 10 }, (_, i) => ({ type: 11, name: i ? `file${i + 1}` : "file", description: "A file to send (10 MB, image, PDF or text)" })),
    ],
  },
];
// /mention's answers, as the approved frames word them (#500).
export const MENTION_NOT_OWNER = "Only the paired owner can use /mention.";
export const MENTION_NOT_POST = "Not sent: /mention works only inside a room's post.";
export const MENTION_EMPTY = "Not sent: add a message, a file, or both.";
export const mentionGone = (name) => `Not sent: ${name} is no longer in this room. Pick again from the list.`;
export const mentionTaken = (seq) => `✓ In the room · seq ${seq}`;
/** Autocomplete entries Discord shows at most, and the length of each one's name. */
export const CHOICES_MAX = 25;
export const CHOICE_NAME_MAX = 100;
// Room left in a /mention's echo for the receipt edited onto it, so the edit fits too.
const RECEIPT_ROOM = `\n${mentionTaken("")}`.length + 20;
/** The whole echo of a /mention, receipt room left out: within one Discord message (X2). */
export const ECHO_MAX = MESSAGE_LIMIT - RECEIPT_ROOM;
const graphemes = new Intl.Segmenter(undefined, { granularity: "grapheme" });

/** `text` in at most `max` UTF-16 units, cut between graphemes and ending "…" when cut: never
 *  through a surrogate pair or a joined emoji (#500 X3). */
export function cutText(text, max) {
  const s = String(text ?? "");
  if (s.length <= max) return s;
  if (max < 1) return "";
  let out = "";
  for (const { segment } of graphemes.segment(s)) {
    if (out.length + segment.length + 1 > max) break;
    out += segment;
  }
  return `${out}…`;
}

/** What a /mention shows in its post (#500): who it went to, the message cut to fit, and its
 *  files by name. The header is whole; past what fits, the file list ends on whole lines and
 *  says how many more, and the message takes what is left (X2). The room gets it all. */
export function mentionEcho(name, text, fileNames = []) {
  const header = `→ ${name} · ask`;
  let files = fileNames.map((n) => `(file: ${n})`);
  const fixed = (list) => [header, ...list].join("\n").length;
  if (fixed(files) > ECHO_MAX) {
    const more = (k) => `…and ${files.length - k} more file${files.length - k === 1 ? "" : "s"}`;
    let kept = files.length;
    while (kept > 0 && fixed([...files.slice(0, kept), more(kept)]) > ECHO_MAX) kept--;
    files = [...files.slice(0, kept), more(kept)];
  }
  const body = text ? cutText(text, ECHO_MAX - fixed(files) - 1) : "";
  return [header, ...(body ? [body] : []), ...files].join("\n");
}
/** How long /status waits for the app before it says the answer is not there (#206). */
const STATUS_WAIT_MS = 10_000;
const STATUS_ROOMS_SHOWN = 25;
const STATUS_MAX_CHARS = 1900;
const OWNER_CHANGED = "No status was shown: the paired owner changed while it was asked.";
const USAGE_OWNER_CHANGED = "No usage was shown: the paired owner changed while it was asked.";
/** How long /usage waits for the app's refresh, which asks every provider (#396). */
const USAGE_WAIT_MS = 60_000;
const USAGE_UNAVAILABLE = "Usage is not available right now.";
const SOURCE_WORDS = { api: "updated", statusline: "from status line", log: "from session log" };

// "@Name: text" or "Name: text" at the very start addresses Name; anything else is for
// everyone. The colon is what ends the name: without it "@Gyre Assistant please reply" could
// mean a member called Gyre Assistant or one called Gyre, and a guess sends it to the wrong
// one (#205 audit; the owner chose "a colon, always"). With no colon it goes to everyone.
export function parseAddress(text) {
  const named = /^@?([^\s:@<][^:\n]{0,63}):\s+([\s\S]*)$/.exec(text);
  if (named) return { to: named[1].trim(), text: named[2].trim() };
  return null;
}
/** Files in one post, and bytes in one file, both ways (#375). */
export const FILES_MAX = 10;
export const FILE_MAX_BYTES = 10 * 1024 * 1024;
/** Where the owner's downloads wait in a room's folder for the bridge, which alone writes the
 *  folder itself and holds its cap (#375). The bridge holds the same name. */
export const ROOM_INCOMING = ".incoming";
// A room's folder, `.incoming` included, never holds more than this; the bridge keeps the same cap.
export const ROOM_FILES_MAX_BYTES = 10 * FILE_MAX_BYTES;

/** What a room's folder holds in bytes, counted as the bridge counts it. */
export function roomFilesBytes(folder) {
  // A folder that cannot be read counts as full: only a file gone since the listing, or a
  // `.incoming` not made yet, is nothing.
  let total = 0;
  const add = (dir, skip, absent = false) => {
    let entries;
    try {
      entries = readdirSync(dir);
    } catch (e) {
      if (absent && e?.code === "ENOENT") return;
      throw e;
    }
    for (const entry of entries) {
      if (skip(entry)) continue;
      let st;
      try {
        st = lstatSync(join(dir, entry));
      } catch (e) {
        if (e?.code === "ENOENT") continue;
        throw e;
      }
      if (st.isFile()) total += st.size;
    }
  };
  try {
    add(folder, (entry) => entry.startsWith("."));
    add(join(folder, ROOM_INCOMING), () => false, true);
  } catch {
    return Infinity;
  }
  return total;
}
/** How long one file may take to download before its post is refused (#375). */
export const FILE_FETCH_MS = 60_000;
/** The only hosts a file is ever downloaded from: Discord's own (#375). */
const FILE_HOSTS = new Set(["cdn.discordapp.com", "media.discordapp.net"]);

/** A file's type by its bytes, never its name (#375): one a session can read, or null. The
 *  bridge holds the same function, byte for byte, tested against the same table. */
export function fileKind(bytes) {
  const b = Buffer.from(bytes);
  if (b.length === 0) return null;
  const starts = (sig, at = 0) => b.subarray(at, at + sig.length).equals(Buffer.from(sig, "latin1"));
  if (starts("\x89PNG\r\n\x1a\n")) return "image/png";
  if (starts("\xff\xd8\xff")) return "image/jpeg";
  if (starts("GIF87a") || starts("GIF89a")) return "image/gif";
  if (starts("RIFF") && starts("WEBP", 8)) return "image/webp";
  if (starts("%PDF-")) return "application/pdf";
  if (b.includes(0)) return null;
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(b);
    return "text/plain";
  } catch {
    return null;
  }
}

/** A file's name as the room shows it: no `/`, no NUL, no leading `.`, at most 120 characters. */
export function displayName(name) {
  const clean = [...String(name ?? "").replace(/[/\\\0-\x1f\x7f]/g, "_").replace(/^\.+/, "")].slice(0, 120).join("");
  return clean || "file";
}

/** "(file: a.png)" / "(files: a.png, b.pdf)": the text of a post that is only files. */
export function filesText(files) {
  const names = files.map((f) => f.name).join(", ");
  return files.length === 1 ? `(file: ${names})` : `(files: ${names})`;
}

/** Whether a file may be downloaded from this address: https, Discord's hosts, nothing else. */
export function fileUrl(url) {
  let u;
  try {
    u = new URL(String(url));
  } catch {
    return false;
  }
  return u.protocol === "https:" && FILE_HOSTS.has(u.hostname) && !u.port && !u.username && !u.password;
}

// The bytes at `url`, read no further than FILE_MAX_BYTES: null past that, whatever the
// response said its length was. A redirect is an error, so it never leaves Discord's hosts.
async function readFile(fetchFile, url, signal) {
  const res = await fetchFile(url, { redirect: "error", signal });
  if (!res?.ok || !res.body) throw new Error(`HTTP ${res?.status ?? "error"}`);
  if (Number(res.headers?.get?.("content-length")) > FILE_MAX_BYTES) return null;
  const chunks = [];
  let total = 0;
  // Leaving the loop early cancels the download.
  for await (const chunk of res.body) {
    total += chunk.length;
    if (total > FILE_MAX_BYTES) return null;
    chunks.push(chunk);
  }
  return Buffer.concat(chunks, total);
}

// Created, never opened if it exists, never through a link, private from the first byte. A write
// or close that fails once the file exists throws with `partial` set to its path, for the caller to take
// back; a file that was never created is never named.
function writeNew(path, bytes) {
  const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
  let failed = null;
  try {
    for (let at = 0; at < bytes.length; ) {
      const written = writeSync(fd, bytes, at, bytes.length - at);
      if (!(written > 0)) throw new Error("the file could not be written in full");
      at += written;
    }
  } catch (e) {
    failed = e;
  }
  try {
    closeSync(fd);
  } catch (e) {
    failed ??= e;
  }
  if (failed) {
    failed.partial = path;
    throw failed;
  }
}

// The bytes handed to Discord are the ones read and checked here, through a held descriptor
// that never follows a link: a path given to discord.js would be opened again, later. Null when
// the file is gone, not a regular file, over the limit, changed size while it was read, or not a
// type a session can read. Never more than the size it had when opened is held in memory.
export function readHeld(path) {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    const st = fstatSync(fd);
    if (!st.isFile() || st.size > FILE_MAX_BYTES) return null;
    const bytes = Buffer.alloc(st.size + 1);
    let n = 0;
    for (let got; n < bytes.length && (got = readSync(fd, bytes, n, bytes.length - n, null)) > 0; ) n += got;
    if (n !== st.size) return null;
    const held = bytes.subarray(0, n);
    return fileKind(held) ? held : null;
  } catch {
    return null;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

/** Removes each file; how many are still there for a reason other than being gone. */
function removeFiles(files) {
  let left = 0;
  for (const f of files) {
    try {
      unlinkSync(f.path);
    } catch (e) {
      if (e?.code !== "ENOENT") left++;
    }
  }
  return left;
}

const CLOSE_TEXT = { closed: "Room closed", ended: "Room ended — Gyredeck stopped", disconnected: "Disconnected" };

export const realClock = {
  now: () => Date.now(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (handle) => clearTimeout(handle),
};

export function splitContent(text, limit = MESSAGE_LIMIT) {
  const parts = [];
  let rest = text;
  while (rest.length > limit) {
    let cut = limit;
    const last = rest.charCodeAt(cut - 1);
    if (last >= 0xd800 && last <= 0xdbff) cut -= 1;
    const head = rest.slice(0, cut);
    const space = Math.max(head.lastIndexOf("\n"), head.lastIndexOf(" "));
    if (space > 0 && space >= cut - 500) cut = space + 1;
    parts.push(rest.slice(0, cut));
    rest = rest.slice(cut);
  }
  parts.push(rest);
  return parts;
}

// Discord refuses a webhook username that contains "discord" or "clyde", and caps it at 80.
export function webhookName(name) {
  const clean = String(name ?? "")
    .replace(/discord/gi, (w) => `${w.slice(0, 4)}​${w.slice(4)}`)
    .replace(/clyde/gi, (w) => `${w.slice(0, 2)}​${w.slice(2)}`)
    .slice(0, 80)
    .trim();
  return clean || "Room";
}

export function formatMessage(m, delayed, mention = null) {
  if (m.kind === "notice") {
    return { username: "Room", content: delayed ? `(delayed)\n${m.text}` : m.text };
  }
  const ask = m.approval && !m.withheld ? `\n\n${approvalAsk(m.approval)}` : "";
  return {
    username: webhookName(m.sender),
    content: `${mention ? `<@${mention}> ` : ""}→ ${m.to} · ${m.kind}${delayed ? " (delayed)" : ""}\n${m.text}${ask}`,
  };
}

/** The Discord messages one line is sent as. A line too long for one keeps its ask for a code
 *  whole, in a message of its own, so a command is never cut through its code block (#374). */
export function messageParts(m, delayed, mention = null) {
  const { username, content } = formatMessage(m, delayed, mention);
  if (content.length <= MESSAGE_LIMIT || !m.approval || m.withheld) return { username, parts: splitContent(content) };
  const ask = approvalAsk(m.approval);
  return { username, parts: [...splitContent(content.slice(0, content.length - ask.length).trimEnd()), ask] };
}

/** What an approval request asks the owner to approve (#207), in the one form the app checks,
 *  or null for anything else. One exact command since #374, in the bridge's form
 *  (`parseApproval`); the app alone refuses a command that only the terminal approves. */
export function approvalOf(a) {
  if (a && typeof a === "object" && a.action === "command") {
    const c = a.command;
    const keys = Object.keys(a).sort().join(",");
    const ok = keys === "action,command" && typeof c === "string" && c.length > 0 && [...c].length <= 1000 &&
      !/[\0\r\n]/.test(c) && !/[\p{Cc}\u00AD\u061C\u180E\u200B-\u200F\u202A-\u202E\u2060-\u2064\u2066-\u206F\uFEFF]/u.test(c) && !/^[\s\u0085]|[\s\u0085]$/.test(c) && !c.includes("```");
    return ok ? { action: "command", command: c } : null;
  }
  if (!a || typeof a !== "object" || typeof a.sha !== "string" || !/^[0-9a-f]{40}$/.test(a.sha)) return null;
  if (a.action === "merge" && Number.isInteger(a.pr) && a.pr > 0) return { action: "merge", pr: a.pr, sha: a.sha };
  if (a.action === "release" && typeof a.version === "string" && /^(0|[1-9]\d{0,4})(\.(0|[1-9]\d{0,4})){2}$/.test(a.version)) {
    return { action: "release", version: a.version, sha: a.sha };
  }
  return null;
}

/** The line under an approval request that says outright it asks for the code (#207). */
export function approvalAsk(a) {
  // The whole command, never shortened, in a code block so nothing in it renders as markup.
  if (a.action === "command") return `Reply to this message with the 6-digit approval code to run this exact command once:\n\`\`\`\n${a.command}\n\`\`\``;
  const act = a.action === "merge" ? `merge PR #${a.pr}` : `release v${a.version}`;
  return `Reply to this message with the 6-digit approval code to ${act} at ${a.sha.slice(0, 12)}.`;
}

export function postName(code) {
  return `Room ${code}`.slice(0, 100);
}

export function postMarker(code, createdAt) {
  return `gyredeck-room: ${code} · ${createdAt ?? "-"}`;
}

export function awayText(ms) {
  const min = Math.round(ms / 60_000);
  if (min < 60) return `${min} min`;
  const h = Math.round(ms / 3_600_000);
  if (h < 48) return `${h} h`;
  return `${Math.round(ms / 86_400_000)} d`;
}

/** The words of a sleep or wake notice (#318); the app sends only how long it slept. */
export function powerText(kind, asleepMs) {
  return kind === "sleep" ? SLEEP_TEXT : `☀️ Back (asleep ${awayText(asleepMs)})`;
}

const ERROR_CODES = new Set([
  "bad_token", "missing_intent", "missing_permission", "no_forum",
  "rate_limited", "discord_down", "room_unknown", "pairing_locked", "reconcile_incomplete", "storage_blocked", "readback_unavailable", "commands_unregistered", "internal",
]);

/** "#41–#43, #47 from Codex, Gyre Assistant" — the same shape as `not_relayed` in discord.rs. */
export function notRelayed(messages) {
  const seqs = [...new Set(messages.map((m) => m.seq))].sort((a, b) => a - b);
  const ranges = [];
  for (let i = 0; i < seqs.length; i++) {
    const start = seqs[i];
    while (i + 1 < seqs.length && seqs[i + 1] === seqs[i] + 1) i++;
    ranges.push(start === seqs[i] ? `#${start}` : `#${start}–#${seqs[i]}`);
  }
  return `${ranges.join(", ")} from ${[...new Set(messages.map((m) => m.sender))].join(", ")}`;
}

export function createConnector({ discord, out, clock = realClock, fetchFile = (url, init) => fetch(url, init) }) {
  let token = null;
  let statePath = null;
  let state = { v: 1, rooms: {} };
  let forumId = null;
  let ownerId = null;
  let identity = null;
  let pairing = null;
  let awaitingOwner = null;
  let online = false;
  let stopped = false;
  let closing = false;
  let started = false;
  let sweepTimer = null;
  let releaseReady;
  const readyGate = new Promise((resolve) => (releaseReady = resolve));
  const workers = new Map();
  const tagCache = new Map();
  const waiters = new Set();
  const reported = new Set();
  let promptSeq = 0;
  let gatewayEpoch = 0;
  // Owner messages sent to the room, by Discord id → whether the "edits" note was posted.
  const spoken = new Map();
  // Approval codes sent to the app, by Discord id, for where its answer goes. Memory only:
  // nothing about a code is saved (#207).
  const approving = new Map();
  // Rooms whose saved says this child has sent again since it started.
  const resaid = new Set();
  // Per room, the owner's post still downloading its files, which every later post waits for.
  const inbound = new Map();

  function redact(text) {
    const s = String(text);
    return token ? s.split(token).join("[redacted]") : s;
  }

  function send(obj) {
    if (stopped) return;
    out(redact(JSON.stringify(obj)));
  }

  function fail(code, message, room, held, forum) {
    const c = ERROR_CODES.has(code) ? code : "internal";
    send({ t: "error", code: c, message: redact(message ?? c), ...(room ? { room } : {}), ...(held ? { held: true } : {}), ...(forum ? { forumId: forum } : {}) });
  }

  function failOnce(key, code, message, room) {
    if (reported.has(key)) return;
    reported.add(key);
    fail(code, message, room);
  }

  // What holds each room's queue head, as last said. Said again only when it changes, so the
  // app shows the current cause, never an earlier one; `unheld` once the head gets past (#199).
  const holds = new Map();

  function hold(w, why, code, message) {
    // The forum the held call targeted, taken when it began (`perform`), never the one picked
    // while it was in flight. Said again when that forum changes.
    const forum = w.target ?? forumId;
    const key = `${why}:${forum}`;
    if (holds.get(w.code) === key) return;
    holds.set(w.code, key);
    fail(code, message, w.code, true, forum);
  }

  function unhold(w) {
    if (holds.delete(w.code)) send({ t: "unheld", room: w.code });
  }

  // Whether a change to the state has not reached the disk yet. Nothing goes on to Discord
  // past a change that is not durable (`settle`), so a failing disk holds the queue rather
  // than widening what a restart would send again.
  let dirty = false;
  // Why state cannot be stored, when it cannot: nothing is connected or posted meanwhile.
  let storageBlocked = null;
  let postsForgotten = false;
  function save() {
    dirty = true;
    if (storageBlocked) throw new Error(storageBlocked);
    if (statePath) saveState(statePath, state);
    dirty = false;
  }
  function settle() {
    if (dirty) save();
  }
  // `msgId` is the app's read-back anchor should this state be lost: the message that carried
  // the seq's last part, or for a seq posted by an earlier run the last message known to be
  // ours, which comes after every line up to `lastSeq` and before any line not yet taken.
  function acked(w, seq, inst, msgId = null) {
    // The room instance travels with the ACK, so a late one for a code's earlier room can
    // never be taken for its new room's seq (#199 r4).
    send({ t: "posted", room: w.code, seq, createdAt: inst ?? null, msgId });
  }

  function wait(ms, { untilOnline = false, untilForum = false } = {}) {
    return new Promise((resolve) => {
      const w = {
        untilOnline,
        untilForum,
        done() {
          if (w.handle !== undefined) clock.clearTimeout(w.handle);
          waiters.delete(w);
          resolve();
        },
      };
      waiters.add(w);
      if (Number.isFinite(ms)) w.handle = clock.setTimeout(w.done, ms);
    });
  }

  function wake(onlyOnline) {
    for (const w of [...waiters]) if (!onlyOnline || w.untilOnline) w.done();
  }

  function wakeForum() {
    for (const w of [...waiters]) if (w.untilForum) w.done();
  }

  discord.on("online", () => {
    online = true;
    // A new session: nothing read before it stands for it (#205 audit, seq 136).
    gatewayEpoch++;
    read.clear();
    reported.delete("down");
    wake(true);
    // Reactions given while the gateway was down never arrive as events: read them (#205 r7).
    if (identity && !stopped) settleAll();
  });
  discord.on("offline", () => {
    online = false;
    gatewayEpoch++;
    read.clear();
  });
  discord.on("forums", () => {
    if (identity && !stopped) send(readyMessage());
  });
  discord.on("dm", (dm) => {
    if (!pairing || stopped) return;
    if (clock.now() > pairing.expiresAt) {
      pairing = null;
      return;
    }
    if (dm.text !== pairing.code) {
      pairing.misses += 1;
      if (pairing.misses >= PAIR_MAX_MISSES) {
        pairing = null;
        fail("pairing_locked", "Too many wrong pairing codes; start pairing again.");
      }
      return;
    }
    // The round of the pair line that opened this window, so the app can tell a code it has
    // since replaced from the one it holds. The owner is the app's to accept: it says so
    // with an `owner` line, and only then is it the owner here.
    const { round } = pairing;
    pairing = null;
    send({ t: "paired", ownerId: dm.userId, username: dm.username, round });
    // Not "paired" yet: the app may refuse this round or fail to save it. The success line
    // waits for the app's `owner` line for this round.
    dm.reply?.("Code received — check Gyredeck.")?.catch?.(() => {});
    awaitingOwner = { round, userId: dm.userId, reply: dm.reply };
  });

  // ── the owner speaking (#205) ──

  discord.on("post", (p) => {
    if (stopped || !ownerId || p.authorId !== ownerId) return;
    const code = roomOfThread(p.channelId);
    if (!code) return;
    if (!workers.get(code)?.accepting) return botReply(p.channelId, p.messageId, "Not sent: this room is no longer connected to Discord.");
    const rs = state.rooms[code];
    const body = String(p.text ?? "").trim();
    const relayed = p.replyToId ? (rs.relayed ?? []).find((r) => r.id === p.replyToId) : null;
    // A code answering an approval request goes to the app to check and nowhere else: never
    // saved, never said to the room (#207).
    const typed = body.replace(/[\s-]/g, "");
    if (relayed?.approval && /^[0-9]{6}$/.test(typed)) {
      approving.set(p.messageId, { room: code, threadId: p.channelId });
      while (approving.size > SPOKEN_MAX) approving.delete(approving.keys().next().value);
      return send({ t: "approve", room: code, threadId: p.channelId, discordMessageId: p.messageId, ownerId, replyToSeq: relayed.seq, code: typed, approval: relayed.approval });
    }
    // Six digits or more in all, whatever separates them, may be a code with words or marks
    // around it: refused unsaved rather than carried into the room (Gyre Audit r1–r2).
    if (relayed?.approval && (body.match(/\p{N}/gu) ?? []).length >= 6) {
      return botReply(p.channelId, p.messageId, "Not sent: that looks like it holds an approval code. Reply with the 6 digits alone.");
    }
    // A Reply to something not in the map (too old, or not a room line) is never sent to
    // everyone instead: who it answers cannot be told (#205 audit).
    if (p.replyToId && !relayed) {
      return botReply(p.channelId, p.messageId, "Not sent: I cannot tell which room message this replies to (it may be too old). Send it again without Reply, or start it with Name: and the text.");
    }
    let say;
    if (relayed) say = { kind: "ask", to: relayed.senderId || relayed.sender, replyToSeq: relayed.seq, text: body };
    else {
      const addressed = parseAddress(body);
      say = addressed ? { kind: "ask", ...addressed } : { kind: "tell", to: "everyone", text: body };
    }
    const attached = Array.isArray(p.attachments) ? p.attachments : [];
    if (!say.text && !attached.length) return botReply(p.channelId, p.messageId, "Not sent: there is no text to send.");
    if (say.text.length > SAY_MAX_TEXT) {
      return botReply(p.channelId, p.messageId, tooLong(say.text));
    }
    speak(code, p, say, attached);
  });

  const tooLong = (text) => `Not sent: a room message is at most ${SAY_MAX_TEXT} characters and this one is ${text.length}. Split it.`;

  // The one way the owner's words reach a room, from a post or a /mention (#500): checked
  // already, keyed by a Discord message of the post, in the order they were written. `key` is
  // that message's id when it is not known yet (a /mention's own reply): its place in the
  // order is taken now, and the say waits for the id.
  function speak(code, p, say, attached, key = null) {
    if (!key && !attached.length && !inbound.has(code)) return sayToRoom(code, p.channelId, p.messageId, say);
    // A post with files is said once they are on disk, and one written after it waits its
    // turn, so the room hears the owner in the order they wrote (#375).
    const turn = (inbound.get(code) ?? Promise.resolve())
      .then(async () => {
        const messageId = key ? await key : p.messageId;
        return sayWithFiles(code, { ...p, messageId }, say, attached);
      })
      .catch((e) => fail("internal", e?.message, code))
      .finally(() => {
        if (inbound.get(code) === turn) inbound.delete(code);
      });
    inbound.set(code, turn);
  }

  // ── /mention (#500) ──

  // Who a /mention's `session` names, in this order: everyone; an id in the room's roster now;
  // the name the room shows exactly one member by, any case, trimmed. Anything else is refused
  // under the best name known for it, never a raw id (X1).
  function resolveSession(w, value) {
    const raw = String(value ?? "").trim();
    const wanted = raw.toLowerCase();
    if (wanted === "everyone") return { to: "everyone", name: "everyone" };
    const members = w.roster?.members ?? [];
    const byId = members.find((m) => m.id === raw);
    if (byId) return { to: byId.id, name: byId.name };
    const byName = members.filter((m) => m.name.trim().toLowerCase() === wanted);
    if (byName.length === 1) return { to: byName[0].id, name: byName[0].name };
    const known = w.seen?.get(raw);
    return { refused: known ?? (looksLikeId(raw) || !raw ? "that member" : raw) };
  }
  // A conversation id as the bridge takes one, long and with a digit: never shown as a name.
  const looksLikeId = (s) => /^[A-Za-z0-9_-]{16,64}$/.test(s) && /\d/.test(s);

  // The room whose current post this is, connected now, with the roster of this instance.
  function mentionRoom(channelId) {
    const code = roomOfThread(channelId);
    const w = code ? workers.get(code) : null;
    return { code, w };
  }

  // Answered at once from the roster the app last sent, never asked of anyone: Discord gives
  // it 3 s. Nobody but the owner, and nowhere but a connected room's post, gets an entry.
  discord.on("autocomplete", (a) => {
    if (stopped) return;
    const answer = (list) => {
      Promise.resolve()
        .then(() => a.respond(list))
        .catch(() => {});
    };
    if (a.name !== "mention" || a.focused?.name !== "session" || !ownerId || a.userId !== ownerId) return answer([]);
    const { w } = mentionRoom(a.channelId);
    if (!w?.accepting || !w.roster) return answer([]);
    const typed = String(a.focused.value ?? "").trim().toLowerCase();
    const entries = [...w.roster.members.map((m) => ({ name: m.name, value: m.id })), { name: "everyone", value: "everyone" }];
    answer(
      entries
        .filter((e) => e.name.toLowerCase().includes(typed))
        .slice(0, CHOICES_MAX)
        .map((e) => ({ name: cutText(e.name, CHOICE_NAME_MAX), value: e.value })),
    );
  });

  // Every check is made before anything shows in the post, with no wait, so a refusal is the
  // owner's alone; then the public reply, and the say keyed by that reply's id goes the way a
  // post's does, in its place among them.
  function mentionCommand(c) {
    const refuse = (content) => void c.reply({ content, ephemeral: true }).catch(() => {});
    if (!ownerId || c.userId !== ownerId) return refuse(MENTION_NOT_OWNER);
    const { code, w } = mentionRoom(c.channelId);
    if (!code) return refuse(MENTION_NOT_POST);
    if (!w?.accepting) return refuse("Not sent: this room is no longer connected to Discord.");
    const pick = resolveSession(w, c.options?.session);
    if (pick.refused) return refuse(mentionGone(cutText(pick.refused, CHOICE_NAME_MAX)));
    // Said as typed: leading spaces or blank lines can be the shape of what was written.
    const raw = String(c.options?.message ?? "");
    const text = raw.trim() ? raw : "";
    const attached = Array.isArray(c.attachments) ? c.attachments : [];
    if (!text && !attached.length) return refuse(MENTION_EMPTY);
    if (text.length > SAY_MAX_TEXT) return refuse(tooLong(text));
    const filesWrong = filesRefused(attached);
    if (filesWrong) return refuse(filesWrong);
    const name = cutText(pick.name, CHOICE_NAME_MAX);
    const echo = mentionEcho(name, text, attached.map((a) => displayName(a?.name)));
    const key = c.reply({ content: echo, ephemeral: false, allowedMentions: { parse: [] } }).then((r) => {
      if (!r?.id) throw new Error("Could not post the /mention reply in Discord.");
      return r.id;
    });
    // Its outcome is the turn's to say; meanwhile it is not left unhandled.
    key.catch(() => {});
    speak(code, { channelId: c.channelId, authorId: c.userId }, { kind: "ask", to: pick.to, text, mention: { name, echo } }, attached, key);
  }

  // The owner's files, downloaded into the room's folder before the say that names them
  // (#375). Every check that needs no download is made for every file first, so a post
  // refused for any of them fetches nothing; one refused for what its bytes turn out to be
  // takes the whole post with it, and none of the post is left on disk.
  async function sayWithFiles(code, p, say, attached) {
    let files = [];
    if (attached.length) {
      // One post's files at a time wait in `.incoming`, so what waits there is never more than
      // one post's worth on top of the folder the bridge caps.
      if ((state.rooms[code]?.saying ?? []).some((l) => l.files?.length)) {
        return botReply(p.channelId, p.messageId, "Not sent: the room is still taking the files of your last post. Send this again once that one has its ✅ or its answer.");
      }
      const got = await ownerFiles(code, p.messageId, attached);
      if (got.refused) return botReply(p.channelId, p.messageId, got.refused);
      files = got.files;
    }
    // The download may have outlived the room's follow, or the owner who wrote it.
    if (stopped || p.authorId !== ownerId || roomOfThread(p.channelId) !== code || !workers.get(code)?.accepting) {
      dropStaged(files);
      if (!stopped && p.authorId === ownerId) botReply(p.channelId, p.messageId, "Not sent: this room is no longer connected to Discord.");
      return;
    }
    sayToRoom(code, p.channelId, p.messageId, say.text ? say : { ...say, text: filesText(files) }, files);
  }

  // A child that stopped between a download and its count, or before its say, left a file no
  // saved say names: the next child removes it as it starts, so the cap holds again (#375).
  // A file it cannot remove is said, and tried again every minute until it is gone. A room
  // still taking a post's files is passed over: what it has written is not saved in a say yet.
  let incomingRoot = null;
  let incomingTimer = null;
  const INCOMING_RETRY_MS = 60_000;
  // A download that could not be removed is left to the sweep, which says so and tries again.
  function dropStaged(files) {
    if (removeFiles(files)) armSweep();
  }
  function armSweep() {
    if (!incomingTimer && !stopped) incomingTimer = clock.setTimeout(sweepIncoming, INCOMING_RETRY_MS);
  }
  function sweepIncoming() {
    incomingTimer = null;
    if (stopped || !incomingRoot) return;
    const root = incomingRoot;
    const named = new Set(Object.values(state.rooms).flatMap((rs) => (rs.saying ?? []).flatMap((l) => (l.files ?? []).map((f) => f.path))));
    let codes = [];
    try {
      if (!lstatSync(root).isDirectory()) return;
      codes = readdirSync(root);
    } catch (e) {
      if (e?.code === "ENOENT") return;
      codes = null;
    }
    let left = codes === null ? 1 : 0;
    let busy = 0;
    for (const code of codes ?? []) {
      if (inbound.has(code)) {
        busy++;
        continue;
      }
      const stage = join(root, code, ROOM_INCOMING);
      try {
        if (!lstatSync(join(root, code)).isDirectory() || !lstatSync(stage).isDirectory()) continue;
      } catch (e) {
        if (e?.code !== "ENOENT") left++;
        continue;
      }
      let names;
      try {
        names = readdirSync(stage);
      } catch (e) {
        if (e?.code !== "ENOENT") left++;
        continue;
      }
      for (const name of names) {
        if (named.has(join(stage, name))) continue;
        try {
          unlinkSync(join(stage, name));
        } catch (e) {
          if (e?.code !== "ENOENT") left++;
        }
      }
    }
    if (!left) {
      reported.delete("incoming");
      // A room passed over is looked at again once its post is done.
      if (busy) incomingTimer = clock.setTimeout(sweepIncoming, INCOMING_RETRY_MS);
      return;
    }
    failOnce("incoming", "internal", "A download no say names could not be removed from a room's folder; trying again every minute.");
    incomingTimer = clock.setTimeout(sweepIncoming, INCOMING_RETRY_MS);
  }

  // A room's folder, `attachments/<room>` beside the state file, a real directory and never a
  // link: the owner's downloads go in its `.incoming`, and the bridge's copies are what is relayed.
  function roomFolder(code) {
    if (!statePath || !/^[\w-]{1,64}$/.test(code)) return null;
    return join(dirname(statePath), "attachments", code);
  }

  // A download that hangs is given up, so the room's later posts are not held behind it.
  function timed(ms, run) {
    const ctl = new AbortController();
    let handle;
    const late = new Promise((_, reject) => {
      handle = clock.setTimeout(() => {
        ctl.abort();
        reject(new Error("timed out"));
      }, ms);
    });
    return Promise.race([run(ctl.signal), late]).finally(() => clock.clearTimeout(handle));
  }

  // What refuses a post's files before any is fetched: how many, the size each one claims, and
  // where it is. Null when they may be downloaded.
  function filesRefused(attached) {
    if (attached.length > FILES_MAX) return `Not sent: at most ${FILES_MAX} files in one post.`;
    for (const a of attached) {
      const name = displayName(a?.name);
      if (Number(a?.size) > FILE_MAX_BYTES) return `Not sent: ${name} is over 10 MB.`;
      if (!fileUrl(a?.url)) return `Not sent: ${name} is not a file Discord holds.`;
    }
    return null;
  }

  async function ownerFiles(code, messageId, attached) {
    const refused = filesRefused(attached);
    if (refused) return { refused };
    const list = attached.map((a) => ({ url: a?.url, name: displayName(a?.name), size: a?.size }));
    const dir = roomFolder(code);
    const files = [];
    const refuse = (refused) => {
      dropStaged(files);
      return { refused };
    };
    let a = list[0];
    try {
      if (!dir) throw new Error("no folder for this room");
      const stage = join(dir, ROOM_INCOMING);
      const folders = (list = [dirname(dir), dir, stage]) => {
        for (const d of list) {
          const st = lstatSync(d);
          if (!st.isDirectory() || st.isSymbolicLink()) throw new Error(`${d} is not a folder`);
        }
      };
      // Each level is made only once the one above it is known to be a folder, not a link.
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      folders([dirname(dir), dir]);
      try {
        mkdirSync(stage, { mode: 0o700 });
      } catch (e) {
        if (e?.code !== "EEXIST") throw e;
      }
      folders();
      // No say holds files here (sayWithFiles), so anything left is from a child that stopped
      // between a download and its say.
      // One that cannot be removed holds the room's next download until it is, so what is
      // left there is never more than one file past the cap.
      if (removeFiles(readdirSync(stage).map((name) => ({ path: join(stage, name) })))) {
        armSweep();
        throw new Error("a file the room took back is still there; try again in a minute");
      }
      const prefix = String(messageId).replace(/[^\w-]/g, "_");
      for (const [i, next] of list.entries()) {
        a = next;
        const bytes = await timed(FILE_FETCH_MS, (signal) => readFile(fetchFile, a.url, signal));
        if (bytes === null) return refuse(`Not sent: ${a.name} is over 10 MB.`);
        const type = fileKind(bytes);
        if (!type) return refuse(`Not sent: ${a.name} is not a file a session can read (images, PDF, text).`);
        // A name of many wide characters is cut short on disk, never in the room.
        let disk = `${prefix}-${i}-${a.name}`;
        while (Buffer.byteLength(disk) > 240) disk = [...disk].slice(0, -1).join("");
        const path = join(stage, disk);
        // Checked again after the download's wait, with no wait before the write.
        folders();
        // Past the cap already: a file one of the two writers could not take back is still
        // there, and nothing more is written until it is gone.
        const before = roomFilesBytes(dir);
        if (before > ROOM_FILES_MAX_BYTES) {
          return refuse(Number.isFinite(before) ? `Not sent: the room's files are past ${ROOM_FILES_MAX_BYTES / 1024 / 1024} MB until one it could not take back is removed.` : "Not sent: the room's files could not be counted.");
        }
        writeNew(path, bytes);
        // Counted after the write, as the bridge counts after its own: a file kept was counted
        // with every file either of them wrote before it.
        const held = roomFilesBytes(dir);
        if (held > ROOM_FILES_MAX_BYTES) {
          dropStaged([{ path }]);
          return refuse(Number.isFinite(held) ? `Not sent: the room's files would pass ${ROOM_FILES_MAX_BYTES / 1024 / 1024} MB.` : "Not sent: the room's files could not be counted.");
        }
        files.push({ path, name: a.name, type, size: bytes.length });
      }
    } catch (e) {
      if (e?.partial) files.push({ path: e.partial });
      return refuse(`Not sent: ${a.name} could not be downloaded (${e?.message}).`);
    }
    return { files };
  }
  discord.on("edit", (e) => {
    if (stopped || !ownerId || e.authorId !== ownerId || !roomOfThread(e.channelId)) return;
    if (spoken.get(e.messageId) !== false) return;
    spoken.set(e.messageId, true);
    botReply(e.channelId, e.messageId, EDIT_NOTE);
  });
  discord.on("reaction", (r) => onReaction(r));
  function onReaction(r, searched = false) {
    if (stopped || !ownerId || r.userId !== ownerId) return;
    const prompt = prompts()[r.messageId];
    // A prompt Discord may hold that no search has found yet: look again now, when it is needed,
    // so one failed search never leaves a prompt on show that cannot be answered (#205 r4).
    // The ✅ itself is looked at again once the search is done, whichever search armed it.
    if (!prompt && !searched && r.emoji === YES && Object.keys(posting()).length) {
      settleAll().then(() => onReaction(r, true));
      return;
    }
    if (prompt) {
      if (r.emoji !== YES || prompt.used || prompt.askedOf !== ownerId || clock.now() > prompt.expiresAt) return;
      const w = workers.get(prompt.room);
      if (prompt.all || !(w?.accepting && w.createdAt === prompt.inst)) return;
      // Used up on disk before it is acted on: a restart never requests it a second time. A
      // quiet one is kept, used, so its spell is not asked about again.
      if (prompt.quiet) prompts()[r.messageId] = { ...prompt, used: true };
      else delete prompts()[r.messageId];
      try {
        save();
      } catch (e) {
        prompts()[r.messageId] = prompt;
        return fail("storage_blocked", e?.message);
      }
      const from = { ownerId: r.userId, ...(prompt.threadId ? { threadId: prompt.threadId } : {}) };
      return send({ t: "disconnect_request", room: prompt.room, createdAt: prompt.inst, ...(prompt.quiet ? { quiet: true } : {}), ...from });
    }
    // Any emoji but these two does nothing (#205).
    if (r.emoji !== YES && r.emoji !== NO) return;
    const code = roomOfThread(r.channelId);
    if (!code || !workers.get(code)?.accepting) return;
    const relayed = (state.rooms[code].relayed ?? []).find((m) => m.id === r.messageId);
    if (!relayed) return;
    const to = relayed.senderId || relayed.sender;
    if (relayed.kind === "tell" && r.emoji === YES) {
      return sayToRoom(code, r.channelId, r.messageId, { kind: "reaction", to, replyToSeq: relayed.seq, text: "acknowledged" });
    }
    if (relayed.kind !== "ask") return;
    if (!relayed.yn) return botReply(r.channelId, r.messageId, "This question needs a typed reply");
    sayToRoom(code, r.channelId, r.messageId, { kind: "tell", to, replyToSeq: relayed.seq, text: r.emoji === YES ? "yes" : "no" });
  }
  discord.on("command", (c) => {
    if (stopped) return;
    if (c.name === "status") return void statusCommand(c).catch((e) => fail("internal", e?.message));
    if (c.name === "usage") return void usageCommand(c).catch((e) => fail("internal", e?.message));
    if (c.name === "mention") {
      try {
        return mentionCommand(c);
      } catch (e) {
        return fail("internal", e?.message);
      }
    }
    if (c.name !== "disconnect") return;
    command(c).catch((e) => fail("internal", e?.message));
  });

  // /status (#206): asked of the app, which checks the owner in the Keychain and answers from
  // what it holds; nothing goes into a room and nobody is woken. In a room's current post it is
  // that room instance; outside every post (a channel, a DM) it is every connected room; in any
  // other thread — an old post among them — it is refused rather than listing every room.
  const statusAsked = new Map();
  async function statusCommand(c) {
    const refuse = (content) => c.reply({ content, ephemeral: true });
    if (!ownerId || c.userId !== ownerId) return refuse("Only the paired owner can see status.");
    const code = roomOfThread(c.channelId);
    const w = code ? workers.get(code) : null;
    let scope = {};
    if (w?.accepting) scope = { room: code, createdAt: w.createdAt, threadId: c.channelId };
    else if (code || c.inThread) return refuse("This is not a connected room's post. Run /status in one, or outside any post for every room.");
    await c.defer({ ephemeral: true });
    const requestId = randomBytes(8).toString("hex");
    const timer = clock.setTimeout(() => statusDone(requestId, "Status is not available right now."), STATUS_WAIT_MS);
    statusAsked.set(requestId, { c, scope, timer, askedBy: c.userId });
    send({ t: "status_request", requestId, ownerId: c.userId, channelId: c.channelId, ...scope });
  }
  // /usage (#396): the app refreshes every provider and answers with its own numbers. Only the
  // owner is asked about, the answer only they see; nothing goes into a room, nobody is woken.
  async function usageCommand(c) {
    if (!ownerId || c.userId !== ownerId) return c.reply({ content: "Only the person paired with this Gyredeck can ask for usage.", ephemeral: true });
    await c.defer({ ephemeral: true });
    const requestId = randomBytes(8).toString("hex");
    const timer = clock.setTimeout(() => statusDone(requestId, USAGE_UNAVAILABLE), USAGE_WAIT_MS);
    statusAsked.set(requestId, { c, scope: {}, timer, askedBy: c.userId, at: clock.now(), usage: true });
    send({ t: "usage_request", requestId, ownerId: c.userId });
  }
  function usageAnswer(msg) {
    const requestId = String(msg.requestId ?? "");
    const asked = statusAsked.get(requestId);
    if (!asked) return;
    if (typeof msg.error === "string") return statusDone(requestId, msg.error);
    statusDone(requestId, usageText(Array.isArray(msg.providers) ? msg.providers : [], msg.mode === "used" ? "used" : "left", asked.at));
  }
  // As the Usage panel words it: a reading this refresh took is "updated" or "from status line /
  // session log" at its time; any other is the last one, with its age, never shown as current.
  function usageText(providers, mode, askedAt) {
    const now = clock.now();
    const lines = [`**Usage** · asked ${hhmm(askedAt)}`];
    if (!providers.length) lines.push("No provider answered.");
    for (const p of providers) {
      const at = Date.parse(p.fetchedAt);
      const source = SOURCE_WORDS[p.source] ?? SOURCE_WORDS.api;
      const plan = p.plan ? ` · ${plain(p.plan)}` : "";
      let when;
      if (!Number.isFinite(at)) when = "couldn't refresh — no reading yet";
      else if (p.current === true) when = `${source} ${hhmm(at)}`;
      else when = `couldn't refresh — last reading ${source === "updated" ? "" : `${source} `}${hhmm(at)} (${ago((now - at) / 1000)})`;
      lines.push(`**${plain(p.display)}**${plan} · ${when}`);
      if (!Number.isFinite(at)) continue;
      for (const l of Array.isArray(p.lines) ? p.lines : []) {
        const pct = Number(l.pct);
        if (!Number.isFinite(pct)) continue;
        const left = mode === "used" ? 100 - pct : pct;
        const low = left > 45 ? "" : left > 20 ? " · running low" : left > 0 ? " · nearly exhausted" : " · exhausted";
        const resetMs = Date.parse(l.resetsAt) - now;
        const resets = Number.isFinite(resetMs) && resetMs > 0 ? ` · resets in ${span(resetMs)}` : "";
        lines.push(`  ${plain(l.label)} ${pct}% ${mode}${low}${resets}`);
      }
    }
    return lines.join("\n");
  }
  function hhmm(ms) {
    const d = new Date(ms);
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  }
  function span(ms) {
    const minutes = Math.max(0, Math.round(ms / 60_000));
    const days = Math.floor(minutes / 1440);
    const hours = Math.floor((minutes % 1440) / 60);
    if (days) return `${days}d ${hours}h`;
    if (hours) return `${hours}h ${minutes % 60}m`;
    return `${minutes}m`;
  }
  function statusDone(requestId, content) {
    const asked = statusAsked.get(requestId);
    if (!asked) return;
    statusAsked.delete(requestId);
    clock.clearTimeout(asked.timer);
    const text = content.length > STATUS_MAX_CHARS ? `${content.slice(0, STATUS_MAX_CHARS - 1)}…` : content;
    asked.c.edit({ content: text, allowedMentions: { parse: [] } }).catch(() => {});
  }
  function statusAnswer(msg) {
    const requestId = String(msg.requestId ?? "");
    const asked = statusAsked.get(requestId);
    if (!asked) return;
    if (typeof msg.error === "string") return statusDone(requestId, msg.error);
    const { room, createdAt } = asked.scope;
    if (room) {
      // Shown only for the instance it was asked of, still followed when it is shown.
      const w = workers.get(room);
      if (!w?.accepting || w.createdAt !== createdAt || msg.room?.room !== room || msg.room?.createdAt !== createdAt) {
        return statusDone(requestId, "That room is no longer connected.");
      }
      return statusDone(requestId, roomStatusText(msg.room));
    }
    return statusDone(requestId, roomsText(Array.isArray(msg.rooms) ? msg.rooms : [], Number(msg.hiddenRooms) || 0));
  }
  // A room this child no longer follows is not shown as connected; one reconnected since is not
  // shown with the old instance's numbers; `needs you` is the post's tag now.
  function roomsText(rooms, hidden) {
    const live = rooms.filter((r) => workers.get(String(r.room))?.accepting);
    if (!live.length && !hidden) return "No room is connected.";
    const lines = live.slice(0, STATUS_ROOMS_SHOWN).map((r) => {
      if (workers.get(String(r.room)).createdAt !== r.createdAt) return `${r.room} · reconnected while asked — run /status again`;
      const n = Number(r.members) || 0;
      return `${r.room} · ${n} member${n === 1 ? "" : "s"}${state.rooms[r.room]?.needsYou ? " · needs you" : ""}`;
    });
    const more = hidden + Math.max(0, live.length - STATUS_ROOMS_SHOWN);
    if (more) lines.push(`…and ${more} more room${more === 1 ? "" : "s"} not shown`);
    return lines.join("\n");
  }
  function roomStatusText(r) {
    const lines = (Array.isArray(r.members) ? r.members : []).map((m) => {
      const doing = m.state === "working" ? "working" : m.state === "idle" ? "idle" : null;
      return `${plain(m.name)} — ${doing ? `${doing}, ${ago(m.secondsAgo)}` : "not heard from since connect"}`;
    });
    if (!lines.length) lines.push("No agent is in this room.");
    if (Number(r.hiddenMembers) > 0) lines.push(`…and ${r.hiddenMembers} more member${r.hiddenMembers === 1 ? "" : "s"} not shown`);
    for (const u of Array.isArray(r.usage) ? r.usage : []) {
      const who = `${plain(u.display ?? u.provider)} usage (the provider's, not this member's)`;
      if (!Array.isArray(u.lines) || !u.lines.length) {
        lines.push(`${who}: no reading yet`);
        continue;
      }
      // Numbers whose age is unknown could be days old: they are not shown as the current ones.
      if (!Number.isFinite(u.secondsOld)) {
        lines.push(`${who}: a reading of unknown age, not shown`);
        continue;
      }
      const parts = u.lines.map((l) => {
        // A reset time that is not a date is left out rather than shown or thrown on.
        const at = l.resetsAt ? new Date(l.resetsAt) : null;
        const resets = at && !Number.isNaN(at.getTime()) ? `, resets ${at.toISOString().slice(0, 16).replace("T", " ")} UTC` : "";
        return `${plain(l.label)} ${Number(l.leftPct)}% left${resets}`;
      });
      lines.push(`${who}: ${parts.join("; ")} · read ${ago(u.secondsOld)}`);
    }
    return lines.join("\n");
  }
  // Shown as written: a name never pings anyone or turns into formatting.
  function plain(text) {
    return String(text ?? "").replace(/[\\*_~`|>@[\]#]/g, (ch) => `\\${ch}`);
  }
  function ago(seconds) {
    const s = Number(seconds);
    if (!Number.isFinite(s) || s < 60) return "just now";
    if (s < 3600) return `${Math.floor(s / 60)} min ago`;
    return `${Math.floor(s / 3600)} h ago`;
  }

  async function command(c) {
    const refuse = (content) => c.reply({ content, ephemeral: true });
    if (!ownerId || c.userId !== ownerId) return refuse("Only the paired owner can disconnect rooms.");
    // A post acts on its own room only: every room at once is the app's Settings button (owner,
    // 2026-11-02). An `all` option left over from an older registration is ignored.
    const code = roomOfThread(c.channelId);
    if (!code || !workers.get(code)?.accepting) return refuse("Run /disconnect inside a connected room's post.");
    const content = `Disconnect ${code}? If no other room is connected the Mac may sleep, and you cannot reconnect until you are back at it.`;
    const target = { room: code, inst: workers.get(code).createdAt, threadId: c.channelId };
    const full = `${content}\nReact ${YES} within 10 minutes to confirm.`;
    // Unsettled intents are bounded too: a new prompt waits rather than one on show going quiet.
    if (Object.keys(posting()).filter((k) => k.startsWith("cmd:")).length >= PROMPTS_MAX) {
      return refuse("Earlier /disconnect prompts are still being checked with Discord. Try again in a minute.");
    }
    const msg = await postPrompt(`cmd:${++promptSeq}@${clock.now()}`, c.channelId, full, target, () => c.reply({ content: full, ephemeral: false }));
    if (msg?.id) await discord.react({ threadId: c.channelId, messageId: msg.id, emoji: YES }).catch(() => {});
  }

  // Armed ✅ prompts (/disconnect, gone quiet), by the prompt's Discord id, kept in the state
  // file: a prompt the owner can see still works after a restart (#205 r3). A quiet one stays
  // until its spell ends, so a restart in the same spell posts no second one.
  function prompts() {
    return (state.prompts ??= {});
  }
  function posting() {
    return (state.promptPosting ??= {});
  }
  function arm(id, prompt) {
    const now = clock.now();
    const all = prompts();
    for (const [key, p] of Object.entries(all)) if (!p.quiet && now > p.expiresAt) delete all[key];
    all[id] = prompt;
    const asked = Object.entries(all).filter(([, p]) => !p.quiet).sort(([, a], [, b]) => a.expiresAt - b.expiresAt);
    for (const [key] of asked.slice(0, Math.max(0, asked.length - PROMPTS_MAX))) delete all[key];
  }
  // The intent is durable before the post, so a post Discord took but this child never heard
  // back from is found again by `settlePosting` and armed, not left on show unanswerable.
  async function postPrompt(key, channelId, content, meta, post) {
    const intent = { channelId, content, sinceMs: clock.now(), meta: { ...meta, channelId, askedOf: ownerId, expiresAt: clock.now() + PROMPT_MS } };
    posting()[key] = intent;
    save();
    const msg = await post();
    // Cancelled while it was being posted (a re-pair): it is on show, so say it does not work.
    if (posting()[key] !== intent) {
      if (msg?.id) voided(channelId, msg.id);
      return null;
    }
    delete posting()[key];
    if (msg?.id) {
      arm(msg.id, intent.meta);
      read.add(msg.id);
    }
    save();
    return msg;
  }
  async function settlePosting(key) {
    const intent = posting()[key];
    if (!intent) return;
    if (clock.now() > intent.meta.expiresAt) {
      delete posting()[key];
      return save();
    }
    const id = await discord.findOwn(intent.channelId, { content: intent.content, sinceMs: intent.sinceMs });
    if (posting()[key] !== intent) {
      if (id && intent.meta.askedOf !== ownerId) voided(intent.channelId, id);
      return;
    }
    delete posting()[key];
    if (id) arm(id, intent.meta);
    save();
  }
  // Every intent not yet settled. One that cannot be searched now is tried again in the
  // background, backing off, until it is armed, found absent, or past its prompt's life (#205 r4).
  let settleTimer = null;
  let settleBackoff = SETTLE_MIN_MS;
  // A ✅ is a state Discord keeps, not an event this child must have heard: each armed prompt
  // this child has not seen posted is read once its room is followed again, and a ✅ already on
  // it counts then (#205 r6). Event and read both end in `onReaction`, which uses a prompt once.
  const read = new Set();
  async function readPrompt(id) {
    const p = prompts()[id];
    if (!p || p.used || read.has(id) || !p.channelId || clock.now() > p.expiresAt) return;
    const w = workers.get(p.room);
    if (p.all || !(w?.accepting && w.createdAt === p.inst)) return;
    // An answer is only good for the gateway session it was asked under: one that comes back
    // after a drop is dropped, and the read after the drop asks again (#205 r7). Whose ✅ it was
    // is `onReaction`'s to check, the one door every ✅ goes through.
    const asked = { owner: ownerId, epoch: gatewayEpoch };
    const given = await discord.reactedBy({ channelId: p.channelId, messageId: id, emoji: YES, userId: asked.owner });
    if (gatewayEpoch !== asked.epoch) return;
    read.add(id);
    if (given) onReaction({ messageId: id, channelId: p.channelId, userId: asked.owner, emoji: YES }, true);
  }

  // A prompt is asked of the owner paired when it was posted. A re-pair cancels every other
  // owner's prompt and intent, in memory first so a save that fails cannot bring one back here,
  // and says so on the prompts still on show (#205 r7).
  function cancelOthers() {
    for (const [id, p] of Object.entries(prompts())) {
      if (p.askedOf === ownerId) continue;
      delete prompts()[id];
      if (p.channelId) voided(p.channelId, id);
    }
    for (const [key, i] of Object.entries(posting())) if (i.meta.askedOf !== ownerId) delete posting()[key];
    read.clear();
    try {
      save();
    } catch (e) {
      fail("storage_blocked", e?.message);
    }
  }
  function voided(channelId, messageId) {
    discord.botEdit({ channelId, messageId, content: "This prompt no longer works: the paired owner changed." }).catch(() => {});
  }

  // One search at a time: two never race over the same intent (#205 r5).
  let settling = Promise.resolve();
  function settleAll() {
    settling = settling.then(settleOnce, settleOnce);
    return settling;
  }
  async function settleOnce() {
    let failed = false;
    for (const key of Object.keys(posting())) {
      await settlePosting(key).catch((e) => {
        failed = true;
        fail("internal", `Could not look for an earlier prompt: ${e?.message}`);
      });
    }
    for (const id of Object.keys(prompts())) {
      await readPrompt(id).catch((e) => {
        failed = true;
        fail("internal", `Could not read the reactions on a prompt: ${e?.message}`);
      });
    }
    if (!failed) settleBackoff = SETTLE_MIN_MS;
    if (!failed || stopped || settleTimer) return;
    settleTimer = clock.setTimeout(() => {
      settleTimer = null;
      if (!stopped) settleAll();
    }, settleBackoff);
    settleBackoff = Math.min(settleBackoff * 2, SETTLE_MAX_MS);
  }

  // Work resuming disarms the room's quiet prompt; the next spell asks again.
  function dropQuietPrompts(code) {
    for (const [id, p] of Object.entries(prompts())) if (p.quiet && p.room === code) delete prompts()[id];
    delete posting()[`quiet:${code}`];
    save();
  }

  // The room whose current post this is: never a set-aside instance (`code@createdAt`).
  function roomOfThread(threadId) {
    if (!threadId) return null;
    for (const [code, rs] of Object.entries(state.rooms)) if (rs.threadId === threadId && !code.includes("@")) return code;
    return null;
  }

  // Saved before it is sent, and kept until its receipt is in the post: a child that dies in
  // between sends it again with the same Discord id, which the bridge answers with the seq
  // it already has (#205 r1).
  function sayToRoom(code, threadId, discordMessageId, say, files = []) {
    const rs = state.rooms[code];
    const { kind, to, text, replyToSeq, mention } = say;
    // The owner who typed it is kept with it: a retry after the owner changed carries the old
    // id, which the app's Keychain check refuses (#205 audit). A /mention keeps its echo and
    // the name it went to, for its receipt; neither goes to the app (#500).
    const line = { room: code, threadId, discordMessageId, ownerId, kind, to, text, ...(replyToSeq != null ? { replyToSeq } : {}), ...(files.length ? { files } : {}), ...(mention ? { mention } : {}) };
    (rs.saying ??= []).push(line);
    try {
      save();
    } catch (e) {
      rs.saying.pop();
      dropStaged(files);
      return botReply(threadId, discordMessageId, `Not sent: Gyredeck could not save it first (${e?.message}).`);
    }
    spoken.delete(discordMessageId);
    spoken.set(discordMessageId, false);
    while (spoken.size > SPOKEN_MAX) spoken.delete(spoken.keys().next().value);
    send(sayLine(line));
  }

  // A saved say as the app takes it: what only the receipt needs stays here.
  function sayLine({ mention, ...line }, extra = {}) {
    return { t: "say", ...line, ...extra };
  }

  function botReply(threadId, replyTo, content) {
    discord
      .botSend({ threadId, content, replyTo, allowedMentions: { parse: [], repliedUser: false } })
      .catch((e) => fail(e?.kind === "permission" ? "missing_permission" : "internal", `Could not reply in Discord: ${e?.message}`));
  }

  // What became of a say: in the room's queue, behind what it is already posting, so a
  // Discord that is down holds the receipt instead of losing it.
  function said(msg) {
    const id = String(msg.discordMessageId ?? "");
    const asked = approving.get(id);
    if (asked) {
      approving.delete(id);
      if (!workers.get(asked.room)) return;
      return enqueue(worker(asked.room), { op: "receipt", id, ok: msg.ok === true && Number.isInteger(msg.seq), error: msg.error, line: { threadId: asked.threadId } });
    }
    const code = Object.keys(state.rooms).find((c) => !c.includes("@") && (state.rooms[c].saying ?? []).some((l) => l.discordMessageId === id));
    if (!code) return;
    enqueue(worker(code), { op: "receipt", id, ok: msg.ok === true && Number.isInteger(msg.seq), seq: msg.seq, error: msg.error, names: msg.names });
  }

  async function receipt(w, item) {
    const rs = state.rooms[w.code];
    const at = (rs?.saying ?? []).findIndex((l) => l.discordMessageId === item.id);
    if (!rs || (at < 0 && !item.line)) return;
    const line = item.line ?? rs.saying[at];
    try {
      if (item.ok) {
        if (line.mention) {
          // A /mention's reply says it was taken, on itself (#500).
          await discord.botEdit({ channelId: line.threadId, messageId: item.id, content: `${line.mention.echo}\n${mentionTaken(item.seq)}`, allowedMentions: { parse: [] } });
        } else {
          await discord.react({ threadId: line.threadId, messageId: item.id, emoji: SENT });
        }
        if (rs.needsYou && rs.threadId === line.threadId) {
          const tags = await tagsFor(rs.forumId ?? forumId);
          await discord.editThread(rs.threadId, { appliedTags: [tags.open] });
          rs.needsYou = false;
        }
      } else if (line.mention) {
        // Refused by the room after the reply showed: answered under it in the frame's words,
        // by the name it went to, never the id (#500 X1). Names come back only when nobody in
        // the room is that member now.
        const { name } = line.mention;
        const said = Array.isArray(item.names) ? mentionGone(name) : String(item.error ?? "Not sent: the room refused it.").split(String(line.to)).join(name);
        await discord.botSend({ threadId: line.threadId, content: said, replyTo: item.id, allowedMentions: { parse: [], repliedUser: false } });
      } else {
        const names = Array.isArray(item.names) && item.names.length ? `\nNames that work: ${item.names.map(String).join(", ")}` : "";
        // The app's error is already a sentence written for the post.
        await discord.botSend({
          threadId: line.threadId,
          content: `${String(item.error ?? "Not sent: the room refused it.")}${names}`,
          replyTo: item.id,
          allowedMentions: { parse: [], repliedUser: false },
        });
      }
    } catch (e) {
      // Down or slowed: tried again by the queue. A post or message that is gone, or a
      // refusal, will not change: the receipt is given up rather than holding the room.
      if (e?.kind === "network" || e?.kind === "rate") throw e;
      fail(e?.kind === "permission" ? "missing_permission" : "internal", `Could not answer in Discord: ${e?.message}`, w.code);
    }
    if (at < 0) return;
    // The answer is final: what the bridge did not take of the say's files is not needed again.
    dropStaged(rs.saying[at].files ?? []);
    rs.saying.splice(at, 1);
    save();
  }

  // The room's post is open: said to the app first, so a say from it is taken, then the says
  // an earlier child saved and never saw a receipt for are sent again, once per child, for
  // the instance followed now only (#205 r1).
  function opened(w, item, line) {
    send(line);
    if (w.accepting && item.createdAt != null && item.createdAt === w.createdAt) {
      resay(w);
      // A ✅ given while this room was not followed is read from Discord now (#205 r6).
      settleAll();
    }
  }

  function resay(w) {
    if (resaid.has(w.code)) return;
    resaid.add(w.code);
    // A line saved before owners were kept with it names nobody, and is refused, never sent
    // as whoever is paired now.
    for (const line of state.rooms[w.code]?.saying ?? []) send(sayLine(line, { ownerId: line.ownerId ?? "", retry: true }));
  }

  async function quietPrompt(w) {
    const rs = state.rooms[w.code];
    if (!rs?.threadId || !w.accepting) return;
    const key = `quiet:${w.code}`;
    // A search that fails now is retried in the background; meanwhile none is posted twice.
    await settleAll();
    if (posting()[key] || Object.values(prompts()).some((p) => p.quiet && p.room === w.code)) return;
    const content = `This room has gone quiet. Disconnect? React ${YES} within 10 minutes to disconnect now.`;
    const msg = await postPrompt(key, rs.threadId, content, { room: w.code, inst: w.createdAt, threadId: rs.threadId, quiet: true }, () =>
      discord.botSend({ threadId: rs.threadId, content, allowedMentions: { parse: [] } }),
    );
    if (!msg?.id) return;
    await discord.react({ threadId: rs.threadId, messageId: msg.id, emoji: YES }).catch(() => {});
  }

  function readyMessage() {
    return { t: "ready", v: PROTOCOL, ...identity, forums: discord.listForums() };
  }

  async function start() {
    let backoff = 1000;
    while (!stopped) {
      try {
        identity = await discord.login(token);
        break;
      } catch (e) {
        if (stopped) return;
        if (e?.kind === "bad_token") return fail("bad_token", "Discord refused the bot token.");
        if (e?.kind === "missing_intent") {
          return fail("missing_intent", "Turn on Message Content Intent for the bot in the Discord Developer Portal.");
        }
        if (e?.kind !== "network") return fail("internal", e?.message);
        failOnce("down", "discord_down", "Cannot reach Discord; retrying.");
        await wait(backoff);
        backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
      }
    }
    if (stopped) return;
    online = true;
    reported.delete("down");
    send(readyMessage());
    releaseReady();
    registerCommands();
    // A prompt Discord may have taken before a restart is found and armed again.
    await settleAll();
    scheduleSweep();
    await sweep();
  }

  // A network failure here is retried like login (#454). Every outcome after a failure goes out
  // as `commands`, which the app keeps apart from `error`: a `ready` leaves it, and only the next
  // `commands` replaces it, so it never says "retrying" once the retries have stopped.
  function commandsSaid(code, message) {
    send({ t: "commands", ...(code ? { code: ERROR_CODES.has(code) ? code : "internal", message: redact(message) } : {}) });
  }

  async function registerCommands() {
    let backoff = 1000;
    let failed = false;
    while (!stopped) {
      try {
        await discord.registerCommands(COMMANDS);
        if (failed && !stopped) commandsSaid(null);
        return;
      } catch (e) {
        if (stopped) return;
        if (e?.kind !== "network") {
          return commandsSaid(e?.kind === "permission" ? "missing_permission" : "internal", `Could not register /disconnect: ${e?.message}`);
        }
        if (!failed) commandsSaid("commands_unregistered", "Could not register /disconnect, /status, /usage and /mention yet; retrying.");
        failed = true;
        await wait(backoff);
        backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
      }
    }
  }

  function scheduleSweep() {
    sweepTimer = clock.setTimeout(async () => {
      sweepTimer = null;
      if (stopped) return;
      await sweep();
      if (!stopped) scheduleSweep();
    }, SWEEP_MS);
  }

  async function sweep() {
    for (const [code, rs] of Object.entries(state.rooms)) {
      if (stopped) return;
      if (!rs.closedAt || clock.now() - rs.closedAt < RETENTION_MS) continue;
      const w = workers.get(code);
      if (w && (w.accepting || w.queue.length)) continue;
      try {
        await discord.deleteThread(rs.threadId);
      } catch (e) {
        if (e?.kind !== "missing") {
          fail(e?.kind === "permission" ? "missing_permission" : "internal", `Could not delete the closed post for ${code}.`, code);
          continue;
        }
      }
      delete state.rooms[code];
      save();
    }
  }

  async function tagsFor(forum) {
    if (!tagCache.has(forum)) tagCache.set(forum, await discord.ensureTags(forum, TAGS));
    return tagCache.get(forum);
  }

  function forgetRoster(w) {
    w.roster = null;
    w.seen = new Map();
  }

  function worker(code) {
    let w = workers.get(code);
    if (!w) {
      w = { code, queue: [], running: false, accepting: false, open: false, highSeq: state.rooms[code]?.lastSeq ?? 0 };
      workers.set(code, w);
    }
    return w;
  }

  function enqueue(w, item) {
    w.queue.push(item);
    drain(w);
  }

  async function drain(w) {
    if (w.running) return;
    w.running = true;
    let idle;
    w.idle = new Promise((resolve) => (idle = resolve));
    try {
      await readyGate;
      // The head leaves the queue only once `attempt` has dealt with it; a failure keeps
      // it at the head and nothing behind it overtakes.
      let backoff = 1000;
      while (w.queue.length && !stopped) {
        try {
          await attempt(w, w.queue[0]);
        } catch (e) {
          hold(w, "stuck", "internal", e?.message);
          await wait(backoff);
          backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
          continue;
        }
        backoff = 1000;
        unhold(w);
        w.queue.shift();
      }
    } finally {
      w.running = false;
      idle();
    }
  }

  async function attempt(w, item) {
    let backoff = 1000;
    while (!stopped) {
      if (!online) {
        hold(w, "network", "discord_down", "Cannot reach Discord; messages are queued.");
        await wait(Infinity, { untilOnline: true });
      }
      if (stopped) return;
      try {
        await perform(w, item);
        unhold(w);
        return;
      } catch (e) {
        if (stopped) return;
        const kind = e?.kind;
        if (kind === "rate") {
          hold(w, "rate", "rate_limited", "Discord asked us to slow down.");
          await wait(Math.max(0, Number(e.retryAfter) || 0));
          continue;
        }
        if (kind === "network") {
          failOnce("down", "discord_down", "Cannot reach Discord; messages are queued.");
          hold(w, "network", "discord_down", "Cannot reach Discord; messages are queued.");
          await wait(backoff, { untilOnline: true });
          backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
          continue;
        }
        if (kind === "permission") {
          hold(w, "perm", "missing_permission", "The bot lacks a permission it needs on the forum.");
          await wait(backoff);
          backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
          continue;
        }
        if (kind === "missing" && (item.op === "send" || item.op === "power")) {
          item.needsPost = true;
          continue;
        }
        if (kind === "missing" && item.op === "open") {
          // Parked, not emptied: the room keeps accepting and its queue waits behind the
          // open until a forum is there — said by a `forum` line, or found on a retry (#199 I19).
          hold(w, "forum", "no_forum", "The chosen forum channel no longer exists.");
          if (forumId) tagCache.delete(forumId);
          await wait(backoff, { untilForum: true });
          backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
          continue;
        }
        // Discord refused this content itself (a 4xx such as 50035 or 40005): after three
        // tries a short line takes its place, so the owner sees the hole and order holds.
        if (kind === "rejected" && item.op === "send") {
          item.rejected = (item.rejected ?? 0) + 1;
          if (item.rejected >= REJECT_TRIES) {
            await postInstead(w, item, e?.message);
            return;
          }
          continue;
        }
        // Anything else may pass — a 5xx, a save that failed — so it is tried again, never
        // dropped, and the room says it is held up.
        hold(w, "other", "internal", e?.message);
        await wait(backoff);
        backoff = Math.min(backoff * 2, BACKOFF_MAX_MS);
      }
    }
  }

  async function perform(w, item) {
    // An open, or a send re-posting a deleted post, makes its post in the forum picked now;
    // anything else goes to the post where it lives.
    w.target = item.op === "open" || item.needsPost ? forumId : state.rooms[w.code]?.forumId ?? forumId;
    if (item.op === "open") return openPost(w, item);
    if (item.op === "send" || item.op === "power") {
      if (item.needsPost) {
        await openPost(w, { members: w.members }, { fresh: true });
        item.needsPost = false;
      }
      return item.op === "power" ? sayPower(w, item) : relay(w, item);
    }
    if (item.op === "close") return closePost(w, item);
    if (item.op === "lost") return sayLost(w, item);
    if (item.op === "quiet") return quietPrompt(w);
    if (item.op === "receipt") return receipt(w, item);
  }

  // Whether Discord already holds this post, looked for after the last message known to be
  // ours: its id, false when it is not there, null when that cannot be told.
  async function readBack(rs, username, content) {
    let after = rs.lastMsgId ?? rs.threadId;
    for (let page = 0; page < READBACK_PAGES; page++) {
      let list;
      try {
        list = await discord.fetchMessages(rs.threadId, { after, limit: 100 });
      } catch (e) {
        if (e?.kind === "permission") return null;
        throw e;
      }
      const hit = list.find((m) => m.webhookId && m.username === username && m.content.trim() === content.trim());
      if (hit) return hit.id;
      if (list.length < 100) return false;
      after = list.at(-1).id;
    }
    return null;
  }

  // Every post into a room's thread goes through here (#199 I8, I9). The intent is durable
  // before the post. An intent found on the way in means a run may have been cut off after
  // Discord took it, so the thread is read back and a post already there is taken, not made
  // again: webhook execute has no idempotency key. An intent for another post (a line cut
  // off, then a divider first after the restart) is settled before it is replaced: when
  // Discord holds it, that is kept in `taken` for its own site. `apply` records the post's
  // effect in the same save that clears the intent. A read-back error is retried, never
  // posted past. One refused for permission posts and says so: with state intact that
  // repeats at most the one post whose intent was pending; with state lost (replay) every
  // owed line Discord took but the app had not seen ACKed is posted again, once each.
  async function postOnce(w, rs, { key, username, content, ...extra }, apply = () => {}, allowedMentions = { parse: [] }) {
    // A note owed for an earlier part goes before anything else is posted in the room (#375).
    if (rs.owedNote && rs.owedNote.key !== key) await postOnce(w, rs, rs.owedNote, (r) => delete r.owedNote);
    // A part Discord took is known by its intent, and the note owed after it comes with it.
    const owe = (i) => {
      if (i.owed) rs.owedNote = { key: `${i.key}:unsent`, username: "Room", content: i.owed };
      return i.owed;
    };
    const paid = async (id) => {
      if (rs.owedNote) await postOnce(w, rs, rs.owedNote, (r) => delete r.owedNote);
      return id;
    };
    const finish = (id, keep, anchor = true) => {
      if (id && anchor) rs.lastMsgId = id;
      if (!keep) delete rs.pending;
      apply(rs, id ?? null);
      save();
      return id ?? null;
    };
    if (rs.taken?.key === key) {
      const { id } = rs.taken;
      delete rs.taken;
      return finish(id, rs.pending?.key === "replay", false);
    }
    let intent = rs.pending;
    if (intent && intent.key !== key && intent.key !== "replay") {
      const found = await readBack(rs, intent.username, intent.content);
      if (found) {
        rs.lastMsgId = found;
        rs.taken = { key: intent.key, id: found };
        owe(intent);
      } else if (found === null) unreadable(w);
      delete rs.pending;
      save();
      if (found && intent.owed) await paid();
      intent = null;
    }
    let wanted = extra.files ?? [];
    if (intent?.key === key) ({ username, content, files: wanted = [] } = intent);
    if (intent) {
      const found = await readBack(rs, username, content);
      // A child that lost its state reads back every line it is handed until one is missing.
      if (found) {
        owe(intent);
        return paid(finish(found, intent.key === "replay"));
      }
      if (found === null) unreadable(w);
    }
    // Read before the intent, so a file that cannot be sent is said in the content the
    // read-back knows the post by, and an intent found after a restart names only the files
    // that went with it (#375).
    const files = [];
    const unsent = [];
    for (const f of wanted) {
      const data = readHeld(f.path);
      if (data) files.push({ data, name: f.name });
      else unsent.push(f);
    }
    // A note that would take the part past Discord's limit is posted on its own right after it,
    // so no word of the part is cut to make room for it.
    const note = unsent.map((f) => `\n(file no longer available: ${f.name})`).join("");
    const after = note && content.length + note.length > MESSAGE_LIMIT ? note.slice(1) : null;
    if (note && !after) content += note;
    const { files: _, ...rest } = extra;
    rs.pending = { key, username, content, ...rest, ...(files.length ? { files: wanted.filter((f) => !unsent.includes(f)) } : {}), ...(after ? { owed: after } : {}) };
    save();
    const sent = await discord.sendWebhook({
      forumId: rs.forumId,
      threadId: rs.threadId,
      username,
      content,
      allowedMentions,
      ...(files.length ? { files } : {}),
    });
    // The note is owed in the same save that records the part, and stays owed until Discord has it.
    owe(rs.pending);
    return paid(finish(sent?.id, false));
  }

  function unreadable(w) {
    failOnce(`readback:${w.code}`, "readback_unavailable", "Discord would not let the bot read the post back; a line cut off mid-post may appear twice.", w.code);
  }

  async function openPost(w, item, { fresh = false } = {}) {
    const forum = forumId;
    if (!forum) throw Object.assign(new Error("no forum"), { kind: "missing" });
    // An open that already did its Discord work and only failed to save is not done twice:
    // a retry saves, and posts no second post or divider (#199 r6).
    if (item.opened) {
      settle();
      w.open = true;
      opened(w, item, { t: "connected", room: w.code, threadId: state.rooms[w.code]?.threadId, createdAt: item.createdAt ?? null, reopened: item.opened === "reopened" });
      return;
    }
    let rs = state.rooms[w.code];
    if (item.createdAt != null && (rs || state.rooms[`${w.code}@${item.createdAt}`]) && rs?.createdAt !== item.createdAt) {
      // The record under the bare code is another instance's. It is set aside under its own
      // instance, and this one's own record, if set aside earlier, comes back — so a restarted
      // child handed a reused code's earlier, draining instance before its live one loses
      // neither's progress (#199 r6). Only a NEWER instance ends the one it displaces (kept to
      // its 30-day delete); an older one coming back for its last lines leaves the live one
      // open. A stored post with no instance is never taken for a named one.
      const back = state.rooms[`${w.code}@${item.createdAt}`];
      if (rs) {
        const newer = rs.createdAt == null || item.createdAt > rs.createdAt;
        state.rooms[`${w.code}@${rs.createdAt}`] = { ...rs, closedAt: newer ? (rs.closedAt ?? clock.now()) : rs.closedAt };
        delete state.rooms[w.code];
      }
      if (back) {
        state.rooms[w.code] = back;
        delete state.rooms[`${w.code}@${item.createdAt}`];
      }
      save();
      rs = state.rooms[w.code];
      w.open = false;
    }
    if (w.open && !fresh && rs) {
      opened(w, item, { t: "connected", room: w.code, threadId: state.rooms[w.code].threadId, createdAt: item.createdAt ?? null, reopened: false });
      return;
    }
    // Handed a closed post's instance with nothing to say but its close — a replay after a
    // child died between closing it and saying `closed` — it is left closed, not reopened
    // to be closed twice (#199 I12).
    const next = w.queue[w.queue.indexOf(item) + 1];
    if (rs?.threadId && (rs.closedAt || rs.closing) && !fresh && item.createdAt != null && rs.createdAt === item.createdAt && next?.op === "close" && next.inst === item.createdAt) {
      opened(w, item, { t: "connected", room: w.code, threadId: rs.threadId, createdAt: item.createdAt ?? null, reopened: false });
      return;
    }
    const tags = await tagsFor(forum);
    if (rs?.threadId && !fresh && (rs.forumId ?? forum) === forum) {
      const thread = await discord.fetchThread(rs.threadId);
      if (thread) {
        await discord.editThread(rs.threadId, { archived: false, appliedTags: [tags.open] });
        const divider = rs.closedAt ? `— Reconnected (away ${awayText(clock.now() - rs.closedAt)}) —` : "— Reconnected —";
        rs.forumId = forum;
        await postOnce(w, rs, { key: "divider", username: "Room", content: divider }, (r) => {
          r.closedAt = null;
          r.needsYou = false;
          delete r.closing;
          item.opened = "reopened";
        });
        w.open = true;
        opened(w, item, { t: "connected", room: w.code, threadId: rs.threadId, createdAt: item.createdAt ?? null, reopened: true });
        return;
      }
    }
    const members = (item.members ?? []).join(", ") || "—";
    const instance = item.createdAt ?? rs?.createdAt ?? w.createdAt ?? null;
    // Every post says which room instance it is, on its last line, so a post created by a
    // run that died before saving it is found again rather than made twice.
    const marker = postMarker(w.code, instance);
    let threadId = await adoptPost(forum, w.code, marker, tags);
    const adopted = Boolean(threadId);
    // A batch recovered from an earlier launch with no post known or found and nothing to say
    // but its close makes no post just to close it (#199 I10).
    if (!threadId && item.resume && !rs?.threadId && next?.op === "close" && next.inst === item.createdAt) return;
    if (!threadId) {
      const head = `Room ${w.code}\nMembers: ${members}`.slice(0, MESSAGE_LIMIT - marker.length - 1);
      threadId = await discord.createPost(forum, {
        name: postName(w.code),
        content: `${head}\n${marker}`,
        appliedTags: [tags.open],
      });
    }
    // The read-back anchor. A post adopted with no record of this instance may already hold
    // lines the app still owes (state lost): every line handed over is read back from the
    // app's anchor until one is missing (#199 I9c).
    const same = rs?.threadId === threadId;
    state.rooms[w.code] = {
      threadId,
      forumId: forum,
      lastSeq: rs?.lastSeq ?? item.resume?.lastAcked ?? 0,
      lastMsgId: same ? (rs.lastMsgId ?? threadId) : !rs && adopted ? (item.resume?.lastMsgId ?? threadId) : threadId,
      ...(same && rs.pending ? { pending: rs.pending } : !rs && adopted ? { pending: { key: "replay" } } : {}),
      openedAt: clock.now(),
      closedAt: null,
      createdAt: item.createdAt ?? rs?.createdAt ?? null,
    };
    item.opened = "created";
    save();
    w.open = true;
    opened(w, item, { t: "connected", room: w.code, threadId, createdAt: item.createdAt ?? null, reopened: false });
  }

  /** This instance's post if Discord already has it: the oldest kept, any later one closed. */
  async function adoptPost(forum, code, marker, tags) {
    const { found: posts, complete } = await discord.findPosts(forum, { name: postName(code), marker, byMarker: postsForgotten });
    // Said, not hidden: the room still connects, and may get a second post.
    if (!complete) fail("reconcile_incomplete", "Not every older post could be checked for this room; it may get a second post.", code);
    const found = posts.sort((a, b) => a.createdAt - b.createdAt || String(a.id).localeCompare(String(b.id)));
    if (!found.length) return null;
    const [kept, ...extra] = found;
    for (const dup of extra) {
      await discord.editThread(dup.id, { archived: true, appliedTags: [tags.closed] });
      state.rooms[`dup@${dup.id}`] = { threadId: dup.id, forumId: forum, lastSeq: 0, openedAt: dup.createdAt, closedAt: clock.now(), createdAt: null };
      save();
    }
    if (kept.archived) await discord.editThread(kept.id, { archived: false, appliedTags: [tags.open] });
    return kept.id;
  }

  async function postInstead(w, item, reason) {
    const rs = state.rooms[w.code];
    const why = String(reason ?? "refused").replace(/\s+/g, " ").slice(0, 200);
    const content = `(message #${item.m.seq} from ${item.m.sender} could not be posted: ${why})`;
    const msgId = await postOnce(w, rs, { key: `instead:${item.m.seq}`, username: "Room", content }, (r) => {
      r.lastSeq = item.m.seq;
      dropParts(r);
    });
    acked(w, item.m.seq, item.inst, msgId);
  }

  function dropParts(r) {
    delete r.partSeq;
    delete r.lastPart;
    delete r.partDelayed;
    delete r.partMissing;
  }

  // A room line's files that cannot be sent: gone from the room's folder, never in it, or no
  // longer a file `readHeld` would send (#375).
  function missingFiles(code, m) {
    const dir = roomFolder(code);
    return (m.files ?? []).flatMap((f, k) => (dir && f.path.startsWith(dir + sep) && readHeld(f.path) ? [] : [k]));
  }

  function withMissing(m, missing) {
    if (!missing.length) return m;
    return { ...m, text: `${m.text}${missing.map((k) => `\n(file no longer available: ${m.files?.[k]?.name ?? "file"})`).join("")}` };
  }

  async function relay(w, item) {
    const rs = state.rooms[w.code];
    if (!rs?.threadId) throw Object.assign(new Error("no post"), { kind: "missing" });
    const seq = item.m.seq;
    if (rs.lastSeq >= seq) {
      settle();
      acked(w, seq, item.inst, rs.lastMsgId ?? rs.threadId);
      return;
    }
    // The owner's own words are already in the post, as the message they typed (#205); a
    // heavy-run notice is for the agents, who collect it from the room (#436).
    if (item.m.senderId === OWNER_VOICE || item.m.kind === HEAVY_KIND) {
      rs.lastSeq = seq;
      dropParts(rs);
      save();
      acked(w, seq, item.inst, rs.lastMsgId ?? rs.threadId);
      return;
    }
    // An ask to the person pings the paired owner, once, on its first part, and marks the
    // post as waiting on them until their next say lands (#205).
    const mention = item.m.kind === "ask" && item.m.toOwner && ownerId ? ownerId : null;
    if (mention && !rs.needsYou) {
      const tags = await tagsFor(rs.forumId ?? forumId);
      await discord.editThread(rs.threadId, { appliedTags: [tags.open, tags[NEEDS_YOU]] });
      rs.needsYou = true;
      save();
    }
    if (item.sent === 0) {
      // A seq a previous run had started: its parts are cut the same way again (the same
      // "(delayed)" choice, saved with its first intent), and the ones Discord already
      // accepted are not sent again.
      const intent = rs.pending?.key?.startsWith("line:") && rs.pending.seq === seq ? rs.pending : null;
      const resumed = rs.partSeq === seq && Number.isInteger(rs.lastPart) && rs.lastPart > 0;
      let delayed = intent ? intent.delayed === true : resumed ? rs.partDelayed === true : clock.now() - item.at > DELAYED_MS;
      // A child that lost its state cannot know whether an earlier run marked this line
      // "(delayed)": the copy Discord holds is looked for under the other mark too, and when
      // found that is the text the line keeps (#199 I9c).
      // Which of its files were gone when the seq was first cut is kept the same way, so the
      // text, and with it the read-back's key, is cut the same again (#375).
      const missing = intent ? intent.missing ?? [] : resumed ? rs.partMissing ?? [] : missingFiles(w.code, item.m);
      const m = withMissing(item.m, missing);
      if (!intent && !resumed && rs.pending?.key === "replay") {
        const other = messageParts(m, !delayed, mention);
        if (await readBack(rs, other.username, other.parts[0])) delayed = !delayed;
      }
      const { username, parts } = messageParts(m, delayed, mention);
      item.username = username;
      item.parts = parts;
      item.delayed = delayed;
      item.missing = missing;
      item.files = (item.m.files ?? []).filter((_, k) => !missing.includes(k));
      if (intent) item.sent = Math.min(intent.part, item.parts.length);
      else if (resumed) item.sent = Math.min(rs.lastPart, item.parts.length);
    }
    // Part k+1 is not sent until part k's acceptance and its message id are durable, so a
    // restart resends at most the one part whose intent was saved — and the read-back in
    // `postOnce` takes even that one when Discord already holds it.
    let msgId = null;
    const finished = (r) => {
      r.lastSeq = seq;
      dropParts(r);
    };
    for (let i = item.sent; i < item.parts.length; i++) {
      settle();
      const last = i + 1 === item.parts.length;
      const after = (r, id) => {
        item.sent = i + 1;
        // Each part's Discord id, in the same save as its acceptance, so a Reply or a
        // reaction to any part names this seq and its sender (#205).
        if (id && item.m.kind !== "notice") {
          (r.relayed ??= []).push({ id, seq, senderId: item.m.senderId ?? null, sender: item.m.sender, kind: item.m.kind, yn: item.m.yesNo === true, ...(item.m.approval ? { approval: item.m.approval } : {}) });
          if (r.relayed.length > RELAYED_MAX) r.relayed.splice(0, r.relayed.length - RELAYED_MAX);
        }
        if (last) finished(r);
        else {
          Object.assign(r, { partSeq: seq, lastPart: i + 1, partDelayed: item.delayed });
          if (item.missing.length) r.partMissing = item.missing;
          else delete r.partMissing;
        }
      };
      if (item.parts[i]) {
        const allowed = mention && i === 0 ? { parse: [], users: [mention] } : { parse: [] };
        // The files go with the first part only; the read-back still knows it by its content.
        const extra = { ...(item.missing.length ? { missing: item.missing } : {}), ...(i === 0 && item.files.length ? { files: item.files } : {}) };
        msgId = await postOnce(w, rs, { key: `line:${seq}:${i}`, seq, part: i, delayed: item.delayed, ...extra, username: item.username, content: item.parts[i] }, after, allowed);
      } else after(rs, null);
    }
    if (rs.lastSeq < seq) {
      finished(rs);
      save();
    }
    settle();
    acked(w, seq, item.inst, msgId ?? rs.lastMsgId ?? null);
  }

  // A sleep or wake notice, once: known by its id, never by a seq (#318). Marked delayed when the
  // app says it was not said before the sleep, or when held as long as a late line.
  async function sayPower(w, item) {
    const rs = state.rooms[w.code];
    if (!rs?.threadId) throw Object.assign(new Error("no post"), { kind: "missing" });
    const done = () => send({ t: "powered", room: w.code, createdAt: item.inst ?? null, id: item.id });
    if (rs.powered?.includes(item.id)) return done();
    const delayed = item.delayed || clock.now() - item.at > DELAYED_MS;
    const { username, content } = formatMessage({ kind: "notice", text: powerText(item.kind, item.asleep) }, delayed);
    settle();
    await postOnce(w, rs, { key: `power:${item.id}`, username, content }, (r) => {
      (r.powered ??= []).push(item.id);
      if (r.powered.length > POWERED_MAX) r.powered.splice(0, r.powered.length - POWERED_MAX);
    });
    settle();
    done();
  }

  // The app is ending the relay (Remove) and these lines will not be delivered: the post
  // says which, once, before its close, and they count as taken (#199 I21).
  async function sayLost(w, item) {
    const rs = state.rooms[w.code];
    if (!rs?.threadId) return;
    settle();
    const owed = item.items.filter((it) => it.m.seq > (rs.lastSeq ?? 0));
    const last = Math.max(...item.items.map((it) => it.m.seq));
    const taken = (r) => {
      r.lastSeq = Math.max(r.lastSeq ?? 0, last);
      dropParts(r);
    };
    let msgId = null;
    if (owed.length) {
      const n = owed.length;
      const content = `${n} message${n === 1 ? "" : "s"} not relayed: ${notRelayed(owed.map((it) => it.m))}`;
      msgId = await postOnce(w, rs, { key: `lost:${last}`, username: "Room", content }, taken);
    } else {
      taken(rs);
      save();
    }
    acked(w, last, item.inst, msgId);
  }

  function endRelay() {
    for (const w of workers.values()) {
      const at = w.queue.findIndex((item) => item.op === "close");
      if (at < 0) continue;
      const from = w.running ? 1 : 0;
      const inst = w.queue[at].inst;
      const items = w.queue.slice(from, at).filter((item) => item.op === "send" && item.inst === inst);
      if (!items.length) continue;
      const rest = w.queue.slice(from, at).filter((item) => !items.includes(item));
      w.queue.splice(from, at - from, ...rest, { op: "lost", items, inst });
    }
  }

  async function closePost(w, item) {
    const rs = state.rooms[w.code];
    // Said back once the close is durable — or when there is no post to close, or this
    // instance's post was already closed by an earlier run — so the app keeps the close
    // until then and hands it to the next child otherwise (#199 I12).
    const done = () => {
      w.open = false;
      send({ t: "closed", room: w.code, createdAt: item.inst ?? null, id: item.id });
    };
    if (!rs?.threadId) return done();
    if (rs.closedAt && !rs.closing && item.inst != null && rs.createdAt === item.inst && !w.open) {
      settle();
      return done();
    }
    // The intent first: a closing line Discord took before an archive or a save failed is
    // found again by its intent, here or after a restart, and not posted twice (#199 I12).
    if (rs.closing?.id !== item.id) {
      rs.closing = { id: item.id, reason: item.reason };
      save();
    }
    try {
      if (!rs.closing.said) {
        await postOnce(w, rs, { key: `close:${item.id}`, username: "Room", content: CLOSE_TEXT[item.reason] }, (r) => {
          r.closing.said = true;
        });
      }
      const tags = await tagsFor(rs.forumId ?? forumId);
      await discord.editThread(rs.threadId, { archived: true, appliedTags: [tags.closed] });
    } catch (e) {
      // A post someone deleted is closed already; waiting on it would hold the room's
      // queue on every launch (#199 C9).
      if (e?.kind !== "missing") throw e;
      delete rs.pending;
    }
    rs.closedAt = clock.now();
    rs.needsYou = false;
    delete rs.closing;
    save();
    done();
  }

  function handle(msg) {
    if (stopped || !msg || typeof msg !== "object") return;
    if (msg.t === "hello") {
      if (started) return;
      if (msg.v !== PROTOCOL || typeof msg.token !== "string" || typeof msg.statePath !== "string") {
        return fail("internal", "Bad hello line.");
      }
      started = true;
      token = msg.token;
      statePath = msg.statePath;
      forumId = msg.forumId ?? null;
      ownerId = msg.ownerId ?? null;
      const loaded = readState(statePath);
      // Begun with no record of its posts (absent, or set aside as unreadable): a post the
      // owner renamed can be found by its marker alone in this life (#305). A file it could
      // not read at all is blocked, and nothing is posted until it is fixed.
      postsForgotten = loaded.fresh === true && !loaded.blocked;
      state = loaded.state;
      // Not swept while the state cannot be read: a say it holds may name a file there, and is
      // sent once a child can read it. What is left meanwhile still counts against the cap.
      incomingRoot = join(dirname(statePath), "attachments");
      if (!loaded.blocked) sweepIncoming();
      if (loaded.blocked) {
        // Not read, so not replaced — and with nowhere to record progress nothing is posted
        // either, or a restart could repeat any number of parts (#199 r5). Fails closed until
        // the file is fixed and the connector starts again.
        storageBlocked = `The Discord state file could not be read (${loaded.blocked}); nothing is posted until it is fixed.`;
        fail("storage_blocked", storageBlocked);
        statePath = null;
      }
      // Prompts asked of an owner paired before this start are no one's to answer now.
      if (!loaded.blocked) cancelOthers();
      if (loaded.aside) {
        fail("internal", `The Discord state file could not be read and was kept aside as ${loaded.aside}; posts will be found again by their marker.`);
      }
      start().catch((e) => fail("internal", e?.message));
      return;
    }
    if (!started) return fail("internal", "Expected hello first.");
    switch (msg.t) {
      case "forum":
        forumId = msg.forumId ?? null;
        wakeForum();
        return;
      case "owner":
        ownerId = msg.ownerId ?? null;
        cancelOthers();
        // A status asked by the old owner is never shown after a re-pair (#206 audit).
        for (const [id, asked] of [...statusAsked]) if (asked.askedBy !== ownerId) statusDone(id, asked.usage ? USAGE_OWNER_CHANGED : OWNER_CHANGED);
        if (awaitingOwner && msg.round === awaitingOwner.round && msg.ownerId === awaitingOwner.userId) {
          awaitingOwner.reply?.("Paired with Gyredeck.")?.catch?.(() => {});
          awaitingOwner = null;
        }
        return;
      case "pair":
        if (!/^\d{6}$/.test(String(msg.code))) return fail("internal", "Pairing code must be 6 digits.");
        if (!/^[0-9a-f]{16,64}$/.test(String(msg.round))) return fail("internal", "Pairing needs its round.");
        pairing = { code: String(msg.code), round: String(msg.round), expiresAt: clock.now() + PAIR_MS, misses: 0 };
        return;
      case "connect": {
        if (typeof msg.room !== "string" || !msg.room) return fail("room_unknown", "connect needs a room.");
        if (!forumId) return fail("no_forum", "Pick a forum channel first.", msg.room);
        // Which room this is, not only its code: without it a reused code could be put in the
        // earlier room's post, so a connect that does not say is refused (#199 r4).
        if (!Number.isFinite(msg.createdAt)) return fail("room_unknown", "connect needs the room's createdAt.", msg.room);
        if (storageBlocked) return fail("storage_blocked", storageBlocked, msg.room);
        const w = worker(msg.room);
        const createdAt = msg.createdAt;
        const known = w.createdAt ?? state.rooms[msg.room]?.createdAt ?? null;
        if (createdAt != null && known != null && createdAt !== known) w.highSeq = 0;
        if (createdAt != null) w.createdAt = createdAt;
        // Another instance's roster, and the names it held, are never this one's (#500).
        if (w.roster?.createdAt !== createdAt) forgetRoster(w);
        w.accepting = true;
        w.members = Array.isArray(msg.members) ? msg.members.map(String) : [];
        const r = msg.resume;
        const resume = r && typeof r === "object" && Number.isFinite(r.lastAcked)
          ? { lastAcked: r.lastAcked, lastMsgId: typeof r.lastMsgId === "string" && r.lastMsgId ? r.lastMsgId : null }
          : null;
        return enqueue(w, { op: "open", members: w.members, createdAt, resume });
      }
      case "message": {
        // Refused at connect for storage, and said then: no `room_unknown` per message on top,
        // which would bury the reason (#199 r6).
        if (storageBlocked) return;
        const w = workers.get(msg.room);
        if (!w?.accepting) return fail("room_unknown", "That room is not connected.", msg.room);
        const seq = Number(msg.seq);
        if (!Number.isFinite(seq)) return;
        if (seq <= w.highSeq) {
          // Already on Discord: said again, because the app keeps every line until it is
          // acknowledged and hands them all to a restarted child (#199). A seq still queued
          // here is acknowledged when it posts.
          const rs = state.rooms[msg.room];
          if (seq <= (rs?.lastSeq ?? 0)) acked(w, seq, w.createdAt, rs.lastMsgId ?? rs.threadId ?? null);
          return;
        }
        w.highSeq = seq;
        const m = {
          seq,
          sender: String(msg.sender ?? ""),
          // Who said it, as the room knows them, so a Reply can address them (#205).
          senderId: typeof msg.senderId === "string" && msg.senderId ? msg.senderId : null,
          to: String(msg.to ?? "everyone"),
          toOwner: msg.toOwner === true,
          // The asker marked it yes/no; only `true` on an ask counts (#205).
          yesNo: msg.yesNo === true,
          kind: String(msg.kind ?? "tell"),
          text: String(msg.text ?? ""),
        };
        // The room's copies of the files it carries, for the first part to take along (#375).
        const files = Array.isArray(msg.files)
          ? msg.files.filter((f) => typeof f?.path === "string" && f.path).slice(0, FILES_MAX).map((f) => ({ path: f.path, name: displayName(f.name ?? basename(f.path)) }))
          : [];
        if (files.length) m.files = files;
        // Only an ask carries an approval request; a malformed one is relayed as plain text,
        // with no line asking for a code (#207).
        const approval = m.kind === "ask" ? approvalOf(msg.approval) : null;
        if (approval) {
          m.approval = approval;
          if (msg.withheld === true) m.withheld = true;
        }
        // Held since the room said it, not since this child was handed it: a line kept over a
        // quit reaches Discord at the next launch marked "(delayed)" (#199 I3).
        const said = typeof msg.ts === "string" ? Date.parse(msg.ts) : NaN;
        const at = Number.isFinite(said) ? Math.min(said, clock.now()) : clock.now();
        return enqueue(w, { op: "send", m, at, sent: 0, inst: w.createdAt });
      }
      case "power": {
        if (storageBlocked) return;
        const w = workers.get(msg.room);
        if (!w?.accepting) return fail("room_unknown", "That room is not connected.", msg.room);
        const id = String(msg.id ?? "");
        const kind = msg.kind;
        if (!/^[0-9a-f]{16}$/.test(id) || (kind !== "sleep" && kind !== "wake")) return;
        if (kind === "wake" && !(Number.isFinite(msg.asleep) && msg.asleep >= 0)) return;
        if (state.rooms[msg.room]?.powered?.includes(id)) return send({ t: "powered", room: msg.room, createdAt: w.createdAt ?? null, id });
        // Handed again — after a wake, or to say it is now late — it is the one already queued.
        const queued = w.queue.find((it) => it.op === "power" && it.id === id);
        if (queued) {
          if (msg.delayed === true) queued.delayed = true;
          return;
        }
        const at = Number.isFinite(msg.at) ? Math.min(msg.at, clock.now()) : clock.now();
        return enqueue(w, { op: "power", id, kind, asleep: kind === "wake" ? msg.asleep : null, at, delayed: msg.delayed === true, inst: w.createdAt });
      }
      case "end":
        return endRelay();
      case "disconnect": {
        const w = workers.get(msg.room);
        if (!w?.accepting) return fail("room_unknown", "That room is not connected.", msg.room);
        w.accepting = false;
        forgetRoster(w);
        for (const [id, p] of Object.entries(prompts())) if (p.room === msg.room) delete prompts()[id];
        for (const [key, i] of Object.entries(posting())) if (i.meta.room === msg.room) delete posting()[key];
        try {
          save();
        } catch {}
        const reason = msg.reason === "closed" || msg.reason === "ended" ? msg.reason : "disconnected";
        return enqueue(w, { op: "close", reason, id: typeof msg.id === "string" && msg.id ? msg.id : null, inst: w.createdAt });
      }
      case "roster": {
        // Only for the instance followed now: one sent before its connect, or for an earlier
        // instance of the code, is dropped and never used (#500).
        const w = workers.get(String(msg.room ?? ""));
        if (!w?.accepting || !Number.isFinite(msg.createdAt) || msg.createdAt !== w.createdAt || !Array.isArray(msg.members)) return;
        const members = msg.members
          .filter((m) => typeof m?.id === "string" && m.id && typeof m?.name === "string")
          .map((m) => ({ id: m.id, name: m.name }));
        w.roster = { createdAt: msg.createdAt, members };
        // Every name this instance has shown, so a pick of one who left is refused by name.
        w.seen ??= new Map();
        for (const m of members) {
          w.seen.delete(m.id);
          w.seen.set(m.id, m.name);
        }
        while (w.seen.size > SEEN_MAX) w.seen.delete(w.seen.keys().next().value);
        return;
      }
      case "status":
        return statusAnswer(msg);
      case "usage":
        return usageAnswer(msg);
      case "said":
        return said(msg);
      case "quiet": {
        const w = workers.get(msg.room);
        if (!w?.accepting) return fail("room_unknown", "That room is not connected.", msg.room);
        return enqueue(w, { op: "quiet" });
      }
      case "quiet_over":
        try {
          dropQuietPrompts(String(msg.room ?? ""));
        } catch (e) {
          fail("storage_blocked", e?.message, msg.room);
        }
        return;
      default:
        return fail("internal", `Unknown message type ${String(msg.t).slice(0, 40)}.`);
    }
  }

  // A close already handed over is finished before stopping, within what the app grants a
  // child at its stdin's end: else every quit leaves each followed post open (#199 I12).
  async function close() {
    if (stopped || closing) return;
    closing = true;
    const pending = [...workers.values()].filter((w) => w.running && w.queue.some((item) => item.op === "close"));
    if (pending.length) {
      const finished = Promise.all(pending.map((w) => w.idle));
      await Promise.race([finished, wait(CLOSE_GRACE_MS)]);
    }
    stopped = true;
    pairing = null;
    spoken.clear();
    if (sweepTimer) clock.clearTimeout(sweepTimer);
    if (incomingTimer) clock.clearTimeout(incomingTimer);
    if (settleTimer) clock.clearTimeout(settleTimer);
    for (const [id, asked] of [...statusAsked]) statusDone(id, asked.usage ? USAGE_UNAVAILABLE : "Status is not available right now.");
    settleTimer = null;
    sweepTimer = null;
    releaseReady();
    wake(false);
    await discord.destroy();
  }

  return {
    handle,
    close,
    redact,
    get ownerId() {
      return ownerId;
    },
  };
}

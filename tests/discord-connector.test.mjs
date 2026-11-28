// #199: the Discord connector child, against an in-memory Discord. No network, no real token.
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { EventEmitter } from "node:events";
import fs from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, symlinkSync, truncateSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { ChannelType, Collection, DiscordAPIError, DiscordjsErrorCodes } from "discord.js";
import { CHOICES_MAX, COMMANDS, createConnector, cutText, ECHO_MAX, FILE_FETCH_MS, MENTION_EMPTY, MENTION_NOT_OWNER, MENTION_NOT_POST, mentionEcho, mentionGone, mentionTaken, FILE_MAX_BYTES, fileKind, parseAddress, MESSAGE_LIMIT, readHeld, RETENTION_MS, ROOM_FILES_MAX_BYTES, ROOM_INCOMING, roomFilesBytes, SEEN_MAX } from "../adapters/discord/connector.mjs";
import { loadState, saveState } from "../adapters/discord/state.mjs";
import { fileKind as bridgeFileKind, ROOM_FILES_MAX_BYTES as BRIDGE_ROOM_FILES_MAX_BYTES, ROOM_INCOMING as BRIDGE_ROOM_INCOMING, roomFilesBytes as bridgeRoomFilesBytes } from "../adapters/bridge/gyredeck-bridge.mjs";
import { createDiscordJs, FIND_PAGES_MAX, FIND_STARTERS_MAX } from "../adapters/discord/discord-js.mjs";
import { createFakeDiscord, fakeClock, flush, kindError } from "./discord/fake.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const SOURCE = join(here, "../adapters/discord/gyredeck-discord.mjs");
const BUNDLE = join(here, "../adapters/discord/dist/gyredeck-discord.mjs");
const CHILD = join(here, "discord/child.mjs");
const TOKEN = "MTIz.fake-bot-token.SECRET-0123456789";
const NO_MENTIONS = { parse: [] };

function tmpState() {
  return join(mkdtempSync(join(tmpdir(), "gd-discord-")), "discord-state.json");
}

// No test reaches the network: a download nobody set up fails.
const noFetch = async (url) => {
  throw new Error(`no network in tests: ${url}`);
};

async function boot({ fake = createFakeDiscord(), clock = fakeClock(), statePath = tmpState(), forumId = "F1", ownerId = null, fetchFile = noFetch } = {}) {
  const lines = [];
  fake.now = () => clock.now();
  const c = createConnector({ discord: fake, clock, out: (l) => lines.push(l), fetchFile });
  c.handle({ t: "hello", v: 1, token: TOKEN, forumId, ownerId, statePath });
  await flush();
  const of = (t) => lines.map((l) => JSON.parse(l)).filter((m) => m.t === t);
  return { c, fake, clock, statePath, lines, of };
}

function message(room, seq, extra = {}) {
  return { t: "message", room, seq, sender: "Gyre", to: "everyone", kind: "tell", text: `m${seq}`, ts: 0, ...extra };
}

const texts = (fake) => fake.sent.map((s) => s.content.split("\n").at(-1));

function deferred() {
  let resolve;
  const promise = new Promise((r) => (resolve = r));
  return { promise, resolve };
}

test("messages reach a room's post one at a time, in seq order", async () => {
  const { c, fake } = await boot();
  const held = [];
  fake.gate = async (op) => {
    if (op !== "send") return;
    const d = deferred();
    held.push(d);
    await d.promise;
  };
  c.handle({ t: "connect", room: "ROOM1", members: ["Gyre", "Codex"] , createdAt: 1 });
  await flush();
  for (const seq of [1, 2, 3]) c.handle(message("ROOM1", seq));
  await flush();
  // Premise: the first send is in flight and unresolved.
  assert.equal(held.length, 1, "only one send may be in flight for a room");
  const attempts = () => fake.log.filter((e) => e.op === "attempt").map((e) => e.content.split("\n").at(-1));
  assert.deepEqual(attempts(), ["m1"]);
  while (held.length) {
    held.shift().resolve();
    await flush();
  }
  assert.deepEqual(texts(fake), ["m1", "m2", "m3"]);
  await c.close();
});

test("a message over 2000 characters is split into ordered parts, header on the first only", async () => {
  const { c, fake, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
  await flush();
  const parts = fake.sent.map((s) => s.content);
  assert.ok(parts.length >= 3, `expected several parts, got ${parts.length}`);
  for (const p of parts) assert.ok(p.length <= 2000, `part of ${p.length} chars`);
  assert.equal(parts.join(""), `→ Codex · ask\n${words}`, "parts rejoin to the exact text, in order");
  assert.equal(parts.filter((p) => p.startsWith("→")).length, 1);
  assert.deepEqual(of("posted"), [{ t: "posted", room: "R", seq: 1, createdAt: 1, msgId: fake.log.filter((e) => e.op === "send").at(-1).id }]);
  await c.close();
});

test("every post the connector makes carries allowed_mentions {parse: []}", async () => {
  const { c, fake, clock } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  c.handle(message("R", 1, { text: "@everyone <@123> <@&456> hi" }));
  c.handle(message("R", 2, { kind: "notice", text: "@here notice" }));
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush();
  await clock.advance(60_000);
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  assert.ok(fake.sent.length >= 4, "premise: message, notice, close line and divider were posted");
  for (const s of fake.sent) assert.deepEqual(s.allowedMentions, NO_MENTIONS);
  await c.close();
});

test("discord.js adapter passes allowed_mentions {parse: []} to webhook, post and client", async () => {
  const seen = {};
  const forum = fakeForum({ tags: [{ id: "t1", name: "open" }, { id: "t2", name: "closed" }] });
  forum.fetchWebhooks = async () => new Collection();
  forum.createWebhook = async () => ({ send: async (body) => (seen.webhook = body) });
  forum.threads = { create: async (opts) => ((seen.post = opts), { id: "T9" }) };
  const { discord, options } = await adapterWith(forum);
  await discord.createPost("F1", { name: "Room R", content: "x", appliedTags: [] });
  await discord.sendWebhook({ forumId: "F1", threadId: "T9", username: "Gyre", content: "@everyone", allowedMentions: { parse: [] } });
  assert.deepEqual(seen.webhook.allowedMentions, NO_MENTIONS);
  assert.equal(seen.webhook.threadId, "T9");
  assert.deepEqual(seen.post.message.allowedMentions, NO_MENTIONS);
  assert.deepEqual(options.allowedMentions, NO_MENTIONS);
});

test("a 429 waits retry_after and keeps the order", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  let limited = false;
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m1") && !limited) {
      limited = true;
      throw kindError("rate", { retryAfter: 5000 });
    }
  };
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  assert.ok(limited, "premise: the first send was refused with 429");
  await clock.advance(4999);
  assert.deepEqual(texts(fake), [], "nothing may go out before retry_after");
  await clock.advance(1);
  assert.deepEqual(texts(fake), ["m1", "m2"]);
  assert.equal(of("error").filter((e) => e.code === "rate_limited").length, 1);
  await c.close();
});

test("while Discord is unreachable messages queue, then flush in order", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  fake.emit("offline");
  for (const seq of [1, 2, 3]) c.handle(message("R", seq));
  await clock.advance(30_000);
  assert.deepEqual(texts(fake), [], "nothing is sent while offline");
  fake.emit("online");
  await flush();
  assert.deepEqual(texts(fake), ["m1", "m2", "m3"]);
  let failed = false;
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m4") && !failed) {
      failed = true;
      throw kindError("network");
    }
  };
  c.handle(message("R", 4));
  c.handle(message("R", 5));
  await flush();
  assert.ok(failed, "premise: a send failed on the network");
  await clock.advance(1000);
  assert.deepEqual(texts(fake), ["m1", "m2", "m3", "m4", "m5"]);
  assert.ok(of("error").some((e) => e.code === "discord_down"));
  await c.close();
});

test("an item held more than 60 s is marked (delayed) on its first line", async () => {
  const { c, fake, clock } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  fake.emit("offline");
  c.handle(message("R", 1));
  c.handle(message("R", 2, { kind: "notice", text: "notice" }));
  await clock.advance(61_000);
  c.handle(message("R", 3));
  await clock.advance(59_000);
  fake.emit("online");
  await flush();
  const firstLines = fake.sent.map((s) => s.content.split("\n")[0]);
  assert.deepEqual(firstLines, ["→ everyone · tell (delayed)", "(delayed)", "→ everyone · tell"]);
  await c.close();
});

test("dedupe by (room, seq) holds across a restart through the state file", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  first.c.handle(message("R", 1));
  first.c.handle(message("R", 2));
  await flush();
  await first.c.close();
  assert.deepEqual(texts(fake), ["m1", "m2"]);

  const second = await boot({ fake, statePath });
  second.c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  for (const seq of [1, 2, 3]) second.c.handle(message("R", seq));
  await flush();
  const after = texts(fake).slice(2).filter((t) => !t.startsWith("—"));
  assert.deepEqual(after, ["m3"], "m1 and m2 were already posted before the restart");
  // Every seq handed over is acknowledged, the two it skipped included: the app trims what it
  // holds for a restarted child only by these (#199).
  assert.deepEqual(second.of("posted").map((p) => [p.room, p.seq]), [["R", 1], ["R", 2], ["R", 3]]);
  assert.equal(JSON.parse(readFileSync(statePath, "utf8")).rooms.R.lastSeq, 3);
  await second.c.close();
});

test("reconnecting the same room reuses its post: unarchive, tag open, divider", async () => {
  const { c, fake, clock, of, statePath } = await boot();
  c.handle({ t: "connect", room: "R", members: ["Gyre"] , createdAt: 1 });
  c.handle(message("R", 1));
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush();
  const [{ threadId }] = of("connected");
  const t = fake.threads.get(threadId);
  assert.equal(t.archived, true);
  assert.deepEqual(t.appliedTags, ["tag-closed"]);
  assert.equal(fake.sent.at(-1).content, "Room closed");
  assert.equal(fake.sent.at(-1).username, "Room");
  assert.ok(JSON.parse(readFileSync(statePath, "utf8")).rooms.R.closedAt);
  c.handle(message("R", 2));
  assert.equal(of("error").at(-1).code, "room_unknown", "a closed room takes no messages");

  await clock.advance(2 * 3_600_000);
  c.handle({ t: "connect", room: "R", members: ["Gyre"] , createdAt: 1 });
  await flush();
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1, "no second post");
  assert.deepEqual(of("connected").at(-1), { t: "connected", room: "R", threadId, createdAt: 1, reopened: true });
  assert.equal(t.archived, false);
  assert.deepEqual(t.appliedTags, ["tag-open"]);
  assert.equal(fake.sent.at(-1).content, "— Reconnected (away 2 h) —");
  assert.equal(fake.sent.at(-1).threadId, threadId);
  assert.equal(JSON.parse(readFileSync(statePath, "utf8")).rooms.R.closedAt, null);
  await c.close();
});

test("a connect with a different createdAt is a new room: new post, fresh seqs, old post left to its 30-day delete", async () => {
  const { c, fake, clock, of, statePath } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1000 });
  c.handle(message("R", 1, { text: "old one" }));
  c.handle(message("R", 2, { text: "old two" }));
  await flush();
  const oldThread = of("connected")[0].threadId;
  c.handle({ t: "connect", room: "R", members: [], createdAt: 2000 });
  c.handle(message("R", 1, { text: "new one" }));
  await flush();
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 2, "a second post for the new room");
  const latest = of("connected").at(-1);
  assert.equal(latest.reopened, false);
  assert.notEqual(latest.threadId, oldThread);
  assert.equal(fake.sent.at(-1).threadId, latest.threadId);
  assert.equal(fake.sent.at(-1).content.split("\n").at(-1), "new one", "seq 1 of the new room is not deduped");
  const rooms = JSON.parse(readFileSync(statePath, "utf8")).rooms;
  assert.equal(rooms.R.createdAt, 2000);
  assert.equal(rooms.R.lastSeq, 1);
  assert.equal(rooms["R@1000"].threadId, oldThread);
  assert.ok(rooms["R@1000"].closedAt, "the old post is dated for deletion");
  await clock.advance(RETENTION_MS + 24 * 3_600_000);
  const deleted = fake.log.filter((e) => e.op === "deleteThread").map((e) => e.id);
  assert.deepEqual(deleted, [oldThread]);
  assert.ok(fake.threads.has(latest.threadId));
  await c.close();
});

test("the same createdAt reopens the same post; a connect without one is refused", async () => {
  const { c, fake, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1000 });
  c.handle(message("R", 1));
  c.handle({ t: "disconnect", room: "R", reason: "disconnected" });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1000 });
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1);
  assert.deepEqual(of("connected").map((m) => m.reopened), [false, true]);
  assert.deepEqual(texts(fake).filter((t) => /^m\d$/.test(t)), ["m1", "m2"]);
  // Without the room's instance the post it belongs in cannot be told, so nothing is done.
  c.handle({ t: "connect", room: "Q", members: [] });
  await flush();
  assert.deepEqual(of("error").map((e) => [e.code, e.room]), [["room_unknown", "Q"]]);
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1);
  await c.close();
});

test("a stored post with no instance is never taken for a named room instance", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  fake.threads.set("T7", { forumId: "F1", archived: true, content: "Room R\nMembers: —\ngyredeck-room: R · -" });
  writeFileSync(statePath, JSON.stringify({ v: 1, rooms: { R: { threadId: "T7", forumId: "F1", lastSeq: 4, openedAt: 1, closedAt: Date.UTC(2026, 9, 27, 8, 0, 0), createdAt: null } } }));
  const { c } = await boot({ fake, statePath });
  // Premise: the old post is still there, inside its 30 days.
  assert.ok(fake.threads.has("T7"));
  c.handle({ t: "connect", room: "R", members: [], createdAt: 200 });
  c.handle(message("R", 1));
  await flush();
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  assert.notEqual(state.rooms.R.threadId, "T7", "the new room got its own post");
  assert.equal(fake.sent.filter((s) => s.threadId === "T7").length, 0, "nothing of the new room went into the old post");
  await c.close();
});

test("closed posts older than 30 days are deleted at start and on the daily tick", async () => {
  const clock = fakeClock();
  const fake = createFakeDiscord();
  fake.threads.set("OLD", { archived: true });
  fake.threads.set("NEARLY", { archived: true });
  fake.threads.set("LIVE", { archived: false });
  const statePath = tmpState();
  const now = clock.now();
  writeFileSync(
    statePath,
    JSON.stringify({
      v: 1,
      rooms: {
        OLD: { threadId: "OLD", lastSeq: 4, openedAt: 0, closedAt: now - RETENTION_MS - 1 },
        NEARLY: { threadId: "NEARLY", lastSeq: 4, openedAt: 0, closedAt: now - RETENTION_MS + 3_600_000 },
        LIVE: { threadId: "LIVE", lastSeq: 4, openedAt: 0, closedAt: null },
      },
    }),
  );
  const { c } = await boot({ fake, clock, statePath });
  const deleted = () => fake.log.filter((e) => e.op === "deleteThread").map((e) => e.id);
  assert.deepEqual(deleted(), ["OLD"], "deleted at start");
  assert.deepEqual(Object.keys(JSON.parse(readFileSync(statePath, "utf8")).rooms).sort(), ["LIVE", "NEARLY"]);
  await clock.advance(24 * 3_600_000 - 1);
  assert.deepEqual(deleted(), ["OLD"], "premise: NEARLY is past 30 days now but the tick has not come");
  await clock.advance(1);
  assert.deepEqual(deleted(), ["OLD", "NEARLY"], "deleted on the daily tick");
  assert.ok(fake.threads.has("LIVE"));
  await c.close();
  assert.equal(clock.pending(), 0, "the daily timer is cleared on close");
});

test("forum tags open/closed are created when missing, and left alone when present", async () => {
  const forum = fakeForum({ tags: [{ id: "t0", name: "bug" }] });
  const { discord } = await adapterWith(forum);
  const ids = await discord.ensureTags("F1", ["open", "closed"]);
  assert.equal(forum.setCalls.length, 1);
  assert.deepEqual(forum.setCalls[0].map((t) => t.name), ["bug", "open", "closed"]);
  assert.ok(ids.open && ids.closed && ids.open !== ids.closed);
  await discord.ensureTags("F1", ["open", "closed"]);
  assert.equal(forum.setCalls.length, 1, "present tags are not re-created");
});

test("closing a post Discord already archived opens it to retag, then archives it again (#199)", async () => {
  const calls = [];
  const thread = {
    id: "F1",
    archived: true,
    async setArchived(v) { calls.push(v ? "archive" : "unarchive"); thread.archived = v; return thread; },
    async setAppliedTags(tags) {
      if (thread.archived) throw Object.assign(new Error("Thread is archived"), { code: 50083, status: 400 });
      calls.push(`tags:${tags}`);
      return thread;
    },
  };
  const { discord } = await adapterWith(thread);
  await discord.editThread("F1", { archived: true, appliedTags: ["closed"] });
  assert.deepEqual(calls, ["unarchive", "tags:closed", "archive"]);
  assert.equal(thread.archived, true);
  calls.length = 0;
  await discord.editThread("F1", { archived: true });
  assert.deepEqual(calls, [], "archived with nothing to retag is left alone");
});

test("a close reads the thread from Discord, not a cache that missed its archive (#199)", async () => {
  const calls = [];
  const thread = {
    id: "F1",
    archived: false,
    refresh() { thread.archived = true; },
    async setArchived(v) { calls.push(v ? "archive" : "unarchive"); thread.archived = v; return thread; },
    async setAppliedTags(tags) {
      if (thread.archived) throw Object.assign(new Error("Thread is archived"), { code: 50083, status: 400 });
      calls.push(`tags:${tags}`);
      return thread;
    },
  };
  const { discord } = await adapterWith(thread);
  await discord.editThread("F1", { archived: true, appliedTags: ["closed"] });
  assert.deepEqual(calls, ["unarchive", "tags:closed", "archive"]);
});

test("a retag alone leaves an archived post open; a close archives it again (#199)", async () => {
  const calls = [];
  const thread = {
    id: "F1",
    archived: true,
    async setArchived(v) { calls.push(v ? "archive" : "unarchive"); thread.archived = v; return thread; },
    async setAppliedTags(tags) { calls.push(`tags:${tags}`); return thread; },
  };
  const { discord } = await adapterWith(thread);
  await discord.editThread("F1", { appliedTags: ["open"] });
  assert.deepEqual(calls, ["unarchive", "tags:open"]);
  assert.equal(thread.archived, false, "its callers act on a live thread, which a message opens anyway");
  thread.archived = true;
  calls.length = 0;
  await discord.editThread("F1", { archived: true, appliedTags: ["closed"] });
  assert.deepEqual(calls, ["unarchive", "tags:closed", "archive"]);
  assert.equal(thread.archived, true);
});

test("a close on an archived post that fails between steps ends archived on its retry (#199)", async () => {
  for (const cut of ["tags", "archive"]) {
    const calls = [];
    let refuse = 1;
    const refused = (step) => {
      if (step !== cut || refuse-- <= 0) return;
      calls.push(`${step}:refused`);
      throw Object.assign(new Error("Internal Server Error"), { status: 500 });
    };
    const thread = {
      id: "F1",
      archived: true,
      async setArchived(v) { if (v) refused("archive"); calls.push(v ? "archive" : "unarchive"); thread.archived = v; return thread; },
      async setAppliedTags(tags) { refused("tags"); calls.push(`tags:${tags}`); return thread; },
    };
    const { discord } = await adapterWith(thread);
    await assert.rejects(discord.editThread("F1", { archived: true, appliedTags: ["closed"] }), cut);
    assert.equal(thread.archived, false, `${cut}: premise, left open by the failure`);
    await discord.editThread("F1", { archived: true, appliedTags: ["closed"] });
    assert.equal(thread.archived, true, cut);
    assert.equal(calls.at(-1), "archive", cut);
  }
});

test("pairing accepts only the exact code, in a DM, within 10 minutes, once", async () => {
  const { c, fake, clock, of } = await boot();
  const dm = (text, userId = "U1") => fake.emit("dm", { userId, username: `user-${userId}`, text });
  c.handle({ t: "pair", code: "482913" , round: "0000000000000001" });
  dm("482913 ");
  dm(" 482913");
  dm("48291");
  dm("4829130");
  dm("code 482913");
  assert.deepEqual(of("paired"), [], "near misses are refused");
  c.handle({ t: "pair", code: "482913" , round: "0000000000000002" });
  await clock.advance(10 * 60_000 + 1);
  dm("482913");
  assert.deepEqual(of("paired"), [], "an expired code is refused");

  c.handle({ t: "pair", code: "482913" , round: "0000000000000003" });
  await clock.advance(9 * 60_000);
  dm("482913", "U7");
  assert.deepEqual(of("paired"), [{ t: "paired", ownerId: "U7", username: "user-U7", round: "0000000000000003" }]);
  dm("482913", "U8");
  assert.equal(of("paired").length, 1, "a code pairs once");
  await c.close();
});

test("paired echoes the round of the pair line that opened its window, never an earlier one", async () => {
  const { c, fake, of } = await boot();
  const dm = (text) => fake.emit("dm", { userId: "U1", username: "owner", text });
  c.handle({ t: "pair", code: "111111", round: "aaaaaaaaaaaaaaaa" });
  c.handle({ t: "pair", code: "222222", round: "bbbbbbbbbbbbbbbb" });
  dm("111111");
  assert.deepEqual(of("paired"), [], "the replaced code no longer pairs");
  dm("222222");
  assert.deepEqual(of("paired").map((p) => p.round), ["bbbbbbbbbbbbbbbb"]);
  c.handle({ t: "pair", code: "333333" });
  assert.equal(of("error").at(-1)?.code, "internal", "a pair line without its round is refused");
  await c.close();
});

test("five wrong codes in one pairing window lock it; a new pair starts afresh", async () => {
  const { c, fake, of } = await boot();
  const dm = (text) => fake.emit("dm", { userId: "U1", username: "owner", text });
  const wrong = (n) => { for (let i = 0; i < n; i++) dm(`00000${i}`); };
  c.handle({ t: "pair", code: "482913" , round: "0000000000000004" });
  wrong(4);
  c.handle({ t: "pair", code: "482913" , round: "0000000000000005" });
  wrong(4);
  dm("482913");
  assert.equal(of("paired").length, 1, "four misses per window are allowed, and a new pair resets the count");
  assert.deepEqual(of("error"), []);

  c.handle({ t: "pair", code: "771204" , round: "0000000000000006" });
  wrong(5);
  assert.deepEqual(of("error").map((e) => e.code), ["pairing_locked"]);
  dm("771204");
  wrong(5);
  assert.equal(of("paired").length, 1, "a locked window accepts nothing");
  assert.equal(of("error").length, 1, "locked once");

  c.handle({ t: "pair", code: "771204" , round: "0000000000000007" });
  dm("771204");
  assert.equal(of("paired").length, 2);
  await c.close();
});

test("the discord.js adapter reports only direct messages from people as DMs", async () => {
  const forum = fakeForum({ tags: [] });
  const { discord, client } = await adapterWith(forum);
  const got = [];
  discord.on("dm", (d) => got.push(d.text));
  const msg = (extra) => ({ content: "482913", author: { id: "U1", username: "u", bot: false }, guildId: null, ...extra });
  client.emit("messageCreate", msg({ guildId: "G1" }));
  client.emit("messageCreate", msg({ author: { id: "B2", username: "b", bot: true } }));
  client.emit("messageCreate", msg({ webhookId: "W1" }));
  assert.deepEqual(got, []);
  client.emit("messageCreate", msg());
  assert.deepEqual(got, ["482913"]);
});

test("the token never reaches stdout, the state file or stderr", async () => {
  const fake = createFakeDiscord();
  fake.loginError = kindError("other");
  fake.loginError.message = `request failed: Authorization Bot ${TOKEN}`;
  const { c, lines, statePath } = await boot({ fake });
  assert.ok(lines.length > 0, "premise: an error line was written");
  for (const l of lines) assert.ok(!l.includes(TOKEN), l);
  await c.close();

  const ok = await boot();
  ok.c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  ok.c.handle(message("R", 1, { text: `paste ${TOKEN}` }));
  await flush();
  const state = readFileSync(ok.statePath, "utf8");
  assert.ok(state.includes('"R"'), "premise: the state file was written");
  assert.ok(!state.includes(TOKEN));
  assert.equal(statSync(ok.statePath).mode & 0o777, 0o600);
  await ok.c.close();
  assert.ok(!existsSync(statePath) || !readFileSync(statePath, "utf8").includes(TOKEN));

  const r = await runChild(SOURCE, { mode: "throw-token" });
  assert.notEqual(r.code, 0, "premise: the child died on the uncaught error");
  assert.ok(r.stderr.includes("exploded holding"), `premise: stderr carried the error: ${r.stderr}`);
  assert.ok(!r.stderr.includes(TOKEN) && !r.stdout.includes(TOKEN), r.stderr);
});

test("a refused token reports error bad_token", async () => {
  const fake = createFakeDiscord();
  fake.loginError = kindError("bad_token");
  const { c, of } = await boot({ fake });
  assert.deepEqual(of("error").map((e) => e.code), ["bad_token"]);
  assert.deepEqual(of("ready"), []);
  await c.close();

  for (const how of ["reject", 4004]) {
    const { discord } = await adapterWith(fakeForum({ tags: [] }), { login: how === "reject" ? "TokenInvalid" : how });
    await assert.rejects(withTimeout(discord.login(TOKEN)), (e) => e.kind === "bad_token");
  }
});

test("a bot without the Message Content intent reports error missing_intent", async () => {
  const { discord } = await adapterWith(fakeForum({ tags: [] }), { login: 4014 });
  const fake = createFakeDiscord();
  fake.login = () => withTimeout(discord.login(TOKEN));
  const { c, of } = await boot({ fake });
  await flush();
  assert.deepEqual(of("error").map((e) => e.code), ["missing_intent"]);
  await c.close();
});

test("#199 a login that times out connecting is Discord being down, not an internal fault", async () => {
  for (const code of ["UND_ERR_CONNECT_TIMEOUT", "UND_ERR_HEADERS_TIMEOUT", "UND_ERR_BODY_TIMEOUT"]) {
    const timeout = Object.assign(new Error("Connect Timeout Error (attempted address: discord.com:443, timeout: 10000ms)"), { code });
    const { discord } = await adapterWith(fakeForum({ tags: [] }), { login: timeout });
    await assert.rejects(withTimeout(discord.login(TOKEN)), (e) => e.kind === "network", code);
    const fake = createFakeDiscord();
    fake.login = () => withTimeout(discord.login(TOKEN));
    const { c, of } = await boot({ fake });
    await flush();
    assert.deepEqual(of("error").map((e) => e.code), ["discord_down"], code);
    await c.close();
  }
});

test("ready carries v, bot, applicationId and forums", async () => {
  const { c, of } = await boot();
  assert.deepEqual(of("ready"), [
    { t: "ready", v: 1, bot: { id: "B1", username: "gyre-bot" }, applicationId: "A1", forums: [{ id: "F1", name: "rooms", guildId: "G1", guildName: "Home" }] },
  ]);
  await c.close();
});

for (const [name, entry] of [["source", SOURCE], ["bundle", BUNDLE]]) {
  test(`stdin end shuts the ${name} child down cleanly with no timers left`, async () => {
    assert.ok(existsSync(entry), `${entry} missing — run pnpm discord:build`);
    const r = await runChild(entry, { endAfterReady: true });
    assert.ok(r.ready, `premise: the child reached ready (${r.stdout})`);
    assert.equal(r.code, 0, r.stderr);
    assert.ok(r.afterEndMs < 1500, `exited ${r.afterEndMs} ms after stdin ended; a live timer or socket held it`);
  });
}

function withTimeout(promise, ms = 2000) {
  let timer;
  const timeout = new Promise((_, rej) => (timer = setTimeout(() => rej(new Error("timed out")), ms)));
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

function fakeForum({ tags }) {
  const forum = {
    id: "F1",
    type: ChannelType.GuildForum,
    availableTags: tags,
    setCalls: [],
    async setAvailableTags(list) {
      forum.setCalls.push(list);
      forum.availableTags = list.map((t, i) => ({ id: t.id ?? `new${i}`, name: t.name }));
      return forum;
    },
  };
  return forum;
}

async function adapterWith(forum, { login = "ready" } = {}) {
  let client;
  let options;
  const discord = createDiscordJs({
    makeClient(opts) {
      options = opts;
      client = new EventEmitter();
      client.user = { id: "B1", username: "gyre-bot" };
      client.channels = { fetch: async (id, opts) => (id === forum.id ? (opts?.force && forum.refresh?.(), forum) : null) };
      client.guilds = { cache: new Map() };
      client.destroy = async () => {};
      client.login = async () => {
        if (login instanceof Error) throw login;
        if (login === "TokenInvalid") throw Object.assign(new Error("An invalid token was provided."), { code: DiscordjsErrorCodes.TokenInvalid });
        setImmediate(() => {
          if (typeof login === "number") client.emit("shardDisconnect", { code: login }, 0);
          else client.emit("clientReady", { user: client.user, application: { id: "A1" } });
        });
        return "ok";
      };
      return client;
    },
  });
  if (login === "ready") await discord.login(TOKEN);
  return { discord, get client() { return client; }, get options() { return options; } };
}

function runChild(entry, { mode, endAfterReady = false } = {}) {
  return new Promise((resolve) => {
    const args = [CHILD, entry, ...(mode ? [mode] : [])];
    const child = spawn(process.execPath, args, { stdio: ["pipe", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    let ready = false;
    let endedAt = 0;
    const kill = setTimeout(() => child.kill("SIGKILL"), 8000);
    child.stdout.on("data", (d) => {
      stdout += d;
      if (!ready && stdout.includes('"t":"ready"')) {
        ready = true;
        if (endAfterReady) {
          endedAt = Date.now();
          child.stdin.end();
        }
      }
    });
    child.stderr.on("data", (d) => (stderr += d));
    child.on("exit", (code) => {
      clearTimeout(kill);
      resolve({ code, stdout, stderr, ready, afterEndMs: endedAt ? Date.now() - endedAt : -1 });
    });
    child.stdin.write(`${JSON.stringify({ t: "hello", v: 1, token: TOKEN, forumId: null, ownerId: null, statePath: tmpState() })}\n`);
  });
}

test("the state file is never read or written through a planted link", () => {
  const dir = mkdtempSync(join(tmpdir(), "gd-discord-link-"));
  const path = join(dir, "discord-state.json");
  const target = join(dir, "victim.json");
  const victim = `${JSON.stringify({ v: 1, rooms: { VICTIM: { threadId: "T", lastSeq: 9 } } })}\n`;
  writeFileSync(target, victim);

  // At the temp name the old writer used, predictable from the pid.
  symlinkSync(target, `${path}.${process.pid}.tmp`);
  saveState(path, { v: 1, rooms: { R: { lastSeq: 1 } } });
  assert.equal(readFileSync(target, "utf8"), victim, "the link's target is untouched");
  assert.equal(loadState(path).rooms.R.lastSeq, 1, "premise: the state was written");
  assert.ok(lstatSync(path).isFile() && !lstatSync(path).isSymbolicLink());
  assert.equal((statSync(path).mode & 0o777), 0o600);

  // At the state path itself: refused on read, replaced (not followed) on write.
  const linked = join(dir, "linked-state.json");
  symlinkSync(target, linked);
  assert.deepEqual(loadState(linked), { v: 1, rooms: {} }, "a symlinked state file is not read");
  saveState(linked, { v: 1, rooms: { S: { lastSeq: 2 } } });
  assert.equal(readFileSync(target, "utf8"), victim);
  assert.ok(!lstatSync(linked).isSymbolicLink(), "the link itself was replaced");
  assert.deepEqual(readdirSync(dir).filter((name) => name.endsWith(".tmp") && !name.includes(String(process.pid))), [], "no temp left behind");
});

test("a restart resumes a split message after the last part saved, and resends no part Discord already took", async () => {
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  const run = async ({ dropSave }) => {
    const statePath = tmpState();
    const fake = createFakeDiscord();
    const first = await boot({ fake, statePath });
    first.c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
    await flush();
    let before = null;
    let sends = 0;
    fake.gate = async (op) => {
      if (op !== "send") return;
      sends += 1;
      // The state as it was before part 1 was accepted, to stand for a save that never landed.
      if (sends === 1) before = readFileSync(statePath, "utf8");
      if (sends === 2) await new Promise(() => {}); // the process dies here, part 2 unsent
    };
    first.c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
    await flush();
    const parts = fake.sent.map((s) => s.content);
    assert.equal(parts.length, 1, "premise: part 1 was accepted and part 2 never was");
    if (dropSave) writeFileSync(statePath, before);

    fake.gate = null;
    const second = await boot({ fake, statePath });
    second.c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
    second.c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
    await flush();
    const all = fake.sent.map((s) => s.content).filter((content) => !content.startsWith("—"));
    await second.c.close();
    return all;
  };

  const saved = await run({ dropSave: false });
  assert.equal(saved.join(""), `→ Codex · ask\n${words}`, "every part once, in order: part 1 is not resent");
  assert.equal(new Set(saved).size, saved.length);

  // The crash came after Discord accepted part 1 and before its save: the intent is on disk,
  // so the restart reads part 1 back — past the divider it posts first — and does not resend it.
  const unsaved = await run({ dropSave: true });
  assert.equal(unsaved.join(""), `→ Codex · ask\n${words}`, "every part once, in order");
  assert.equal(new Set(unsaved).size, unsaved.length, "no part sent twice");
});

test("an unknown Discord error keeps the message at the head: retried, delivered once, nothing overtakes", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  let failed = 0;
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m1") && failed === 0) {
      failed += 1;
      throw kindError("other");
    }
  };
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  assert.equal(failed, 1, "premise: the first send failed");
  assert.deepEqual(texts(fake), [], "m2 does not overtake the held m1");
  assert.equal(of("error").at(-1)?.room, "R", "the room says it is held up");
  await clock.advance(1000);
  assert.deepEqual(texts(fake), ["m1", "m2"]);
  assert.deepEqual(of("posted").map((p) => p.seq), [1, 2]);
  await c.close();
});

test("a state save that fails once is retried: nothing is lost or sent twice", async () => {
  const statePath = tmpState();
  const { c, fake, clock, of } = await boot({ statePath });
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  let broke = false;
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m1") && !broke) {
      broke = true;
      chmodSync(dirname(statePath), 0o500);
    }
  };
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  assert.ok(broke, "premise: the save after m1 could not be written");
  assert.deepEqual(texts(fake), ["m1"]);
  assert.deepEqual(of("posted"), [], "not acknowledged while unsaved");
  chmodSync(dirname(statePath), 0o700);
  await clock.advance(1000);
  assert.deepEqual(texts(fake), ["m1", "m2"], "m1 is not sent again, m2 follows");
  assert.deepEqual(of("posted").map((p) => p.seq), [1, 2]);
  assert.equal(JSON.parse(readFileSync(statePath, "utf8")).rooms.R.lastSeq, 2);
  await c.close();
});

test("content Discord refuses three times is replaced by one line, and the next seq follows", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [] , createdAt: 1 });
  await flush();
  let refused = 0;
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m1")) {
      refused += 1;
      throw Object.assign(kindError("rejected"), { message: "Invalid Form Body" });
    }
  };
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await clock.advance(1000);
  assert.equal(refused, 3);
  assert.deepEqual(fake.sent.map((s) => s.content), ["(message #1 from Gyre could not be posted: Invalid Form Body)", "→ everyone · tell\nm2"]);
  assert.deepEqual(of("posted").map((p) => p.seq), [1, 2]);
  await c.close();
});

test("a post created by a run that died before saving it is adopted, never made twice", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  fake.gate = async (op) => {
    if (op === "createPost") {
      // Discord makes the post; the save that would record it never lands.
      chmodSync(dirname(statePath), 0o500);
    }
  };
  first.c.handle({ t: "connect", room: "R", members: ["Gyre"], createdAt: 1700 });
  await flush();
  chmodSync(dirname(statePath), 0o700);
  assert.deepEqual([...fake.threads.keys()], ["T101"], "premise: one post was created");
  assert.equal(existsSync(statePath) ? JSON.parse(readFileSync(statePath, "utf8")).rooms.R : undefined, undefined, "premise: and not recorded");
  fake.gate = null;

  const second = await boot({ fake, statePath });
  second.c.handle({ t: "connect", room: "R", members: ["Gyre"], createdAt: 1700 });
  await flush();
  assert.deepEqual([...fake.threads.keys()], ["T101"], "no T102");
  assert.equal(JSON.parse(readFileSync(statePath, "utf8")).rooms.R.threadId, "T101");
  assert.ok(fake.threads.get("T101").content.endsWith("\ngyredeck-room: R · 1700"));
  await second.c.close();
});

test("two posts for one room instance: the oldest is kept, the other closed for its 30-day delete", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const marker = "Room R\nMembers: —\ngyredeck-room: R · 1700";
  fake.threads.set("T50", { forumId: "F1", archived: false, content: marker, createdAt: 50 });
  fake.threads.set("T40", { forumId: "F1", archived: true, content: marker, createdAt: 40 });
  const { c } = await boot({ fake, statePath });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1700 });
  await flush();
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  assert.equal(state.rooms.R.threadId, "T40", "the oldest is the room's post");
  assert.equal(fake.threads.get("T40").archived, false);
  assert.equal(fake.threads.get("T50").archived, true);
  assert.deepEqual(fake.threads.get("T50").appliedTags, ["tag-closed"]);
  assert.ok(Object.values(state.rooms).some((r) => r.threadId === "T50" && r.closedAt), "recorded for the 30-day delete");
  assert.equal(fake.threads.size, 2, "nothing new created");
  await c.close();
});

/** A forum whose archived posts come in pages of 100, newest first, each archived a second apart. */
function forumWithArchive({ pages, match = null, endless = false, tieAt = null }) {
  const forum = fakeForum({ tags: [] });
  const starters = { fetched: [] };
  const thread = (id, name, at, content = "Room other\nMembers: —\ngyredeck-room: other · 1") => ({
    id, name, parentId: "F1", ownerId: "B1", archived: true, archiveTimestamp: at, createdTimestamp: at,
    fetchStarterMessage: async () => (starters.fetched.push(id), { content }),
  });
  const all = [];
  for (let page = 0; page < pages; page++) {
    for (let i = 0; i < 100; i++) {
      const n = page * 100 + i;
      // `tieAt`: this post was archived in the same millisecond as the one before it.
      const at = 1_000_000_000 - (tieAt !== null && n >= tieAt ? n - 1 : n) * 1000;
      all.push(match && match.at === n ? thread(`A${n}`, match.name, at, match.content) : thread(`A${n}`, "Room other", at));
    }
  }
  forum.threads = {
    fetchActive: async () => ({ threads: new Collection() }),
    fetchArchived: async ({ before }) => {
      const older = all.filter((t) => before === undefined || t.archiveTimestamp < before).slice(0, 100);
      return { threads: new Collection(older.map((t) => [t.id, t])), hasMore: endless || all.indexOf(older.at(-1)) < all.length - 1 };
    },
  };
  return { forum, starters };
}

test("findPosts fetches only posts with the room's name, and finds one far back in the archive", async () => {
  const marker = "gyredeck-room: R · 1700";
  const { forum, starters } = forumWithArchive({ pages: 14, match: { at: 1234, name: "Room R", content: `Room R\nMembers: —\n${marker}` } });
  const { discord } = await adapterWith(forum);
  const { found, complete } = await discord.findPosts("F1", { name: "Room R", marker });
  assert.deepEqual(found.map((p) => p.id), ["A1234"], "found on page 13, past the old 1,000");
  assert.equal(complete, true);
  assert.deepEqual(starters.fetched, ["A1234"], "only the post with the room's name had its first message fetched");
});

test("findPosts says when the safety cap stopped it short", async () => {
  const { forum } = forumWithArchive({ pages: FIND_PAGES_MAX + 2, endless: true });
  const { discord } = await adapterWith(forum);
  const { complete } = await discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1" });
  assert.equal(complete, false);
});

test("an incomplete search still connects, and says so for the room", async () => {
  const fake = createFakeDiscord();
  fake.findIncomplete = true;
  const { c, of } = await boot({ fake });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1700 });
  await flush();
  assert.deepEqual(of("error").map((e) => [e.code, e.room]), [["reconcile_incomplete", "R"]]);
  assert.equal(of("connected").length, 1, "the room is still followed");
  await c.close();
});

test("a short write never replaces the state: the old bytes stay and the save throws", () => {
  const path = tmpState();
  saveState(path, { v: 1, rooms: { R: { lastSeq: 7 } } });
  const before = readFileSync(path);
  // A disk that takes ten bytes, then no more.
  let given = 0;
  const short = (fd, buffer, offset, length) => {
    const n = Math.max(0, Math.min(length, 10 - given));
    given += n;
    return n;
  };
  assert.throws(() => saveState(path, { v: 1, rooms: { R: { lastSeq: 8 }, S: { lastSeq: 1 } } }, { writeSync: short }));
  assert.ok(given > 0, "premise: some bytes went out before the disk filled");
  assert.deepEqual(readFileSync(path), before);
  assert.deepEqual(readdirSync(dirname(path)).filter((name) => name.endsWith(".tmp")), [], "no temp left behind");
});

test("a corrupt state file is kept aside and said, not read as empty in silence", async () => {
  const statePath = tmpState();
  writeFileSync(statePath, '{"v":1,"rooms":{"R":');
  const { c, of } = await boot({ statePath });
  const aside = readdirSync(dirname(statePath)).filter((name) => name.includes(".bad-"));
  assert.equal(aside.length, 1, "the bad file is kept");
  assert.equal(readFileSync(join(dirname(statePath), aside[0]), "utf8"), '{"v":1,"rooms":{"R":');
  assert.equal(of("error").filter((e) => e.code === "internal" && /kept aside/.test(e.message)).length, 1);
  await c.close();
});

test("an ACK names the room instance its message belonged to, even when it lands after a reconnect", async () => {
  const { c, fake, of } = await boot();
  const held = deferred();
  fake.gate = async (op, args) => {
    if (op === "send" && args.content.endsWith("m1")) await held.promise;
  };
  c.handle({ t: "connect", room: "R", members: [], createdAt: 100 });
  c.handle(message("R", 1));
  await flush();
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 200 });
  held.resolve();
  await flush();
  assert.deepEqual(of("posted").map((p) => [p.seq, p.createdAt]), [[1, 100]]);
  await c.close();
});

test("with saves failing, no part goes out: the intent is durable first, so a restart repeats none", async () => {
  const words = Array.from({ length: 1400 }, (_, i) => `word${i}`).join(" ");
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  chmodSync(dirname(statePath), 0o500);
  first.c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
  await first.clock.advance(10_000);
  await first.clock.advance(10_000);
  const sentWhileFailing = fake.sent.length;
  chmodSync(dirname(statePath), 0o700);
  assert.ok(first.of("error").length >= 1, "premise: the failing save was reported");
  assert.equal(sentWhileFailing, 0, "no part goes out before its intent is on disk");

  const second = await boot({ fake, statePath });
  second.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  second.c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
  await flush();
  const parts = fake.sent.map((s) => s.content).filter((content) => !content.startsWith("—"));
  const repeats = parts.length - new Set(parts).size;
  assert.equal(repeats, 0, `${repeats} parts repeated`);
  assert.equal(parts.join(""), `→ Codex · ask\n${words}`);
  await second.c.close();
});

test("a state file that cannot be read is reported and never saved over", async () => {
  const statePath = tmpState();
  const bytes = `${JSON.stringify({ v: 1, rooms: { R: { threadId: "T1", lastSeq: 17 } } })}\n`;
  writeFileSync(statePath, bytes);
  chmodSync(statePath, 0o000);
  try {
    const { c, of } = await boot({ statePath });
    c.handle({ t: "connect", room: "S", members: [], createdAt: 1 });
    c.handle(message("S", 1));
    await flush();
    assert.ok(of("error").some((e) => e.code === "storage_blocked" && /could not be read/.test(e.message)), JSON.stringify(of("error")));
    await c.close();
  } finally {
    chmodSync(statePath, 0o600);
  }
  assert.equal(readFileSync(statePath, "utf8"), bytes, "the bytes are as they were");
});

test("Discord is told paired only after the app accepts that round", async () => {
  const { c, fake, of } = await boot();
  const replies = [];
  const dm = (text) => fake.emit("dm", { userId: "U1", username: "owner", text, reply: async (line) => replies.push(line) });
  c.handle({ t: "pair", code: "111111", round: "aaaaaaaaaaaaaaaa" });
  dm("111111");
  assert.equal(of("paired").length, 1);
  assert.deepEqual(replies, ["Code received — check Gyredeck."]);
  c.handle({ t: "owner", ownerId: "U1", round: "bbbbbbbbbbbbbbbb" });
  assert.deepEqual(replies, ["Code received — check Gyredeck."], "another round's owner line says nothing");
  c.handle({ t: "owner", ownerId: "U1", round: "aaaaaaaaaaaaaaaa" });
  assert.deepEqual(replies, ["Code received — check Gyredeck.", "Paired with Gyredeck."]);
  await c.close();
});

test("findPosts finds a post archived in the same millisecond as the end of a page", async () => {
  const marker = "gyredeck-room: R · 1700";
  // Post 100 opens page 2 and shares post 99's millisecond, the last of page 1.
  const { forum } = forumWithArchive({ pages: 3, tieAt: 100, match: { at: 100, name: "Room R", content: `Room R\nMembers: —\n${marker}` } });
  const { discord } = await adapterWith(forum);
  const { found, complete } = await discord.findPosts("F1", { name: "Room R", marker });
  assert.deepEqual(found.map((p) => p.id), ["A100"]);
  assert.equal(complete, true);
});

test("with the state file blocked nothing is connected or posted, so nothing can repeat", async () => {
  const dir = mkdtempSync(join(tmpdir(), "gd-discord-blocked-"));
  const statePath = join(dir, "discord-state.json");
  writeFileSync(join(dir, "elsewhere.json"), `${JSON.stringify({ v: 1, rooms: {} })}\n`);
  symlinkSync(join(dir, "elsewhere.json"), statePath);
  const fake = createFakeDiscord();
  const { c, of } = await boot({ fake, statePath });
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  c.handle(message("R", 1, { text: words, to: "Codex", kind: "ask" }));
  await flush();
  assert.equal(fake.sent.length, 0, "not one part went out");
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 0, "nor a post");
  assert.deepEqual(of("posted"), [], "and nothing is acknowledged");
  assert.ok(of("error").some((e) => e.room === "R" && /nothing is posted/.test(e.message)), JSON.stringify(of("error")));
  await c.close();
});

// ── ported from the r4 and r5 stand-in audits ──
const auditLine = (s) => s.content.split("\n").at(-1).replace(/^— Reconnected.*—$/, "— Reconnected —");
const auditTexts = (fake) => fake.sent.map(auditLine);
const dividerState = join(mkdtempSync(join(tmpdir(), "gd-standin-")), "discord-state.json");

test("(ported from the r5 stand-in) a restarted child replays two draining batches of one instance in order, every seq ACKed once", async () => {
  const { c, fake, of } = await boot();
  // What Hub::attach sends for draining [(m1), (m2)] then the connected room with m3.
  c.handle({ t: "connect", room: "R", members: ["Gyre"], createdAt: 1 });
  c.handle(message("R", 1));
  c.handle({ t: "disconnect", room: "R", reason: "disconnected" });
  c.handle({ t: "connect", room: "R", members: ["Gyre"], createdAt: 1 });
  c.handle(message("R", 2));
  c.handle({ t: "disconnect", room: "R", reason: "disconnected" });
  c.handle({ t: "connect", room: "R", members: ["Gyre"], createdAt: 1 });
  c.handle(message("R", 3));
  await flush();
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1, "one post for one instance");
  assert.deepEqual(auditTexts(fake), ["m1", "Disconnected", "— Reconnected —", "m2", "Disconnected", "— Reconnected —", "m3"]);
  assert.deepEqual(of("posted").map((p) => [p.seq, p.createdAt]), [[1, 1], [2, 1], [3, 1]]);
  assert.deepEqual(of("error"), []);
  await c.close();
});

test("(ported from the r5 stand-in) draining batches of an earlier instance go to the old post, the current room to its own", async () => {
  const { c, fake, of, statePath } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  c.handle(message("R", 1));
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 2 });
  c.handle(message("R", 1));
  c.handle({ t: "disconnect", room: "R", reason: "disconnected" });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 2 });
  c.handle(message("R", 2));
  await flush();
  assert.equal(fake.log.filter((e) => e.op === "createPost").length, 2, "one post per instance");
  const [oldPost, newPost] = of("connected").map((e) => e.threadId);
  assert.notEqual(oldPost, newPost);
  assert.deepEqual(fake.sent.filter((s) => s.threadId === oldPost).map(auditLine), ["m1", "Room closed"]);
  assert.deepEqual(fake.sent.filter((s) => s.threadId === newPost).map(auditLine), ["m1", "Disconnected", "— Reconnected —", "m2"]);
  assert.deepEqual(of("posted").map((p) => [p.seq, p.createdAt]), [[1, 1], [1, 2], [2, 2]]);
  const saved = JSON.parse(readFileSync(statePath, "utf8")).rooms;
  assert.equal(saved.R.createdAt, 2);
  assert.equal(saved["R@1"].threadId, oldPost);
  await c.close();
});

/** Child 1 left: instance A (100) closed with post TA; instance B (200) live with post TB and m1 posted. */
function seedReused() {
  const fake = createFakeDiscord();
  fake.threads.set("TA", { forumId: "F1", archived: true, content: "Room R\nMembers: —\ngyredeck-room: R · 100" });
  fake.threads.set("TB", { forumId: "F1", archived: false, content: "Room R\nMembers: —\ngyredeck-room: R · 200" });
  const statePath = tmpState();
  writeFileSync(statePath, JSON.stringify({ v: 1, rooms: {
    // Closed an hour before the fake clock's start, well inside the 30-day retention.
    "R@100": { threadId: "TA", forumId: "F1", lastSeq: 5, openedAt: 1, closedAt: Date.UTC(2026, 9, 27, 8, 0, 0), createdAt: 100 },
    R: { threadId: "TB", forumId: "F1", lastSeq: 1, openedAt: 3, closedAt: null, createdAt: 200 },
  } }));
  return { fake, statePath };
}

test("(ported from the r4 stand-in) control: without a draining replay the saved progress dedupes B's seq 1", async () => {
  const { fake, statePath } = seedReused();
  const { c } = await boot({ fake, statePath });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 200 });
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  const toB = fake.sent.filter((s) => s.threadId === "TB").map((s) => s.content.split("\n").at(-1)).filter((t) => /^m\d$/.test(t));
  assert.deepEqual(toB, ["m2"], "premise: the state file's lastSeq 1 keeps m1 off Discord");
  await c.close();
});

test("(ported from the r4 stand-in) a draining replay of the code's earlier instance must not lose the live instance's progress", async () => {
  const { fake, statePath } = seedReused();
  const { c, of } = await boot({ fake, statePath });
  // Exactly Rust Hub::attach for draining {R: A} then rooms {R: B}.
  c.handle({ t: "connect", room: "R", members: [], createdAt: 100 });
  c.handle(message("R", 6));
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 200 });
  c.handle(message("R", 1));
  c.handle(message("R", 2));
  await flush();
  const toA = fake.sent.filter((s) => s.threadId === "TA").map((s) => s.content.split("\n").at(-1));
  const toB = fake.sent.filter((s) => s.threadId === "TB").map((s) => s.content.split("\n").at(-1)).filter((t) => /^m\d$/.test(t));
  assert.ok(toA.includes("m6") && toA.includes("Room closed"), `premise: A's last line and close reached TA: ${JSON.stringify(toA)}`);
  assert.deepEqual(of("posted").map((p) => [p.seq, p.createdAt]), [[6, 100], [1, 200], [2, 200]]);
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  assert.equal(state.rooms.R.threadId, "TB", "B is back on its own post");
  const problems = [];
  if (state.rooms["R@200"] !== undefined) problems.push(`B's live post is recorded as closed (for the 30-day delete): ${JSON.stringify(state.rooms["R@200"])}`);
  if (JSON.stringify(toB) !== JSON.stringify(["m2"])) problems.push(`B's seq 1 was already on Discord, so only m2 may follow; got ${JSON.stringify(toB)}`);
  assert.deepEqual(problems, []);
  await c.close();
});

test("(ported from the r4 stand-in) while the state cannot be saved, the open retries post no second divider", async () => {
  const fake = createFakeDiscord();
  const clock = fakeClock();
  const lines = [];
  const c = createConnector({ discord: fake, clock, out: (l) => lines.push(l) });
  c.handle({ t: "hello", v: 1, token: TOKEN, forumId: "F1", ownerId: null, statePath: dividerState });
  await flush();
  chmodSync(dirname(dividerState), 0o500);
  try {
    c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
    await flush();
    assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1, "premise: the post was created");
    assert.ok(lines.some((l) => /"code":"internal"/.test(l)), "premise: the failed save was reported");
    // Retry ticks: 1 s, 2 s, 4 s, 8 s.
    for (const ms of [1000, 2000, 4000, 8000]) await clock.advance(ms);
    const dividers = fake.sent.filter((s) => /^— Reconnected/.test(s.content));
    assert.equal(fake.log.filter((e) => e.op === "createPost").length, 1, "still one post");
    assert.equal(dividers.length, 0, `${dividers.length} "— Reconnected —" lines went into the post while nothing was reconnected`);
  } finally {
    chmodSync(dirname(dividerState), 0o700);
    await c.close();
  }
});

test("with storage blocked each room says why once, and no room_unknown buries it", async () => {
  const dir = mkdtempSync(join(tmpdir(), "gd-discord-blocked2-"));
  const statePath = join(dir, "discord-state.json");
  writeFileSync(join(dir, "elsewhere.json"), `${JSON.stringify({ v: 1, rooms: {} })}\n`);
  symlinkSync(join(dir, "elsewhere.json"), statePath);
  const { c, of } = await boot({ statePath });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  for (const seq of [1, 2, 3]) c.handle(message("R", seq));
  await flush();
  assert.deepEqual(of("error").map((e) => [e.code, e.room ?? null]), [["storage_blocked", null], ["storage_blocked", "R"]]);
  await c.close();
});

test("an earlier instance replayed for its last lines leaves the live one open, not marked for deletion", async () => {
  const { fake, statePath } = seedReused();
  const { c } = await boot({ fake, statePath });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 100 });
  c.handle(message("R", 6));
  c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush();
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  assert.equal(state.rooms["R@200"]?.threadId, "TB", "premise: the live instance was set aside while the earlier one drained");
  assert.equal(state.rooms["R@200"].closedAt, null, "and is not closed, so the 30-day sweep never takes it");
  await c.close();
});

// ── #199 r7: the invariants the audit found open (199-invariants.md §5), one proof each ──

test("I19: a forum missing at open parks the room; the forum line wakes it and nothing handed over is lost", async () => {
  const fake = createFakeDiscord();
  fake.gate = async (op) => { if (op === "ensureTags") throw kindError("missing"); };
  const b = await boot({ fake });
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  b.c.handle(message("R", 1));
  b.c.handle(message("R", 2));
  await flush();
  assert.deepEqual(b.of("error").map((e) => e.code), ["no_forum"], "said once, and the lines behind it are taken, not refused");
  fake.gate = null;
  b.c.handle({ t: "forum", forumId: "F1" });
  await flush(4);
  assert.deepEqual(texts(fake), ["m1", "m2"]);
  assert.deepEqual(b.of("posted").map((p) => p.seq), [1, 2]);
});

test("I19: a forum that comes back without a forum line is found by the retry", async () => {
  const fake = createFakeDiscord();
  let missing = true;
  fake.gate = async (op) => { if (op === "ensureTags" && missing) throw kindError("missing"); };
  const b = await boot({ fake });
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  b.c.handle(message("R", 1));
  await flush();
  missing = false;
  await b.clock.advance(2_000);
  await flush(4);
  assert.deepEqual(texts(fake), ["m1"]);
});

test("I12: a close taken just before stdin ends is finished: closing line, archive, closedAt, and `closed` said", async () => {
  const b = await boot();
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  b.c.handle(message("R", 1));
  await flush();
  assert.deepEqual(texts(b.fake), ["m1"], "premise");
  const { editThread, sendWebhook } = b.fake;
  const released = deferred();
  b.fake.sendWebhook = async (args) => { await released.promise; if (b.fake.destroyed) throw kindError("network"); return sendWebhook(args); };
  b.fake.editThread = async (...a) => { if (b.fake.destroyed) throw kindError("network"); return editThread(...a); };
  b.c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush(2);
  const closing = b.c.close();
  released.resolve();
  await closing;
  await flush();
  assert.deepEqual(texts(b.fake).slice(1), ["Room closed"]);
  assert.ok(loadState(b.statePath).rooms.R?.closedAt, "closedAt is durable, so the post is deleted after 30 days");
  assert.deepEqual(b.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: null }]);
});

test("I12: a close of a post an earlier run already closed is said done without posting again", async () => {
  const statePath = tmpState();
  const first = await boot({ statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  first.c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush(4);
  assert.equal(first.of("closed").length, 1, "premise");
  await first.c.close();
  const next = await boot({ statePath, fake: first.fake });
  const sent = first.fake.sent.length;
  next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  next.c.handle({ t: "disconnect", room: "R", reason: "closed" });
  await flush(4);
  assert.deepEqual(next.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: null }]);
  assert.ok(!first.fake.sent.slice(sent).some((s) => s.content === "Room closed"), "no second closing line");
});

test("I21: at the relay's end, what is still queued is said once, by seq and sender, before the close", async () => {
  const fake = createFakeDiscord();
  const b = await boot({ fake });
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  const held = deferred();
  fake.gate = async (op) => { if (op === "send") await held.promise; };
  b.c.handle(message("R", 40));
  for (const [seq, sender] of [[41, "Codex"], [42, "Gyre Assistant"], [43, "Codex"], [47, "Codex"]]) b.c.handle(message("R", seq, { sender }));
  b.c.handle({ t: "disconnect", room: "R", reason: "closed" });
  b.c.handle({ t: "end" });
  fake.gate = null;
  held.resolve();
  await flush(6);
  assert.deepEqual(texts(fake), ["m40", "4 messages not relayed: #41–#43, #47 from Codex, Gyre Assistant", "Room closed"]);
  assert.deepEqual(b.of("posted").map((p) => p.seq), [40, 47], "taken, so the app does not count them again");
  assert.equal(loadState(b.statePath).rooms.R.lastSeq, 47);
});

// ── #199 option B (199-invariants-v2.md §7.3, §8): postOnce, the durable close, recovery ──

/** Discord takes the first post `match` picks, and the reply to it is lost on the way back. */
function loseReplyOnce(fake, match) {
  const seen = { lost: false };
  fake.after = async (op, args) => {
    if (op === "send" && !seen.lost && match(args.content)) {
      seen.lost = true;
      throw kindError("network");
    }
  };
  return seen;
}

const count = (fake, pred) => fake.sent.filter((s) => pred(s.content)).length;

test("postOnce, every site: a post Discord took whose reply was lost is read back, not made again", async () => {
  const sites = {
    async line(b) {
      const seen = loseReplyOnce(b.fake, (t) => t.endsWith("m1"));
      b.c.handle(message("R", 1));
      await b.clock.advance(2_000);
      return [seen, (t) => t.endsWith("m1")];
    },
    async divider(b) {
      b.c.handle({ t: "disconnect", room: "R", reason: "closed" });
      await flush();
      await b.clock.advance(60_000);
      const seen = loseReplyOnce(b.fake, (t) => t.startsWith("— Reconnected"));
      b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
      await b.clock.advance(2_000);
      return [seen, (t) => t.startsWith("— Reconnected")];
    },
    async close(b) {
      const seen = loseReplyOnce(b.fake, (t) => t === "Room closed");
      b.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
      await b.clock.advance(2_000);
      assert.deepEqual(b.of("closed").map((e) => e.id), ["c1"]);
      return [seen, (t) => t === "Room closed"];
    },
    async lost(b) {
      const held = deferred();
      b.fake.gate = async (op) => { if (op === "send") await held.promise; };
      b.c.handle(message("R", 40));
      b.c.handle(message("R", 41));
      b.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
      b.c.handle({ t: "end" });
      b.fake.gate = null;
      const seen = loseReplyOnce(b.fake, (t) => t.includes("not relayed"));
      held.resolve();
      await b.clock.advance(2_000);
      return [seen, (t) => t.includes("not relayed")];
    },
    async instead(b) {
      b.fake.gate = async (op, args) => {
        if (op === "send" && args.content.endsWith("m1")) throw Object.assign(kindError("rejected"), { message: "Invalid Form Body" });
      };
      const seen = loseReplyOnce(b.fake, (t) => t.startsWith("(message #1"));
      b.c.handle(message("R", 1));
      await b.clock.advance(5_000);
      return [seen, (t) => t.startsWith("(message #1")];
    },
  };
  for (const [name, run] of Object.entries(sites)) {
    const b = await boot();
    b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
    await flush();
    const [seen, pick] = await run(b);
    assert.ok(seen.lost, `${name}: premise, Discord took the post and its reply was lost`);
    assert.equal(count(b.fake, pick), 1, `${name}: posted once`);
    assert.ok(b.fake.log.some((e) => e.op === "fetchMessages"), `${name}: it was read back`);
    await b.c.close();
  }
});

test("a close whose archive Discord refuses once is said closed only after its retry archives it (#199)", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  let refuse = 1;
  let tries = 0;
  fake.gate = async (op) => { if (op === "editThread" && tries++ < refuse) throw kindError("other"); };
  c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
  await flush();
  assert.deepEqual(of("closed"), [], "nothing said while the archive is refused");
  await clock.advance(60_000);
  assert.deepEqual(of("closed").map((e) => e.id), ["c1"]);
  assert.equal(tries, 2, "premise: refused once, then tried again");
  assert.ok(fake.log.some((e) => e.op === "editThread" && e.archived), "the retry archived it");
  await c.close();
});

test("T8 (ported from the r7 audit): a closing line taken before the archive failed is not posted again by the next child", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  let failed = false;
  fake.gate = async (op) => {
    if (op === "editThread" && !failed) { failed = true; throw kindError("network"); }
  };
  first.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
  await flush();
  assert.equal(count(fake, (t) => t === "Room closed"), 1, "premise: close line accepted");
  assert.equal(loadState(statePath).rooms.R.closedAt, null, "premise: close not durable");
  fake.gate = null;
  const next = await boot({ fake, statePath });
  next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
  next.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
  await flush();
  assert.equal(count(fake, (t) => t === "Room closed"), 1, "one closing line");
  assert.equal(count(fake, (t) => t.startsWith("— Reconnected")), 0, "a post being closed is not reopened to finish its close");
  assert.ok(loadState(statePath).rooms.R.closedAt);
  assert.deepEqual(next.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: "c1" }]);
});

test("T8: a close cut off after Discord took it, after its save failed, or after its archive, says one closing line across restarts", async () => {
  for (const cut of ["reply", "save", "archive"]) {
    const statePath = tmpState();
    const fake = createFakeDiscord();
    const first = await boot({ fake, statePath });
    first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
    await flush();
    if (cut === "reply") loseReplyOnce(fake, (t) => t === "Room closed");
    if (cut === "save") fake.after = async (op) => { if (op === "send") chmodSync(dirname(statePath), 0o500); };
    if (cut === "archive") fake.gate = async (op) => { if (op === "editThread") chmodSync(dirname(statePath), 0o500); };
    first.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
    await flush();
    chmodSync(dirname(statePath), 0o700);
    fake.after = null;
    fake.gate = null;
    assert.equal(count(fake, (t) => t === "Room closed"), 1, `${cut}: premise, Discord took the closing line`);
    if (cut === "archive") assert.ok(fake.log.some((e) => e.op === "editThread" && e.archived), "archive: premise, the post was archived");
    assert.deepEqual(first.of("closed"), [], `${cut}: premise, the close was not finished`);
    for (let run = 0; run < 2; run++) {
      const next = await boot({ fake, statePath });
      next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
      next.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
      await flush();
      assert.deepEqual(next.of("closed").map((e) => e.id), ["c1"], `${cut}: restart ${run} finishes the close`);
      await next.c.close();
    }
    assert.equal(count(fake, (t) => t === "Room closed"), 1, `${cut}: one closing line in all`);
  }
});

test("T8: with read-back refused, a recovery repeats at most one closing line and says readback_unavailable", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  loseReplyOnce(fake, (t) => t === "Room closed");
  first.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
  await flush();
  fake.after = null;
  assert.equal(count(fake, (t) => t === "Room closed"), 1, "premise: Discord took the closing line");
  fake.gate = async (op) => { if (op === "fetchMessages") throw kindError("permission"); };
  const counts = [];
  for (let run = 0; run < 2; run++) {
    const next = await boot({ fake, statePath });
    next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
    next.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
    await flush();
    counts.push(count(fake, (t) => t === "Room closed"));
    if (run === 0) assert.deepEqual(next.of("error").map((e) => [e.code, e.held]), [["readback_unavailable", undefined]], "a warning, not a held room");
    assert.deepEqual(next.of("closed").map((e) => e.id), ["c1"]);
    await next.c.close();
  }
  assert.deepEqual(counts, [2, 2], "one repeat for the one recovery that could not read back, none after");
});

test("T9 (ported from the r7 audit): a child whose state was lost reads back what the app still owes, and posts it once", async () => {
  const path = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath: path });
  const ts = new Date(first.clock.now()).toISOString();
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  first.c.handle(message("R", 1, { sender: "Codex", text: "one", ts }));
  await flush();
  assert.equal(count(fake, (t) => t.endsWith("one")), 1, "premise: Discord accepted line 1");
  assert.ok(first.of("posted").some((x) => x.seq === 1), "premise: ACK emitted, but could die before Rust reads it");
  await first.c.close();
  writeFileSync(path, "{", "utf8");
  // Relaunched five minutes later: the line is now older than the "(delayed)" mark's 60 s.
  const next = await boot({ fake, statePath: path, clock: fakeClock(first.clock.now() + 5 * 60_000) });
  next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
  next.c.handle(message("R", 1, { sender: "Codex", text: "one", ts }));
  await flush();
  assert.equal(count(fake, (t) => t.endsWith("one")), 1, "one copy");
  assert.deepEqual(next.of("posted").map((p) => p.seq), [1]);
});

test("T9: lost state × (ACK applied or not) × (read-back or refused): no copy where it can read back, at most one extra per owed line where not", async () => {
  for (const applied of [false, true]) {
    for (const refused of [false, true]) {
      const label = `applied=${applied} refused=${refused}`;
      const statePath = tmpState();
      const fake = createFakeDiscord();
      const first = await boot({ fake, statePath });
      const ts = new Date(first.clock.now()).toISOString();
      first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
      first.c.handle(message("R", 1, { ts }));
      first.c.handle(message("R", 2, { ts }));
      await flush();
      const ids = Object.fromEntries(first.of("posted").map((p) => [p.seq, p.msgId]));
      assert.ok(ids[1] && ids[2], `${label}: premise, both lines posted with their message ids`);
      await first.c.close();
      writeFileSync(statePath, "{", "utf8");
      if (refused) fake.gate = async (op) => { if (op === "fetchMessages") throw kindError("permission"); };
      // Relaunched five minutes later, so the owed lines would now render "(delayed)".
      const next = await boot({ fake, statePath, clock: fakeClock(first.clock.now() + 5 * 60_000) });
      const resume = applied ? { lastAcked: 1, lastMsgId: ids[1] } : { lastAcked: 0, lastMsgId: null };
      next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume });
      for (const seq of applied ? [2, 3] : [1, 2, 3]) next.c.handle(message("R", seq, { ts: seq === 3 ? new Date(next.clock.now()).toISOString() : ts }));
      await flush();
      const n = (seq) => count(fake, (t) => t.endsWith(`m${seq}`));
      assert.equal(n(3), 1, `${label}: the new line once`);
      assert.equal(n(1), applied || !refused ? 1 : 2, `${label}: m1`);
      assert.equal(n(2), refused ? 2 : 1, `${label}: m2`);
      assert.deepEqual(next.of("posted").map((p) => p.seq), applied ? [2, 3] : [1, 2, 3], `${label}: every owed line ACKed`);
      assert.equal(next.of("error").some((e) => e.code === "readback_unavailable"), refused, `${label}: said when it could not read back`);
      await next.c.close();
    }
  }
});

test("T14: a close on a post someone deleted finishes as closed and does not hold the room", async () => {
  const b = await boot();
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  const threadId = b.of("connected")[0].threadId;
  b.fake.threads.delete(threadId);
  b.c.handle({ t: "disconnect", room: "R", reason: "closed", id: "c1" });
  await b.clock.advance(2_000);
  assert.deepEqual(b.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: "c1" }]);
  const rs = loadState(b.statePath).rooms.R;
  assert.ok(rs.closedAt, "closedAt saved, so the sweep forgets it");
  assert.equal(rs.closing, undefined);
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  b.c.handle(message("R", 1));
  await b.clock.advance(2_000);
  assert.deepEqual(texts(b.fake), ["m1"], "the queue behind it moves");
  await b.c.close();
});

test("T15: a recovered batch with no post known, none found and no lines creates no post, and its close is said done", async () => {
  const b = await boot();
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
  b.c.handle({ t: "disconnect", room: "R", reason: "ended", id: "c9" });
  await flush();
  assert.ok(b.fake.log.some((e) => e.op === "findPosts"), "premise: it looked for the post");
  assert.equal(b.fake.log.filter((e) => e.op === "createPost").length, 0);
  assert.deepEqual(b.fake.sent, []);
  assert.deepEqual(b.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: "c9" }]);
  await b.c.close();
});

test("a close with reason ended says the app stopped, and `closed` and `posted` carry the close id and message id", async () => {
  const b = await boot();
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  b.c.handle(message("R", 1));
  b.c.handle({ t: "disconnect", room: "R", reason: "ended", id: "e1" });
  await flush();
  assert.deepEqual(texts(b.fake), ["m1", "Room ended — Gyredeck stopped"]);
  const sends = b.fake.log.filter((e) => e.op === "send");
  assert.deepEqual(b.of("posted"), [{ t: "posted", room: "R", seq: 1, createdAt: 1, msgId: sends[0].id }]);
  assert.deepEqual(b.of("closed"), [{ t: "closed", room: "R", createdAt: 1, id: "e1" }]);
  assert.equal(loadState(b.statePath).rooms.R.lastMsgId, sends[1].id, "the anchor is the last message Discord took");
  await b.c.close();
});

test("a line the room said more than 60 s ago, handed over at the next launch, is marked (delayed) at once", async () => {
  const { c, fake, clock } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
  c.handle(message("R", 1, { ts: new Date(clock.now() - 3_600_000).toISOString() }));
  c.handle(message("R", 2, { ts: new Date(clock.now() - 1_000).toISOString() }));
  c.handle(message("R", 3, { ts: "not a time" }));
  await flush();
  assert.deepEqual(fake.sent.map((s) => s.content.split("\n")[0]), ["→ everyone · tell (delayed)", "→ everyone · tell", "→ everyone · tell"]);
  await c.close();
});

test("discord.js adapter: sendWebhook returns the message id; fetchMessages reads after an id, oldest first; a 403 is a permission", async () => {
  const forum = fakeForum({ tags: [] });
  forum.fetchWebhooks = async () => new Collection();
  forum.createWebhook = async () => ({ send: async () => ({ id: "1002", content: "x" }) });
  const asked = [];
  const msg = (id, webhookId, username, content) => [id, { id, webhookId, author: { username }, content }];
  const thread = {
    id: "900",
    messages: {
      fetch: async (opts) => {
        asked.push(opts);
        return new Collection([msg("1003", "W1", "Gyre", "b"), msg("1001", null, "someone", "a")]);
      },
    },
  };
  const a = await adapterWith(forum);
  a.client.channels.fetch = async (id) => (id === "F1" ? forum : id === "900" ? thread : null);
  assert.deepEqual(await a.discord.sendWebhook({ forumId: "F1", threadId: "900", username: "Gyre", content: "x", allowedMentions: NO_MENTIONS }), { id: "1002" });
  assert.deepEqual(await a.discord.fetchMessages("900", { after: "1000", limit: 100 }), [
    { id: "1001", webhookId: null, username: "someone", content: "a" },
    { id: "1003", webhookId: "W1", username: "Gyre", content: "b" },
  ]);
  assert.deepEqual(asked, [{ after: "1000", limit: 100, cache: false }]);
  thread.messages.fetch = async () => {
    throw new DiscordAPIError({ code: 50001, message: "Missing Access" }, 50001, 403, "GET", "/channels/900/messages", {});
  };
  await assert.rejects(a.discord.fetchMessages("900", { after: "1000" }), (e) => e.kind === "permission");
  await assert.rejects(a.discord.fetchMessages("901", { after: "1000" }), (e) => e.kind === "missing");
});

test("AUDIT-A (ported): a line Discord took before its save is read back after a plain restart, though the divider posts first", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  fake.after = async (op, args) => { if (op === "send" && args.content.endsWith("m1")) await new Promise(() => {}); };
  first.c.handle(message("R", 1));
  await flush();
  assert.equal(count(fake, (t) => t.endsWith("m1")), 1, "premise: Discord took m1");
  assert.equal(loadState(statePath).rooms.R.pending?.key, "line:1:0", "premise: the intent is durable, the result is not");
  fake.after = null;
  const next = await boot({ fake, statePath });
  next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1, resume: { lastAcked: 0, lastMsgId: null } });
  next.c.handle(message("R", 1));
  next.c.handle(message("R", 2));
  await flush();
  assert.deepEqual(texts(fake), ["m1", "— Reconnected —", "m2"]);
  assert.deepEqual(next.of("posted").map((p) => [p.seq, p.msgId]), [[1, fake.log.find((e) => e.op === "send").id], [2, fake.log.filter((e) => e.op === "send").at(-1).id]]);
});

test("AUDIT-C (Node half): a seq an earlier run posted is ACKed with the last message known to be ours, never with no id", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await boot({ fake, statePath });
  first.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  first.c.handle(message("R", 1));
  first.c.handle(message("R", 2));
  await flush();
  const last = first.of("posted").at(-1).msgId;
  assert.ok(last, "premise: posted");
  first.c.handle(message("R", 1));
  await flush();
  assert.deepEqual(first.of("posted").slice(2).map((p) => [p.seq, p.msgId]), [[1, last]], "a seq handed again in the same run");
  await first.c.close();
  const next = await boot({ fake, statePath });
  next.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  next.c.handle(message("R", 1));
  next.c.handle(message("R", 2));
  await flush();
  const posted = next.of("posted");
  assert.deepEqual(posted.map((p) => p.seq), [1, 2], "premise: both re-handed seqs ACKed without posting");
  assert.ok(posted.every((p) => typeof p.msgId === "string"), JSON.stringify(posted));
});

test("AUDIT-C (Node half): a seq posted earlier and handed again after an instance switch is ACKed with its post's anchor", async () => {
  const b = await boot();
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  b.c.handle(message("R", 1));
  b.c.handle(message("R", 2));
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 2 });
  b.c.handle(message("R", 1));
  b.c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  b.c.handle(message("R", 2));
  await flush();
  const first = b.of("connected")[0].threadId;
  const posted = b.of("posted");
  assert.deepEqual(posted.map((p) => [p.seq, p.createdAt]), [[1, 1], [2, 1], [1, 2], [2, 1]], "premise: seq 2 of instance 1 ACKed again");
  assert.equal(b.fake.sent.filter((s) => s.content.endsWith("m2")).length, 1, "premise: not posted again");
  const lastInFirst = b.fake.log.filter((e) => e.op === "send" && e.threadId === first).at(-1).id;
  assert.equal(posted.at(-1).msgId, lastInFirst);
  await b.c.close();
});

// ── #205: the owner speaking from Discord ──

const OWNER = "U-OWNER";

async function ownerRoom(opts = {}) {
  const b = await boot({ ownerId: OWNER, ...opts });
  b.c.handle({ t: "connect", room: "sync-abcd", members: opts.members ?? ["Claude / Gyre"], createdAt: 1 });
  await flush();
  b.threadId = b.of("connected").at(-1).threadId;
  assert.ok(b.threadId, "premise: the room has a post");
  return b;
}

function relayedIds(fake, seq) {
  return fake.sent.filter((s) => s.content.endsWith(`m${seq}`)).map((s) => s.id);
}

const saved = (statePath) => JSON.parse(readFileSync(statePath, "utf8")).rooms["sync-abcd"];

test("#205 the owner's plain text in a connected post is a say to everyone; others and other channels say nothing", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  fake.ownerSays({ channelId: threadId, authorId: "U-STRANGER", text: "hi from a stranger" });
  fake.ownerSays({ channelId: "T-ELSEWHERE", authorId: OWNER, text: "hi elsewhere" });
  assert.deepEqual(of("say"), []);
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "  hello room  " });
  assert.deepEqual(of("say"), [{ t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: id, kind: "tell", to: "everyone", text: "hello room" }]);
  await c.close();
});

test("#205 a say is saved before it is sent, and is not sent when it cannot be saved", async () => {
  const { c, fake, of, threadId, statePath } = await ownerRoom();
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "kept" });
  assert.deepEqual(saved(statePath).saying.map((l) => [l.discordMessageId, l.text]), [[id, "kept"]]);
  chmodSync(dirname(statePath), 0o500);
  try {
    const refused = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "not kept" });
    await flush();
    assert.equal(of("say").length, 1, "nothing sent past a save that failed");
    assert.equal(fake.bot.at(-1).replyTo, refused);
    assert.match(fake.bot.at(-1).content, /^Not sent: Gyredeck could not save it first/);
  } finally {
    chmodSync(dirname(statePath), 0o700);
  }
  await c.close();
});

test("#205 a Discord Reply to a relayed message asks its sender, with replyToSeq", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 7, { sender: "Claude / Gyre", senderId: "conv-gyre", text: "m7" }));
  await flush();
  const [relayed] = relayedIds(fake, 7);
  assert.ok(relayed, "premise: m7 was relayed and has a Discord id");
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "go ahead", replyToId: relayed });
  assert.deepEqual(of("say").at(-1), { t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: id, kind: "ask", to: "conv-gyre", replyToSeq: 7, text: "go ahead" });
  const before = of("say").length;
  const lost = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "plain", replyToId: "M-NOT-RELAYED" });
  await flush();
  assert.equal(of("say").length, before, "a Reply whose message is not known is never sent to everyone instead (#205 audit)");
  assert.equal(fake.bot.at(-1).replyTo, lost);
  assert.match(fake.bot.at(-1).content, /^Not sent: .*cannot tell which room message/);
  await c.close();
});

test("#205 every part of a split message answers to its seq, and the map survives a restart", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await ownerRoom({ fake, statePath });
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  first.c.handle(message("sync-abcd", 3, { senderId: "conv-gyre", kind: "ask", text: words }));
  await flush();
  const parts = fake.sent.filter((s) => s.content.includes("word")).map((s) => s.id);
  assert.ok(parts.length >= 3, "premise: split");
  await first.c.close();
  assert.deepEqual(saved(statePath).relayed.map((r) => [r.id, r.seq, r.senderId, r.kind]), parts.map((id) => [id, 3, "conv-gyre", "ask"]));

  const second = await ownerRoom({ fake, statePath });
  fake.ownerSays({ channelId: second.threadId, authorId: OWNER, text: "answer", replyToId: parts.at(-1) });
  assert.equal(second.of("say").at(-1).replyToSeq, 3);
  assert.equal(second.of("say").at(-1).to, "conv-gyre");
  await second.c.close();
});

test("#205 a line replayed from the journal with no sender id is answered by its shown name", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 4, { sender: "Codex / Altrix", text: "m4" }));
  await flush();
  const [relayed] = relayedIds(fake, 4);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "ok", replyToId: relayed });
  assert.equal(of("say").at(-1).to, "Codex / Altrix");
  await c.close();
});

test("#205 the relayed-message map keeps at most 500 per room, dropping the oldest", async () => {
  const { c, fake, statePath } = await ownerRoom();
  for (let seq = 1; seq <= 503; seq++) c.handle(message("sync-abcd", seq, { senderId: "conv-gyre" }));
  await flush(400);
  assert.equal(fake.sent.filter((s) => /^m\d+$/.test(s.content.split("\n").at(-1))).length, 503, "premise: all 503 relayed");
  const kept = saved(statePath).relayed;
  assert.equal(kept.length, 500);
  assert.equal(kept[0].seq, 4);
  assert.equal(kept.at(-1).seq, 503);
  await c.close();
});

test("#205 a leading @Name or Name: asks that member; anything else is for everyone", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Codex: please look" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "Claude / Gyre: run the tests" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "see https://example.com: ok" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Codex please look" });
  assert.deepEqual(of("say").map((s) => [s.kind, s.to, s.text]), [
    ["ask", "Codex", "please look"],
    ["ask", "Claude / Gyre", "run the tests"],
    ["tell", "everyone", "see https://example.com: ok"],
    ["tell", "everyone", "@Codex please look"],
  ]);
  assert.deepEqual(parseAddress("@Gyre: hi"), { to: "Gyre", text: "hi" });
  assert.equal(parseAddress("no address here"), null);
  assert.equal(parseAddress("<@123> hi"), null);
  await c.close();
});

test("#205 a say over the bridge's 4096 limit is refused with a reply in the post, never cut", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x".repeat(4097) });
  await flush();
  assert.deepEqual(of("say"), []);
  assert.equal(fake.bot.length, 1);
  assert.equal(fake.bot[0].threadId, threadId);
  assert.equal(fake.bot[0].replyTo, id);
  assert.match(fake.bot[0].content, /at most 4096 characters and this one is 4097/);
  assert.deepEqual(fake.bot[0].allowedMentions.parse, []);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x".repeat(4096) });
  assert.equal(of("say").at(-1).text.length, 4096, "exactly the limit goes through whole");
  await c.close();
});

test("#205 📨 only on ok with a seq; a refusal replies with the reason and the names; a second said does nothing", async () => {
  const { c, fake, threadId, statePath } = await ownerRoom();
  const good = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "hello" });
  const bad = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Nobody hi" });
  const noSeq = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "no seq" });
  c.handle({ t: "said", discordMessageId: good, ok: true, seq: 9 });
  c.handle({ t: "said", discordMessageId: bad, ok: false, error: "Not sent: no member is called Nobody.", names: ["Claude / Gyre", "Codex"] });
  c.handle({ t: "said", discordMessageId: noSeq, ok: true });
  await flush();
  assert.deepEqual(fake.reactions, [{ threadId, messageId: good, emoji: "📨" }]);
  assert.deepEqual(fake.bot.map((b) => [b.replyTo, b.content]), [
    [bad, "Not sent: no member is called Nobody.\nNames that work: Claude / Gyre, Codex"],
    [noSeq, "Not sent: the room refused it."],
  ]);
  assert.deepEqual(saved(statePath).saying, [], "every say answered is let go");
  c.handle({ t: "said", discordMessageId: good, ok: true, seq: 9 });
  await flush();
  assert.equal(fake.reactions.length, 1, "a said for a say already answered does nothing");
  await c.close();
});

test("#205 Discord down at the receipt: the 📨 waits and lands once; the say stays saved until then", async () => {
  const { c, fake, clock, threadId, statePath } = await ownerRoom();
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "hello" });
  let down = true;
  fake.gate = async (op) => {
    if (op === "react" && down) throw kindError("network");
  };
  c.handle({ t: "said", discordMessageId: id, ok: true, seq: 3 });
  await flush();
  assert.deepEqual(fake.reactions, []);
  assert.equal(saved(statePath).saying.length, 1, "kept while the receipt is owed");
  down = false;
  await clock.advance(2000);
  assert.deepEqual(fake.reactions, [{ threadId, messageId: id, emoji: "📨" }]);
  assert.deepEqual(saved(statePath).saying, []);
  await c.close();
});

test("#205 a child that dies between a say and its receipt sends it again, with the same Discord id, once", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await ownerRoom({ fake, statePath });
  const id = fake.ownerSays({ channelId: first.threadId, authorId: OWNER, text: "did it land?" });
  assert.equal(first.of("say").length, 1);
  await first.c.close();

  const second = await ownerRoom({ fake, statePath });
  const again = second.of("say");
  assert.deepEqual(again, [{ t: "say", room: "sync-abcd", threadId: first.threadId, ownerId: OWNER, discordMessageId: id, kind: "tell", to: "everyone", text: "did it land?", retry: true }]);
  const order = second.lines.map((l) => JSON.parse(l).t);
  assert.ok(order.indexOf("connected") < order.indexOf("say"), "the post is said before the say, so the app takes it");
  // A second connect in the same life does not send it again.
  second.c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 1 });
  await flush();
  assert.equal(second.of("say").length, 1);
  // The bridge answers the retry with the seq the first try got: one 📨.
  second.c.handle({ t: "said", discordMessageId: id, ok: true, seq: 5 });
  await flush();
  assert.deepEqual(fake.reactions, [{ threadId: first.threadId, messageId: id, emoji: "📨" }]);
  await second.c.close();
});

test("#205 an ask to the owner @-mentions only the owner, once, and tags the post needs you until the owner's next say lands", async () => {
  const { c, fake, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", to: "You", kind: "ask", toOwner: true, text: "m1" }));
  c.handle(message("sync-abcd", 2, { senderId: "conv-gyre", to: "Codex", kind: "ask", text: "m2" }));
  c.handle(message("sync-abcd", 3, { senderId: "conv-gyre", to: "You", kind: "tell", toOwner: true, text: "m3" }));
  await flush();
  const [one, two, three] = fake.sent.slice(-3);
  assert.equal(one.content.split("\n")[0], `<@${OWNER}> → You · ask`);
  assert.deepEqual(one.allowedMentions, { parse: [], users: [OWNER] });
  for (const s of [two, three]) {
    assert.ok(!s.content.includes("<@"), s.content);
    assert.deepEqual(s.allowedMentions, NO_MENTIONS);
  }
  const t = fake.threads.get(threadId);
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"]);
  assert.ok(fake.log.some((e) => e.op === "ensureTags" && e.names.includes("needs you")), "the tag is created if missing");

  const answer = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "yes do it" });
  await flush();
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"], "a say that has not landed leaves the tag");
  c.handle({ t: "said", discordMessageId: answer, ok: false, error: "Not sent." });
  await flush();
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"], "nor does one refused");
  const landed = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "yes do it" });
  c.handle({ t: "said", discordMessageId: landed, ok: true, seq: 4 });
  await flush();
  assert.deepEqual(t.appliedTags, ["tag-open"]);
  await c.close();
});

test("#205 a long ask to the owner pings once: the mention is on the first part only", async () => {
  const { c, fake } = await ownerRoom();
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", to: "You", kind: "ask", toOwner: true, text: words }));
  await flush();
  const parts = fake.sent.filter((s) => s.content.includes("word"));
  assert.ok(parts.length >= 3, "premise: the ask was split");
  assert.deepEqual(parts[0].allowedMentions, { parse: [], users: [OWNER] });
  for (const p of parts.slice(1)) assert.deepEqual(p.allowedMentions, NO_MENTIONS);
  await c.close();
});

test("#205 the owner's ✅ on a relayed tell says acknowledged as a reaction to its sender; anything else does nothing", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 5, { senderId: "conv-gyre", text: "m5" }));
  await flush();
  const [id] = relayedIds(fake, 5);
  fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "❌" });
  fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "👍" });
  fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "📨" });
  fake.addReaction({ messageId: id, channelId: threadId, userId: "U-STRANGER", emoji: "✅" });
  assert.deepEqual(of("say"), [], "❌ on a tell, another emoji, or another person: nothing");
  fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("say"), [{ t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: id, kind: "reaction", to: "conv-gyre", replyToSeq: 5, text: "acknowledged" }]);
  c.handle({ t: "said", discordMessageId: id, ok: true, seq: 6 });
  await flush();
  assert.deepEqual(fake.reactions.at(-1), { threadId, messageId: id, emoji: "📨" });
  await c.close();
});

// The asker says an ask is yes/no when it posts it; nothing is guessed from the wording, in any
// language (owner, 2026-11-02, after the live test: a Thai ask got "needs a typed reply").
test("#205 ✅/❌ answers only an ask its asker marked yes/no, in any language; any other ask needs a typed reply", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", kind: "ask", yesNo: true, text: "ทดสอบต่ออีกไหม" }));
  c.handle(message("sync-abcd", 2, { senderId: "conv-codex", kind: "ask", text: "Tests pass. Should I merge it?" }));
  c.handle(message("sync-abcd", 3, { senderId: "conv-codex", kind: "ask", yesNo: false, text: "Is it fine?" }));
  c.handle(message("sync-abcd", 4, { senderId: "conv-codex", kind: "ask", yesNo: "true", text: "Release now?" }));
  await flush();
  const [marked, unmarked, off, malformed] = fake.sent.slice(-4).map((s) => s.id);
  fake.addReaction({ messageId: marked, channelId: threadId, userId: OWNER, emoji: "✅" });
  fake.addReaction({ messageId: marked, channelId: threadId, userId: OWNER, emoji: "❌" });
  assert.deepEqual(of("say").map((s) => [s.kind, s.to, s.replyToSeq, s.text]), [
    ["tell", "conv-gyre", 1, "yes"],
    ["tell", "conv-gyre", 1, "no"],
  ]);
  for (const say of of("say")) assert.deepEqual([say.threadId, say.ownerId], [threadId, OWNER]);
  for (const id of [unmarked, off, malformed]) fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "✅" });
  await flush();
  assert.equal(of("say").length, 2, "an English yes/no wording, a false flag and a non-boolean one answer nothing");
  assert.deepEqual(fake.bot.slice(-3).map((b) => [b.replyTo, b.content]), [unmarked, off, malformed].map((id) => [id, "This question needs a typed reply"]));
  await c.close();
});

test("#205 a yes/no flag on anything but an ask opens no yes/no answer", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", kind: "tell", yesNo: true, text: "Done?" }));
  await flush();
  fake.addReaction({ messageId: fake.sent.at(-1).id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("say").map((s) => [s.kind, s.text]), [["reaction", "acknowledged"]], "✅ on a tell stays an acknowledgement");
  await c.close();
});

test("#205 every part of a long yes/no ask takes ✅ as yes, and the flag outlives a restart", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await ownerRoom({ fake, statePath });
  first.c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", kind: "ask", yesNo: true, text: "ก".repeat(3500) }));
  await flush();
  const parts = fake.sent.filter((s) => s.threadId === first.threadId).map((s) => s.id);
  assert.ok(parts.length >= 2, "premise: split into parts");
  await first.c.close();
  const second = await boot({ fake, statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  second.fake.addReaction({ messageId: parts.at(-1), channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(second.of("say").map((s) => [s.to, s.replyToSeq, s.text]), [["conv-gyre", 1, "yes"]]);
  await second.c.close();
});

test("#205 the owner voice's own messages coming back from the room are not relayed again, and are acknowledged", async () => {
  const { c, fake, statePath, of } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { sender: "You (via Discord)", senderId: "gyredeck-owner-discord", text: "m1" }));
  c.handle(message("sync-abcd", 2, { senderId: "conv-gyre", text: "m2" }));
  await flush();
  assert.deepEqual(texts(fake).filter((t) => /^m\d$/.test(t)), ["m2"]);
  assert.equal(saved(statePath).lastSeq, 2);
  assert.deepEqual(of("posted").map((p) => p.seq), [1, 2], "the app may let it go");
  await c.close();
});

test("#436 a heavy-run notice is acknowledged and never posted; the room's other notices and lines still are", async () => {
  const { c, fake, statePath, of } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { sender: "Room", senderId: "gyredeck-room", kind: "heavy", text: "HEAVY RUN: Claude Code started cargo test." }));
  c.handle(message("sync-abcd", 2, { sender: "Room", senderId: "gyredeck-room", kind: "notice", text: "Codex joined." }));
  c.handle(message("sync-abcd", 3, { sender: "Room", senderId: "gyredeck-room", kind: "heavy", text: "HEAVY RUN: Claude Code's cargo test finished (1m 2s)." }));
  c.handle(message("sync-abcd", 4, { senderId: "conv-gyre", text: "m4" }));
  await flush();
  const said = fake.sent.map((s) => s.content).join("\n");
  assert.doesNotMatch(said, /HEAVY RUN/);
  assert.deepEqual(texts(fake).filter((t) => t === "Codex joined." || /^m\d$/.test(t)), ["Codex joined.", "m4"]);
  assert.deepEqual(of("posted").map((p) => p.seq), [1, 2, 3, 4], "every seq is accounted for, so no gap is said");
  assert.equal(saved(statePath).lastSeq, 4);
  await c.close();
});

test("#205 /disconnect is registered as a guild command with no option: it acts on its post's room only", async () => {
  const { c, fake } = await boot({ ownerId: OWNER });
  assert.deepEqual(fake.commands.find((d) => d.name === "disconnect"), { name: "disconnect", description: "Stop following this room in Discord (the room stays open)" });
  await c.close();
});

test("#205 /disconnect from anyone but the paired owner gets an ephemeral refusal", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  fake.command({ userId: "U-STRANGER", channelId: threadId });
  await flush();
  assert.deepEqual(fake.replies.map((r) => [r.ephemeral, r.content]), [[true, "Only the paired owner can disconnect rooms."]]);
  assert.deepEqual(of("disconnect_request"), []);
  await c.close();
});

test("#205 /disconnect in a post asks first; only the owner's ✅ within 10 minutes requests it", async () => {
  const { c, fake, clock, threadId, of } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const prompt = fake.replies.at(-1);
  assert.equal(prompt.ephemeral, false);
  assert.match(prompt.content, /^Disconnect sync-abcd\? If no other room is connected the Mac may sleep, and you cannot reconnect until you are back at it\./);
  assert.deepEqual(fake.reactions.at(-1), { threadId, messageId: prompt.id, emoji: "✅" }, "the bot offers the ✅");
  fake.addReaction({ messageId: prompt.id, channelId: threadId, userId: "U-STRANGER", emoji: "✅" });
  fake.addReaction({ messageId: prompt.id, channelId: threadId, userId: OWNER, emoji: "❌" });
  assert.deepEqual(of("disconnect_request"), [], "only the owner's ✅ counts");
  await clock.advance(9 * 60_000);
  fake.addReaction({ messageId: prompt.id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), [{ t: "disconnect_request", room: "sync-abcd", createdAt: 1, ownerId: OWNER, threadId }]);

  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const late = fake.replies.at(-1);
  await clock.advance(10 * 60_000 + 1);
  fake.addReaction({ messageId: late.id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.equal(of("disconnect_request").length, 1, "an expired prompt requests nothing");
  await c.close();
});

// The owner, 2026-11-02: a post acts on its own room only, so /disconnect all left Discord for
// the app's Settings. Outside a post, and with the old all option, nothing is asked.
test("#205 /disconnect outside a connected post is refused and asks nothing, with or without the old all option", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: "C-GENERAL" });
  fake.command({ userId: OWNER, channelId: "C-GENERAL", all: true });
  await flush();
  assert.deepEqual(fake.replies.map((r) => r.ephemeral), [true, true]);
  for (const r of fake.replies) assert.match(r.content, /inside a connected room's post/);
  assert.doesNotMatch(fake.replies[0].content, /all/i, "the refusal no longer points at /disconnect all");
  fake.command({ userId: OWNER, channelId: threadId, all: true });
  await flush();
  fake.addReaction({ messageId: fake.replies.at(-1).id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), [{ t: "disconnect_request", room: "sync-abcd", createdAt: 1, ownerId: OWNER, threadId }], "inside a post, the old option still means this room only");
  await c.close();
});

test("#205 quiet posts 'gone quiet' once with a ✅ and never disconnects by itself; the owner's ✅ requests it", async () => {
  const { c, fake, clock, threadId, of } = await ownerRoom();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  assert.equal(fake.bot.length, 1);
  assert.equal(fake.bot[0].threadId, threadId);
  assert.match(fake.bot[0].content, /^This room has gone quiet\. Disconnect\?/);
  assert.deepEqual(fake.bot[0].allowedMentions, NO_MENTIONS);
  assert.deepEqual(fake.reactions.at(-1), { threadId, messageId: fake.bot[0].id, emoji: "✅" });
  await clock.advance(30 * 60_000);
  assert.deepEqual(of("disconnect_request"), [], "nothing disconnects on its own");
  c.handle({ t: "quiet_over", room: "sync-abcd" });
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  fake.addReaction({ messageId: fake.bot.at(-1).id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), [{ t: "disconnect_request", room: "sync-abcd", createdAt: 1, quiet: true, ownerId: OWNER, threadId }]);
  c.handle({ t: "quiet", room: "sync-zzzz" });
  assert.equal(of("error").at(-1).code, "room_unknown");
  await c.close();
});

test("#205 one quiet prompt per spell: a repeated quiet posts nothing, quiet_over disarms it, a new spell asks again", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  assert.equal(fake.bot.length, 1, "the same spell asks once");
  c.handle({ t: "quiet_over", room: "sync-abcd" });
  fake.addReaction({ messageId: fake.bot[0].id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), [], "work resumed: the prompt is disarmed");
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  fake.addReaction({ messageId: fake.bot.at(-1).id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.equal(of("disconnect_request").length, 1, "a fresh prompt still works");
  await c.close();
});

test("#205 a disconnect disarms the room's prompts", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  c.handle({ t: "disconnect", room: "sync-abcd", reason: "disconnected", id: "close-1" });
  await flush();
  fake.addReaction({ messageId: fake.bot[0].id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), []);
  await c.close();
});

// A connector restart keeps every ✅ prompt already on Discord: a prompt that shows must still
// work, and none may request a disconnect twice (#205 audit r3).
async function restarted(first) {
  await first.c.close();
  const b = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  b.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  return b;
}

test("#205 a quiet prompt posted before a restart still disconnects, once; the resent quiet posts nothing new", async () => {
  const first = await ownerRoom();
  first.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  const prompt = first.fake.bot.at(-1);
  const second = await restarted(first);
  second.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  assert.equal(second.fake.bot.length, 1, "the same spell: the prompt already on Discord is the one");
  second.fake.addReaction({ messageId: prompt.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(second.of("disconnect_request"), [{ t: "disconnect_request", room: "sync-abcd", createdAt: 1, quiet: true, ownerId: OWNER, threadId: first.threadId }]);
  second.fake.addReaction({ messageId: prompt.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  const third = await restarted(second);
  third.fake.addReaction({ messageId: prompt.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.equal(second.of("disconnect_request").length + third.of("disconnect_request").length, 1, "one ✅ prompt, one request, across restarts");
  await third.c.close();
});

test("#205 a quiet prompt is not posted without a quiet, and work resuming after a restart disarms the old one", async () => {
  const first = await ownerRoom();
  first.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  const prompt = first.fake.bot.at(-1);
  const second = await restarted(first);
  second.c.handle({ t: "quiet_over", room: "sync-abcd" });
  second.fake.addReaction({ messageId: prompt.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(second.of("disconnect_request"), []);
  second.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  assert.equal(second.fake.bot.length, 2, "a new spell posts a new prompt");
  await second.c.close();
});

test("#205 a /disconnect prompt posted before a restart still works", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const prompt = first.fake.replies.at(-1);
  const second = await restarted(first);
  second.fake.addReaction({ messageId: prompt.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(second.of("disconnect_request"), [{ t: "disconnect_request", room: "sync-abcd", createdAt: 1, ownerId: OWNER, threadId: first.threadId }]);
  await second.c.close();
});

test("#205 a quiet prompt Discord took before the child heard back is found after a restart and works; none is posted again", async () => {
  const first = await ownerRoom();
  first.fake.after = async (op) => { if (op === "botSend") throw new Error("cut off on the way back"); };
  first.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  first.fake.after = null;
  const shown = first.fake.bot.at(-1);
  assert.ok(shown, "premise: Discord shows the prompt");
  const second = await restarted(first);
  second.c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  assert.equal(second.fake.bot.length, 1, "the prompt on show is the one");
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.equal(second.of("disconnect_request").length, 1);
  await second.c.close();
});

test("#205 a /disconnect prompt Discord took before the child heard back is found at start and works", async () => {
  const first = await ownerRoom();
  first.fake.after = async (op) => { if (op === "reply") throw new Error("cut off on the way back"); };
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  first.fake.after = null;
  const shown = first.fake.replies.at(-1);
  const second = await restarted(first);
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  assert.equal(second.of("disconnect_request").length, 1);
  await second.c.close();
});

for (const kind of ["/disconnect", "quiet"]) {
  test(`#205 a ${kind} prompt whose search failed once is searched again when the owner reacts, and works`, async () => {
    const first = await ownerRoom();
    const op = kind === "quiet" ? "botSend" : "reply";
    first.fake.after = async (o) => { if (o === op) throw new Error("cut off on the way back"); };
    if (kind === "quiet") first.c.handle({ t: "quiet", room: "sync-abcd" });
    else first.fake.command({ userId: OWNER, channelId: first.threadId });
    await flush();
    first.fake.after = null;
    const shown = kind === "quiet" ? first.fake.bot.at(-1) : first.fake.replies.at(-1);
    let down = true;
    first.fake.gate = async (o) => { if (o === "findOwn" && down) { down = false; throw kindError("network"); } };
    const second = await restarted(first);
    if (kind === "quiet") {
      second.c.handle({ t: "quiet", room: "sync-abcd" });
      await flush();
    }
    assert.equal(down, false, "premise: one search failed");
    second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
    await flush();
    assert.equal(second.of("disconnect_request").length, 1);
    await second.c.close();
  });
}

test("#205 a ✅ given while every search fails counts once a background search finds the prompt; nothing to press again", async () => {
  const first = await ownerRoom();
  first.fake.after = async (o) => { if (o === "reply") throw new Error("cut off on the way back"); };
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  first.fake.after = null;
  const shown = first.fake.replies.at(-1);
  let down = true;
  first.fake.gate = async (o) => { if ((o === "findOwn" || o === "reactedBy") && down) throw kindError("network"); };
  const second = await restarted(first);
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  await flush();
  assert.deepEqual(second.of("disconnect_request"), [], "premise: not found yet");
  down = false;
  let reactedOnce = true;
  second.fake.gate = async (o) => { if (o === "reactedBy" && reactedOnce) { reactedOnce = false; throw kindError("network"); } };
  await second.clock.advance(2 * 60_000);
  assert.equal(reactedOnce, false, "premise: one reaction check failed");
  assert.equal(second.of("disconnect_request").length, 1, "the ✅ already on it counted, the failed check tried again");
  await second.clock.advance(5 * 60_000);
  assert.equal(second.of("disconnect_request").length, 1, "once");
  await second.c.close();
});

test("#205 a ✅ given while a search is under way counts once that search arms the prompt; searches never overlap", async () => {
  const first = await ownerRoom();
  first.fake.after = async (o) => { if (o === "reply") throw new Error("cut off on the way back"); };
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  first.fake.after = null;
  const shown = first.fake.replies.at(-1);
  let release;
  const held = new Promise((r) => (release = r));
  let checks = 0;
  first.fake.gate = async (o) => { if (o === "reactedBy" && ++checks === 1) await held; };
  const realReacted = first.fake.reactedBy;
  let searches = 0;
  const realFind = first.fake.findOwn;
  first.fake.findOwn = (...a) => (searches++, realFind(...a));
  // The first check reads "not given" from before the owner reacts.
  first.fake.reactedBy = async (q) => { const before = checks === 0; const answer = await realReacted(q); return before ? false : answer; };
  const second = await restarted(first);
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  await flush();
  release();
  await flush();
  assert.equal(second.of("disconnect_request").length, 1, "the ✅ given during the search counted, once");
  assert.equal(searches, 1, "the second search waited for the first, which had settled it");
  await second.c.close();
});

test("#205 unsettled /disconnect prompts are bounded: past the limit a new one is refused, none on show goes quiet", async () => {
  const { c, fake, threadId, statePath } = await ownerRoom();
  fake.after = async (o) => { if (o === "reply") throw new Error("cut off on the way back"); };
  for (let i = 0; i < 22; i++) {
    fake.command({ userId: OWNER, channelId: threadId });
    await flush();
  }
  fake.after = null;
  assert.equal(Object.keys(JSON.parse(readFileSync(statePath, "utf8")).promptPosting).length, 20);
  assert.equal(fake.replies.filter((r) => !r.ephemeral).length, 20, "no prompt past the limit is posted");
  assert.match(fake.replies.at(-1).content, /still being checked/);
  assert.equal(fake.replies.at(-1).ephemeral, true);
  await c.close();
});

// The ✅ is given while no child runs; the new child finds the prompt before the room's Connect.
for (const kind of ["/disconnect", "quiet"]) {
  for (const lost of [true, false]) {
    test(`#205 a ${kind} prompt ${lost ? "never heard back" : "armed before"}: a ✅ given while the child was down counts once its room connects`, async () => {
      const first = await ownerRoom();
      const op = kind === "quiet" ? "botSend" : "reply";
      if (lost) first.fake.after = async (o) => { if (o === op) throw new Error("cut off on the way back"); };
      if (kind === "quiet") first.c.handle({ t: "quiet", room: "sync-abcd" });
      else first.fake.command({ userId: OWNER, channelId: first.threadId });
      await flush();
      first.fake.after = null;
      const shown = kind === "quiet" ? first.fake.bot.at(-1) : first.fake.replies.at(-1);
      await first.c.close();
      first.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
      const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
      assert.deepEqual(second.of("disconnect_request"), [], "no room followed yet");
      second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
      if (kind === "quiet") second.c.handle({ t: "quiet", room: "sync-abcd" });
      await flush();
      assert.equal(second.of("disconnect_request").length, 1);
      assert.equal(second.fake.bot.length + second.fake.replies.length, 1, "nothing posted again");
      await second.c.close();
    });
  }
}

test("#205 a ✅ given while the child was down is not used for another instance of the room", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  first.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 2 });
  await flush();
  assert.deepEqual(second.of("disconnect_request"), []);
  await second.c.close();
});

for (const kind of ["/disconnect", "quiet"]) {
  test(`#205 a ✅ on a ${kind} prompt given while the gateway was down counts once it is back, once`, async () => {
    const { c, fake, threadId, of } = await ownerRoom();
    if (kind === "quiet") c.handle({ t: "quiet", room: "sync-abcd" });
    else fake.command({ userId: OWNER, channelId: threadId });
    await flush();
    const shown = kind === "quiet" ? fake.bot.at(-1) : fake.replies.at(-1);
    fake.emit("offline");
    fake.given.push({ messageId: shown.id, channelId: threadId, userId: OWNER, emoji: "✅" });
    fake.emit("online");
    await flush();
    assert.equal(of("disconnect_request").length, 1);
    fake.emit("offline");
    fake.emit("online");
    await flush();
    assert.equal(of("disconnect_request").length, 1, "used once");
    await c.close();
  });
}

// ---- #205 realtime audit, step 2: every way a ✅ can arrive (rows of the locked table) ----

const NEW_OWNER = "U-NEW-OWNER";
function held() {
  let release;
  const promise = new Promise((r) => (release = r));
  return { promise, release };
}
async function lostPrompt(kind = "/disconnect") {
  const first = await ownerRoom();
  const op = kind === "quiet" ? "botSend" : "reply";
  first.fake.after = async (o) => { if (o === op) throw new Error("cut off on the way back"); };
  if (kind === "quiet") first.c.handle({ t: "quiet", room: "sync-abcd" });
  else first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  first.fake.after = null;
  return { first, shown: kind === "quiet" ? first.fake.bot.at(-1) : first.fake.replies.at(-1) };
}

test("#205 row 2: a ✅ event that reaches a new child before its room connects counts once the room does", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  await flush();
  assert.deepEqual(second.of("disconnect_request"), [], "no room followed yet");
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  assert.equal(second.of("disconnect_request").length, 1);
  await second.c.close();
});

test("#205 row 9: a ✅ given before Discord's answer to the post arrives counts once", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  fake.after = async (o, args) => { if (o === "reply") fake.addReaction({ messageId: args.id, channelId: threadId, userId: OWNER, emoji: "✅" }); };
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  fake.after = null;
  await flush();
  assert.equal(of("disconnect_request").length, 1);
  await c.close();
});

test("#205 row 14: reactedBy finds the owner past the first hundred users", async () => {
  const forum = fakeForum({ tags: [] });
  const users = (from, n) => new Collection(Array.from({ length: n }, (_, i) => [String(from + i), { id: String(from + i) }]));
  const asked = [];
  let pages;
  const message = { reactions: { cache: new Map([["✅", { users: { fetch: async (opts) => (asked.push(opts), pages.shift()) } }]]) } };
  const channel = { messages: { fetch: async () => message } };
  const a = await adapterWith(forum);
  a.client.channels.fetch = async () => channel;
  pages = [users(1000, 100), users(2000, 3).set("OWNER-ID", { id: "OWNER-ID" })];
  assert.equal(await a.discord.reactedBy({ channelId: "C", messageId: "M", emoji: "✅", userId: "OWNER-ID" }), true);
  assert.deepEqual(asked, [{ limit: 100 }, { limit: 100, after: "1099" }]);
  pages = [users(1000, 40)];
  assert.equal(await a.discord.reactedBy({ channelId: "C", messageId: "M", emoji: "✅", userId: "OWNER-ID" }), false);
});

test("#205 row 16: a read begun before the gateway dropped never marks the prompt read for after it is back", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  const hold = held();
  let reads = 0;
  // The first read answers "no ✅" as of when it was asked, however late that answer arrives.
  const live = first.fake.reactedBy;
  first.fake.reactedBy = async (q) => {
    if (++reads === 1) {
      await hold.promise;
      return false;
    }
    return live(q);
  };
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  assert.equal(reads, 1, "premise: the first read is under way, before any ✅");
  second.fake.emit("offline");
  second.fake.given.push({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  second.fake.emit("online");
  hold.release();
  await flush();
  await second.clock.advance(2 * 60_000);
  assert.equal(second.of("disconnect_request").length, 1, "the read after the gateway came back counted it");
  await second.c.close();
});

test("#205 row 17: a read of an armed prompt that fails is tried again, and counts once", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  first.fake.given.push({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  let fails = 1;
  first.fake.gate = async (o) => { if (o === "reactedBy" && fails-- > 0) throw kindError("network"); };
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  assert.deepEqual(second.of("disconnect_request"), [], "premise: the first read failed");
  await second.clock.advance(2 * 60_000);
  assert.equal(second.of("disconnect_request").length, 1);
  await second.c.close();
});

test("#205 row 18: a search under way across a gateway drop still reads the ✅ given meanwhile", async () => {
  const { first, shown } = await lostPrompt();
  const hold = held();
  let searches = 0;
  first.fake.gate = async (o) => { if (o === "findOwn" && ++searches === 1) await hold.promise; };
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  second.fake.emit("offline");
  second.fake.given.push({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  second.fake.emit("online");
  hold.release();
  await flush();
  await second.clock.advance(2 * 60_000);
  assert.equal(second.of("disconnect_request").length, 1);
  await second.c.close();
});

test("#205 row 19: a read for the old owner that answers after a re-pair is not taken as the new owner's ✅", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  first.fake.given.push({ messageId: shown.id, channelId: first.threadId, userId: OWNER, emoji: "✅" });
  const hold = held();
  first.fake.gate = async (o) => { if (o === "reactedBy") await hold.promise; };
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  second.c.handle({ t: "owner", ownerId: NEW_OWNER });
  hold.release();
  await flush();
  await second.clock.advance(2 * 60_000);
  assert.deepEqual(second.of("disconnect_request"), []);
  await second.c.close();
});

test("#205 row 19a: after a restart under another owner, a prompt asked of the old one takes no ✅, not even the new owner's", async () => {
  const first = await ownerRoom();
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  const shown = first.fake.replies.at(-1);
  await first.c.close();
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: NEW_OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: NEW_OWNER, emoji: "✅" });
  await second.clock.advance(2 * 60_000);
  assert.deepEqual(second.of("disconnect_request"), []);
  await second.c.close();
});

test("#205 row 19b: a re-pair cancels the old owner's prompts even when that cannot be saved", async () => {
  const { c, fake, threadId, of, statePath } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const shown = fake.replies.at(-1);
  rmSync(statePath);
  mkdirSync(statePath);
  c.handle({ t: "owner", ownerId: NEW_OWNER });
  // The disk is back for the ✅: only the cancellation was not saved.
  rmSync(statePath, { recursive: true });
  fake.addReaction({ messageId: shown.id, channelId: threadId, userId: NEW_OWNER, emoji: "✅" });
  fake.addReaction({ messageId: shown.id, channelId: threadId, userId: OWNER, emoji: "✅" });
  await flush();
  assert.deepEqual(of("disconnect_request"), []);
  await c.close();
});

test("#205 row 19c: a prompt still being posted when the owner changes is never armed", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  const hold = held();
  // Discord has taken the prompt; its answer reaches the child only after the re-pair.
  fake.after = async (o) => { if (o === "reply") await hold.promise; };
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  assert.deepEqual(fake.edits, [], "premise: nothing armed yet, so nothing to cancel on show");
  c.handle({ t: "owner", ownerId: NEW_OWNER });
  fake.after = null;
  hold.release();
  await flush();
  const shown = fake.replies.at(-1);
  fake.addReaction({ messageId: shown.id, channelId: threadId, userId: NEW_OWNER, emoji: "✅" });
  await flush();
  assert.deepEqual(of("disconnect_request"), []);
  assert.ok(fake.edits.some((e) => e.messageId === shown.id && /no longer works/.test(e.content)), "the prompt on show says it no longer works");
  await c.close();
});

test("#205 row 19e: a prompt found by a search that was under way at a re-pair is never armed, and says it no longer works", async () => {
  const { first, shown } = await lostPrompt();
  const hold = held();
  first.fake.gate = async (o) => { if (o === "findOwn") await hold.promise; };
  const second = await boot({ fake: first.fake, clock: first.clock, statePath: first.statePath, ownerId: OWNER });
  second.c.handle({ t: "owner", ownerId: NEW_OWNER });
  second.fake.gate = null;
  hold.release();
  await flush();
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  second.fake.addReaction({ messageId: shown.id, channelId: first.threadId, userId: NEW_OWNER, emoji: "✅" });
  await second.clock.advance(2 * 60_000);
  assert.deepEqual(second.of("disconnect_request"), []);
  assert.ok(second.fake.edits.some((e) => e.messageId === shown.id && /no longer works/.test(e.content)));
  await second.c.close();
});

test("#205 row 19d: after a re-pair the old owner's prompts on show say they no longer work", async () => {
  const { c, fake, threadId } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const shown = fake.replies.at(-1);
  c.handle({ t: "owner", ownerId: NEW_OWNER });
  await flush();
  const edit = fake.edits?.find((e) => e.messageId === shown.id);
  assert.ok(edit, "the prompt was edited");
  assert.match(edit.content, /no longer works/i);
  await c.close();
});

test("#205 row 19f: when Discord refuses the edit, the old prompt still shows its words but is cancelled all the same", async () => {
  const { c, fake, threadId, of, statePath } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const shown = fake.replies.at(-1);
  fake.gate = async (o) => { if (o === "botEdit") throw kindError("permission"); };
  c.handle({ t: "owner", ownerId: NEW_OWNER });
  await flush();
  assert.deepEqual(fake.edits, [], "premise: the edit failed");
  assert.deepEqual(JSON.parse(readFileSync(statePath, "utf8")).prompts, {}, "cancelled on disk");
  fake.gate = null;
  fake.addReaction({ messageId: shown.id, channelId: threadId, userId: NEW_OWNER, emoji: "✅" });
  await c.clock?.advance?.(0);
  await flush();
  assert.deepEqual(of("disconnect_request"), []);
  await c.close();
});

test("#205: Discord can no longer disconnect every room: /disconnect all is gone and an old all-prompt does nothing", async () => {
  assert.ok(!COMMANDS[0].options?.some((o) => o.name === "all"), "no all option is registered");
  const { c, fake, threadId, of, statePath } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: "C-GENERAL", all: true });
  await flush();
  assert.deepEqual(fake.replies.filter((r) => !r.ephemeral), [], "no prompt is posted");
  await c.close();
  const state = JSON.parse(readFileSync(statePath, "utf8"));
  state.prompts = { "M-OLD-ALL": { all: true, channelId: "C-GENERAL", expiresAt: Date.UTC(2030, 0, 1) } };
  writeFileSync(statePath, JSON.stringify(state));
  const second = await boot({ fake, statePath, ownerId: OWNER });
  second.c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 1 });
  await flush();
  second.fake.addReaction({ messageId: "M-OLD-ALL", channelId: "C-GENERAL", userId: OWNER, emoji: "✅" });
  await flush();
  assert.deepEqual([...of("disconnect_request"), ...second.of("disconnect_request")], []);
  await second.c.close();
});

// Codex's repro (#205 audit, seq 136): a retried read that lands while the gateway is down
// must not count as having read the prompt for when it is back.
test("#205 a retried reaction read while the gateway is down never stands for the read after it is back", async () => {
  const { c, fake, clock, threadId, of } = await ownerRoom();
  fake.command({ userId: OWNER, channelId: threadId });
  await flush();
  const shown = fake.replies.at(-1);
  let failOnce = true;
  let reads = 0;
  fake.gate = async (op) => {
    if (op === "reactedBy") {
      reads++;
      if (failOnce) {
        failOnce = false;
        throw kindError("network", "temporary read failure");
      }
    }
  };
  fake.emit("offline");
  fake.emit("online");
  await flush();
  assert.equal(failOnce, false, "premise: the first read after coming back failed and a retry is set");
  fake.emit("offline");
  await clock.advance(6_000);
  await flush();
  fake.given.push({ messageId: shown.id, channelId: threadId, userId: OWNER, emoji: "✅" });
  fake.emit("online");
  await flush();
  assert.equal(of("disconnect_request").length, 1, "the owner's ✅ given during the outage counts once the gateway is back");
  await c.close();
});

test("#205 an intent older than its prompt's life is dropped, not searched", async () => {
  const first = await ownerRoom();
  first.fake.after = async (o) => { if (o === "reply") throw new Error("cut off on the way back"); };
  first.fake.command({ userId: OWNER, channelId: first.threadId });
  await flush();
  first.fake.after = null;
  await first.clock.advance(11 * 60_000);
  const second = await restarted(first);
  assert.ok(!second.fake.log.some((e) => e.op === "findOwn"), "expired: nothing to arm");
  assert.deepEqual(JSON.parse(readFileSync(first.statePath, "utf8")).promptPosting ?? {}, {});
  await second.c.close();
});

test("#205 a prompt is bound to its room's instance: a reconnected room ignores the old ✅", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 2 });
  await flush();
  fake.addReaction({ messageId: fake.bot[0].id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), []);
  await c.close();
});

test("#205 a ✅ that cannot be recorded as used requests nothing", async () => {
  const { c, fake, threadId, of, statePath } = await ownerRoom();
  c.handle({ t: "quiet", room: "sync-abcd" });
  await flush();
  rmSync(statePath);
  mkdirSync(statePath);
  fake.addReaction({ messageId: fake.bot.at(-1).id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("disconnect_request"), [], "else a restart could request it again");
  await c.close();
});

test("#205 an owner edit of a message already sent gets one note in the post, and nothing goes to the room", async () => {
  const { c, fake, threadId, of } = await ownerRoom();
  const sent = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "hello" });
  const before = of("say").length;
  fake.edit({ messageId: "D-NEVER-SENT", channelId: threadId, authorId: OWNER });
  fake.edit({ messageId: sent, channelId: threadId, authorId: "U-STRANGER" });
  await flush();
  assert.deepEqual(fake.bot, [], "an unsent message or another author's edit: no note");
  fake.edit({ messageId: sent, channelId: threadId, authorId: OWNER });
  fake.edit({ messageId: sent, channelId: threadId, authorId: OWNER });
  await flush();
  assert.deepEqual(fake.bot.map((b) => [b.replyTo, b.content]), [[sent, "Edits are not sent to the room; send a new message."]], "once per message");
  assert.equal(of("say").length, before, "the edit is not relayed");
  await c.close();
});

test("#205 with no owner paired, or after the owner is unpaired, nothing in a post is a say", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle({ t: "owner", ownerId: null });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "after unpairing" });
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", kind: "ask", text: "Should I?" }));
  await flush();
  const [id] = relayedIds(fake, 1);
  fake.addReaction({ messageId: id, channelId: threadId, userId: OWNER, emoji: "✅" });
  assert.deepEqual(of("say"), []);
  await c.close();
});

test("#205 discord.js adapter: reaction intents, guild posts, reactions and the slash command reach the connector", async () => {
  const forum = fakeForum({ tags: [] });
  const { discord, client, options } = await adapterWith(forum);
  const { GatewayIntentBits, Partials, MessageFlags } = await import("discord.js");
  for (const i of [GatewayIntentBits.GuildMessageReactions, GatewayIntentBits.DirectMessageReactions]) assert.ok(options.intents.includes(i));
  for (const p of [Partials.Message, Partials.Reaction]) assert.ok(options.partials.includes(p));
  const got = [];
  for (const e of ["post", "reaction", "command", "dm"]) discord.on(e, (x) => got.push([e, x]));
  client.emit("messageCreate", { id: "D1", channelId: "T1", guildId: "G1", content: "hi", author: { id: OWNER, bot: false }, reference: { messageId: "M9" } });
  client.emit("messageCreate", { id: "D2", channelId: "T1", guildId: "G1", content: "relay", author: { id: "W", bot: true }, webhookId: "W1" });
  client.emit("messageCreate", { id: "D3", channelId: "T1", guildId: "G1", content: "You (via Discord)", author: { id: "W", bot: false }, webhookId: "W1" });
  client.emit("messageCreate", { id: "D4", channelId: "T1", guildId: "G1", content: "Room sync-exzx (Gyredeck)", author: { id: OWNER, bot: false }, type: 4, system: true });
  client.emit("messageReactionAdd", { emoji: { name: "✅" }, message: { id: "M9", channelId: "T1" } }, { id: OWNER, bot: false });
  client.emit("messageReactionAdd", { emoji: { name: "✅" }, message: { id: "M9", channelId: "T1" } }, { id: "B1", bot: true });
  const replies = [];
  client.emit("interactionCreate", {
    isChatInputCommand: () => true,
    commandName: "disconnect",
    user: { id: OWNER },
    channelId: "T1",
    options: { getBoolean: (n) => (n === "all" ? true : null) },
    reply: async (o) => (replies.push(o), o.withResponse ? { resource: { message: { id: "P1" } } } : undefined),
  });
  assert.deepEqual(got.map(([e, x]) => [e, x.messageId ?? x.name]), [["post", "D1"], ["reaction", "M9"], ["command", "disconnect"]], "a webhook's or a bot's message, or a system message such as a post renamed (#356), is never a post");
  assert.deepEqual(got[0][1], { messageId: "D1", channelId: "T1", authorId: OWNER, text: "hi", replyToId: "M9", attachments: [] });
  assert.deepEqual(got[1][1], { messageId: "M9", channelId: "T1", userId: OWNER, emoji: "✅" });
  const cmd = got[2][1];
  assert.equal("all" in cmd, false, "an all option left from an older registration is not read");
  assert.deepEqual(await cmd.reply({ content: "Disconnect?", ephemeral: false }), { id: "P1" });
  assert.equal(await cmd.reply({ content: "no", ephemeral: true }), null);
  assert.equal(replies[1].flags, MessageFlags.Ephemeral);
  for (const r of replies) assert.deepEqual(r.allowedMentions, NO_MENTIONS);

  const sets = [];
  client.guilds = { cache: new Map([["G1", { commands: { set: async (d) => sets.push(["G1", d]) } }]]) };
  await discord.registerCommands([{ name: "disconnect" }]);
  client.emit("guildCreate", { commands: { set: async (d) => sets.push(["G2", d]) } });
  await flush();
  assert.deepEqual(sets.map(([g]) => g), ["G1", "G2"], "registered in every guild, and in one joined later");
});

test("#205 discord.js adapter reports only real edits by people in guilds", async () => {
  const { discord, client } = await adapterWith(fakeForum({ tags: [] }));
  const got = [];
  discord.on("edit", (e) => got.push(e));
  const msg = (extra) => ({ id: "D1", channelId: "T1", guildId: "G1", author: { id: OWNER, bot: false }, editedTimestamp: 5, ...extra });
  client.emit("messageUpdate", {}, msg({ editedTimestamp: null }));
  client.emit("messageUpdate", {}, msg({ author: { id: "B", bot: true } }));
  client.emit("messageUpdate", {}, msg({ guildId: null }));
  assert.deepEqual(got, []);
  client.emit("messageUpdate", {}, msg());
  assert.deepEqual(got, [{ messageId: "D1", channelId: "T1", authorId: OWNER }]);
});

test("#205 audit: without a colon nothing is addressed, so a name that is not in the room never reaches a shorter one", async () => {
  // The roster has Gyre; Gyre Assistant is not (or no longer) in the room.
  const { c, fake, of, threadId } = await ownerRoom({ members: ["Codex / Gyre"] });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Gyre Assistant please reply" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Gyre Assistant: please reply" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "Gyre Assistant: please reply" });
  assert.deepEqual(of("say").map((s) => [s.kind, s.to, s.text]), [
    ["tell", "everyone", "@Gyre Assistant please reply"],
    ["ask", "Gyre Assistant", "please reply"],
    ["ask", "Gyre Assistant", "please reply"],
  ], "the named forms go to Gyre Assistant, which the bridge refuses with the names that work; never to Gyre");
  await c.close();
});

test("#205 audit: a say saved under one owner is never sent again under another", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const first = await ownerRoom({ fake, statePath });
  const id = fake.ownerSays({ channelId: first.threadId, authorId: OWNER, text: "from the first owner" });
  await first.c.close();
  const second = await ownerRoom({ fake, statePath, ownerId: "U-NEW-OWNER" });
  const again = second.of("say");
  assert.equal(again.length, 1, "premise: the saved say is tried again");
  assert.equal(again[0].discordMessageId, id);
  assert.equal(again[0].ownerId, OWNER, "it carries the owner who typed it, so the app's Keychain check refuses it");
  await second.c.close();
});

// ---- #206 /status: answered from what the app holds, to the paired owner only ----

const askStatus = async (fake, channelId, userId = OWNER) => {
  fake.command({ name: "status", userId, channelId });
  await flush();
  return fake.interactions.at(-1);
};
const roomStatus = (requestId, extra = {}) => ({
  t: "status",
  requestId,
  room: {
    room: "sync-abcd",
    createdAt: 1,
    members: [
      { name: "Codex / Gyre Audit", state: "working", secondsAgo: 120 },
      { name: "Claude Code / @everyone **bold**", state: "unknown" },
    ],
    hiddenMembers: 0,
    usage: [{ provider: "codex", display: "Codex", lines: [{ label: "Weekly", leftPct: 10, resetsAt: "2026-11-05T03:09:00.000Z" }], secondsOld: 300 }],
    ...extra,
  },
});

test("#206 /status in a connected room's post: deferred, asked of the app for that room instance, answered with members, what they last did and the provider's usage", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const answer = await askStatus(fake, threadId);
  assert.deepEqual(answer.deferred, { ephemeral: true }, "only the owner sees it");
  const [req] = of("status_request");
  assert.deepEqual({ ...req, requestId: typeof req.requestId }, { t: "status_request", requestId: "string", ownerId: OWNER, channelId: threadId, threadId, room: "sync-abcd", createdAt: 1 });
  c.handle(roomStatus(req.requestId));
  await flush();
  const [edit] = answer.edits;
  assert.deepEqual(edit.allowedMentions, { parse: [] });
  assert.match(edit.content, /Codex \/ Gyre Audit — working, 2 min ago/);
  assert.match(edit.content, /not heard from since connect/);
  assert.match(edit.content, /\\@everyone \\\*\\\*bold\\\*\\\*/, "names are shown as text, never as a ping or formatting");
  assert.match(edit.content, /Codex usage \(the provider's, not this member's\): Weekly 10% left, resets/);
  assert.match(edit.content, /read 5 min ago/);
  assert.deepEqual([of("say"), fake.sent.slice(-1)[0]?.content?.includes("Weekly") ? ["posted"] : []], [[], []], "nothing goes into the room or its post");
  await c.close();
});

test("#206 /status outside any post lists the rooms the app says are connected, with members and needs you as they are now", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { kind: "ask", to: "Owner", toOwner: true, senderId: "conv-gyre" }));
  await flush();
  const answer = await askStatus(fake, "C-GENERAL");
  const [req] = of("status_request");
  assert.equal(req.room, undefined, "no room: every connected one");
  assert.equal(req.threadId, undefined);
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 2, createdAt: 1 }], hiddenRooms: 0 });
  await flush();
  assert.equal(answer.edits[0].content, "sync-abcd · 2 members · needs you");
  void threadId;
  await c.close();
});

test("#206 /status from another person, or in a post whose room is no longer connected, is refused and asks the app nothing", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  await askStatus(fake, threadId, "U-STRANGER");
  assert.match(fake.replies.at(-1).content, /Only the paired owner/);
  assert.equal(fake.replies.at(-1).ephemeral, true);
  c.handle({ t: "disconnect", room: "sync-abcd", reason: "disconnected", id: "close-1" });
  await flush();
  await askStatus(fake, threadId);
  assert.match(fake.replies.at(-1).content, /not a connected room's post/, "an old post never falls through to the list of every room");
  assert.deepEqual(of("status_request"), []);
  await c.close();
});

test("#206 two /status at once each get their own answer; one that never comes says so", async () => {
  const { c, fake, of, clock, threadId } = await ownerRoom();
  const first = await askStatus(fake, threadId);
  const second = await askStatus(fake, "C-GENERAL");
  const [a, b] = of("status_request");
  c.handle({ t: "status", requestId: b.requestId, rooms: [{ room: "sync-abcd", members: 1, createdAt: 1 }], hiddenRooms: 0 });
  c.handle({ t: "status", requestId: "unknown", rooms: [], hiddenRooms: 0 });
  await flush();
  assert.equal(second.edits[0].content, "sync-abcd · 1 member");
  assert.deepEqual(first.edits, []);
  await clock.advance(11_000);
  assert.equal(first.edits[0].content, "Status is not available right now.");
  c.handle(roomStatus(a.requestId));
  await flush();
  assert.equal(first.edits.length, 1, "a late answer is not shown after the timeout said so");
  await c.close();
});

test("#206 an answer for a room that disconnected or reconnected meanwhile is not shown as current", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const gone = await askStatus(fake, threadId);
  const [req] = of("status_request");
  c.handle({ t: "disconnect", room: "sync-abcd", reason: "disconnected", id: "close-1" });
  await flush();
  c.handle(roomStatus(req.requestId));
  await flush();
  assert.equal(gone.edits[0].content, "That room is no longer connected.");
  await c.close();
});

test("#206 the listing drops a room disconnected while it was asked, and says how many it did not show", async () => {
  const { c, fake, of } = await ownerRoom();
  const answer = await askStatus(fake, "C-GENERAL");
  const [req] = of("status_request");
  const rooms = Array.from({ length: 30 }, (_, i) => ({ room: `sync-${String(i).padStart(4, "0")}`, members: 1 }));
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 1, createdAt: 1 }, ...rooms.slice(0, 24)], hiddenRooms: 6 });
  await flush();
  const text = answer.edits[0].content;
  assert.match(text, /^sync-abcd · 1 member/);
  assert.doesNotMatch(text, /sync-0000/, "a room this child no longer follows is not shown as connected");
  assert.match(text, /…and 6 more rooms not shown/, "the hidden count is what the app held back; a room no longer connected is not a hidden one");
  await c.close();
});

test("#206 /status in a DM to the bot lists every connected room, as outside a post", async () => {
  const { c, fake, of } = await ownerRoom();
  fake.command({ name: "status", userId: OWNER, channelId: "DM-1", dm: true, inThread: false });
  await flush();
  const answer = fake.interactions.at(-1);
  const [req] = of("status_request");
  assert.equal(req.room, undefined);
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 2, createdAt: 1 }], hiddenRooms: 0 });
  await flush();
  assert.equal(answer.edits[0].content, "sync-abcd · 2 members");
  await c.close();
});

test("#206 /status is registered for the server and for a DM to the bot; /disconnect only in the server", async () => {
  const { c, fake } = await boot({ ownerId: OWNER });
  const status = fake.commands.find((d) => d.name === "status");
  assert.ok(status, "registered");
  assert.equal(status.dm, true, "usable in a DM to the bot");
  assert.notEqual(fake.commands.find((d) => d.name === "disconnect").dm, true);
  await c.close();
});

test("#206 a provider with no reading says so, and an old reading says how old; nothing is made up", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const answer = await askStatus(fake, threadId);
  const [req] = of("status_request");
  c.handle(roomStatus(req.requestId, { usage: [
    { provider: "claude", display: "Claude", lines: null, secondsOld: null },
    { provider: "codex", display: "Codex", lines: [{ label: "Weekly", leftPct: 40, resetsAt: null }], secondsOld: 3 * 3600 },
  ] }));
  await flush();
  const text = answer.edits[0].content;
  assert.match(text, /Claude usage[^\n]*: no reading yet/);
  assert.match(text, /Codex usage[^\n]*: Weekly 40% left[^\n]*read 3 h ago/);
  assert.doesNotMatch(text, /Claude usage[^\n]*%/);
  await c.close();
});

test("#206 needs you is read when the answer is shown, not when it was asked", async () => {
  const { c, fake, of } = await ownerRoom();
  const answer = await askStatus(fake, "C-GENERAL");
  const [req] = of("status_request");
  c.handle(message("sync-abcd", 1, { kind: "ask", to: "Owner", toOwner: true, senderId: "conv-gyre" }));
  await flush();
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 2, createdAt: 1 }], hiddenRooms: 0 });
  await flush();
  assert.equal(answer.edits[0].content, "sync-abcd · 2 members · needs you", "set while it was asked: shown");
  await c.close();
});

test("discord.js adapter: /status goes to the app's global commands for the server and DMs; a command says whether it came from a DM or a thread", async () => {
  const { discord, client } = await adapterWith(fakeForum({ tags: [] }));
  const guildSets = [];
  const globalSets = [];
  client.guilds = { cache: new Map([["G1", { commands: { set: async (d) => guildSets.push(d) } }]]) };
  client.application = { commands: { set: async (d) => globalSets.push(d) } };
  await discord.registerCommands([{ name: "disconnect", description: "d" }, { name: "status", description: "s", dm: true }]);
  assert.deepEqual(guildSets.at(-1).map((d) => d.name), ["disconnect"]);
  assert.deepEqual(globalSets.at(-1), [{ name: "status", description: "s", contexts: [0, 1], integration_types: [0] }]);
  const got = [];
  discord.on("command", (x) => got.push(x));
  const interaction = (extra) => ({ isChatInputCommand: () => true, commandName: "status", user: { id: OWNER }, channelId: "C9", ...extra });
  client.emit("interactionCreate", interaction({ guildId: null, channel: { isThread: () => false } }));
  client.emit("interactionCreate", interaction({ guildId: "G1", channel: { isThread: () => true } }));
  await flush();
  assert.deepEqual(got.map((x) => [x.dm, x.inThread]), [[true, false], [false, true]]);
});

test("#206 a /status asked before a re-pair is not shown to the old owner", async () => {
  const { c, fake, of } = await ownerRoom();
  const answer = await askStatus(fake, "C-GENERAL");
  const [req] = of("status_request");
  c.handle({ t: "owner", ownerId: "U-NEW-OWNER" });
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 2, createdAt: 1 }], hiddenRooms: 0 });
  await flush();
  assert.equal(answer.edits.length, 1);
  assert.doesNotMatch(answer.edits[0].content, /sync-abcd/, "nothing about any room");
  assert.match(answer.edits[0].content, /paired owner changed/);
  await c.close();
});

test("#206 a usage reset time that is not a date is left out, never a crash", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const answer = await askStatus(fake, threadId);
  const [req] = of("status_request");
  c.handle(roomStatus(req.requestId, { usage: [{ provider: "codex", display: "Codex", lines: [{ label: "Weekly", leftPct: 10, resetsAt: "bad-date" }], secondsOld: 60 }] }));
  await flush();
  assert.match(answer.edits[0]?.content ?? "", /Weekly 10% left · read 1 min ago/);
  await c.close();
});

test("#206 usage numbers whose read time is unknown are not shown as the current ones", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const answer = await askStatus(fake, threadId);
  const [req] = of("status_request");
  c.handle(roomStatus(req.requestId, { usage: [{ provider: "codex", display: "Codex", lines: [{ label: "Weekly", leftPct: 10, resetsAt: null }], secondsOld: null }] }));
  await flush();
  const content = answer.edits[0]?.content ?? "";
  assert.match(content, /Codex usage \(the provider's, not this member's\): a reading of unknown age, not shown/);
  assert.doesNotMatch(content, /10% left/);
  await c.close();
});

test("#206 a room reconnected while the listing was asked is not shown with the old instance's numbers", async () => {
  const { c, fake, of } = await ownerRoom();
  const answer = await askStatus(fake, "C-GENERAL");
  const [req] = of("status_request");
  c.handle({ t: "disconnect", room: "sync-abcd", reason: "disconnected", id: "close-1" });
  await flush();
  c.handle({ t: "connect", room: "sync-abcd", members: ["Claude / Gyre"], createdAt: 2 });
  await flush();
  c.handle({ t: "status", requestId: req.requestId, rooms: [{ room: "sync-abcd", members: 2, createdAt: 1 }], hiddenRooms: 0 });
  await flush();
  assert.doesNotMatch(answer.edits[0].content, /2 members/);
  assert.match(answer.edits[0].content, /sync-abcd · reconnected while asked — run \/status again/);
  await c.close();
});

// #305: a post the owner renamed is found again by its marker alone, only in a life that began
// with no record of its posts, bounded, and never another room's.
test("#305 findPosts by marker finds a renamed post; without byMarker only named posts are read", async () => {
  const marker = "gyredeck-room: R · 1700";
  const { forum, starters } = forumWithArchive({ pages: 2, match: { at: 120, name: "My notes on R", content: `Room R\nMembers: —\n${marker}` } });
  const { discord } = await adapterWith(forum);
  assert.deepEqual((await discord.findPosts("F1", { name: "Room R", marker })).found, [], "by name alone: not found");
  assert.deepEqual(starters.fetched, [], "and no first message read");
  const { found, complete } = await discord.findPosts("F1", { name: "Room R", marker, byMarker: true });
  assert.deepEqual(found.map((p) => p.id), ["A120"]);
  assert.equal(complete, true);
});

test("#305 the marker search never takes another room's or another instance's post", async () => {
  const { forum } = forumWithArchive({ pages: 1, match: { at: 5, name: "Renamed", content: "Room R\nMembers: —\ngyredeck-room: R · 1699" } });
  const { discord } = await adapterWith(forum);
  const { found } = await discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1700", byMarker: true });
  assert.deepEqual(found, []);
});

test("#305 past FIND_STARTERS_MAX first messages, or with one unreadable, the marker search says it is incomplete", async () => {
  const many = forumWithArchive({ pages: Math.ceil((FIND_STARTERS_MAX + 50) / 100) });
  const a = await adapterWith(many.forum);
  const capped = await a.discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1700", byMarker: true });
  assert.equal(capped.complete, false, "past the bound");
  assert.equal(many.starters.fetched.length, FIND_STARTERS_MAX, "and no more read than the bound");
  const one = forumWithArchive({ pages: 1 });
  [...one.forum.threads.all ?? []];
  const b = await adapterWith(one.forum);
  const archived = await one.forum.threads.fetchArchived({});
  const first = [...archived.threads.values()][0];
  first.fetchStarterMessage = async () => { throw new Error("gone"); };
  const unreadable = await b.discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1700", byMarker: true });
  assert.equal(unreadable.complete, false, "an unreadable first message is not a miss");
  const none = forumWithArchive({ pages: 1 });
  const c = await adapterWith(none.forum);
  const [gone] = [...(await none.forum.threads.fetchArchived({})).threads.values()];
  gone.fetchStarterMessage = async () => null;
  const missing = await c.discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1700", byMarker: true });
  assert.equal(missing.complete, false, "a first message discord.js answers null for is not a miss either");
});

test("#305 a post by the room's name whose first message cannot be read leaves the name search incomplete", async () => {
  for (const [why, read] of [["null", async () => null], ["a throw", async () => { throw new Error("gone"); }]]) {
    const { forum } = forumWithArchive({ pages: 1, match: { at: 3, name: "Room R", content: "Room R\nMembers: —\ngyredeck-room: R · 1700" } });
    const [named] = [...(await forum.threads.fetchArchived({})).threads.values()].filter((t) => t.name === "Room R");
    named.fetchStarterMessage = read;
    const { discord } = await adapterWith(forum);
    const { found, complete } = await discord.findPosts("F1", { name: "Room R", marker: "gyredeck-room: R · 1700" });
    assert.deepEqual(found, [], `${why}: premise, not found`);
    assert.equal(complete, false, `${why}: not a miss, so no second post is made unwarned`);
  }
});

test("#305 a life with no record of its posts searches by marker for every room it connects, each bounded", async () => {
  // The cost the owner accepted (option A): until this child restarts, each new room it
  // connects may read up to FIND_STARTERS_MAX first messages, once.
  const fresh = await boot();
  // One after another, each search done before the next room connects.
  for (const [room, createdAt] of [["R", 1700], ["S", 1701], ["T", 1702]]) {
    fresh.c.handle({ t: "connect", room, members: [], createdAt });
    await flush();
  }
  const searches = fresh.fake.log.filter((e) => e.op === "findPosts");
  assert.equal(searches.length, 3, "one search a room");
  assert.ok(searches.every((e) => e.byMarker === true), "each by marker");
  await fresh.c.close();
});

test("#305 only a life that began with no record of its posts searches by marker", async () => {
  const fresh = await boot();
  fresh.c.handle({ t: "connect", room: "R", members: [], createdAt: 1700 });
  await flush();
  assert.equal(fresh.fake.log.find((e) => e.op === "findPosts")?.byMarker, true, "no state file: by marker");
  await fresh.c.close();
  const statePath = tmpState();
  saveState(statePath, { v: 1, rooms: {} });
  const kept = await boot({ statePath });
  kept.c.handle({ t: "connect", room: "S", members: [], createdAt: 1701 });
  await flush();
  assert.equal(kept.fake.log.find((e) => e.op === "findPosts")?.byMarker, false, "a state file read: by name only");
  await kept.c.close();
});

test("#305 a renamed post is adopted after the state file is lost, so no second post is made", async () => {
  const fake = createFakeDiscord();
  fake.threads.set("T9", { forumId: "F1", archived: false, name: "Renamed by the owner", content: "Room R\nMembers: —\ngyredeck-room: R · 1700", createdAt: 1 });
  const { c } = await boot({ fake });
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1700 });
  await flush();
  assert.ok(!fake.log.some((e) => e.op === "createPost"), "no second post");
  await c.close();
});

// ── #207: approval codes ──

const SHA = "0123456789abcdef0123456789abcdef01234567";
const MERGE = { action: "merge", pr: 370, sha: SHA };

test("#207 an approval request is relayed with the line asking for the code; anything else is relayed without one", async () => {
  const { c, fake, threadId, statePath } = await ownerRoom();
  c.handle(message("sync-abcd", 1, { kind: "ask", senderId: "conv-gyre", text: "merge it?", approval: MERGE }));
  c.handle(message("sync-abcd", 2, { kind: "ask", text: "release it?", approval: { action: "release", version: "1.33.0", sha: SHA } }));
  c.handle(message("sync-abcd", 3, { kind: "tell", text: "told", approval: MERGE }));
  c.handle(message("sync-abcd", 4, { kind: "ask", text: "bad sha", approval: { ...MERGE, sha: SHA.toUpperCase() } }));
  c.handle(message("sync-abcd", 5, { kind: "ask", text: "extra", approval: { action: "push", sha: SHA } }));
  await flush();
  const posted = fake.sent.filter((s) => s.threadId === threadId).map((s) => s.content.split("\n").slice(1).join("\n"));
  assert.deepEqual(posted.slice(-5), [
    "merge it?\n\nReply to this message with the 6-digit approval code to merge PR #370 at 0123456789ab.",
    "release it?\n\nReply to this message with the 6-digit approval code to release v1.33.0 at 0123456789ab.",
    "told",
    "bad sha",
    "extra",
  ]);
  const kept = saved(statePath).relayed;
  assert.deepEqual(kept.map((r) => r.approval ?? null), [MERGE, { action: "release", version: "1.33.0", sha: SHA }, null, null, null]);
  await c.close();
});

test("#207 a code answering an approval request goes to the app as approve, and is never saved or said", async () => {
  const { c, fake, of, threadId, statePath, lines } = await ownerRoom();
  c.handle(message("sync-abcd", 7, { kind: "ask", senderId: "conv-gyre", text: "merge it?", approval: MERGE }));
  c.handle(message("sync-abcd", 8, { kind: "ask", senderId: "conv-gyre", text: "m8" }));
  await flush();
  const request = fake.sent.find((s) => s.content.includes("merge it?")).id;
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: " 284 913 ", replyToId: request });
  assert.deepEqual(of("approve"), [{ t: "approve", room: "sync-abcd", threadId, discordMessageId: id, ownerId: OWNER, replyToSeq: 7, code: "284913", approval: MERGE }]);
  assert.deepEqual(of("say"), [], "the code is not said to the room");
  const file = readFileSync(statePath, "utf8");
  assert.ok(!file.includes("284913") && !file.includes("284 913"), "the code is not saved");
  assert.equal(lines.filter((l) => l.includes("284913")).length, 1, "the approve line is the only place the code goes");
  // Words in Reply to the request, and digits in Reply to a plain ask, are says as before.
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "wait, not yet", replyToId: request });
  const [plain] = relayedIds(fake, 8);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "123456", replyToId: plain });
  assert.deepEqual(of("say").map((s) => [s.replyToSeq, s.text]), [[7, "wait, not yet"], [8, "123456"]]);
  assert.equal(of("approve").length, 1);
  await c.close();
});

test("#207 a request the app withheld is posted as the app worded it, with no ask for a code, and a code typed under it still never reaches the room (Gyre Audit r5–r6)", async () => {
  const { c, fake, of, threadId, statePath } = await ownerRoom();
  const text = "Asked to merge PR #370 at 0123456789ab. Too many approval requests are open in this room, so this cannot be approved from Discord. Do not reply with a code.";
  c.handle(message("sync-abcd", 7, { kind: "ask", senderId: "conv-gyre", text, approval: MERGE, withheld: true }));
  c.handle(message("sync-abcd", 8, { kind: "ask", senderId: "conv-gyre", text: "plain", withheld: true }));
  await flush();
  const line = fake.sent.find((s) => s.content.includes("Too many approval requests"));
  assert.equal(line.content, `→ everyone · ask\n${text}`, "the whole post: nothing asks for a code");
  assert.equal(fake.sent.find((s) => s.content.includes("plain")).content, "→ everyone · ask\nplain");
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "284913", replyToId: line.id });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "284.913 ok", replyToId: line.id });
  assert.deepEqual(of("approve").map((a) => [a.replyToSeq, a.code]), [[7, "284913"]], "to the app, which refuses it unchecked");
  assert.deepEqual(of("say"), [], "never said to the room");
  assert.ok(!readFileSync(statePath, "utf8").includes("284"), "nor saved");
  await c.close();
});

test("#207 the app's answer to a code is a 📨 or its reason in Reply, and touches no saved say", async () => {
  const { c, fake, threadId, statePath } = await ownerRoom();
  c.handle(message("sync-abcd", 7, { kind: "ask", senderId: "conv-gyre", text: "merge it?", approval: MERGE }));
  await flush();
  const request = fake.sent.find((s) => s.content.includes("merge it?")).id;
  const good = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "111111", replyToId: request });
  const bad = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "222222", replyToId: request });
  const kept = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "a say in flight" });
  c.handle({ t: "said", discordMessageId: good, ok: true, seq: 9 });
  c.handle({ t: "said", discordMessageId: bad, ok: false, error: "That code is not right, so nothing was approved. 2 more wrong codes lock approvals" });
  await flush();
  assert.deepEqual(fake.reactions, [{ threadId, messageId: good, emoji: "📨" }]);
  assert.equal(fake.bot.at(-1).replyTo, bad);
  assert.match(fake.bot.at(-1).content, /^That code is not right/);
  assert.deepEqual(saved(statePath).saying.map((l) => l.discordMessageId), [kept]);
  c.handle({ t: "said", discordMessageId: good, ok: true, seq: 9 });
  await flush();
  assert.equal(fake.reactions.length, 1, "an answer is used once");
  await c.close();
});

test("#207 a Reply to an approval request with six digits among words or marks is refused unsaved, and words with fewer are a say (Gyre Audit r1–r2)", async () => {
  const { c, fake, of, threadId, statePath, lines } = await ownerRoom();
  c.handle(message("sync-abcd", 7, { kind: "ask", senderId: "conv-gyre", text: "merge it?", approval: MERGE }));
  await flush();
  const request = fake.sent.find((s) => s.content.includes("merge it?")).id;
  const tries = ["284913 please", "ok 284 913 go", "use 28-49-13 now", "284.913 please", "284/913", "284_913 ok", "２８４９１３"];
  for (const text of tries) {
    const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text, replyToId: request });
    await flush();
    assert.equal(fake.bot.at(-1).replyTo, id, text);
    assert.match(fake.bot.at(-1).content, /^Not sent: that looks like it holds an approval code/, text);
  }
  assert.deepEqual(of("say"), []);
  assert.deepEqual(of("approve"), []);
  const file = readFileSync(statePath, "utf8");
  for (const digits of ["284913", "284 913", "28-49-13", "284.913", "284/913", "284_913", "２８４９１３"]) {
    assert.ok(!file.includes(digits), `not saved: ${digits}`);
    assert.ok(!lines.some((l) => l.includes(digits)), `not sent: ${digits}`);
  }
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "not yet, wait for v1.33.0", replyToId: request });
  assert.deepEqual(of("say").map((s) => s.text), ["not yet, wait for v1.33.0"]);
  await c.close();
});

// ── #375: files in sync rooms ──

const MiB = 1024 * 1024;
const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, 0x49, 0x48, 0x44, 0x52]);
const ZIP = Buffer.from([0x50, 0x4b, 0x03, 0x04, 0x14, 0, 0, 0, 8, 0]);

// The one table `fileKind` is held to; the bridge's copy answers the same for every row.
const FILE_KINDS = [
  ["png", PNG, "image/png"],
  ["jpeg", Buffer.from([0xff, 0xd8, 0xff, 0xe0, 0, 0x10, 0x4a, 0x46]), "image/jpeg"],
  ["gif87a", Buffer.from("GIF87a\x01\x00\x01\x00", "latin1"), "image/gif"],
  ["gif89a", Buffer.from("GIF89a\x01\x00\x01\x00", "latin1"), "image/gif"],
  ["webp", Buffer.concat([Buffer.from("RIFF"), Buffer.from([0x24, 0, 0, 0]), Buffer.from("WEBPVP8 ")]), "image/webp"],
  ["pdf", Buffer.from("%PDF-1.7\n%\xe2\xe3\xcf\xd3\n", "latin1"), "application/pdf"],
  ["utf-8 text", Buffer.from("héllo, ห้อง, ルーム\n"), "text/plain"],
  ["json named anything", Buffer.from('{"a":1}\n'), "text/plain"],
  ["empty", Buffer.alloc(0), null],
  ["text with a NUL", Buffer.from("a\0b"), null],
  ["invalid utf-8", Buffer.from([0x68, 0xc3, 0x28]), null],
  ["docx / zip", ZIP, null],
  ["mp4", Buffer.concat([Buffer.from([0, 0, 0, 0x18]), Buffer.from("ftypmp42")]), null],
  ["RIFF that is not WEBP (wav)", Buffer.concat([Buffer.from("RIFF"), Buffer.from([0x24, 0, 0, 0]), Buffer.from("WAVEfmt ")]), null],
  ["png signature cut short", Buffer.from([0x89, 0x50, 0x4e, 0x47]), null],
];

test("#375 the connector stages the owner's downloads where the bridge takes them from", () => {
  assert.equal(ROOM_INCOMING, BRIDGE_ROOM_INCOMING);
});

test("#375 fileKind types a file by its bytes alone, from the shared table, and the bridge's copy agrees on every row", () => {
  for (const [name, bytes, kind] of FILE_KINDS) {
    assert.equal(fileKind(bytes), kind, name);
    assert.equal(bridgeFileKind(bytes), kind, `bridge: ${name}`);
  }
});

const cdn = (name) => `https://cdn.discordapp.com/attachments/1/2/${encodeURIComponent(name)}?ex=1&hm=2`;

// A Discord CDN in memory: url → bytes, or a list of chunks streamed one pull at a time.
function fakeCdn(files = {}) {
  const calls = [];
  const pulled = { chunks: 0 };
  const fetchFile = async (url, init) => {
    calls.push({ url, redirect: init?.redirect });
    const f = files[url];
    if (f === undefined) return new Response(null, { status: 404 });
    if (!Array.isArray(f)) return new Response(f);
    let i = 0;
    return new Response(new ReadableStream({
      pull(ctl) {
        if (i === f.length) return ctl.close();
        pulled.chunks++;
        ctl.enqueue(new Uint8Array(f[i++]));
      },
    }));
  };
  return { fetchFile, calls, pulled };
}

const roomDir = (statePath) => join(dirname(statePath), "attachments", "sync-abcd");
// The owner's downloads wait in the room folder's `.incoming` for the bridge to copy them out.
const stageDir = (statePath) => join(roomDir(statePath), ROOM_INCOMING);
const onDisk = (statePath) => (existsSync(stageDir(statePath)) ? readdirSync(stageDir(statePath)) : []);
const attach = (name, size) => ({ url: cdn(name), name, size });

test("#375 the owner's files are downloaded into the room's folder and said with the say; a post of files alone says their names", async () => {
  const notes = Buffer.from("# notes\n");
  const net = fakeCdn({ [cdn("shot.png")]: PNG, [cdn("notes.md")]: notes });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  const one = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "", attachments: [attach("shot.png", PNG.length)] });
  await flush();
  const dir = stageDir(statePath);
  const png = join(dir, `${one}-0-shot.png`);
  assert.deepEqual(of("say"), [{ t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: one, kind: "tell", to: "everyone", text: "(file: shot.png)", files: [{ path: png, name: "shot.png", type: "image/png", size: PNG.length }] }]);
  assert.deepEqual(readFileSync(png), PNG);
  assert.equal(statSync(png).mode & 0o777, 0o600);
  assert.equal(statSync(dir).mode & 0o777, 0o700);
  assert.deepEqual(net.calls.map((x) => x.redirect), ["error"], "a redirect never leads off Discord's hosts");
  c.handle({ t: "said", discordMessageId: one, ok: true, seq: 1 });
  await flush();

  const two = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "", attachments: [attach("shot.png", PNG.length), attach("notes.md", notes.length)] });
  await flush();
  assert.equal(of("say").at(-1).text, "(files: shot.png, notes.md)");
  assert.deepEqual(of("say").at(-1).files.map((f) => [f.name, f.type]), [["shot.png", "image/png"], ["notes.md", "text/plain"]]);
  c.handle({ t: "said", discordMessageId: two, ok: true, seq: 2 });
  await flush();
  const typed = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "Codex: look at this", attachments: [attach("notes.md", notes.length)] });
  await flush();
  assert.deepEqual([of("say").at(-1).kind, of("say").at(-1).to, of("say").at(-1).text], ["ask", "Codex", "look at this"]);
  const plain = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "no files" });
  assert.deepEqual(of("say").at(-1), { t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: plain, kind: "tell", to: "everyone", text: "no files" }, "a post without files says what it said before #375");
  assert.deepEqual(saved(statePath).saying.map((l) => [l.discordMessageId, l.files?.length ?? 0]), [[typed, 1], [plain, 0]]);
  await c.close();
});

test("#375 a post after one still downloading waits its turn: the room hears them in the order written", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const gate = deferred();
  const slow = async (url, init) => {
    await gate.promise;
    return net.fetchFile(url, init);
  };
  const { c, fake, of, threadId } = await ownerRoom({ fetchFile: slow });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "first", attachments: [attach("a.png", PNG.length)] });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "second" });
  await flush();
  assert.deepEqual(of("say"), [], "premise: the first post is still downloading");
  gate.resolve();
  await flush();
  assert.deepEqual(of("say").map((s) => s.text), ["first", "second"]);
  await c.close();
});

test("#375 only the owner's post in a followed room downloads anything", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  fake.ownerSays({ channelId: threadId, authorId: "U-STRANGER", text: "", attachments: [attach("a.png", PNG.length)] });
  fake.ownerSays({ channelId: "T-ELSEWHERE", authorId: OWNER, text: "", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.deepEqual(net.calls, [], "a stranger's post, and the owner's outside a room, fetch nothing");
  c.handle({ t: "disconnect", room: "sync-abcd", reason: "closed" });
  await flush();
  const late = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.deepEqual(net.calls, [], "a room no longer followed fetches nothing");
  assert.equal(fake.bot.at(-1).replyTo, late);
  assert.match(fake.bot.at(-1).content, /no longer connected/);
  assert.deepEqual([of("say"), onDisk(statePath)], [[], []]);
  c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 1 });
  await flush();
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.equal(net.calls.length, 1, "control: the owner in the followed room downloads");
  await c.close();
});

test("#375 a file is downloaded only from Discord's own https hosts; any other address refuses the post before anything is fetched", async () => {
  const bad = [
    ["http.png", "http://cdn.discordapp.com/attachments/1/2/http.png"],
    ["elsewhere.png", "https://example.com/elsewhere.png"],
    ["lookalike.png", "https://cdn.discordapp.com.example.com/lookalike.png"],
    ["port.png", "https://cdn.discordapp.com:8443/port.png"],
    ["user.png", "https://me@cdn.discordapp.com/user.png"],
    ["local.png", "file:///etc/passwd"],
    ["nothing.png", undefined],
  ];
  const good = { url: "https://media.discordapp.net/attachments/1/2/ok.png", name: "ok.png", size: PNG.length };
  const net = fakeCdn({ [good.url]: PNG });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  for (const [name, url] of bad) {
    const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [good, { url, name, size: PNG.length }] });
    await flush();
    assert.equal(fake.bot.at(-1).replyTo, id, name);
    assert.equal(fake.bot.at(-1).content, `Not sent: ${name} is not a file Discord holds.`);
  }
  assert.deepEqual([net.calls, of("say"), onDisk(statePath)], [[], [], []]);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [good] });
  await flush();
  assert.equal(of("say").length, 1, "control: media.discordapp.net is Discord's");
  await c.close();
});

test("#375 more than 10 files, or one over 10 MB by its word or by its bytes, refuses the whole post and leaves nothing on disk", async () => {
  const ten = Array.from({ length: 10 }, (_, i) => `f${i}.txt`);
  const files = Object.fromEntries(ten.map((n) => [cdn(n), Buffer.from(n)]));
  const growing = Array.from({ length: 20 }, () => Buffer.alloc(MiB, 0x61));
  const net = fakeCdn({ ...files, [cdn("big.txt")]: growing, [cdn("first.png")]: PNG });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });

  const eleven = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [...ten, "f10.txt"].map((n) => attach(n, 3)) });
  await flush();
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [eleven, "Not sent: at most 10 files in one post."]);
  assert.deepEqual(net.calls, []);

  const said = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("first.png", PNG.length), attach("huge.pdf", 10 * MiB + 1)] });
  await flush();
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [said, "Not sent: huge.pdf is over 10 MB."]);
  assert.deepEqual(net.calls, [], "a size Discord states as too big fetches nothing");

  // Discord said 3 bytes; the body keeps coming.
  const grew = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("first.png", PNG.length), attach("big.txt", 3)] });
  await flush(200);
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [grew, "Not sent: big.txt is over 10 MB."]);
  assert.ok(net.pulled.chunks >= 11 && net.pulled.chunks <= 12, `reading stopped just past 10 MB (${net.pulled.chunks} of 20 chunks)`);
  assert.deepEqual([of("say"), onDisk(statePath)], [[], []], "the file read before it is removed too");

  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: ten.map((n) => attach(n, 3)) });
  await flush(100);
  assert.equal(of("say").at(-1)?.files?.length, 10, "control: ten files go");
  await c.close();
});

test("#375 a file a session cannot read refuses the whole post, by its bytes whatever its name, and removes what the post downloaded", async () => {
  const net = fakeCdn({ [cdn("shot.png")]: PNG, [cdn("report.txt")]: ZIP, [cdn("empty.txt")]: Buffer.alloc(0) });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  for (const name of ["report.txt", "empty.txt"]) {
    const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("shot.png", PNG.length), attach(name, 10)] });
    await flush();
    assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [id, `Not sent: ${name} is not a file a session can read (images, PDF, text).`]);
  }
  assert.equal(net.calls.length, 4, "premise: shot.png was downloaded before each refusal");
  assert.deepEqual([of("say"), onDisk(statePath)], [[], []]);
  await c.close();
});

test("#375 a say with files is sent again with them by the next child, which removes every download no saved say names", async () => {
  const statePath = tmpState();
  const fake = createFakeDiscord();
  const net = fakeCdn({ [cdn("shot.png")]: PNG });
  const first = await ownerRoom({ fake, statePath, fetchFile: net.fetchFile });
  const id = fake.ownerSays({ channelId: first.threadId, authorId: OWNER, text: "", attachments: [attach("shot.png", PNG.length)] });
  await flush();
  const said = first.of("say");
  assert.equal(said.length, 1, "premise: said once, receipt owed");
  await first.c.close();
  // A child that stopped after a download and before its count or its say left these.
  writeFileSync(join(stageDir(statePath), "9-0-orphan.png"), PNG);
  const other = join(dirname(stageDir(statePath)), "..", "sync-other", ROOM_INCOMING);
  mkdirSync(other, { recursive: true });
  writeFileSync(join(other, "8-0-orphan.png"), PNG);
  // A room folder that is a link is never looked into.
  const elsewhere = mkdtempSync(join(tmpdir(), "gd-sweep-"));
  mkdirSync(join(elsewhere, ROOM_INCOMING));
  writeFileSync(join(elsewhere, ROOM_INCOMING, "keep.png"), PNG);
  symlinkSync(elsewhere, join(dirname(stageDir(statePath)), "..", "sync-link"));

  const second = await ownerRoom({ fake, statePath });
  const files = [{ path: join(stageDir(statePath), `${id}-0-shot.png`), name: "shot.png", type: "image/png", size: PNG.length }];
  assert.deepEqual(second.of("say"), [{ ...said[0], files, retry: true }]);
  assert.ok(existsSync(files[0].path));
  assert.deepEqual(onDisk(statePath), [`${id}-0-shot.png`], "what no saved say names is removed as the child starts");
  assert.deepEqual(readdirSync(other), [], "in every room's folder");
  assert.deepEqual(readdirSync(join(elsewhere, ROOM_INCOMING)), ["keep.png"]);
  rmSync(elsewhere, { recursive: true, force: true });
  await second.c.close();
});

test("#375 a leftover download the starting child cannot remove is said, and removed once it can be", async () => {
  const statePath = tmpState();
  const stage = stageDir(statePath);
  mkdirSync(stage, { recursive: true });
  const orphan = join(stage, "9-0-orphan.png");
  writeFileSync(orphan, PNG);
  chmodSync(stage, 0o500);
  let b;
  try {
    b = await boot({ statePath, ownerId: OWNER });
    assert.ok(existsSync(orphan), "premise: it could not be removed");
    assert.ok(b.of("error").some((e) => /could not be removed from a room's folder/.test(e.message)), JSON.stringify(b.of("error")));
  } finally {
    chmodSync(stage, 0o700);
  }
  await b.clock.advance(60_000);
  assert.equal(existsSync(orphan), false, "tried again, and gone once it could be");
  await b.c.close();
});

test("#375 a leftover download is kept while the state cannot be read, since a say there may name it", async () => {
  const statePath = tmpState();
  writeFileSync(statePath, "{}");
  chmodSync(statePath, 0o000);
  const stage = stageDir(statePath);
  mkdirSync(stage, { recursive: true });
  writeFileSync(join(stage, "9-0-shot.png"), PNG);
  try {
    const { c, of, clock } = await boot({ statePath });
    assert.ok(of("error").some((e) => e.code === "storage_blocked"), "premise: blocked");
    await clock.advance(120_000);
    assert.deepEqual(readdirSync(stage), ["9-0-shot.png"]);
    await c.close();
  } finally {
    chmodSync(statePath, 0o600);
  }
});

test("#375 a sweep tried again while a post's files are still coming leaves the ones already down", async () => {
  const statePath = tmpState();
  // A leftover in another room that cannot be removed keeps the sweep coming back.
  const other = join(dirname(stageDir(statePath)), "..", "sync-other", ROOM_INCOMING);
  mkdirSync(other, { recursive: true });
  writeFileSync(join(other, "8-0-orphan.png"), PNG);
  chmodSync(other, 0o500);
  let release;
  const held = new Promise((r) => (release = r));
  const net = fakeCdn({ [cdn("a.png")]: PNG, [cdn("b.png")]: PNG });
  const fetchFile = async (url, init) => {
    if (url === cdn("b.png")) await held;
    return net.fetchFile(url, init);
  };
  try {
    const { c, fake, of, clock, threadId } = await ownerRoom({ statePath, fetchFile });
    assert.ok(of("error").some((e) => /could not be removed from a room's folder/.test(e.message)), "premise: a sweep is due");
    await clock.advance(30_000);
    const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length), attach("b.png", PNG.length)] });
    await flush();
    assert.deepEqual(onDisk(statePath), [`${id}-0-a.png`], "premise: the first is down, the second is coming");
    await clock.advance(30_000);
    assert.deepEqual(onDisk(statePath), [`${id}-0-a.png`], "the sweep passed over it");
    release();
    await flush(100);
    const files = of("say").at(-1)?.files ?? [];
    assert.deepEqual(files.map((f) => existsSync(f.path)), [true, true]);
    await c.close();
  } finally {
    chmodSync(other, 0o700);
  }
});

test("#375 a room passed over by a sweep while its post downloads is swept once the post is done", async () => {
  const statePath = tmpState();
  // Another room's leftover that cannot be removed yet puts a sweep a minute out.
  const other = join(dirname(stageDir(statePath)), "..", "sync-other", ROOM_INCOMING);
  mkdirSync(other, { recursive: true });
  writeFileSync(join(other, "8-0-orphan.png"), PNG);
  chmodSync(other, 0o500);
  const orphan = join(stageDir(statePath), "9-0-orphan.png");
  let release;
  const held = new Promise((r) => (release = r));
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const fetchFile = async (url, init) => {
    // A file no say names lands in this room while its post is downloading.
    writeFileSync(orphan, PNG);
    await held;
    return net.fetchFile(url, init);
  };
  let b;
  try {
    b = await ownerRoom({ statePath, fetchFile });
    assert.ok(b.of("error").some((e) => /could not be removed from a room's folder/.test(e.message)), "premise: a sweep is due");
    await b.clock.advance(30_000);
    b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
    await flush();
  } finally {
    chmodSync(other, 0o700);
  }
  await b.clock.advance(30_000);
  assert.ok(existsSync(orphan), "premise: the sweep passed over the room while its post downloads");
  release();
  await flush(100);
  assert.equal(b.of("say").at(-1)?.files?.length, 1, "premise: the post went");
  await b.clock.advance(60_000);
  assert.equal(existsSync(orphan), false);
  await b.c.close();
});

test("#375 a download that cannot be taken back is said, holds the room's next download, and is removed once it can be", async () => {
  const statePath = tmpState();
  const stage = stageDir(statePath);
  const net = fakeCdn({ [cdn("a.png")]: PNG, [cdn("b.zip")]: ZIP, [cdn("c.png")]: PNG });
  const fetchFile = async (url, init) => {
    // a.png is on disk; the folder turns unwritable before the refusal takes it back.
    if (url === cdn("b.zip")) chmodSync(stage, 0o500);
    return net.fetchFile(url, init);
  };
  const b = await ownerRoom({ statePath, fetchFile });
  try {
    const first = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length), attach("b.zip", ZIP.length)] });
    await flush(100);
    assert.deepEqual([b.fake.bot.at(-1).replyTo, b.fake.bot.at(-1).content], [first, "Not sent: b.zip is not a file a session can read (images, PDF, text)."]);
    assert.deepEqual(onDisk(statePath), [`${first}-0-a.png`], "premise: it could not be taken back");
    await b.clock.advance(60_000);
    assert.ok(b.of("error").some((e) => /could not be removed from a room's folder/.test(e.message)), "said with no later post: " + JSON.stringify(b.of("error")));
    const next = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("c.png", PNG.length)] });
    await flush(100);
    assert.equal(b.fake.bot.at(-1).replyTo, next);
    assert.match(b.fake.bot.at(-1).content, /still there/);
    assert.deepEqual(onDisk(statePath), [`${first}-0-a.png`], "nothing more was written");
  } finally {
    chmodSync(stage, 0o700);
  }
  await b.clock.advance(60_000);
  assert.deepEqual(onDisk(statePath), [], "removed once it could be");
  await b.c.close();
});

test("#375 a download whose close fails is taken back", async () => {
  const statePath = tmpState();
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const b = await ownerRoom({ statePath, fetchFile: net.fetchFile });
  const { openSync, closeSync } = fs;
  const made = new Set();
  fs.openSync = (path, flags, mode) => {
    const fd = openSync(path, flags, mode);
    if (typeof flags === "number" && flags & fs.constants.O_EXCL && String(path).startsWith(stageDir(statePath))) made.add(fd);
    return fd;
  };
  fs.closeSync = (fd) => {
    closeSync(fd);
    if (made.delete(fd)) throw Object.assign(new Error("EIO: i/o error, close"), { code: "EIO" });
  };
  syncBuiltinESMExports();
  try {
    const id = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
    await flush(100);
    assert.equal(b.fake.bot.at(-1).replyTo, id);
    assert.match(b.fake.bot.at(-1).content, /could not be downloaded \(EIO/);
    assert.deepEqual(onDisk(statePath), [], "taken back");
  } finally {
    Object.assign(fs, { openSync, closeSync });
    syncBuiltinESMExports();
  }
  await b.c.close();
});

// Runs only in a child under a file-size limit, so the write fails part way for real.
const CUT_SHORT = "#375 a download cut short by a failed write is taken back, and tried again until it is";
test(CUT_SHORT, { skip: process.env.GYREDECK_TEST_FILE_LIMIT !== "1" }, async () => {
  const statePath = tmpState();
  const stage = stageDir(statePath);
  const big = Buffer.from("x".repeat(200 * 1024));
  const net = fakeCdn({ [cdn("a.txt")]: big, [cdn("b.txt")]: big });
  const fetchFile = async (url, init) => {
    // The part b.txt writes cannot be removed at first.
    if (url === cdn("b.txt")) spawnSync("chmod", ["+a", "everyone deny delete_child", stage]);
    return net.fetchFile(url, init);
  };
  const b = await ownerRoom({ statePath, fetchFile });
  try {
    const first = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("a.txt", big.length)] });
    await flush(100);
    assert.equal(b.fake.bot.at(-1).replyTo, first);
    assert.match(b.fake.bot.at(-1).content, /could not be downloaded/);
    assert.deepEqual(onDisk(statePath), [], "the part written was taken back");
    const second = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("b.txt", big.length)] });
    await flush(100);
    assert.equal(b.fake.bot.at(-1).replyTo, second);
    assert.deepEqual(onDisk(statePath), [`${second}-0-b.txt`], "premise: it could not be taken back");
    await b.clock.advance(60_000);
    assert.ok(b.of("error").some((e) => /could not be removed from a room's folder/.test(e.message)), "said with no later post: " + JSON.stringify(b.of("error")));
  } finally {
    spawnSync("chmod", ["-N", stage]);
  }
  await b.clock.advance(60_000);
  assert.deepEqual(onDisk(statePath), [], "removed once it could be");
  await b.c.close();
});

test("#375 a download cut short by a failed write (run under a 64 KB file-size limit)", { skip: process.env.GYREDECK_TEST_FILE_LIMIT === "1" }, () => {
  const run = spawnSync("sh", ["-c", 'ulimit -f 64; exec "$0" "$@"', process.execPath, "--test", "--test-reporter=tap", "--test-name-pattern", `^${CUT_SHORT.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}$`, fileURLToPath(import.meta.url)], {
    // Without the runner's own context, so the child reports to its stdout.
    env: { ...process.env, NODE_TEST_CONTEXT: undefined, GYREDECK_TEST_FILE_LIMIT: "1" },
    encoding: "utf8",
  });
  assert.equal(run.status, 0, run.stdout + run.stderr);
  assert.match(run.stdout, /^# pass 1$/m, "the child ran the test: " + run.stdout);
});

test("#375 a folder past its cap from the bridge's side takes no download, not even for a moment", async () => {
  const statePath = tmpState();
  const stage = stageDir(statePath);
  mkdirSync(stage, { recursive: true });
  // A copy the bridge could not take back holds the folder past its cap.
  const stuck = join(roomDir(statePath), "7-stuck.bin");
  writeFileSync(stuck, "");
  truncateSync(stuck, ROOM_FILES_MAX_BYTES + 1);
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const b = await ownerRoom({ statePath, fetchFile: net.fetchFile });
  // A download written here could not be removed again.
  spawnSync("chmod", ["+a", "everyone deny delete_child", stage]);
  try {
    const id = b.fake.ownerSays({ channelId: b.threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
    await flush(100);
    assert.deepEqual([b.fake.bot.at(-1).replyTo, b.fake.bot.at(-1).content], [id, "Not sent: the room's files are past 100 MB until one it could not take back is removed."]);
    assert.deepEqual(onDisk(statePath), [], "nothing was written to be taken back");
  } finally {
    spawnSync("chmod", ["-N", stage]);
  }
  await b.c.close();
});

// A room line's file, as the bridge stores it under the room's folder.
function roomFile(statePath, name, bytes = PNG) {
  mkdirSync(roomDir(statePath), { recursive: true, mode: 0o700 });
  const path = join(roomDir(statePath), `7-${name}`);
  writeFileSync(path, bytes);
  return { path, name, type: "image/png", size: bytes.length };
}

test("#375 a room line's files go with its first part only", async () => {
  const { c, fake, statePath } = await ownerRoom();
  const file = roomFile(statePath, "diagram.png");
  const words = Array.from({ length: 900 }, (_, i) => `word${i}`).join(" ");
  c.handle(message("sync-abcd", 1, { text: words, files: [file] }));
  await flush();
  const parts = fake.sent.filter((s) => s.content.includes("word"));
  assert.ok(parts.length >= 3, "premise: split");
  assert.deepEqual(parts.map((s) => s.files), [[{ data: PNG, name: "diagram.png" }], ...parts.slice(1).map(() => undefined)]);
  c.handle(message("sync-abcd", 2));
  await flush();
  assert.equal(fake.sent.at(-1).files, undefined, "a line without files sends none");
  await c.close();
});

test("#375 a file gone from the room's folder, outside it, or a link is not sent: the text says so, and that text is what is read back", async () => {
  const { c, fake, clock, statePath } = await ownerRoom();
  const gone = roomFile(statePath, "gone.pdf");
  rmSync(gone.path);
  const outside = join(dirname(statePath), "outside.png");
  writeFileSync(outside, PNG);
  const link = join(roomDir(statePath), "7-link.png");
  symlinkSync(outside, link);
  const kept = roomFile(statePath, "kept.png");
  const seen = loseReplyOnce(fake, (t) => t.includes("hello"));
  c.handle(message("sync-abcd", 1, { text: "hello", files: [gone, { ...gone, path: outside, name: "outside.png" }, { ...gone, path: link, name: "link.png" }, kept] }));
  await clock.advance(2_000);
  assert.ok(seen.lost, "premise: Discord took it and the reply was lost");
  const sent = fake.sent.filter((s) => s.content.includes("hello"));
  assert.equal(sent.length, 1, "read back by the same content, not posted again");
  assert.equal(sent[0].content, "→ everyone · tell\nhello\n(file no longer available: gone.pdf)\n(file no longer available: outside.png)\n(file no longer available: link.png)");
  assert.deepEqual(sent[0].files, [{ data: PNG, name: "kept.png" }]);
  assert.ok(fake.log.some((e) => e.op === "fetchMessages"), "it was read back");
  await c.close();
});

test("#375 a file is sent as the bytes read through one held descriptor: never through a link, never a folder, never over 10 MB", () => {
  const dir = mkdtempSync(join(tmpdir(), "gy-held-"));
  const real = join(dir, "real.png");
  writeFileSync(real, PNG);
  const link = join(dir, "link.png");
  symlinkSync(real, link);
  const big = join(dir, "big.txt");
  writeFileSync(big, "");
  truncateSync(big, FILE_MAX_BYTES + 1);
  const edge = join(dir, "edge.txt");
  writeFileSync(edge, Buffer.alloc(FILE_MAX_BYTES, 0x61));
  const zip = join(dir, "zip.png");
  writeFileSync(zip, Buffer.from([0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00]));
  assert.deepEqual(readHeld(real), PNG, "control: a regular file is read");
  assert.equal(readHeld(link), null, "a link is not followed");
  assert.equal(readHeld(dir), null, "a folder is not a file");
  assert.ok(readHeld(big) === null, "over 10 MB");
  assert.equal(readHeld(edge)?.length, FILE_MAX_BYTES, "control: exactly 10 MB goes");
  assert.equal(readHeld(join(dir, "gone.png")), null, "gone");
  assert.equal(readHeld(zip), null, "bytes that are not a type a session can read, whatever the name");
  rmSync(dir, { recursive: true, force: true });
});

test("#375 a room line's file whose bytes are no longer an allowed type is not sent as what it was: the text says so", async () => {
  const { c, fake, statePath } = await ownerRoom();
  const swapped = roomFile(statePath, "shot.png", Buffer.from([0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00]));
  c.handle(message("sync-abcd", 1, { text: "hello", files: [swapped] }));
  await flush();
  const [sent] = fake.sent.filter((s) => s.content.includes("hello"));
  assert.equal(sent.content, "→ everyone · tell\nhello\n(file no longer available: shot.png)");
  assert.equal(sent.files, undefined);
  await c.close();
});

test("#375 a file gone when a cut-off post is sent again is said in that post, never dropped in silence", async () => {
  const { c, fake, clock, statePath } = await ownerRoom();
  const file = roomFile(statePath, "shot.png");
  let refused = false;
  fake.gate = async (op, args) => {
    if (op === "send" && !refused && args.content.includes("hello")) {
      refused = true;
      rmSync(file.path);
      throw kindError("network");
    }
  };
  c.handle(message("sync-abcd", 1, { text: "hello", files: [file] }));
  await clock.advance(5_000);
  assert.ok(refused, "premise: the first send was cut off before Discord took it");
  const sent = fake.sent.filter((s) => s.content.includes("hello"));
  assert.equal(sent.length, 1);
  assert.equal(sent[0].content, "→ everyone · tell\nhello\n(file no longer available: shot.png)");
  assert.equal(sent[0].files, undefined);
  await c.close();
});

test("#375 a gone-file note that would not fit the part is posted on its own after it; no word of the part is cut", async () => {
  const { c, fake, clock, statePath } = await ownerRoom();
  const file = roomFile(statePath, "shot.png");
  const head = "→ everyone · tell\n";
  const text = "x".repeat(MESSAGE_LIMIT - head.length);
  let refused = false;
  fake.gate = async (op, args) => {
    if (op === "send" && !refused && args.content.includes("xxx")) {
      refused = true;
      rmSync(file.path);
      throw kindError("network");
    }
  };
  c.handle(message("sync-abcd", 1, { text, files: [file] }));
  await clock.advance(5_000);
  assert.ok(refused, "premise: the first send was cut off before Discord took it");
  const [part, note] = fake.sent.slice(-2);
  assert.equal(part.content, head + text, "the part whole");
  assert.equal(part.files, undefined);
  assert.deepEqual([note.username, note.content], ["Room", "(file no longer available: shot.png)"]);
  await c.close();
});

test("#375 a note owed for a part stays owed through a failed send and a restart, and goes before anything else", async () => {
  const fake = createFakeDiscord();
  const statePath = tmpState();
  const first = await ownerRoom({ fake, statePath });
  const file = roomFile(statePath, "shot.png");
  const head = "→ everyone · tell\n";
  const text = "x".repeat(MESSAGE_LIMIT - head.length);
  let cut = false;
  fake.gate = async (op, args) => {
    if (op !== "send") return;
    if (!cut && args.content.includes("xxx")) {
      cut = true;
      rmSync(file.path);
      throw kindError("network");
    }
    if (args.content.startsWith("(file no longer available")) throw kindError("network");
  };
  first.c.handle(message("sync-abcd", 1, { text, files: [file] }));
  await first.clock.advance(5_000);
  await first.c.close();
  const note = (s) => s.content === "(file no longer available: shot.png)";
  assert.equal(fake.sent.filter((s) => s.content === head + text).length, 1, "premise: the part went");
  assert.equal(fake.sent.filter(note).length, 0, "premise: the note did not");
  assert.ok(saved(statePath).owedNote, "owed on disk");

  fake.gate = null;
  const sentBefore = fake.sent.length;
  const second = await ownerRoom({ fake, statePath });
  second.c.handle(message("sync-abcd", 2));
  await flush();
  const later = fake.sent.slice(sentBefore);
  assert.ok(later.length >= 2, "premise: the second child posted");
  assert.ok(note(later[0]), `the note first, then the rest: ${JSON.stringify(later.map((s) => s.content))}`);
  assert.equal(fake.sent.filter(note).length, 1, "once");
  assert.equal(saved(statePath).owedNote, undefined);
  await second.c.close();
});

test("#375 the connector counts a room's folder as the bridge does, against the same cap", () => {
  assert.equal(ROOM_FILES_MAX_BYTES, BRIDGE_ROOM_FILES_MAX_BYTES);
  const dir = mkdtempSync(join(tmpdir(), "gy-count-"));
  mkdirSync(join(dir, ROOM_INCOMING));
  writeFileSync(join(dir, "1-a.png"), PNG);
  writeFileSync(join(dir, ROOM_INCOMING, "2-0-b.txt"), "bb");
  writeFileSync(join(dir, ".hidden"), "not counted");
  mkdirSync(join(dir, "sub"));
  symlinkSync(join(dir, "1-a.png"), join(dir, "link.png"));
  assert.equal(roomFilesBytes(dir), PNG.length + 2);
  assert.equal(bridgeRoomFilesBytes(dir), roomFilesBytes(dir));
  // A `.incoming` not made yet is nothing; one that cannot be read, or a folder that cannot, is full.
  rmSync(join(dir, ROOM_INCOMING), { recursive: true });
  assert.deepEqual([roomFilesBytes(dir), bridgeRoomFilesBytes(dir)], [PNG.length, PNG.length]);
  mkdirSync(join(dir, ROOM_INCOMING));
  chmodSync(join(dir, ROOM_INCOMING), 0o300);
  assert.deepEqual([roomFilesBytes(dir), bridgeRoomFilesBytes(dir)], [Infinity, Infinity]);
  chmodSync(join(dir, ROOM_INCOMING), 0o700);
  chmodSync(dir, 0o300);
  assert.deepEqual([roomFilesBytes(dir), bridgeRoomFilesBytes(dir)], [Infinity, Infinity]);
  chmodSync(dir, 0o700);
  assert.deepEqual([roomFilesBytes(join(dir, "gone")), bridgeRoomFilesBytes(join(dir, "gone"))], [Infinity, Infinity], "a room folder that is not there is not empty");
  rmSync(dir, { recursive: true, force: true });
});

test("#375 a download that would take the room's folder past its cap is refused, and nothing of it is kept", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  let blinding = false;
  const fetchFile = async (url, init) => {
    if (blinding) chmodSync(stageDir(statePath), 0o300);
    return net.fetchFile(url, init);
  };
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile });
  mkdirSync(roomDir(statePath), { recursive: true, mode: 0o700 });
  const filler = join(roomDir(statePath), "1-filler.txt");
  writeFileSync(filler, "");
  truncateSync(filler, ROOM_FILES_MAX_BYTES - PNG.length + 1);
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [id, "Not sent: the room's files would pass 100 MB."]);
  assert.deepEqual([of("say"), onDisk(statePath)], [[], []]);
  truncateSync(filler, ROOM_FILES_MAX_BYTES - PNG.length);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.equal(of("say").at(-1)?.files?.length, 1, "control: exactly at the cap goes");
  assert.equal(roomFilesBytes(roomDir(statePath)), ROOM_FILES_MAX_BYTES);
  c.handle({ t: "said", discordMessageId: of("say").at(-1).discordMessageId, ok: true, seq: 1 });
  await flush();
  // A `.incoming` the download can be written into but not listed: the folder cannot be counted.
  truncateSync(filler, 0);
  blinding = true;
  const blind = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  chmodSync(stageDir(statePath), 0o700);
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [blind, "Not sent: the room's files could not be counted."]);
  assert.deepEqual(onDisk(statePath), []);
  await c.close();
});

test("#375 one post's files wait at a time; an answer either way removes what the bridge did not take; a leftover is swept", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG, [cdn("b.png")]: PNG });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  const first = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "to Nobody", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.deepEqual(onDisk(statePath), [`${first}-0-a.png`], "premise: staged, answer owed");

  const second = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("b.png", PNG.length)] });
  await flush();
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [second, "Not sent: the room is still taking the files of your last post. Send this again once that one has its ✅ or its answer."]);
  assert.equal(net.calls.length, 1, "nothing downloaded for it");
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "words alone still go" });
  await flush();
  assert.equal(of("say").at(-1).text, "words alone still go");

  // Refused before the bridge took the file, e.g. a name no member has.
  c.handle({ t: "said", discordMessageId: first, ok: false, error: "Not sent: no member is called Nobody." });
  await flush();
  assert.deepEqual(onDisk(statePath), [], "a refusal removes the staged file");

  const third = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("b.png", PNG.length)] });
  await flush();
  assert.equal(of("say").at(-1).files?.length, 1, "control: free again once answered");
  c.handle({ t: "said", discordMessageId: third, ok: true, seq: 9 });
  await flush();
  assert.deepEqual(onDisk(statePath), [], "an ok removes whatever the bridge left");

  // A child that stopped between a download and its say leaves a file no say names.
  writeFileSync(join(stageDir(statePath), "orphan.png"), PNG);
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.ok(!onDisk(statePath).includes("orphan.png"), "swept before the next post's files");
  await c.close();
});

for (const crash of [false, true]) {
  test(`#375 a note owed after a part Discord took whose reply was lost is posted once${crash ? ", after a restart" : ""}`, async () => {
    const fake = createFakeDiscord();
    const statePath = tmpState();
    const first = await ownerRoom({ fake, statePath });
    const file = roomFile(statePath, "shot.png");
    const head = "→ everyone · tell\n";
    const text = "x".repeat(MESSAGE_LIMIT - head.length);
    // Cut off once with the file there, gone by the retry; that retry Discord takes and the reply is lost.
    let cut = false;
    let lost = false;
    fake.gate = async (op, args) => {
      if (op === "send" && !cut && args.content === head + text) {
        cut = true;
        rmSync(file.path);
        throw kindError("network");
      }
    };
    fake.after = async (op, args) => {
      if (op === "send" && !lost && args.content === head + text) {
        lost = true;
        throw kindError("network");
      }
    };
    first.c.handle(message("sync-abcd", 1, { text, files: [file] }));
    for (let i = 0; i < 40 && !lost; i++) await first.clock.advance(250);
    assert.ok(cut && lost, "premise: Discord took the part, the reply was lost");
    const note = (s) => s.content === "(file no longer available: shot.png)";
    let c = first.c;
    if (crash) {
      await first.c.close();
      assert.equal(saved(statePath).pending?.owed, "(file no longer available: shot.png)", "the note is on disk with the part's intent");
      const second = await ownerRoom({ fake, statePath });
      second.c.handle(message("sync-abcd", 2));
      c = second.c;
      await flush();
    } else {
      await first.clock.advance(5_000);
    }
    assert.equal(fake.sent.filter((s) => s.content === head + text).length, 1, "the part once");
    assert.equal(fake.sent.filter(note).length, 1, "the note once");
    const at = fake.sent.findIndex(note);
    assert.equal(fake.sent[at - 1].content, head + text, "right after the part");
    assert.equal(saved(statePath).owedNote, undefined);
    await c.close();
  });
}

test("#375 a room folder swapped for a link while a file downloads: nothing is written through it", async () => {
  const gate = deferred();
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const slow = async (url, init) => {
    await gate.promise;
    return net.fetchFile(url, init);
  };
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: slow });
  const elsewhere = mkdtempSync(join(tmpdir(), "gd-swap-"));
  const posted = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.ok(existsSync(roomDir(statePath)), "premise: the folder was made and checked before the wait");
  rmSync(roomDir(statePath), { recursive: true });
  symlinkSync(elsewhere, roomDir(statePath));
  gate.resolve();
  await flush();
  assert.equal(fake.bot.at(-1).replyTo, posted);
  assert.match(fake.bot.at(-1).content, /is not a folder\)\.$/);
  assert.deepEqual([of("say"), readdirSync(elsewhere)], [[], []]);
  await c.close();
});

test("#375 discord.js adapter: a post's attachments reach the connector, and a webhook send carries its files", async () => {
  const seen = {};
  const forum = fakeForum({ tags: [] });
  forum.fetchWebhooks = async () => new Collection();
  forum.createWebhook = async () => ({ send: async (body) => ((seen.webhook = body), { id: "M1" }) });
  const { discord, client } = await adapterWith(forum);
  const posts = [];
  discord.on("post", (p) => posts.push(p.attachments));
  const msg = { id: "D1", channelId: "T9", guildId: "G1", content: "", author: { id: "U1", bot: false } };
  client.emit("messageCreate", { ...msg, attachments: new Collection([["a1", { url: cdn("a.png"), name: "a.png", size: 12, contentType: "image/png" }]]) });
  client.emit("messageCreate", { ...msg, attachments: new Collection() });
  assert.deepEqual(posts, [[{ url: cdn("a.png"), name: "a.png", size: 12 }], []]);
  await discord.sendWebhook({ forumId: "F1", threadId: "T9", username: "Gyre", content: "x", allowedMentions: NO_MENTIONS, files: [{ data: PNG, name: "a.png" }] });
  assert.deepEqual(seen.webhook.files, [{ attachment: PNG, name: "a.png" }]);
  await discord.sendWebhook({ forumId: "F1", threadId: "T9", username: "Gyre", content: "x", allowedMentions: NO_MENTIONS });
  assert.equal("files" in seen.webhook, false);
});

test("#375 a download that hangs is given up after its time, and the posts behind it go on", async () => {
  let signal = null;
  const hang = async (url, init) => {
    signal = init.signal;
    return new Promise(() => {});
  };
  const { c, fake, clock, of, threadId, statePath } = await ownerRoom({ fetchFile: hang });
  const stuck = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("slow.png", PNG.length)] });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "after" });
  await flush();
  assert.ok(signal && !signal.aborted, "premise: the download is in flight");
  assert.deepEqual(of("say"), []);
  await clock.advance(FILE_FETCH_MS);
  assert.ok(signal.aborted, "the download itself is cancelled");
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [stuck, "Not sent: slow.png could not be downloaded (timed out)."]);
  assert.deepEqual(of("say").map((x) => x.text), ["after"]);
  assert.deepEqual(onDisk(statePath), []);
  await c.close();
});

test("#375 a room unfollowed, or an owner changed, while the files download: nothing is said and the files are removed", async () => {
  for (const change of ["disconnect", "owner"]) {
    const gate = deferred();
    const net = fakeCdn({ [cdn("a.png")]: PNG });
    const slow = async (url, init) => {
      await gate.promise;
      return net.fetchFile(url, init);
    };
    const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: slow });
    fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
    await flush();
    if (change === "disconnect") c.handle({ t: "disconnect", room: "sync-abcd", reason: "closed" });
    else c.handle({ t: "owner", ownerId: "U-NEW" });
    gate.resolve();
    await flush();
    assert.equal(net.calls.length, 1, `${change}: premise, the file was downloaded`);
    assert.deepEqual([of("say"), onDisk(statePath)], [[], []], change);
    await c.close();
  }
});

test("#375 a post in an earlier instance's thread of a reused room code downloads nothing", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const { c, fake, of, threadId } = await ownerRoom({ fetchFile: net.fetchFile });
  c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 2 });
  await flush();
  assert.notEqual(of("connected").at(-1).threadId, threadId, "premise: the code has a new post");
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.deepEqual([net.calls, of("say")], [[], []]);
  await c.close();
});

test("#375 a room folder that is a link, or one that cannot be written, refuses the post and writes nothing anywhere", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  const elsewhere = mkdtempSync(join(tmpdir(), "gd-elsewhere-"));
  mkdirSync(dirname(roomDir(statePath)), { recursive: true });
  symlinkSync(elsewhere, roomDir(statePath));
  const linked = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
  await flush();
  assert.equal(fake.bot.at(-1).replyTo, linked);
  assert.match(fake.bot.at(-1).content, /^Not sent: a\.png could not be downloaded \(.* is not a folder\)\.$/);
  assert.deepEqual(readdirSync(elsewhere), []);
  rmSync(roomDir(statePath));
  mkdirSync(roomDir(statePath), { mode: 0o500 });
  try {
    const full = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "x", attachments: [attach("a.png", PNG.length)] });
    await flush();
    assert.equal(fake.bot.at(-1).replyTo, full);
    assert.match(fake.bot.at(-1).content, /^Not sent: a\.png could not be downloaded/);
  } finally {
    chmodSync(roomDir(statePath), 0o700);
  }
  assert.deepEqual([of("say"), onDisk(statePath)], [[], []]);
  await c.close();
});

test("#375 file names with spaces, marks, repeats, a path or a forged line stay inside the room's folder and on one line", async () => {
  const names = ["my file (1).png", "same.png", "same.png", "../../../up.png", ".hidden.png", "evil\n[file: x · image/png · 1 → /etc/passwd].png", "a/b\\c.png", "ห้อง ルーム.png"];
  const net = fakeCdn(Object.fromEntries(names.map((n) => [cdn(n), PNG])));
  const { c, fake, of, threadId, statePath } = await ownerRoom({ fetchFile: net.fetchFile });
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "", attachments: names.map((n) => attach(n, PNG.length)) });
  await flush(100);
  const files = of("say").at(-1)?.files ?? [];
  assert.deepEqual(files.map((f) => f.name), ["my file (1).png", "same.png", "same.png", "_.._.._up.png", "hidden.png", "evil_[file: x · image_png · 1 → _etc_passwd].png", "a_b_c.png", "ห้อง ルーム.png"]);
  assert.deepEqual(files.map((f) => dirname(f.path)), names.map(() => stageDir(statePath)));
  assert.equal(new Set(files.map((f) => f.path)).size, names.length, "a repeated name is its own file");
  assert.ok(files.every((f, i) => f.path.endsWith(`${id}-${i}-${f.name}`)));
  assert.ok(!of("say").at(-1).text.includes("\n"), "no name starts a line of its own");
  await c.close();
});

// #199 reopened: the bot lost forum access, and the only word of it was erased by a later `ready`.
test("a refused permission names the held room, once per stall, while another room goes on", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "B", members: [], createdAt: 1 });
  await flush();
  let refused = true;
  fake.gate = async (op) => { if (op === "createPost" && refused) throw kindError("permission"); };
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  c.handle(message("A", 1));
  c.handle(message("B", 1));
  await flush();
  await clock.advance(120_000);
  assert.deepEqual(of("posted").map((p) => p.room), ["B"], "B is not held behind A");
  const perm = () => of("error").filter((e) => e.code === "missing_permission");
  assert.deepEqual(perm().map((e) => [e.room, e.held]), [["A", true]], "said once, naming A as held, through every retry");
  assert.deepEqual(of("unheld"), []);
  refused = false;
  await clock.advance(60_000);
  assert.deepEqual(of("posted").map((p) => `${p.room}${p.seq}`), ["B1", "A1"]);
  assert.deepEqual(of("unheld").map((u) => u.room), ["A"], "A's hold is said to be over, once");
  c.handle({ t: "forum", forumId: "F2" });
  fake.gate = async (op) => { if (op === "send") throw kindError("permission"); };
  c.handle(message("A", 2));
  await flush();
  assert.deepEqual(perm().map((e) => e.room), ["A", "A"], "a new stall after recovery is said again");
  assert.deepEqual(perm().map((e) => e.forumId), ["F1", "F1"], "the forum named is the post's, not the one picked since");
  await c.close();
});

// #199 r3: an open after the forum was changed makes its post in the new forum, so a refusal
// there names the new forum, and a forum picked again while held is said again.
test("a refused open into a newly picked forum names that forum, not the room's old one", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  c.handle({ t: "disconnect", room: "A", reason: "closed" });
  await flush();
  c.handle({ t: "forum", forumId: "F2" });
  fake.gate = async (op) => { if (op === "createPost") throw kindError("permission"); };
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  await clock.advance(60_000);
  const perm = () => of("error").filter((e) => e.code === "missing_permission");
  assert.deepEqual(perm().map((e) => [e.room, e.forumId]), [["A", "F2"]]);
  c.handle({ t: "forum", forumId: "F3" });
  await clock.advance(120_000);
  assert.deepEqual(perm().map((e) => e.forumId), ["F2", "F3"], "said again for the forum picked since");
  await c.close();
});

test("a refusal that lands after another forum was picked names the forum the call went to", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  c.handle({ t: "disconnect", room: "A", reason: "closed" });
  await flush();
  c.handle({ t: "forum", forumId: "F2" });
  const inFlight = deferred();
  let first = true;
  fake.gate = async (op) => {
    if (op !== "createPost") return;
    if (first) { first = false; await inFlight.promise; }
    throw kindError("permission");
  };
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  c.handle({ t: "forum", forumId: "F3" });
  inFlight.resolve();
  await flush();
  const perm = () => of("error").filter((e) => e.code === "missing_permission");
  assert.deepEqual(perm().map((e) => e.forumId), ["F2"], "the refused call was made in F2");
  await clock.advance(120_000);
  assert.deepEqual(perm().map((e) => e.forumId), ["F2", "F3"], "the retry goes to F3, and says so");
  await c.close();
});

test("a send whose post was deleted is refused in the forum it is re-posted to, and names that forum", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  c.handle({ t: "forum", forumId: "F2" });
  fake.threads.clear();
  fake.gate = async (op) => { if (op === "createPost") throw kindError("permission"); };
  c.handle(message("A", 1));
  await flush();
  await clock.advance(60_000);
  assert.deepEqual(of("error").filter((e) => e.code === "missing_permission").map((e) => e.forumId), ["F2"]);
  await c.close();
});

test("a hold that changes cause is said again, so the app shows the current one; the same cause is said once", async () => {
  const { c, fake, clock, of } = await boot();
  const causes = ["permission", "permission", "rate", "permission", "permission"];
  fake.gate = async (op) => {
    if (op === "createPost" && causes.length) throw kindError(causes.shift(), { retryAfter: 10 });
  };
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  await clock.advance(300_000);
  assert.equal(causes.length, 0, "premise: every refusal was met");
  assert.deepEqual(of("error").filter((e) => e.held).map((e) => e.code), ["missing_permission", "rate_limited", "missing_permission"]);
  assert.deepEqual(of("unheld").map((u) => u.room), ["A"]);
  await c.close();
});

test("every wait of a held head shows its own cause: refused, unreachable, gone offline; back online and through, it is unheld", async () => {
  const { c, fake, clock, of } = await boot();
  const causes = ["permission", "network", "permission"];
  fake.gate = async (op) => {
    if (op === "createPost" && causes.length) throw kindError(causes.shift());
  };
  c.handle({ t: "connect", room: "A", members: [], createdAt: 1 });
  await flush();
  await clock.advance(300_000);
  assert.equal(causes.length, 0, "premise: every refusal was met");
  const held = () => of("error").filter((e) => e.held).map((e) => e.code);
  assert.deepEqual(held(), ["missing_permission", "discord_down", "missing_permission"]);
  assert.deepEqual(of("error").filter((e) => e.code === "discord_down" && !e.held).length, 1, "the connector's own word stays");
  fake.emit("offline");
  c.handle(message("A", 1));
  await flush();
  assert.deepEqual(held().at(-1), "discord_down", "a head waiting for Discord to come back says so, after a different cause");
  fake.emit("online");
  await flush();
  assert.deepEqual(texts(fake), ["m1"]);
  assert.deepEqual(of("unheld").map((u) => u.room), ["A", "A"]);
  await c.close();
});

test("a receipt Discord refuses names its room but holds nothing: no held, no unheld, the queue goes on", async () => {
  const { c, fake, of, threadId, statePath } = await ownerRoom();
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "hello" });
  fake.gate = async (op) => { if (op === "react") throw kindError("permission"); };
  c.handle({ t: "said", discordMessageId: id, ok: true, seq: 3 });
  await flush();
  const refused = of("error").filter((e) => e.code === "missing_permission");
  assert.equal(refused.length, 1, "premise: the receipt was refused");
  assert.equal(refused[0].held, undefined);
  assert.deepEqual(saved(statePath).saying, [], "given up, so nothing waits behind it");
  assert.deepEqual(of("unheld"), []);
  await c.close();
});

test("#454 a /disconnect registration that fails on the network is retried, and its error clears once it lands", async () => {
  const fake = createFakeDiscord();
  let refusals = 2;
  fake.gate = async (op) => {
    if (op === "registerCommands" && refusals > 0) {
      refusals--;
      throw kindError("network", "Connect Timeout Error");
    }
  };
  const { c, clock, of } = await boot({ fake });
  const said = () => of("commands").map((m) => m.code ?? null);
  assert.deepEqual(said(), ["commands_unregistered"], "said once, as commands, never as the connector's error");
  assert.equal(of("error").length, 0);
  assert.equal(fake.commands, null, "premise: not registered yet");
  await clock.advance(1000);
  assert.equal(fake.commands, null, "second try refused too");
  assert.deepEqual(said(), ["commands_unregistered"], "a retry does not say it again");
  fake.emit("forums");
  await flush();
  assert.equal(of("ready").length, 2, "premise: a forum change sends ready again");
  assert.deepEqual(said(), ["commands_unregistered"], "a forum change while it waits says nothing about the commands");
  await clock.advance(2000);
  assert.deepEqual(fake.commands.map((d) => d.name), COMMANDS.map((d) => d.name), "registered on the third try");
  assert.deepEqual(said(), ["commands_unregistered", null], "a commands with no code once it lands");
  await c.close();
});

test("#454 a retry that then meets a refusal stops and says the refusal in place of retrying", async () => {
  const fake = createFakeDiscord();
  let tries = 0;
  fake.gate = async (op) => {
    if (op === "registerCommands") {
      tries++;
      throw tries === 1 ? kindError("network", "Connect Timeout Error") : kindError("permission", "Missing Access");
    }
  };
  const { c, clock, of } = await boot({ fake });
  await clock.advance(120_000);
  assert.equal(tries, 2, "no retry after the refusal");
  assert.deepEqual(of("commands").map((m) => m.code), ["commands_unregistered", "missing_permission"]);
  assert.equal(of("error").length, 0);
  await c.close();
});

test("#454 a /disconnect registration refused for a permission is not retried and stays shown", async () => {
  const fake = createFakeDiscord();
  let tries = 0;
  fake.gate = async (op) => {
    if (op === "registerCommands") {
      tries++;
      throw kindError("permission", "Missing Access");
    }
  };
  const { c, clock, of } = await boot({ fake });
  await clock.advance(120_000);
  assert.equal(tries, 1);
  assert.deepEqual(of("commands").map((m) => m.code ?? null), ["missing_permission"], "said once, and nothing clears it");
  await c.close();
});

test("#318 a sleep notice still queued at the wake goes marked (delayed), then the wake, and none is posted twice", async () => {
  const { c, fake, clock, of } = await boot();
  c.handle({ t: "connect", room: "R", members: [], createdAt: 1 });
  await flush();
  const held = [];
  fake.gate = async (op) => {
    if (op !== "send") return;
    const d = deferred();
    held.push(d);
    await d.promise;
  };
  const at = clock.now();
  const sleep = { t: "power", room: "R", id: "00000000000000a1", kind: "sleep", at, delayed: false };
  const wake = { t: "power", room: "R", id: "00000000000000a2", kind: "wake", at, asleep: 300_000, delayed: false };
  c.handle(message("R", 1));
  c.handle(sleep);
  await flush();
  assert.equal(held.length, 1, "premise: m1 is in flight, the sleep notice queued behind it");
  c.handle({ ...sleep, delayed: true });
  c.handle(wake);
  c.handle(wake);
  fake.gate = null;
  held.shift().resolve();
  await flush();
  assert.deepEqual(fake.sent.slice(1).map((s) => s.content), ["(delayed)\n💤 Mac is going to sleep", "☀️ Back (asleep 5 min)"]);
  c.handle({ ...sleep, delayed: true });
  c.handle(wake);
  await flush();
  assert.equal(fake.sent.length, 3, "a notice already posted is not posted again");
  assert.deepEqual(of("powered").map((m) => [m.id, m.createdAt]), [["00000000000000a1", 1], ["00000000000000a2", 1], ["00000000000000a1", 1], ["00000000000000a2", 1]]);
  await c.close();
});

// ---- #396 /usage: the app refreshes, only the paired owner sees the answer ----

const askUsage = async (fake, channelId, userId = OWNER) => {
  fake.command({ name: "usage", userId, channelId });
  await flush();
  return fake.interactions.at(-1);
};
const hhmm = (ms) => `${String(new Date(ms).getHours()).padStart(2, "0")}:${String(new Date(ms).getMinutes()).padStart(2, "0")}`;

test("#396 /usage from anyone but the paired owner gets a one-line refusal only they see, and the app is asked nothing", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const answer = await askUsage(fake, threadId, "U-STRANGER");
  assert.deepEqual(fake.replies.map((r) => [r.ephemeral, r.content]), [[true, "Only the person paired with this Gyredeck can ask for usage."]]);
  assert.equal(answer.deferred, null, "never deferred, so no answer can follow");
  assert.deepEqual(of("usage_request"), [], "no refresh, no numbers");
  await c.close();
});

test("#396 /usage is ephemeral and asks the app before answering; nothing reaches the room, its post or anyone else", async () => {
  const { c, fake, of, threadId } = await ownerRoom();
  const sentBefore = fake.sent.length;
  const answer = await askUsage(fake, threadId);
  assert.deepEqual(answer.deferred, { ephemeral: true }, "only you can see this");
  const [req] = of("usage_request");
  assert.deepEqual({ ...req, requestId: typeof req.requestId }, { t: "usage_request", requestId: "string", ownerId: OWNER });
  assert.deepEqual(answer.edits, [], "nothing shown before the app has refreshed");
  c.handle({ t: "usage", requestId: req.requestId, mode: "left", providers: [{ display: "Codex", plan: "Plus", source: "api", fetchedAt: new Date(Date.UTC(2026, 9, 27, 9, 0, 0)).toISOString(), current: true, lines: [{ label: "Weekly", pct: 45, resetsAt: null }] }] });
  await flush();
  assert.equal(answer.edits.length, 1);
  assert.deepEqual(answer.edits[0].allowedMentions, { parse: [] });
  assert.match(answer.edits[0].content, /Weekly 45% left/);
  assert.equal(fake.sent.length, sentBefore, "no post into the room's thread");
  assert.deepEqual(fake.replies, [], "no public reply");
  assert.deepEqual([of("say"), of("status_request")], [[], []], "nothing said to the room");
  await c.close();
});

test("#396 a provider that could not refresh shows its last reading with its time and age, never as current; the source is named", async () => {
  const { c, fake, of, clock } = await ownerRoom();
  const now = clock.now();
  const answer = await askUsage(fake, "C-GENERAL");
  const [req] = of("usage_request");
  const at = (minutesAgo) => new Date(now - minutesAgo * 60_000).toISOString();
  c.handle({ t: "usage", requestId: req.requestId, mode: "left", providers: [
    { display: "Claude Code", plan: "Team 5x", source: "statusline", fetchedAt: at(2), current: true, lines: [{ label: "Session", pct: 90, resetsAt: new Date(now + 125 * 60_000).toISOString() }] },
    { display: "Codex", plan: "Plus", source: "api", fetchedAt: at(43), current: false, lines: [{ label: "Weekly", pct: 45, resetsAt: null }] },
    { display: "Antigravity", plan: null, source: "api", fetchedAt: at(0), current: true, lines: [] },
    { display: "Old log", source: "log", fetchedAt: at(130), current: false, lines: [] },
    { display: "Fresh log", source: "log", fetchedAt: at(1), current: true, lines: [] },
    { display: "Never read", current: false, lines: [] },
  ] });
  await flush();
  const lines = answer.edits[0].content.split("\n");
  const of_ = (name) => lines.find((l) => l.startsWith(`**${name}**`));
  assert.equal(of_("Claude Code"), `**Claude Code** · Team 5x · from status line ${hhmm(now - 2 * 60_000)}`);
  assert.ok(lines.includes("  Session 90% left · resets in 2h 5m"));
  assert.equal(of_("Codex"), `**Codex** · Plus · couldn't refresh — last reading ${hhmm(now - 43 * 60_000)} (43 min ago)`);
  assert.ok(lines.includes("  Weekly 45% left · running low"));
  assert.equal(of_("Antigravity"), `**Antigravity** · updated ${hhmm(now)}`);
  assert.equal(of_("Old log"), `**Old log** · couldn't refresh — last reading from session log ${hhmm(now - 130 * 60_000)} (2 h ago)`);
  assert.equal(of_("Fresh log"), `**Fresh log** · from session log ${hhmm(now - 60_000)}`);
  assert.equal(of_("Never read"), "**Never read** · couldn't refresh — no reading yet");
  assert.doesNotMatch(of_("Codex"), /updated/, "a failed refresh is never worded as current");
  await c.close();
});

test("#396 audit S2: /usage cut off by a re-pair or a close says so in usage words, never /status ones", async () => {
  const { c, fake, of } = await ownerRoom();
  const repaired = await askUsage(fake, "C-GENERAL");
  c.handle({ t: "owner", ownerId: "U-NEW-OWNER" });
  await flush();
  assert.deepEqual(repaired.edits.map((e) => e.content), ["No usage was shown: the paired owner changed while it was asked."]);
  c.handle({ t: "owner", ownerId: OWNER });
  await flush();
  const closed = await askUsage(fake, "C-GENERAL");
  assert.equal(of("usage_request").length, 2);
  await c.close();
  assert.deepEqual(closed.edits.map((e) => e.content), ["Usage is not available right now."]);
});

test("#396 /usage shows percent used when the app's Usage mode says Used", async () => {
  const { c, fake, of, clock } = await ownerRoom();
  const answer = await askUsage(fake, "C-GENERAL");
  const [req] = of("usage_request");
  c.handle({ t: "usage", requestId: req.requestId, mode: "used", providers: [{ display: "Codex", source: "api", fetchedAt: new Date(clock.now()).toISOString(), current: true, lines: [{ label: "Weekly", pct: 80, resetsAt: null }] }] });
  await flush();
  assert.match(answer.edits[0].content, /\n {2}Weekly 80% used · nearly exhausted$/, "80% used is 20% left");
  assert.doesNotMatch(answer.edits[0].content, /left/);
  await c.close();
});

test("#396 /usage is registered for the server and a DM; an app that never answers is said so; an error is shown as sent", async () => {
  const { c, fake, of, clock } = await ownerRoom();
  assert.equal(fake.commands.find((d) => d.name === "usage")?.dm, true);
  const late = await askUsage(fake, "C-GENERAL");
  await clock.advance(61_000);
  assert.deepEqual(late.edits.map((e) => e.content), ["Usage is not available right now."]);
  const refused = await askUsage(fake, "C-GENERAL");
  const [, req] = of("usage_request");
  c.handle({ t: "usage", requestId: req.requestId, error: "No Discord account is paired with Gyredeck, so no usage was shown" });
  await flush();
  assert.deepEqual(refused.edits.map((e) => e.content), ["No Discord account is paired with Gyredeck, so no usage was shown"]);
  await c.close();
});

// ── #500: /mention ──

// Conversation ids as the bridge mints them: long, with digits, never shown as a name.
const GYRE = { id: "c0nv-gyre-1a2b3c4d5e", name: "Claude Code / Gyre" };
const CODEX = { id: "c0nv-codex-9z8y7x6w5v", name: "Codex / Gyre Audit" };
const rosterOf = (c, members, { room = "sync-abcd", createdAt = 1 } = {}) => c.handle({ t: "roster", room, createdAt, members });

async function mentionRoom(opts = {}) {
  const b = await ownerRoom(opts);
  rosterOf(b.c, opts.roster ?? [GYRE, CODEX]);
  return b;
}

function mention(fake, channelId, { session = GYRE.id, message = "look at this", attachments = [], userId = OWNER } = {}) {
  fake.command({ name: "mention", userId, channelId, options: { session, ...(message != null ? { message } : {}) }, attachments });
}

const shown = (fake) => fake.replies.filter((r) => !r.ephemeral);

// A refusal is the asker's alone: one ephemeral answer, nothing in the post, nothing said.
async function refusedOnly(b, content) {
  await flush();
  assert.deepEqual(b.fake.replies.map((r) => [r.content, r.ephemeral]), [[content, true]]);
  assert.deepEqual(shown(b.fake), [], "nothing public");
  assert.deepEqual(b.of("say"), [], "nothing said");
  b.fake.replies.length = 0;
}

async function choices(fake, channelId, value = "", userId = OWNER) {
  const asked = fake.autocomplete({ userId, channelId, focused: { name: "session", value } });
  await flush();
  return asked.choices;
}

test("#500 /mention is the last command, its options as decided, and the retry copy names it", async () => {
  assert.equal(COMMANDS[0].name, "disconnect");
  const m = COMMANDS.at(-1);
  assert.equal(m.name, "mention");
  assert.equal(m.description, "Send a message or files to one member of this room");
  assert.equal("dm" in m, false, "guild only");
  assert.deepEqual(m.options.map((o) => [o.type, o.name, Boolean(o.required), Boolean(o.autocomplete)]), [
    [3, "session", true, true],
    [3, "message", false, false],
    ...["file", "file2", "file3", "file4", "file5", "file6", "file7", "file8", "file9", "file10"].map((n) => [11, n, false, false]),
  ]);
  assert.equal(m.options[0].description, "Who it is for — pick from the room's members");
  assert.equal(m.options[1].description, "What to say");
  assert.ok(m.options.slice(2).every((o) => o.description === "A file to send (10 MB, image, PDF or text)"));
  const fake = createFakeDiscord();
  fake.gate = async (op) => {
    if (op === "registerCommands") throw kindError("network", "Connect Timeout Error");
  };
  const { c, of } = await boot({ fake });
  assert.equal(of("commands")[0].message, "Could not register /disconnect, /status, /usage and /mention yet; retrying.");
  await c.close();
});

test("#500 the roster line the app writes is the one the child reads", async () => {
  const line = JSON.parse(readFileSync(join(here, "discord/roster-line.json"), "utf8"));
  const b = await boot({ ownerId: OWNER });
  b.c.handle({ t: "connect", room: line.room, members: [], createdAt: line.createdAt });
  await flush();
  const threadId = b.of("connected").at(-1).threadId;
  b.c.handle(line);
  assert.deepEqual(await choices(b.fake, threadId), [...line.members.map((m) => ({ name: m.name, value: m.id })), { name: "everyone", value: "everyone" }]);
  assert.deepEqual(b.of("error"), []);
  await b.c.close();
});

test("#500 autocomplete answers nobody but the owner with an empty list", async () => {
  const { c, fake, threadId } = await mentionRoom();
  assert.ok((await choices(fake, threadId)).length > 0, "premise: the owner is offered members");
  assert.deepEqual(await choices(fake, threadId, "", "U-STRANGER"), []);
  const asked = fake.autocomplete({ userId: OWNER, channelId: threadId, name: "status", focused: { name: "session", value: "" } });
  await flush();
  assert.deepEqual(asked.choices, [], "another command's option gets nothing");
  await c.close();
});

test("#500 autocomplete with no roster yet answers an empty list at once, and never asks the app", async () => {
  const { c, fake, threadId, lines } = await ownerRoom();
  const before = lines.length;
  assert.deepEqual(await choices(fake, threadId), []);
  assert.equal(lines.length, before, "nothing sent to the app");
  await c.close();
});

test("#500 autocomplete lists the post's room members and everyone, filtered by the typed text", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  c.handle({ t: "connect", room: "sync-efgh", members: [], createdAt: 1 });
  await flush();
  const other = of("connected").at(-1).threadId;
  assert.notEqual(other, threadId, "premise: two posts");
  const long = "N".repeat(120);
  const many = Array.from({ length: 30 }, (_, i) => ({ id: `c0nv-many-${String(i).padStart(10, "0")}`, name: i === 0 ? long : `Agent ${i}` }));
  rosterOf(c, many, { room: "sync-efgh" });
  assert.deepEqual(await choices(fake, threadId), [{ name: GYRE.name, value: GYRE.id }, { name: CODEX.name, value: CODEX.id }, { name: "everyone", value: "everyone" }]);
  assert.deepEqual(await choices(fake, threadId, "gy"), await choices(fake, threadId, "GY"), "any case");
  assert.deepEqual((await choices(fake, threadId, "AUDIT")).map((e) => e.value), [CODEX.id]);
  const there = await choices(fake, other);
  assert.equal(there.length, CHOICES_MAX, "at most 25");
  assert.ok(there.every((e) => e.value !== GYRE.id && e.value !== CODEX.id), "only that post's room");
  assert.equal(there[0].value, many[0].id);
  assert.ok(there[0].name.length <= 100 && there[0].name.endsWith("…"), "a long name is cut to 100");
  await c.close();
});

test("#500 a member who left is no longer offered once the app says so", async () => {
  const { c, fake, threadId } = await mentionRoom();
  rosterOf(c, [GYRE]);
  assert.deepEqual((await choices(fake, threadId)).map((e) => e.value), [GYRE.id, "everyone"]);
  await c.close();
});

test("#500 a roster for an older instance of the room is not used", async () => {
  const { c, fake, of } = await mentionRoom();
  c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 2 });
  await flush();
  const now = of("connected").at(-1).threadId;
  assert.deepEqual(await choices(fake, now), [], "the earlier instance's roster is forgotten");
  rosterOf(c, [GYRE], { createdAt: 1 });
  assert.deepEqual(await choices(fake, now), [], "a late roster of the earlier instance is dropped");
  mention(fake, now, { session: GYRE.id });
  await flush();
  assert.deepEqual(of("say"), [], "nor used at send");
  rosterOf(c, [CODEX], { createdAt: 2 });
  assert.deepEqual((await choices(fake, now)).map((e) => e.value), [CODEX.id, "everyone"]);
  await c.close();
});

test("#500 /mention from anyone but the owner is refused, ephemeral, and nothing is said", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const b = await mentionRoom({ fetchFile: net.fetchFile });
  mention(b.fake, b.threadId, { userId: "U-STRANGER", attachments: [attach("a.png", PNG.length)] });
  await refusedOnly(b, MENTION_NOT_OWNER);
  assert.deepEqual(net.calls, [], "nothing downloaded");
  await b.c.close();
  const none = await boot({ ownerId: null });
  none.c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 1 });
  await flush();
  const t = none.of("connected").at(-1).threadId;
  rosterOf(none.c, [GYRE]);
  mention(none.fake, t, { userId: OWNER });
  await refusedOnly(none, MENTION_NOT_OWNER);
  assert.deepEqual(await choices(none.fake, t), [], "no owner paired: nobody is offered anything");
  await none.c.close();
});

test("#500 /mention outside a connected room's current post is refused", async () => {
  const b = await mentionRoom();
  mention(b.fake, "C-GENERAL");
  await refusedOnly(b, MENTION_NOT_POST);
  const old = b.threadId;
  b.c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 2 });
  await flush();
  rosterOf(b.c, [GYRE], { createdAt: 2 });
  mention(b.fake, old);
  await refusedOnly(b, MENTION_NOT_POST);
  assert.deepEqual(await choices(b.fake, old), [], "an old post offers nothing");
  await b.c.close();
});

test("#500 a session not in the room now is refused at send and nothing is said", async () => {
  const b = await mentionRoom();
  mention(b.fake, b.threadId, { session: "Nobody" });
  await refusedOnly(b, mentionGone("Nobody"));
  mention(b.fake, b.threadId, { session: "c0nv-never-0000000000" });
  await refusedOnly(b, mentionGone("that member"));
  rosterOf(b.c, [GYRE]);
  mention(b.fake, b.threadId, { session: CODEX.id });
  await refusedOnly(b, mentionGone(CODEX.name));
  await b.c.close();
});

test("#500 a member who rejoined under the same name is a new session; the old pick is refused", async () => {
  const b = await mentionRoom({ roster: [{ id: "c0nv-old-0000000001", name: "Gyre" }] });
  rosterOf(b.c, [{ id: "c0nv-new-0000000002", name: "Gyre" }]);
  mention(b.fake, b.threadId, { session: "c0nv-old-0000000001" });
  await refusedOnly(b, mentionGone("Gyre"));
  mention(b.fake, b.threadId, { session: "  gYRE " });
  await flush();
  assert.equal(b.of("say").at(-1).to, "c0nv-new-0000000002", "a typed name goes to whoever holds it now");
  await b.c.close();
});

test("#500 a typed shown name of one member is sent to that member, and everyone to everyone", async () => {
  const b = await mentionRoom();
  mention(b.fake, b.threadId, { session: "codex / gyre audit" });
  await flush();
  assert.deepEqual([b.of("say").at(-1).to, shown(b.fake).at(-1).content], [CODEX.id, `→ ${CODEX.name} · ask\nlook at this`]);
  mention(b.fake, b.threadId, { session: "everyone", message: "all of you" });
  await flush();
  assert.deepEqual([b.of("say").at(-1).kind, b.of("say").at(-1).to, shown(b.fake).at(-1).content], ["ask", "everyone", "→ everyone · ask\nall of you"]);
  await b.c.close();
});

test("#500 with neither a message nor a file it says so and sends nothing", async () => {
  const b = await mentionRoom();
  mention(b.fake, b.threadId, { message: "   " });
  await refusedOnly(b, MENTION_EMPTY);
  mention(b.fake, b.threadId, { message: null });
  await refusedOnly(b, MENTION_EMPTY);
  await b.c.close();
});

test("#500 a mention reaches the room as an ask from the owner to that member, keyed by its own reply", async () => {
  const { c, fake, of, threadId, statePath } = await mentionRoom();
  mention(fake, threadId, { message: "  look at this  " });
  await flush();
  const [reply] = shown(fake);
  assert.deepEqual([reply.content, reply.allowedMentions], [`→ ${GYRE.name} · ask\n  look at this  `, NO_MENTIONS], "the public echo pings nobody");
  assert.match(reply.id, /^M\d+$/);
  assert.deepEqual(of("say"), [{ t: "say", room: "sync-abcd", threadId, discordMessageId: reply.id, ownerId: OWNER, kind: "ask", to: GYRE.id, text: "  look at this  " }]);
  assert.deepEqual(saved(statePath).saying.map((l) => [l.discordMessageId, l.mention?.name]), [[reply.id, GYRE.name]], "saved before it is sent, with what its receipt needs");
  await c.close();
});

test("#500 a mention whose public reply fails says nothing", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  fake.after = async (op) => {
    if (op === "reply") throw new Error("cut off on the way back");
  };
  mention(fake, threadId);
  await flush();
  assert.deepEqual(of("say"), []);
  assert.equal(of("error").length, 1, "said once to the app");
  await c.close();
});

test("#500 /mention files are checked and staged as a post's are", async () => {
  const net = fakeCdn({ [cdn("shot.png")]: PNG });
  const b = await mentionRoom({ fetchFile: net.fetchFile });
  mention(b.fake, b.threadId, { message: null, attachments: [attach("big.png", FILE_MAX_BYTES + 1)] });
  await refusedOnly(b, "Not sent: big.png is over 10 MB.");
  mention(b.fake, b.threadId, { message: null, attachments: [{ url: "https://evil.example/a.png", name: "a.png", size: 3 }] });
  await refusedOnly(b, "Not sent: a.png is not a file Discord holds.");
  mention(b.fake, b.threadId, { message: null, attachments: Array.from({ length: 11 }, (_, i) => attach(`f${i}.png`, 1)) });
  await refusedOnly(b, "Not sent: at most 10 files in one post.");
  assert.deepEqual(net.calls, [], "nothing fetched for a refusal");
  mention(b.fake, b.threadId, { message: null, attachments: [attach("shot.png", PNG.length)] });
  await flush();
  const [reply] = shown(b.fake);
  assert.equal(reply.content, `→ ${GYRE.name} · ask\n(file: shot.png)`);
  const path = join(stageDir(b.statePath), `${reply.id}-0-shot.png`);
  assert.deepEqual(b.of("say"), [{ t: "say", room: "sync-abcd", threadId: b.threadId, discordMessageId: reply.id, ownerId: OWNER, kind: "ask", to: GYRE.id, text: "(file: shot.png)", files: [{ path, name: "shot.png", type: "image/png", size: PNG.length }] }]);
  assert.deepEqual(readFileSync(path), PNG);
  await b.c.close();
});

test("#500 a mention waits behind a post still taking its files", async () => {
  const net = fakeCdn({ [cdn("a.png")]: PNG });
  const gate = deferred();
  const slow = async (url, init) => {
    await gate.promise;
    return net.fetchFile(url, init);
  };
  const { c, fake, of, threadId } = await mentionRoom({ fetchFile: slow });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "first", attachments: [attach("a.png", PNG.length)] });
  await flush();
  mention(fake, threadId, { message: "second" });
  await flush();
  assert.deepEqual(of("say"), [], "the mention waits its turn");
  gate.resolve();
  await flush();
  assert.deepEqual(of("say").map((s) => s.text), ["first", "second"]);
  await c.close();
});

test("#500 a post written after a mention is heard after it, even while its reply is on the way", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  const held = deferred();
  fake.gate = async (op, args) => {
    if (op === "reply" && !args.ephemeral) await held.promise;
  };
  mention(fake, threadId, { message: "mentioned" });
  fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "after" });
  await flush();
  assert.deepEqual(of("say"), [], "the post waits for the mention ahead of it");
  held.resolve();
  await flush();
  assert.deepEqual(of("say").map((s) => s.text), ["mentioned", "after"]);
  await c.close();
});

test("#500 the receipt of a mention edits its reply, and a refusal answers it by name", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  mention(fake, threadId);
  await flush();
  const [reply] = shown(fake);
  c.handle({ t: "said", discordMessageId: reply.id, ok: true, seq: 7 });
  await flush();
  assert.deepEqual(fake.edits, [{ channelId: threadId, messageId: reply.id, content: `${reply.content}\n${mentionTaken(7)}`, allowedMentions: NO_MENTIONS }]);
  assert.equal(mentionTaken(7), "✓ In the room · seq 7");
  assert.deepEqual(fake.reactions.filter((r) => r.messageId === reply.id), [], "no 📨 on a mention");

  mention(fake, threadId, { session: CODEX.id, message: "gone soon" });
  await flush();
  const second = shown(fake).at(-1);
  c.handle({ t: "said", discordMessageId: second.id, ok: false, error: `Not sent: ${CODEX.id} is not in this room.`, names: ["Claude Code / Gyre"] });
  await flush();
  const refusal = fake.bot.at(-1);
  assert.deepEqual([refusal.replyTo, refusal.content], [second.id, mentionGone(CODEX.name)]);
  assert.ok(!refusal.content.includes(CODEX.id), "never the raw id");

  mention(fake, threadId, { message: "third" });
  await flush();
  const third = shown(fake).at(-1);
  c.handle({ t: "said", discordMessageId: third.id, ok: false, error: `Not sent: the room refused a message to ${GYRE.id}.` });
  await flush();
  assert.deepEqual([fake.bot.at(-1).replyTo, fake.bot.at(-1).content], [third.id, `Not sent: the room refused a message to ${GYRE.name}.`]);
  assert.equal(fake.edits.length, 1);
  assert.deepEqual(of("say").length, 3);
  await c.close();
});

test("#500 names kept for a refusal are bounded: past the bound the oldest is refused as that member, a newer one by name, never an id", async () => {
  const { c, fake, threadId } = await mentionRoom({ roster: [] });
  const m = (i) => ({ id: `conv${String(i).padStart(16, "0")}`, name: `Member ${i}` });
  rosterOf(c, [m(0)]);
  rosterOf(c, Array.from({ length: SEEN_MAX }, (_, i) => m(i + 1)));
  rosterOf(c, [m(SEEN_MAX + 1)]);
  mention(fake, threadId, { session: m(0).id });
  await flush();
  assert.equal(fake.replies.at(-1).content, mentionGone("that member"));
  mention(fake, threadId, { session: m(2).id });
  await flush();
  assert.equal(fake.replies.at(-1).content, mentionGone(m(2).name));
  assert.ok(fake.replies.every((r) => !r.content.includes("conv0")), "never an id");
  await c.close();
});

test("#500 a mention's message is said as typed, its leading and trailing spaces and lines kept; only blank counts as none", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  const typed = "\n    indented code\n  second line  \n";
  mention(fake, threadId, { message: typed });
  await flush();
  assert.equal(of("say").at(-1).text, typed);
  mention(fake, threadId, { message: "   \n  " });
  await flush();
  assert.equal(fake.replies.at(-1).content, MENTION_EMPTY);
  assert.equal(of("say").length, 1);
  await c.close();
});

test("#500 a mention that lands clears needs you, as an owner's post does; one not yet landed or refused leaves it", async () => {
  const { c, fake, threadId } = await mentionRoom();
  c.handle(message("sync-abcd", 1, { senderId: "conv-gyre", to: "You", kind: "ask", toOwner: true, text: "which one?" }));
  await flush();
  const t = fake.threads.get(threadId);
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"]);
  mention(fake, threadId, { message: "the first" });
  await flush();
  const refused = shown(fake).at(-1);
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"], "not landed yet");
  c.handle({ t: "said", discordMessageId: refused.id, ok: false, error: "Not sent." });
  await flush();
  assert.deepEqual(t.appliedTags, ["tag-open", "tag-needs-you"], "refused");
  mention(fake, threadId, { message: "the first" });
  await flush();
  c.handle({ t: "said", discordMessageId: shown(fake).at(-1).id, ok: true, seq: 2 });
  await flush();
  assert.deepEqual(t.appliedTags, ["tag-open"]);
  await c.close();
});

test("#500 a pick refused after the roster changed or the child restarted never shows a raw id", async () => {
  const { c, fake, of, threadId, statePath } = await mentionRoom();
  for (const members of [[CODEX], [], [GYRE]]) rosterOf(c, members);
  rosterOf(c, []);
  mention(fake, threadId, { session: CODEX.id });
  await refusedOnly({ fake, of }, mentionGone(CODEX.name));
  await c.close();
  const again = await boot({ ownerId: OWNER, statePath });
  again.c.handle({ t: "connect", room: "sync-abcd", members: [], createdAt: 1 });
  await flush();
  rosterOf(again.c, []);
  mention(again.fake, again.of("connected").at(-1).threadId, { session: CODEX.id });
  await refusedOnly(again, mentionGone("that member"));
  await again.c.close();
});

test("#500 the echo of a long message is cut to fit; the room gets the full text", async () => {
  const { c, fake, of, threadId } = await mentionRoom();
  const text = "x".repeat(4000);
  mention(fake, threadId, { message: text });
  await flush();
  const [reply] = shown(fake);
  assert.ok(reply.content.length <= ECHO_MAX && reply.content.endsWith("…"));
  assert.ok(`${reply.content}\n${mentionTaken(99999999)}`.length <= MESSAGE_LIMIT, "room left for the receipt");
  assert.equal(of("say")[0].text, text);
  await c.close();
});

test("#500 ten files with long non-BMP names: the echo fits whole lines and says how many more, every file still goes", () => {
  const names = Array.from({ length: 10 }, (_, i) => `${"😀".repeat(120)}${i}.png`);
  const echo = mentionEcho("Codex", "hi", names);
  assert.ok(echo.length <= ECHO_MAX, `${echo.length}`);
  const lines = echo.split("\n");
  assert.equal(lines[0], "→ Codex · ask");
  assert.match(lines.at(-1), /^…and \d+ more files$/);
  const listed = lines.filter((l) => l.startsWith("(file: "));
  assert.ok(listed.every((l, i) => l === `(file: ${names[i]})`), "a file line is whole or absent");
  assert.equal(listed.length + Number(/\d+/.exec(lines.at(-1))[0]), 10);
});

test("#500 a cut never splits a character", () => {
  const face = "👩‍💻";
  const cut = cutText(face.repeat(60), 100);
  assert.ok(cut.length <= 100 && cut.endsWith("…"));
  assert.equal(cut.slice(0, -1), face.repeat(Math.floor(99 / face.length)), "whole graphemes only");
  assert.doesNotMatch(cut, /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/, "no lone surrogate");
  const echo = mentionEcho("X", "😀".repeat(1500));
  assert.doesNotMatch(echo, /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/);
});

test("#500 @Name: text still addresses Name after the helper split", async () => {
  const { c, fake, of, threadId } = await ownerRoom({ members: ["Codex"] });
  const id = fake.ownerSays({ channelId: threadId, authorId: OWNER, text: "@Codex: please look" });
  assert.deepEqual(of("say").at(-1), { t: "say", room: "sync-abcd", threadId, ownerId: OWNER, discordMessageId: id, kind: "ask", to: "Codex", text: "please look" });
  c.handle({ t: "said", discordMessageId: id, ok: true, seq: 2 });
  await flush();
  assert.deepEqual(fake.reactions.map((r) => [r.messageId, r.emoji]), [[id, "📨"]]);
  assert.deepEqual(fake.edits, []);
  await c.close();
});

test("#500 discord.js adapter: autocomplete is answered through the interaction; a command carries its options and files in order", async () => {
  const { discord, client } = await adapterWith(fakeForum({ tags: [] }));
  const asked = [];
  discord.on("autocomplete", (a) => asked.push(a));
  const responded = [];
  client.emit("interactionCreate", {
    isAutocomplete: () => true,
    commandName: "mention",
    user: { id: OWNER },
    channelId: "T9",
    options: { getFocused: () => ({ name: "session", value: "gy" }) },
    respond: async (list) => responded.push(list),
  });
  assert.deepEqual(asked.map((a) => [a.name, a.userId, a.channelId, a.focused]), [["mention", OWNER, "T9", { name: "session", value: "gy" }]]);
  await asked[0].respond([{ name: "Gyre", value: "c1" }]);
  assert.deepEqual(responded, [[{ name: "Gyre", value: "c1" }]]);
  const commands = [];
  discord.on("command", (x) => commands.push(x));
  const file = (name) => ({ url: cdn(name), name, size: 1, contentType: "image/png" });
  let sent = null;
  client.emit("interactionCreate", {
    isChatInputCommand: () => true,
    commandName: "mention",
    user: { id: OWNER },
    channelId: "T9",
    guildId: "G1",
    channel: { isThread: () => true },
    options: { data: [
      { type: 11, name: "file10", attachment: file("j.png") },
      { type: 3, name: "session", value: "c1" },
      { type: 11, name: "file2", attachment: file("b.png") },
      { type: 11, name: "file", attachment: file("a.png") },
      { type: 3, name: "message", value: "hi" },
    ] },
    reply: async (body) => ((sent = body), { resource: { message: { id: "M7" } } }),
  });
  assert.deepEqual(commands[0].options, { session: "c1", message: "hi" });
  assert.deepEqual(commands[0].attachments.map((a) => a.name), ["a.png", "b.png", "j.png"]);
  assert.deepEqual(await commands[0].reply({ content: "x", ephemeral: false, allowedMentions: NO_MENTIONS }), { id: "M7" });
  assert.deepEqual(sent.allowedMentions, NO_MENTIONS);
});

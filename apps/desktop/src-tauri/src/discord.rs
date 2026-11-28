//! Following a sync room on the owner's Discord (#199).
//!
//! The connector is a child process (`gyredeck-discord.mjs --parent-stdio`) that talks only
//! to Discord. This side holds everything the child must never see — the broker's secret,
//! the machine token — reads every connected room's `/events` itself and
//! hands the child finished lines. The one way anything reaches the child's stdin is
//! [`ChildChannel::send`], which takes a [`ToChild`] and nothing else, and no variant of it
//! has a field a secret could travel in. The bot token rides only in `hello`.
//!
//! The guarantee (#199, option B): every line Rust takes from a room is written to a disk
//! journal ([`journal`]) before the child can be handed it, and stays there until Discord has
//! taken it, across child restarts and app launches. At quit, lines Rust holds are late, not
//! lost: the next launch delivers them. What the bridge still held unread for the relay dies
//! with the bridge, so it is counted into a `loss` record and said once at the next launch
//! (I21). Remove has no token left to deliver later: there the post gets one "N messages not
//! relayed: #41–#43 from Codex, Gyre Assistant" line before its close, or Remove's `dropped`
//! status carries the same seqs and senders, and the journals are deleted.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Condvar, Mutex, MutexGuard, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::standalone_bridge::{self, SupervisorLog};

mod approvals;
mod journal;
mod secrets;
mod totp;

use approvals::{Approval, Requested};

pub(crate) const KEYCHAIN_SERVICE: &str = "Gyredeck Discord";
pub(crate) const KEYCHAIN_ACCOUNT: &str = "bot-token";
const CONFIG_FORUM: &str = "discordForumId";
/// The paired owner lives in the Keychain (account `owner`), never in the config file, which
/// any process of this user can write: the owner is who #205 lets give commands. These are
/// the config keys earlier builds kept it under; they are never read, and deleted on start.
const KEYCHAIN_OWNER_ACCOUNT: &str = "owner";
/// The approval code's secret and its use (#207): one JSON record, [`totp::Record`].
const KEYCHAIN_APPROVAL_ACCOUNT: &str = "approval-code";
#[cfg(target_os = "macos")]
const KEYCHAIN_APPROVAL_MOVED: &str = "moved-approval-code";
/// Set once the token and owner left by an ad-hoc build were moved to the team's group (#288).
#[cfg(target_os = "macos")]
const KEYCHAIN_MOVED: &str = "moved-bot-token";
#[cfg(target_os = "macos")]
const KEYCHAIN_OWNER_MOVED: &str = "moved-owner";
const LEGACY_OWNER_KEYS: [&str; 3] = ["discordOwner", "discordOwnerId", "discordOwnerName"];
/// The sender the bridge uses when the room speaks about itself (`ROOM_SENDER`).
const ROOM_SENDER: &str = "gyredeck-room";
/// The sender of what the person typed into Gyredeck itself.
const APP_SENDER: &str = "gyredeck";
/// The sender of what the owner types in a followed post (#205); the bridge takes it only
/// from a call carrying the machine token and the app's word.
pub(crate) const OWNER_SENDER: &str = "gyredeck-owner-discord";
const OWNER_LABEL: &str = "You (via Discord)";
/// The kind a room's heavy-run notice reaches the child under (#436): it accounts for the seq
/// and posts nothing, so the owner's post is not filled with other sessions' runs.
const HEAVY_KIND: &str = "heavy";
/// Every agent in a connected room idle this long, and the owner is asked once whether to
/// disconnect (#205). Nothing disconnects on its own.
const QUIET_AFTER: Duration = Duration::from_secs(10 * 60);
/// A session last seen mid-turn this long ago has stopped saying anything; it is no longer
/// counted as working. Generous, so a long build is never called quiet.
const BUSY_STALE: Duration = Duration::from_secs(30 * 60);
/** What one /status shows at most (#206); the rest is counted, never dropped silently. */
const STATUS_ROOMS: usize = 25;
const STATUS_MEMBERS: usize = 20;
const STATUS_BUSY: &str = "Another /status is still being answered; try again in a moment.";
const USAGE_BUSY: &str = "Another /usage is still being answered; try again in a moment.";

/// How far ahead of this clock a read time may be and still count as just read.
const READ_CLOCK_SKEW: i64 = 5 * 60;

/// A reading's age in seconds, or unknown: a read time further ahead than clock skew allows
/// has no age that can be told, so it is never shown as "just now" (#206 audit).
fn reading_age(at: time::OffsetDateTime, now: time::OffsetDateTime) -> Option<i64> {
    let old = (now - at).whole_seconds();
    (old >= -READ_CLOCK_SKEW).then_some(old.max(0))
}

/// Each provider's usage from the bridge's room status, with how old the reading is: a provider
/// never read says so, and no number is made up (#206).
fn status_usage(status: &serde_json::Value) -> Vec<serde_json::Value> {
    let Some(usage) = status.get("usage").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut providers: Vec<&String> = usage.keys().collect();
    providers.sort();
    providers
        .into_iter()
        .map(|provider| match usage.get(provider).filter(|reading| !reading.is_null()) {
            None => serde_json::json!({ "provider": provider, "display": provider, "lines": null, "secondsOld": null }),
            Some(reading) => {
                let fetched = reading.get("fetchedAt").and_then(serde_json::Value::as_str)
                    .and_then(|at| time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339).ok());
                let old = fetched.and_then(|at| reading_age(at, time::OffsetDateTime::now_utc()));
                serde_json::json!({
                    "provider": provider,
                    "display": reading.get("displayName").cloned().unwrap_or_else(|| provider.clone().into()),
                    "lines": reading.get("lines").cloned().unwrap_or(serde_json::Value::Null),
                    "secondsOld": old,
                })
            }
        })
        .collect()
}
const PAIRING_TTL: Duration = Duration::from_secs(10 * 60);
/// How many of a room's lines may wait for the child's `posted` before the room's stream is
/// closed. Lines are dropped only by an acknowledgement, never by a count: a full room stops
/// reading instead, so the relay's read position holds the bridge's trim floor.
const UNACKED_CAP: usize = 1000;
/// The same budget in bytes of line text, live and draining together, per room code (I14).
const ROOM_BUDGET_BYTES: usize = 4 * 1024 * 1024;
/// How many held lines a launch loads from earlier journals; the rest wait on disk (d26).
const LAUNCH_WINDOW: usize = 2 * UNACKED_CAP;
/// A journal is compacted once it is this many times the byte budget.
const JOURNAL_COMPACT_FACTOR: u64 = 2;
const JOURNAL_DIR: &str = "discord-journal";
/// Beside the state file: `<dir>/attachments/<room>/` holds the room's files, the only place a
/// file a room message names may be (#375).
const ATTACHMENTS_DIR: &str = "attachments";
/// At most this many files in one message, either way (#375).
const FILES_MAX: usize = 10;
const JOURNAL_BLOCKED: &str = "journal_blocked";
/// A quit's loss kept only in the Keychain, or a Keychain record of losses that cannot be read.
const LOSS_UNRECORDED: &str = "loss_unrecorded";
/// Room instances whose loss the Keychain keeps one by one; past it they are counted together.
const LOSS_MARKS_MAX: usize = 16;
const KEYCHAIN_LOSS_ACCOUNT: &str = "discord-loss";
const KEYCHAIN_LOSS_MOVED: &str = "moved-discord-loss";
const JOURNAL_CORRUPT: &str = "journal_corrupt";
/// The label of the loss a quit leaves: what the bridge held unread for the relay.
const UNREAD_AT_QUIT: &str = "unread when Gyredeck quit";
/// The bridge could not be asked at quit: a count from its last answer, at least.
const UNREAD_AT_QUIT_AT_LEAST: &str = "unread when Gyredeck quit, at least";
/// The bridge could not be asked at quit and never said a count: how many is not known.
const UNREAD_AT_QUIT_UNKNOWN: &str = "unread when Gyredeck quit, unknown";
/// How long one write to the child's stdin may block before the child is judged stuck: it
/// is not reading. A fresh Node child reads nothing for its first half second or so.
const CHILD_STUCK: Duration = Duration::from_secs(20);
const CHILD_LINE_MAX_BYTES: usize = 64 * 1024;
/// How long a sleep waits for its notices to reach Discord (#318): a probe's round trip took
/// 27–75 ms, and the Mac sleeps whatever is still owed.
const SLEEP_GRACE: Duration = Duration::from_millis(400);
const SUPERVISOR_INTERVAL: Duration = Duration::from_millis(500);
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A child that ran this long before dying starts the backoff again from one second.
const HEALTHY_RUN: Duration = Duration::from_secs(60);
/// The child's error for a state file it cannot use: it posts nothing until restarted with
/// one it can, so the error stays in status until a new child is attached.
const STORAGE_BLOCKED: &str = "storage_blocked";
/// Errors after which the child idles and is never restarted for the same token.
const FATAL_ERRORS: [&str; 2] = ["bad_token", "missing_intent"];
/// How often the reader tells the bridge what Discord has accepted, coalesced.
const ACK_EVERY: Duration = Duration::from_secs(2);
/// How often a reader waiting on Discord asks the bridge whether its room still exists (#377).
const ROOM_RECHECK_EVERY: Duration = Duration::from_secs(5);
/// How many times a quit tries to journal its loss record before it uses the fallback file.
const QUIT_LOSS_TRIES: u32 = 3;
const QUIT_LOSS_RETRY: Duration = Duration::from_millis(100);
/// How long Remove, and quitting, wait for the connector to take what it holds to Discord.
const REMOVE_DRAIN: Duration = Duration::from_secs(5);
const QUIT_DRAIN: Duration = Duration::from_secs(2);
const READER_POLL: Duration = Duration::from_millis(250);
const READER_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// View Channels, Send Messages, Send Messages in Threads, Create Public Threads, Manage
/// Threads, Manage Channels (for the forum's tags), Manage Webhooks, Read Message History, and
/// Add Reactions (the prompts of #205). The owner invites once, so it is all asked for now.
pub(crate) const INVITE_PERMISSIONS: u64 =
    (1 << 10) | (1 << 11) | (1 << 38) | (1 << 35) | (1 << 34) | (1 << 4) | (1 << 29) | (1 << 16) | (1 << 6);

// ── what the child is told ──

/// A Discord bot token. Its text is never formatted: `Debug` says only that one is there,
/// and the only way out of this type is the `hello` line.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct BotToken(String);

impl fmt::Debug for BotToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BotToken(<redacted>)")
    }
}

impl Serialize for BotToken {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl BotToken {
    /// A token in the shape Discord issues: three dot-separated base64url parts.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let token = raw.trim();
        let parts: Vec<&str> = token.split('.').collect();
        let base64url = |part: &str| part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let shaped = token.len() <= 128
            && parts.len() == 3
            && parts[0].len() >= 17
            && parts[1].len() >= 4
            && parts[2].len() >= 20
            && parts.iter().all(|part| base64url(part));
        if shaped {
            Ok(Self(token.to_string()))
        } else {
            Err("That is not a Discord bot token. Copy it from the Bot page of your application in the Discord Developer Portal".to_string())
        }
    }

    #[cfg(test)]
    fn expose(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DisconnectReason {
    /// The room has ended.
    Closed,
    /// The room goes on; Discord no longer follows it.
    Disconnected,
    /// The app ended under the room without closing it: a journal with no close.
    Ended,
}

/// How far an earlier child got with a room instance: the read-back anchor for a child whose
/// own state is lost (#199 I9c).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Resume {
    pub last_acked: u64,
    pub last_msg_id: Option<String>,
}

/// Every line the child can be sent: the spec's IPC v1, app → child.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub(crate) enum ToChild {
    #[serde(rename_all = "camelCase")]
    Hello { v: u8, token: BotToken, forum_id: Option<String>, owner_id: Option<String>, state_path: String },
    #[serde(rename_all = "camelCase")]
    Forum { forum_id: String },
    #[serde(rename_all = "camelCase")]
    /// `round` names the pairing it accepts, so the child says "Paired" only for that one.
    Owner { owner_id: Option<String>, round: Option<String> },
    /// `round` is fresh for each start; the child echoes it in `paired`.
    Pair { code: String, round: String },
    #[serde(rename_all = "camelCase")]
    Connect { room: String, members: Vec<String>, created_at: Option<u64>, resume: Option<Resume> },
    #[serde(rename_all = "camelCase")]
    Message {
        room: String,
        seq: u64,
        sender: String,
        to: String,
        kind: String,
        text: String,
        ts: String,
        /// The conversation id behind `sender`, so a Reply on Discord can address it (#205).
        #[serde(skip_serializing_if = "Option::is_none")]
        sender_id: Option<String>,
        /// An ask addressed to the person: the child mentions the paired owner on this one.
        to_owner: bool,
        /// The asker marked this ask yes/no: ✅/❌ on Discord answers it (#205).
        #[serde(rename = "yesNo", skip_serializing_if = "std::ops::Not::not")]
        yes_no: bool,
        /// An ask to the owner for an approval code (#207): the child asks for the code on it.
        /// Never journalled, so a request relayed again after a relaunch takes no code.
        #[serde(skip_serializing_if = "Option::is_none")]
        approval: Option<Approval>,
        /// The request came while [`approvals::REQUESTS_MAX`] were open: its text says it cannot be
        /// approved from Discord, the child adds no ask for the code, and still keeps one off the room.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        withheld: bool,
        /// The files the line carries, each inside the room's attachments folder (#375).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        files: Vec<FileRef>,
    },
    /// `id` names this close, so `closed` clears this one and not another of the instance.
    Disconnect { room: String, reason: DisconnectReason, id: String },
    /// Remove stops the relay: what is still queued will not be delivered, so each closing
    /// room's post says so once before its close (#199 I21). Quitting does not send it.
    End {},
    /// The answer to one `/status` (#206): an error, a room, or the connected rooms.
    #[serde(rename_all = "camelCase")]
    Status {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        room: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        rooms: Option<Vec<serde_json::Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hidden_rooms: Option<usize>,
    },
    /// The answer to one `/usage` (#396): an error, or each provider just refreshed.
    #[serde(rename_all = "camelCase")]
    Usage {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mode: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        providers: Option<Vec<serde_json::Value>>,
    },
    /// What became of one `say` (#205): 📨 only on `ok` with a seq.
    #[serde(rename_all = "camelCase")]
    Said {
        discord_message_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        names: Option<Vec<String>>,
    },
    /// Every agent in the room has been idle for [`QUIET_AFTER`]; sent once per quiet spell.
    Quiet { room: String },
    /// A room said quiet shows work again: the child disarms its prompt.
    #[serde(rename = "quiet_over")]
    QuietOver { room: String },
    /// The agents of a connected room as the room shows them (#500): what `/mention` offers and
    /// checks a pick against. `createdAt` names the instance, so the child never keeps one roster
    /// for another instance of the code. Never the relay or a reserved voice.
    #[serde(rename_all = "camelCase")]
    Roster { room: String, created_at: Option<u64>, members: Vec<RosterMember> },
    /// The Mac is going to sleep, or is back (#318): the child words it, and says `powered`
    /// once Discord has it. `delayed`: a sleep notice not said before the sleep.
    #[serde(rename_all = "camelCase")]
    Power {
        room: String,
        id: String,
        kind: journal::PowerKind,
        at: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        asleep: Option<u64>,
        delayed: bool,
    },
}

/// One agent in a [`ToChild::Roster`]: its conversation id and the name the room shows it by.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct RosterMember {
    pub id: String,
    pub name: String,
}

/// The child's stdin. One thread owns the pipe and pulls each line from the [`Hub`] only when
/// it can write it, at the pace the child reads: nothing is queued but references to what the
/// Hub already holds, so an attach that hands a restarted child everything held never copies
/// it (#199 I18). Stuck is the child not reading: one write blocked past `CHILD_STUCK`.
pub(crate) struct ChildChannel {
    out: Option<Box<dyn Write + Send>>,
    shared: Arc<ChannelShared>,
    wake: Option<Arc<Condvar>>,
    born: Instant,
    stuck_after: Duration,
}

#[derive(Default)]
struct ChannelShared {
    broken: AtomicBool,
    /// Milliseconds since `born` at which the write in progress began; 0 while idle.
    writing_since: AtomicU64,
    /// The channel was let go: write what the outbox still holds, then close the pipe.
    closing: AtomicBool,
}

impl ChildChannel {
    pub(crate) fn new(out: Box<dyn Write + Send>) -> Self {
        Self::stuck_after(out, CHILD_STUCK)
    }

    pub(crate) fn stuck_after(out: Box<dyn Write + Send>, stuck_after: Duration) -> Self {
        Self { out: Some(out), shared: Arc::default(), wake: None, born: Instant::now(), stuck_after }
    }

    fn is_broken(&self) -> bool {
        if self.shared.broken.load(Ordering::SeqCst) {
            return true;
        }
        let since = self.shared.writing_since.load(Ordering::SeqCst);
        since != 0 && self.born.elapsed().saturating_sub(Duration::from_millis(since - 1)) > self.stuck_after
    }
}

impl Drop for ChildChannel {
    fn drop(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            wake.notify_all();
        }
    }
}

/// The stdin writer: pull one line, write it with the Hub unlocked, repeat. It stops when a
/// newer child is attached, when a write fails, or once let go and the outbox is empty.
fn write_to_child(hub: Arc<Mutex<Hub>>, wake: Arc<Condvar>, writer: u64, shared: Arc<ChannelShared>, born: Instant, mut out: Box<dyn Write + Send>) {
    let mut guard = lock(&hub);
    loop {
        if guard.writer != writer {
            return;
        }
        match guard.next_line() {
            Some(line) => {
                drop(guard);
                shared.writing_since.store(born.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
                let written = out.write_all(line.as_bytes()).and_then(|()| out.flush());
                shared.writing_since.store(0, Ordering::SeqCst);
                if written.is_err() {
                    shared.broken.store(true, Ordering::SeqCst);
                    return;
                }
                guard = lock(&hub);
            }
            None if shared.closing.load(Ordering::SeqCst) => return,
            None => {
                guard = match wake.wait_timeout(guard, READER_POLL) {
                    Ok((guard, _)) => guard,
                    Err(poisoned) => poisoned.into_inner().0,
                };
            }
        }
    }
}

/// What the stdin writer is to hand over next: a control line, or the next unhanded line of
/// one feed, found in the Hub when it is pulled.
#[derive(Clone, Debug)]
enum Out {
    Control(ToChild),
    Feed { room: String, feed: u64 },
    /// The room's roster as it stands when written (#500): one per feed at most, however often
    /// it changes before the child reads it (I18).
    Roster { room: String, feed: u64 },
}

// ── what the child says ──

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Bot {
    pub id: String,
    pub username: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChildForum {
    id: String,
    name: String,
    #[serde(default)]
    guild_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum FromChild {
    #[serde(rename_all = "camelCase")]
    Ready { bot: Bot, application_id: String, #[serde(default)] forums: Vec<ChildForum> },
    #[serde(rename_all = "camelCase")]
    Paired { owner_id: String, username: String, #[serde(default)] round: Option<String> },
    /// `createdAt` is the room instance the message belonged to (#199 r4); `msgId` is the
    /// Discord id of its last part, journalled as the next child's read-back anchor.
    #[serde(rename_all = "camelCase")]
    Posted { room: String, seq: u64, #[serde(default)] created_at: Option<u64>, #[serde(default)] msg_id: Option<String> },
    /// The close `id` of that room instance is said, archived and `closedAt` saved (#199 I12).
    #[serde(rename_all = "camelCase")]
    Closed { room: String, #[serde(default)] created_at: Option<u64>, #[serde(default)] id: Option<String> },
    /// Discord took the sleep or wake notice `id` of that room instance (#318).
    #[serde(rename_all = "camelCase")]
    Powered { room: String, #[serde(default)] created_at: Option<u64>, id: String },
    /// The post the child opened for a room instance: the only post a `say` is taken from.
    #[serde(rename_all = "camelCase")]
    Connected {
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        thread_id: Option<String>,
        #[serde(default)]
        created_at: Option<u64>,
    },
    /// `room` names the room the error is about; `held` says that room's queue head is
    /// waiting on it, and stays so until `unheld` (#199 reopened).
    Error {
        code: String,
        message: String,
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        held: bool,
        /// The forum a held room's post lives in.
        #[serde(default, rename = "forumId")]
        forum_id: Option<String>,
    },
    /// What held this room's queue head has passed.
    Unheld { room: String },
    /// Where setting up the slash commands stands (#454): no code once they are set up; else
    /// `commands_unregistered` while a network failure is retried, or the refusal that ended it.
    Commands {
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    /// The owner typed in a followed post, or reacted to a relayed message (#205).
    Say(Say),
    /// The owner replied to an approval request with six digits (#207).
    Approve(Approve),
    #[serde(rename = "disconnect_request")]
    #[serde(rename_all = "camelCase")]
    DisconnectRequest {
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        all: bool,
        /// Who confirmed it, checked against the owner in the Keychain; required.
        owner_id: String,
        /// The post it was confirmed in, checked against the room's; required for one room.
        #[serde(default)]
        thread_id: Option<String>,
        /// The room instance the prompt was posted for: a reconnected room is another (#205 r3).
        #[serde(default)]
        created_at: Option<u64>,
        /// From a quiet prompt: honoured only while the room is still quiet here, whatever the
        /// child remembers of it (#205 r3).
        #[serde(default)]
        quiet: bool,
    },
    /// `/status` (#206): answered by the app, after its own checks, from what it holds.
    #[serde(rename = "status_request")]
    #[serde(rename_all = "camelCase")]
    StatusRequest {
        request_id: String,
        owner_id: String,
        #[serde(default)]
        thread_id: Option<String>,
        /// A room's current post: that room instance. Absent: every connected room.
        #[serde(default)]
        room: Option<String>,
        #[serde(default)]
        created_at: Option<u64>,
    },
    /// `/usage` (#396): answered by the app after it refreshes usage.
    #[serde(rename = "usage_request")]
    #[serde(rename_all = "camelCase")]
    UsageRequest { request_id: String, owner_id: String },
}

/// One owner message, as the child saw it (#205). The post and the author are both checked
/// here against what the app holds, never taken on the child's word.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Say {
    room: String,
    discord_message_id: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    to: Option<String>,
    text: String,
    #[serde(default)]
    reply_to_seq: Option<u64>,
    thread_id: String,
    owner_id: String,
    /// Sent again by a child that found it saved without a receipt.
    #[serde(default)]
    retry: bool,
    /// What the child downloaded into the room's attachments folder (#375).
    #[serde(default)]
    files: Vec<FileRef>,
}

/// One file a room message carries (#375): a copy inside `attachments/<room>/` that the bridge
/// or the connector made. `type` and `size` were read from the bytes, never from the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileRef {
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub size: u64,
}

/// `<dir of the state file>/attachments`: the folder every room's files live under.
fn attachments_root(state_path: &Path) -> PathBuf {
    state_path.parent().map(|dir| dir.join(ATTACHMENTS_DIR)).unwrap_or_else(|| PathBuf::from(ATTACHMENTS_DIR))
}

/// Whether `path` is a regular file inside `<root>/<room>/` once every link is followed: a
/// relative path, `..`, another room's folder or a link out of it is not, and neither is
/// anything under a room folder that is itself a link (#375). The bridge checks again with its
/// own realpath when it reads the file.
fn in_room_folder(root: &Path, room: &str, path: &str) -> bool {
    if !Path::new(path).is_absolute() || !valid_sync_code(room) {
        return false;
    }
    if !std::fs::symlink_metadata(root.join(room)).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let (Ok(folder), Ok(file)) = (std::fs::canonicalize(root.join(room)), std::fs::canonicalize(path)) else {
        return false;
    };
    file.starts_with(&folder) && std::fs::metadata(&file).is_ok_and(|meta| meta.is_file())
}

/// Six digits or more in all, whatever separates them: a code typed with words or marks around
/// it is still a code, so no separator can carry one into the room (#207, Gyre Audit r1–r2).
fn holds_code(text: &str) -> bool {
    text.chars().filter(|ch| ch.is_numeric()).count() >= 6
}

/// What Settings shows once while the approval code is set up (#207).
#[derive(Debug, Serialize)]
pub(crate) struct ApprovalSetup {
    pub svg: String,
    /// The same secret in base32, for an app that cannot scan.
    pub secret: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ApprovalState {
    Off,
    SettingUp,
    On,
    Locked,
    Unreadable,
}

/// The six digits, kept out of every `Debug` print.
#[derive(Deserialize)]
#[serde(transparent)]
struct Code(String);

impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Code(…)")
    }
}

/// The connector is trusted to say which request a reply answered (`replyToSeq`); `approval`
/// is what it remembers that request asked for, and must equal what this side relayed, so a
/// reply mapped to the wrong request is refused rather than approving it (#207).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Approve {
    room: String,
    thread_id: String,
    discord_message_id: String,
    owner_id: String,
    reply_to_seq: u64,
    code: Code,
    approval: serde_json::Value,
}

// ── the shared state ──

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Forum {
    pub id: String,
    pub name: String,
    pub guild_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Owner {
    pub id: String,
    pub username: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscordError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forum_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscordStatus {
    pub configured: bool,
    pub running: bool,
    /// The child said `ready` and nothing since has undone it: only then can a room be
    /// followed. The UI offers Connect on this, not on a bot name left from an older child.
    pub ready: bool,
    pub bot: Option<Bot>,
    pub forums: Vec<Forum>,
    pub forum_id: Option<String>,
    pub owner: Option<Owner>,
    pub invite_url: Option<String>,
    pub connected_rooms: Vec<String>,
    /// Per connected room, the lines handed to the child that Discord has not yet accepted.
    /// Only rooms with any are listed.
    pub behind: BTreeMap<String, usize>,
    /// Lines Remove had to leave undelivered, per room. Kept after Remove.
    pub dropped: BTreeMap<String, usize>,
    /// Which those were, per room: seq ranges and senders, to find them in the agents' own
    /// transcripts ("#41–#43 from Codex, Gyre Assistant").
    pub dropped_lines: BTreeMap<String, String>,
    /// Rooms whose relay could not be taken out, with why. A later disconnect retries.
    pub leaving: BTreeMap<String, String>,
    pub pairing_code: Option<String>,
    pub error: Option<DiscordError>,
    /// Journals from earlier launches still waiting on disk for room in the launch window,
    /// unread: their lines are not counted until they are loaded.
    pub held: usize,
    /// What the journal refused: `journal_blocked` per room code, `journal_corrupt` per file.
    pub journal_errors: BTreeMap<String, DiscordError>,
    /// Why a room's relay is held, per room (#199 reopened). Its own field, so a later `ready`
    /// does not clear it: it goes when the child says that room is `unheld`, or the child goes.
    pub room_errors: BTreeMap<String, DiscordError>,
    /// A saved token or owner macOS would not hand over, by which ("token", "owner") (#288). Its
    /// own field, so nothing that clears the connector's error clears it: it goes only when a
    /// read or a save of that item succeeds.
    pub keychain_refused: BTreeMap<String, String>,
}

struct Pairing {
    code: String,
    round: String,
    at: Instant,
}

struct RoomFeed {
    /// Which feed this is, for the outbox's references to it.
    id: u64,
    members: Vec<String>,
    created_at: Option<u64>,
    /// Every line forwarded and not yet acknowledged, in seq order.
    unacked: VecDeque<ToChild>,
    /// The text bytes of `unacked`, for the byte budget.
    bytes: usize,
    last_seq: u64,
    /// The highest seq Discord has accepted (`posted`), which the reader tells the bridge.
    acked: u64,
    /// The highest seq the current child was handed; every attach starts it again at 0.
    handed: u64,
    /// The relay's join point (`relayFrom`): nothing at or below it is ever said as missed.
    floor: u64,
    /// Seqs the bridge said it will never send (pre-join history, a dropped prefix): passed
    /// over without a record. `last_seq` stays the last seq journalled, so no open's `since`
    /// is past the journal's sync (I1).
    skip: u64,
    /// The room's seq as the bridge last reported it: the quit count when it cannot be asked.
    bridge_seq: u64,
    /// Its close record is in the journal, so the child may be told of it (`Then::CloseLanded`).
    close_durable: bool,
    /// Its closeack is on its way to the journal: a repeated `closed` adds nothing.
    close_acking: bool,
    /// A let-go batch whose close the child has not yet said is done (`closed`): it is kept,
    /// replayed and counted until then, like a line (#199 I12). `close_id` names that close.
    close_pending: bool,
    close_id: Option<String>,
    /// The room instance's journal; `None` only for a Hub with no journal directory (tests).
    journal: Option<Arc<journal::File>>,
    /// The post the child said it opened for this instance; a `say` is taken only from it (#205).
    thread_id: Option<String>,
    /// The app's word this room was connected with, for the owner's posts and the relay's
    /// leave on a Discord disconnect. Never in a [`ToChild`].
    word: String,
    /// The agents in the room, by conversation id: whose idleness makes it quiet (#205).
    agents: Vec<String>,
    /// The same agents with the names the room shows, sorted, as last read (#500); `None`
    /// until the first read, so that one is always told.
    roster: Option<Vec<RosterMember>>,
    /// When this Connect began: only what is heard after it counts toward quiet.
    connected_at: Instant,
    quiet_said: bool,
    /// The approval requests relayed from this instance, by seq (#207): a code is checked only
    /// against one of these, so a closed or reconnected room takes none.
    approvals: HashMap<u64, Requested>,
    /// Sleep and wake notices Discord has not taken (#318), outside the seqs and the budget.
    power: Vec<PowerNote>,
}

#[derive(Clone, Debug)]
struct PowerNote {
    power: journal::Power,
    delayed: bool,
    /// The sleep call this 💤 answers, counted from 1; 0 for a wake or a replayed notice.
    cycle: u64,
    /// Handed to the current child; every attach starts it again.
    handed: bool,
}

/// A 💤 handed once the sleep was let go can only land after it: it goes marked delayed, and
/// stays so, whatever kept it from going sooner (#318 audit r3).
fn power_line(room: &str, note: &mut PowerNote, let_go: u64) -> ToChild {
    if note.cycle != 0 && note.cycle <= let_go && note.power.kind == journal::PowerKind::Sleep {
        note.delayed = true;
    }
    let power = &note.power;
    ToChild::Power { room: room.to_string(), id: power.id.clone(), kind: power.kind, at: power.at, asleep: power.asleep, delayed: note.delayed }
}

/// What the bridge's event stream last said of a session (#205).
#[derive(Clone, Copy, Debug)]
struct Seen {
    at: Instant,
    busy: bool,
}

/// Whether an event leaves its session working or done, as the presence model reads it.
fn busy_after(event: &str) -> Option<bool> {
    match event {
        "turn_start" | "llm_start" | "llm_end" | "tool_start" | "tool_end" | "compact_start" | "compact_end" | "attention_requested" => Some(true),
        "turn_complete" | "turn_stop" | "conversation_open" | "conversation_close" => Some(false),
        _ => None,
    }
}

fn is_agent(room: &str, id: &str) -> bool {
    id != relay_member(room) && ![ROOM_SENDER, APP_SENDER, OWNER_SENDER].contains(&id)
}

impl RoomFeed {
    /// The last seq this feed has accounted for: what it took, what a notice or loss reached,
    /// and what its journal holds now — a record that landed for another feed of the same
    /// instance (a held fallback loss) counts too, so its replay is passed over (#199 r9).
    fn seen_through(&self) -> u64 {
        let journalled = self.journal.as_ref().map_or(0, |file| file.covered_through());
        self.last_seq.max(self.skip).max(journalled)
    }

    fn new(id: u64, members: Vec<String>, created_at: Option<u64>, last_seq: u64, journal: Option<Arc<journal::File>>) -> Self {
        Self {
            id,
            members,
            created_at,
            unacked: VecDeque::new(),
            bytes: 0,
            last_seq,
            acked: 0,
            handed: 0,
            floor: 0,
            skip: 0,
            bridge_seq: 0,
            close_durable: false,
            close_acking: false,
            close_pending: false,
            close_id: None,
            journal,
            thread_id: None,
            word: String::new(),
            agents: Vec::new(),
            roster: None,
            connected_at: Instant::now(),
            quiet_said: false,
            approvals: HashMap::new(),
            power: Vec::new(),
        }
    }

    fn done(&self) -> bool {
        self.unacked.is_empty() && self.power.is_empty() && !self.close_pending
    }

    /// What it still owes Discord: its lines, and its closing line.
    fn owed(&self) -> usize {
        self.unacked.len() + usize::from(self.close_pending)
    }
}

/// What a journal record authorises once it is in the journal. Nothing leaves the process —
/// a line or a close to the child, a deleted file — before the record that authorises it.
#[derive(Clone, Debug)]
enum Then {
    Nothing,
    /// A close is journalled: the child may be told.
    CloseLanded { room: String, feed: u64 },
    /// A closeack is journalled: the batch is done, and its instance may finish.
    CloseAcked { room: String, at: u64, feed: u64 },
    /// A loss is journalled and synced: its line may be handed on, its fallback deleted.
    LossLanded { room: String, at: u64, feed: u64, line: ToChild },
}

/// A record the journal has not taken yet, with its effect, kept in order per file and
/// retried; never re-minted.
struct Pending {
    room: String,
    file: Arc<journal::File>,
    record: journal::Record,
    then: Then,
}

/// What became of a line offered to a room.
#[derive(Debug, PartialEq, Eq)]
enum Forwarded {
    Taken,
    /// Not this room's, or already forwarded.
    Ignored,
    /// The room's budget is spent: stop reading until Discord catches up (I14).
    Full,
    /// The journal could not write it, so it was not taken in (d25).
    Blocked,
}

fn line_seq(line: &ToChild) -> u64 {
    match line {
        ToChild::Message { seq, .. } => *seq,
        _ => 0,
    }
}

fn line_bytes(line: &ToChild) -> usize {
    match line {
        ToChild::Message { text, .. } => text.len(),
        _ => 0,
    }
}

fn notice(room: &str, seq: u64, text: String) -> ToChild {
    ToChild::Message {
        room: room.to_string(),
        seq,
        sender: "Room".to_string(),
        to: "everyone".to_string(),
        kind: "notice".to_string(),
        text,
        ts: String::new(),
        sender_id: None,
        to_owner: false,
        yes_no: false,
        approval: None,
        withheld: false,
        files: Vec::new(),
    }
}

fn plural(count: u64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn loss_text(n: u64, label: &str) -> String {
    let lines = format!("{n} line{} {}", plural(n), if n == 1 { "was" } else { "were" });
    match label {
        UNREAD_AT_QUIT_AT_LEAST => return format!("At least {lines} unread when Gyredeck quit; the bridge could not say how many more"),
        UNREAD_AT_QUIT_UNKNOWN => return "Lines the bridge still held when Gyredeck quit may not have been relayed; it could not say how many".to_string(),
        _ => {}
    }
    format!("{n} line{} {} {label}", plural(n), if n == 1 { "was" } else { "were" })
}

const RELAYED_AGAIN: &str = "It was relayed again after Gyredeck restarted";
const TOO_MANY_OPEN: &str = "Too many approval requests are open in this room";
const TERMINAL_ONLY: &str = "It touches credentials, the Discord pairing, the approval secret, installing on this Mac or an agent's hooks or settings";

/// A request is journalled as its act alone: relayed again after a relaunch it takes no code, so
/// the asker's words asking for one are not what is shown (#207).
fn line_record(line: &ToChild) -> Option<journal::Record> {
    match line.clone() {
        ToChild::Message { seq, sender, to, kind, text, ts, sender_id, to_owner, yes_no, approval, files, .. } => {
            let text = approval.map_or(text, |approval| approval.not_approvable(RELAYED_AGAIN));
            Some(journal::Record::Line { seq, sender, to, kind, text, ts, through: None, sender_id, to_owner, yes_no, files })
        }
        _ => None,
    }
}

fn item_line(room: &str, item: journal::Item) -> ToChild {
    match item {
        journal::Item::Line { seq, sender, to, kind, text, ts, sender_id, to_owner, yes_no, files, .. } => {
            ToChild::Message { room: room.to_string(), seq, sender, to, kind, text, ts, sender_id, to_owner, yes_no, approval: None, withheld: false, files }
        }
        journal::Item::Loss { seq, n, label, .. } => notice(room, seq, loss_text(n, &label)),
    }
}

/// A record into its journal, once. A line or loss at a seq the file already holds is skipped
/// only when it is that very record, written by a try whose sync then failed; any other record
/// at that seq is refused, never taken for written (#199 r7).
fn append_once(file: &journal::File, record: &journal::Record) -> std::io::Result<()> {
    match record {
        journal::Record::Line { seq, .. } | journal::Record::Loss { seq, .. } if file.written_through() >= *seq => {
            if file.last_item().as_ref() == Some(record) {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("the journal already holds another record at seq {seq}")))
            }
        }
        record => file.append(record),
    }
}

fn close_id() -> String {
    random_hex(8).unwrap_or_else(|_| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|at| at.as_nanos()).unwrap_or_default();
        format!("{:016x}", nanos as u64)
    })
}

#[derive(Default)]
struct Hub {
    channel: Option<ChildChannel>,
    rooms: BTreeMap<String, RoomFeed>,
    forum_id: Option<String>,
    owner: Option<Owner>,
    bot: Option<Bot>,
    application_id: Option<String>,
    forums: Vec<Forum>,
    error: Option<DiscordError>,
    /// Why the slash commands are not set up (#454), said only by `commands` and kept apart from
    /// `error` so neither clears or hides the other for good: shown only while `error` is empty.
    commands_error: Option<DiscordError>,
    /// The code being offered, its round, and when it was offered.
    pairing: Option<Pairing>,
    /// True only between the current child's `ready` and its exit or a fatal error: the
    /// one state in which a connected room reaches Discord.
    ready: bool,
    /// The last seq forwarded of each room instance Discord stopped following, by code with
    /// its `createdAt`, so a reconnect can say how much it missed. Dropped when it closes.
    /// With it, how far the bridge said it would never send (`skip`), so the same gap is not
    /// counted again by the next reconnect.
    resume: HashMap<String, (Option<u64>, u64, u64)>,
    /// `UNACKED_CAP` unless a test sets a smaller one.
    cap: usize,
    /// `ROOM_BUDGET_BYTES` unless a test sets another.
    cap_bytes: usize,
    /// Rooms Discord no longer follows whose relay member the bridge could not be told to
    /// take out. It is still in the room, unread, holding the room's floor, so it is shown
    /// and every later disconnect or remove tries again.
    leaving: BTreeMap<String, String>,
    /// Which child is current; anything an earlier child says is not news (#199 r4).
    epoch: u64,
    /// Rooms no longer followed whose last lines Discord has not yet taken, with why each was
    /// let go. They are kept, replayed to a restarted child with their `disconnect`, and
    /// trimmed by ACKs like a connected room, so a Disconnect never drops what was queued.
    /// One entry per connection let go, oldest first: a second Disconnect of the same code
    /// before the first was taken adds to the list, never replaces it (#199 r5).
    draining: BTreeMap<String, Vec<(RoomFeed, DisconnectReason)>>,
    /// What Remove had to leave undelivered, per room; shown, never silent.
    dropped: BTreeMap<String, usize>,
    dropped_lines: BTreeMap<String, String>,
    /// The Hub's own handle, for the stdin writer an attach starts.
    me: Weak<Mutex<Hub>>,
    /// Told the followed room codes whenever one is followed or let go (#211).
    on_rooms: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
    /// Wakes the stdin writer when the outbox has something.
    wake: Arc<Condvar>,
    /// What the current child is handed next, in order: references, never copies (I18).
    outbox: VecDeque<Out>,
    /// Which stdin writer is current; each attach starts a new one.
    writer: u64,
    next_feed: u64,
    /// Per room instance, the ACK watermark and the Discord id of its last part.
    progress: HashMap<(String, u64), (u64, Option<String>)>,
    journal_dir: Option<journal::Dir>,
    /// Where a quit's loss goes when the journal and its fallback file both refuse it (#282).
    losses: Option<Arc<dyn LossStore>>,
    /// What the Keychain holds of them, or why it could not be read: then it is never written
    /// over, since that would drop what it holds.
    marks: Marks,
    /// Why the journal directory could not be used: every Connect is refused until it can.
    journal_down: Option<String>,
    journal_errors: BTreeMap<String, DiscordError>,
    room_errors: BTreeMap<String, DiscordError>,
    keychain_refused: BTreeMap<String, String>,
    /// Journals recovery refused, by name: left as they are, until Remove deletes them.
    refused: Vec<String>,
    /// Recovered journals past the launch window, oldest first.
    /// Records waiting for their journal, oldest first: the only queue a journal write takes.
    pending: VecDeque<Pending>,
    flushing: bool,
    /// Recovered journal names past the launch window: nothing of them is opened or read.
    parked: VecDeque<String>,
    /// `LAUNCH_WINDOW` unless a test sets a smaller one.
    window: usize,
    /// `JOURNAL_COMPACT_FACTOR × ROOM_BUDGET_BYTES` unless a test sets a smaller one.
    compact_over: u64,
    /// What the bridge's event stream last said of each session, for the quiet prompt (#205).
    presence: HashMap<String, Seen>,
    /// Since when the Mac sleeps, and the room instances told so: one wake notice each (#318).
    asleep: Option<(u64, Vec<(String, Option<u64>)>)>,
    /// The latest sleep call already let go, by its cycle: raised by the IOKit side the moment
    /// it allows the sleep, without waiting for this hub, and never lowered (#318 audit r4).
    let_go: Arc<AtomicU64>,
}

impl Hub {
    fn send(&mut self, message: &ToChild) {
        if self.channel.is_some() {
            self.outbox.push_back(Out::Control(message.clone()));
            self.wake.notify_all();
        }
    }

    /// Hand the current child this feed's lines, unless a reference to it is already queued.
    fn queue_feed(&mut self, room: &str, feed: u64) {
        if self.channel.is_none() {
            return;
        }
        if !self.outbox.iter().any(|out| matches!(out, Out::Feed { room: queued, feed: id } if queued == room && *id == feed)) {
            self.outbox.push_back(Out::Feed { room: room.to_string(), feed });
        }
        self.wake.notify_all();
    }

    /// Tell the current child this feed's roster, read when it is written. Ahead of the feed's
    /// lines still to hand, after its connect; never twice for one feed (#500, I18).
    fn queue_roster(&mut self, room: &str, feed: u64) {
        if self.channel.is_none() || self.outbox.iter().any(|out| matches!(out, Out::Roster { room: queued, feed: id } if queued == room && *id == feed)) {
            return;
        }
        let entry = Out::Roster { room: room.to_string(), feed };
        match self.outbox.iter().position(|out| matches!(out, Out::Feed { room: queued, feed: id } if queued == room && *id == feed)) {
            Some(at) => self.outbox.insert(at, entry),
            None => self.outbox.push_back(entry),
        }
        self.wake.notify_all();
    }

    fn feed_mut(&mut self, room: &str, id: u64) -> Option<&mut RoomFeed> {
        if let Some(feed) = self.rooms.get_mut(room).filter(|feed| feed.id == id) {
            return Some(feed);
        }
        self.draining.get_mut(room)?.iter_mut().map(|(feed, _)| feed).find(|feed| feed.id == id)
    }

    /// The next line for the stdin writer, serialized only now; `None` when nothing waits.
    fn next_line(&mut self) -> Option<String> {
        loop {
            let message = match self.outbox.pop_front()? {
                Out::Control(message) => message,
                Out::Roster { room, feed } => {
                    let Some(entry) = self.rooms.get(&room).filter(|entry| entry.id == feed) else {
                        continue;
                    };
                    let Some(members) = entry.roster.clone() else {
                        continue;
                    };
                    ToChild::Roster { created_at: entry.created_at, room, members }
                }
                Out::Feed { room, feed } => {
                    let let_go = self.let_go.load(Ordering::SeqCst);
                    let Some(entry) = self.feed_mut(&room, feed) else {
                        continue;
                    };
                    let handed = entry.handed;
                    let next = entry.unacked.iter().find(|line| line_seq(line) > handed).cloned();
                    // A sleep or wake notice goes after the lines taken before it, ahead of the rest.
                    let before = next.as_ref().map_or(u64::MAX, line_seq);
                    let line = if let Some(note) = entry.power.iter_mut().find(|note| !note.handed && note.power.after < before) {
                        note.handed = true;
                        power_line(&room, note, let_go)
                    } else {
                        let Some(line) = next else {
                            continue;
                        };
                        entry.handed = line_seq(&line);
                        line
                    };
                    self.outbox.push_front(Out::Feed { room, feed });
                    line
                }
            };
            if let Ok(mut line) = serde_json::to_string(&message) {
                line.push('\n');
                return Some(line);
            }
        }
    }

    fn resume_of(&self, room: &str, created_at: Option<u64>) -> Option<Resume> {
        let (acked, last_msg_id) = self.progress.get(&(room.to_string(), created_at?))?;
        Some(Resume { last_acked: *acked, last_msg_id: last_msg_id.clone() })
    }

    fn connect_line(&self, room: &str, feed: &RoomFeed, replay: bool) -> ToChild {
        let resume = self.resume_of(room, feed.created_at).or_else(|| replay.then(Resume::default));
        ToChild::Connect { room: room.to_string(), members: feed.members.clone(), created_at: feed.created_at, resume }
    }

    /// A fresh child: `hello` first, then every let-go batch with its close, oldest first, then
    /// every connected room. Only references are queued; the lines are read when written.
    fn attach(&mut self, mut channel: ChildChannel, token: BotToken, state_path: String) {
        let hello = ToChild::Hello {
            v: 1,
            token,
            forum_id: self.forum_id.clone(),
            owner_id: self.owner.as_ref().map(|owner| owner.id.clone()),
            state_path,
        };
        self.ready = false;
        self.flush_pending();
        self.writer += 1;
        self.outbox.clear();
        self.outbox.push_back(Out::Control(hello));
        let mut plan = Vec::new();
        for (room, batches) in &self.draining {
            for (feed, reason) in batches {
                plan.push(Out::Control(self.connect_line(room, feed, true)));
                plan.push(Out::Feed { room: room.clone(), feed: feed.id });
                if let Some(id) = feed.close_id.as_ref().filter(|_| feed.close_pending && feed.close_durable) {
                    plan.push(Out::Control(ToChild::Disconnect { room: room.clone(), reason: *reason, id: id.clone() }));
                }
            }
        }
        for (room, feed) in &self.rooms {
            plan.push(Out::Control(self.connect_line(room, feed, true)));
            // A new child knows no roster: it is told the one held, with no change needed (#500).
            if feed.roster.is_some() {
                plan.push(Out::Roster { room: room.clone(), feed: feed.id });
            }
            plan.push(Out::Feed { room: room.clone(), feed: feed.id });
            // What the last child was told may have been lost with it, and `send` drops lines
            // while no child is attached: say where the spell stands now (#205 r3).
            let room = room.clone();
            plan.push(Out::Control(if feed.quiet_said { ToChild::Quiet { room } } else { ToChild::QuietOver { room } }));
        }
        self.outbox.extend(plan);
        let feeds = self.rooms.values_mut().chain(self.draining.values_mut().flat_map(|batches| batches.iter_mut().map(|(feed, _)| feed)));
        for feed in feeds {
            feed.handed = 0;
            for note in &mut feed.power {
                note.handed = false;
            }
        }
        let (Some(out), Some(hub)) = (channel.out.take(), self.me.upgrade()) else {
            channel.shared.broken.store(true, Ordering::SeqCst);
            self.channel = Some(channel);
            return;
        };
        channel.wake = Some(Arc::clone(&self.wake));
        let (wake, writer, shared, born) = (Arc::clone(&self.wake), self.writer, Arc::clone(&channel.shared), channel.born);
        let started = thread::Builder::new()
            .name("gyredeck-discord-stdin".to_string())
            .spawn(move || write_to_child(hub, wake, writer, shared, born, out));
        if started.is_err() {
            channel.shared.broken.store(true, Ordering::SeqCst);
        }
        self.channel = Some(channel);
        // A new child reports its own storage and registers its own commands; the last one's
        // refusal is not this one's.
        self.commands_error = None;
        if self.error.as_ref().is_some_and(|error| error.code == STORAGE_BLOCKED) {
            self.error = None;
        }
        self.wake.notify_all();
    }

    /// The journal this room instance already has open, if any: a reconnect appends to it.
    fn journal_of(&self, room: &str, created_at: u64) -> Option<Arc<journal::File>> {
        let draining = self.draining.get(room).into_iter().flatten().map(|(feed, _)| feed);
        self.rooms
            .get(room)
            .into_iter()
            .chain(draining)
            .filter(|feed| feed.created_at == Some(created_at))
            .find_map(|feed| feed.journal.clone())
    }

    fn journal_blocked(&mut self, room: &str, error: impl fmt::Display) -> String {
        let message = format!("The relay journal for {room} could not be written ({error}), so Discord stops taking its lines in until it can");
        self.journal_errors.insert(room.to_string(), DiscordError { code: JOURNAL_BLOCKED.to_string(), message: message.clone(), forum_id: None });
        message
    }

    /// Follow a room: its journal (with its header) exists before the child hears of it.
    fn connect(&mut self, room: &str, members: Vec<String>, created_at: Option<u64>) -> Result<u64, String> {
        if let Some(why) = self.journal_down.clone() {
            return Err(self.journal_blocked(room, why));
        }
        if let Some(at) = created_at {
            // A parked journal of this very instance is loaded now, so it is appended to.
            let name = journal::file_name(room, at);
            if let Some(index) = self.parked.iter().position(|parked| *parked == name) {
                self.parked.remove(index);
                self.load(&name);
            }
        }
        // The same room instance followed again picks up its count where it stopped, so the
        // first line after the reconnect says how many went by unfollowed (the gap notice).
        // Read, not taken: a Connect refused below (a header the journal would not take) keeps
        // it for the retry; it goes only once this Connect is in (#199 r9).
        let (mut last_seq, mut skip) = match self.resume.get(room) {
            Some((instance, last, skip)) if instance.is_some() && *instance == created_at => (*last, *skip),
            _ => (0, 0),
        };
        let journal = match (created_at, self.journal_dir.as_ref()) {
            (Some(at), Some(dir)) => match self.journal_of(room, at) {
                Some(file) => Some(file),
                None => match dir.create_bare(room, at) {
                    Ok(file) => {
                        // The header goes through the one write path; refused, the file goes too
                        // and the Connect is refused, so a retry starts it again.
                        let file = Arc::new(file);
                        // A file started again for an instance already followed carries where
                        // that left off, so a crash before the bridge's first frame still says
                        // the gap after it (#199 r9).
                        let covered = Some(last_seq.max(skip)).filter(|reach| *reach > 0);
                        let header = journal::Record::Open { code: room.to_string(), created_at: at, members: members.clone(), v: journal::VERSION, covered };
                        if !self.write_now(room, &file, &header) {
                            let _ = file.finish();
                            return Err(format!("The relay journal for {room} could not be written, so Discord does not follow it yet. Try again"));
                        }
                        Some(file)
                    }
                    Err(error) => return Err(self.journal_blocked(room, error)),
                },
            },
            _ => None,
        };
        // An instance this app has journalled before starts where its journal stands, however
        // the last position was lost (a relaunch, a Closed reconnect): the reader opens the
        // bridge past it, and a replay of what the journal holds is passed over as seen,
        // never offered to the journal again (#199 r8).
        if let Some(file) = &journal {
            last_seq = last_seq.max(file.written_through());
            skip = skip.max(file.covered_through());
        }
        let acked = created_at.and_then(|at| self.progress.get(&(room.to_string(), at))).map_or(0, |(acked, _)| (*acked).min(last_seq));
        self.next_feed += 1;
        let mut feed = RoomFeed::new(self.next_feed, members, created_at, last_seq, journal);
        feed.skip = skip;
        feed.acked = acked;
        let line = self.connect_line(room, &feed, false);
        let id = feed.id;
        self.resume.remove(room);
        self.rooms.insert(room.to_string(), feed);
        self.rooms_changed();
        self.send(&line);
        self.queue_feed(room, id);
        Ok(id)
    }

    /// The agents of a connected room, from a roster read: whose idleness makes it quiet, and
    /// what the child offers `/mention`, told again only when an id or a shown name changed (#500).
    fn set_agents(&mut self, room: &str, roster: &Roster) {
        let Some(feed) = self.rooms.get_mut(room) else {
            return;
        };
        feed.agents = roster.members.iter().map(|entry| entry.id.clone()).filter(|id| is_agent(room, id)).collect();
        let mut members: Vec<RosterMember> =
            roster.members.iter().filter(|entry| is_agent(room, &entry.id)).map(|entry| RosterMember { id: entry.id.clone(), name: entry.shown.clone() }).collect();
        members.sort();
        members.dedup();
        if feed.roster.as_ref() == Some(&members) {
            return;
        }
        feed.roster = Some(members);
        let id = feed.id;
        self.queue_roster(room, id);
    }

    fn note_presence(&mut self, conversation_id: &str, event: &str, at: Instant) {
        if let Some(busy) = busy_after(event) {
            self.presence.insert(conversation_id.to_string(), Seen { at, busy });
        }
    }

    /// Tell the child of each connected room whose agents have all been idle for
    /// [`QUIET_AFTER`], once per quiet spell: any sign of work starts a new one. Only this
    /// Connect's own hearing counts; nothing here ever disconnects (#205).
    fn check_quiet(&mut self, now: Instant) {
        let mut lines = Vec::new();
        for (room, feed) in self.rooms.iter_mut() {
            if feed.agents.is_empty() {
                continue;
            }
            // Only what was heard while this room was followed: a session last seen before
            // Connect, or before a reconnect, is not known to be idle now.
            let seen: Vec<Seen> = feed
                .agents
                .iter()
                .filter_map(|id| self.presence.get(id).copied())
                .filter(|entry| entry.at >= feed.connected_at)
                .collect();
            // An agent the event stream has not spoken of since it was followed may be deep in
            // a tool call that began before: unknown, so not idle, until its first event.
            let unknown = seen.len() < feed.agents.len();
            let working = unknown || seen.iter().any(|entry| entry.busy && now.saturating_duration_since(entry.at) < BUSY_STALE);
            let last = seen.iter().map(|entry| entry.at).fold(feed.connected_at, Instant::max);
            let is_quiet = !working && now.saturating_duration_since(last) >= QUIET_AFTER;
            if is_quiet && !feed.quiet_said {
                feed.quiet_said = true;
                lines.push(ToChild::Quiet { room: room.clone() });
            } else if !is_quiet && feed.quiet_said {
                feed.quiet_said = false;
                lines.push(ToChild::QuietOver { room: room.clone() });
            }
        }
        for line in lines {
            self.send(&line);
        }
    }

    /// Take lines into a connected room: each is journalled before it can be handed on, and
    /// none is taken past the room's budget. Each comes with the seq it accounts for through (a
    /// gap notice for the seqs it counts). Taken one record at a time: what the journal took is
    /// taken in even when a later record is refused, so a retry is computed from what the
    /// journal holds and never says another gap or loss at a seq already written (#199 r7).
    fn take_in(&mut self, room: &str, lines: Vec<(ToChild, journal::Record, u64)>, force: bool) -> Forwarded {
        let (owed, owed_bytes, cap) = (self.owed_in(room), self.owed_bytes_in(room), self.cap());
        let cap_bytes = if self.cap_bytes == 0 { ROOM_BUDGET_BYTES } else { self.cap_bytes };
        let Some(feed) = self.rooms.get(room) else {
            return Forwarded::Ignored;
        };
        let bytes: usize = lines.iter().map(|(line, ..)| line_bytes(line)).sum();
        if !force && owed > 0 && (owed + lines.len() > cap || owed_bytes + bytes > cap_bytes) {
            return Forwarded::Full;
        }
        let (journal, id) = (feed.journal.clone(), feed.id);
        let mut taken = Forwarded::Taken;
        let mut any = false;
        for (line, mut record, through) in lines {
            // A notice that accounts for seqs past its own says how far, so a relaunch resumes
            // past them and never counts them again (#199 r9).
            if let journal::Record::Line { seq, through: reach, .. } | journal::Record::Loss { seq, through: reach, .. } = &mut record {
                if through > *seq && reach.is_none() {
                    *reach = Some(through);
                }
            }
            if let Some(journal) = &journal {
                if !self.write_now(room, journal, &record) {
                    taken = Forwarded::Blocked;
                    break;
                }
            }
            let Some(feed) = self.rooms.get_mut(room) else {
                return Forwarded::Ignored;
            };
            feed.last_seq = feed.last_seq.max(line_seq(&line));
            feed.skip = feed.skip.max(through);
            feed.bytes += line_bytes(&line);
            feed.unacked.push_back(line);
            any = true;
        }
        if taken == Forwarded::Taken {
            self.journal_errors.remove(room);
        }
        if any {
            self.queue_feed(room, id);
        }
        taken
    }

    /// Forward one room line, in seq order, once. Nothing is taken for a room not connected.
    fn forward(&mut self, line: ToChild) -> Forwarded {
        let (room, seq) = match &line {
            ToChild::Message { room, seq, .. } => (room.clone(), *seq),
            _ => return Forwarded::Ignored,
        };
        let Some(feed) = self.rooms.get(&room) else {
            return Forwarded::Ignored;
        };
        let base = feed.seen_through();
        if seq <= base {
            return Forwarded::Ignored;
        }
        // The relay is handed every seq but its own, and it never posts; so a jump is what
        // the room dropped before it could be read. Said once, at the first missing seq —
        // which no message will ever carry — rather than skipped in silence.
        let mut lines = Vec::new();
        if base > 0 && seq > base + 1 {
            let missed = seq - base - 1;
            lines.push((notice(&room, base + 1, format!("{missed} line{} went by unfollowed", plural(missed))), seq - 1));
        }
        lines.push((line, seq));
        let lines = lines.into_iter().filter_map(|(line, through)| line_record(&line).map(|record| (line, record, through))).collect();
        self.take_in(&room, lines, false)
    }

    /// The bridge's first frame on every open (`event: dropped`): where the relay joined, and
    /// how far the room has dropped lines owed to it. A resume gap below the join is said as
    /// unfollowed, a drop past it as dropped; history before the first join is never said (I4).
    fn on_dropped(&mut self, room: &str, dropped_through: u64, relay_from: u64) -> Forwarded {
        let Some(feed) = self.rooms.get_mut(room) else {
            return Forwarded::Ignored;
        };
        feed.floor = feed.floor.max(relay_from);
        let last = feed.seen_through();
        let mut lines = Vec::new();
        if last > 0 && relay_from > last {
            let missed = relay_from - last;
            lines.push((notice(room, last + 1, format!("{missed} line{} went by unfollowed", plural(missed))), relay_from));
        }
        let mut through = last.max(relay_from);
        if dropped_through > through {
            let lost = dropped_through - through;
            lines.push((notice(room, through + 1, format!("{lost} line{} the room dropped", plural(lost))), dropped_through));
            through = dropped_through;
        }
        if lines.is_empty() {
            feed.skip = feed.skip.max(through);
            return Forwarded::Taken;
        }
        let lines = lines.into_iter().filter_map(|(line, through)| line_record(&line).map(|record| (line, record, through))).collect();
        self.take_in(room, lines, false)
    }

    /// At quit: what the bridge still held unread for the relay dies with it, so it is counted
    /// into the room's journal as one `loss`, said at the next launch (I21, C2). With no answer
    /// from the bridge now, the count is its last answer's, said as "at least", or said as
    /// unknown: never claimed complete. A loss the journal cannot take is still handed to a
    /// running child, and the refusal is shown.
    fn lose_unread(&mut self, room: &str, room_seq: Option<u64>) {
        let Some(feed) = self.rooms.get(room) else {
            return;
        };
        let through = feed.seen_through().max(feed.floor);
        // `reach`: the last seq this loss accounts for, so a relaunch never counts it again.
        let (n, label, reach) = match room_seq {
            Some(seq) if seq <= through => return,
            Some(seq) => (seq - through, UNREAD_AT_QUIT, seq),
            None if feed.bridge_seq > through => (feed.bridge_seq - through, UNREAD_AT_QUIT_AT_LEAST, feed.bridge_seq),
            None => (0, UNREAD_AT_QUIT_UNKNOWN, through + 1),
        };
        let seq = through + 1;
        let created_at = feed.created_at;
        let line = notice(room, seq, loss_text(n, label));
        let record = journal::Record::Loss { seq, n, label: label.to_string(), through: (reach > seq).then_some(reach) };
        // A write the disk refuses once may land a moment later: tried again within the quit's
        // grace. A failed try leaves no partial record (`File::append`), so a later success is
        // the one record. Past that, the separate fallback file holds it for the next launch.
        let mut taken = Forwarded::Blocked;
        for attempt in 0..QUIT_LOSS_TRIES {
            if attempt > 0 {
                thread::sleep(QUIT_LOSS_RETRY);
            }
            taken = self.take_in(room, vec![(line.clone(), record.clone(), reach)], true);
            if taken != Forwarded::Blocked {
                break;
            }
        }
        if taken != Forwarded::Blocked {
            return;
        }
        // The journal refused it through the quit's grace: the fallback file holds it for the
        // next launch, and it waits in the journal's queue, its line not handed on, so the
        // close queued after it can never be journalled or sent ahead of it.
        let (Some(file), Some(at), Some(feed)) = (self.rooms.get(room).and_then(|feed| feed.journal.clone()), created_at, self.rooms.get(room).map(|feed| feed.id)) else {
            return;
        };
        match self.journal_dir.as_ref().map(|dir| dir.write_loss(room, at, &record)) {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                self.journal_blocked(room, error);
                self.mark_loss(room, at, &record);
            }
            None => self.mark_loss(room, at, &record),
        }
        self.pending.push_back(Pending { room: room.to_string(), file, record, then: Then::LossLanded { room: room.to_string(), at, feed, line } });
    }

    /// The journal and its fallback file both refused this quit's loss: the Keychain keeps it
    /// for the next launch. A record that could not be read is never written over.
    fn mark_loss(&mut self, room: &str, at: u64, record: &journal::Record) {
        let Some(store) = self.losses.clone() else {
            return;
        };
        let marks = match &mut self.marks.0 {
            Ok(marks) => marks,
            Err(why) => {
                let why = format!("the Keychain's record of lost lines could not be read ({why}), so this loss is not kept either");
                self.journal_blocked(room, why);
                return;
            }
        };
        marks.marks.retain(|mark| !(mark.room == room && mark.at == at));
        marks.marks.push(LossMark { room: room.to_string(), at, record: record.clone() });
        while marks.marks.len() > LOSS_MARKS_MAX {
            let oldest = marks.marks.remove(0);
            marks.overflow_instances += 1;
            marks.overflow_lines += lost_lines(&oldest.record);
        }
        let bytes = serde_json::to_vec(&*marks).unwrap_or_default();
        if let Err(why) = store.write(&bytes) {
            self.journal_blocked(room, format!("the Keychain refused it too ({why})"));
        }
    }

    fn mark_of(&self, room: &str, at: u64) -> Option<journal::Record> {
        let marks = self.marks.0.as_ref().ok()?;
        marks.marks.iter().find(|mark| mark.room == room && mark.at == at).map(|mark| mark.record.clone())
    }

    /// The loss is in a synced journal: the Keychain lets it go. A delete that fails leaves it for
    /// the next launch, which finds it in the journal and lets it go then, without saying it twice.
    fn drop_mark(&mut self, room: &str, at: u64) {
        let (Some(store), Ok(marks)) = (self.losses.clone(), &mut self.marks.0) else {
            return;
        };
        let before = marks.marks.len();
        marks.marks.retain(|mark| !(mark.room == room && mark.at == at));
        if marks.marks.len() == before {
            return;
        }
        let _ = if *marks == LossMarks::default() { store.delete() } else { store.write(&serde_json::to_vec(&*marks).unwrap_or_default()) };
        self.journal_errors.remove(&format!("loss:{room}@{at}"));
    }

    /// After recovery: every loss the Keychain keeps that no journal took up is shown, and kept
    /// shown until Remove — as is a record that could not be read.
    fn show_marks(&mut self) {
        let shown: Vec<(String, String)> = match &self.marks.0 {
            Err(why) => vec![("loss:keychain".to_string(), format!("Lines may have been lost at an earlier quit: the Keychain's record of them could not be read ({why})."))],
            Ok(marks) => {
                let mut shown: Vec<(String, String)> = marks
                    .marks
                    .iter()
                    .filter(|mark| !self.progress.contains_key(&(mark.room.clone(), mark.at)))
                    .map(|mark| (format!("loss:{}@{}", mark.room, mark.at), format!("At an earlier quit, {} line{} of {} never reached Discord and could not be recorded in its post.", lost_lines(&mark.record), plural(lost_lines(&mark.record)), mark.room)))
                    .collect();
                if marks.overflow_instances > 0 {
                    shown.push(("loss:more".to_string(), format!("At earlier quits, {} more line{} in {} more room{} never reached Discord.", marks.overflow_lines, plural(marks.overflow_lines), marks.overflow_instances, plural(marks.overflow_instances))));
                }
                shown
            }
        };
        for (key, message) in shown {
            self.journal_errors.insert(key, DiscordError { code: LOSS_UNRECORDED.to_string(), message, forum_id: None });
        }
    }

    fn rooms_changed(&self) {
        if let Some(on_rooms) = &self.on_rooms {
            on_rooms(self.rooms.keys().cloned().collect());
        }
    }

    fn disconnect(&mut self, room: &str, reason: DisconnectReason) -> bool {
        let Some(mut feed) = self.rooms.remove(room) else {
            if reason == DisconnectReason::Closed {
                self.resume.remove(room);
            }
            return false;
        };
        self.rooms_changed();
        match reason {
            DisconnectReason::Disconnected => {
                self.resume.insert(room.to_string(), (feed.created_at, feed.last_seq, feed.seen_through()));
            }
            DisconnectReason::Closed | DisconnectReason::Ended => {
                self.resume.remove(room);
            }
        }
        // A connection with nothing to say, let go while the last close of the same instance
        // and reason is still owed, adds no second close: the child is told the same close
        // again (the post it reopened is closed), and nothing is kept or journalled. Empty
        // Disconnect/Connect cycles while Discord is down stay one batch (d19). That close
        // stands in for this connection's own, so it is told only when nothing of the file
        // still waits for the journal — a quit's loss for this connection above all; otherwise
        // the connection is kept and closed behind what waits, as any other (#199 r6b).
        if feed.unacked.is_empty() && feed.power.is_empty() && !self.waiting(feed.journal.as_ref()) {
            let owed = self.draining.get(room).and_then(|batches| batches.last()).filter(|(last, last_reason)| {
                last.close_pending && last.close_durable && last.created_at == feed.created_at && *last_reason == reason
            });
            if let Some(id) = owed.and_then(|(last, _)| last.close_id.clone()) {
                self.send(&ToChild::Disconnect { room: room.to_string(), reason, id });
                return true;
            }
        }
        // Kept until Discord has taken its lines and the child has said this close is done,
        // so a child that dies before closing the post is followed by one that does (#199 I12).
        // The close is journalled before the child can be told of it.
        let id = close_id();
        feed.close_pending = true;
        feed.close_id = Some(id.clone());
        let (journal, at, feed_id) = (feed.journal.clone(), feed.last_seq, feed.id);
        self.draining.entry(room.to_string()).or_default().push((feed, reason));
        self.record(room, journal, journal::Record::Close { id, reason, at }, Then::CloseLanded { room: room.to_string(), feed: feed_id });
        true
    }

    /// Every feed of one room instance, followed or let go.
    fn instance_feeds(&mut self, room: &str, created_at: u64) -> Vec<&mut RoomFeed> {
        let draining = self.draining.get_mut(room).into_iter().flat_map(|batches| batches.iter_mut().map(|(feed, _)| feed));
        self.rooms.get_mut(room).into_iter().chain(draining).filter(|feed| feed.created_at == Some(created_at)).collect()
    }

    /// Discord accepted every line of this room instance up to `seq`. An ACK naming another
    /// instance — a late one for a code's earlier room — or none is not this room's, and none
    /// reaches past what was forwarded.
    fn ack(&mut self, room: &str, seq: u64, created_at: Option<u64>, msg_id: Option<String>) {
        let Some(at) = created_at else {
            return;
        };
        let mut journal = None;
        let mut through = 0;
        for feed in self.instance_feeds(room, at) {
            let seq = seq.min(feed.last_seq);
            through = through.max(seq);
            feed.acked = feed.acked.max(seq);
            while feed.unacked.front().is_some_and(|held| line_seq(held) <= seq) {
                if let Some(line) = feed.unacked.pop_front() {
                    feed.bytes = feed.bytes.saturating_sub(line_bytes(&line));
                }
            }
            journal = journal.or_else(|| feed.journal.clone());
        }
        let key = (room.to_string(), at);
        let (acked, last_msg_id) = self.progress.get(&key).cloned().unwrap_or_default();
        // A dedupe ACK (`msgId` null) moves the watermark, never the anchor: its record carries
        // no id, so the anchor stays paired with the seq that gave it (AUDIT-C).
        if through > acked || (through == acked && through > 0 && msg_id.is_some() && msg_id != last_msg_id) {
            // An ACK clamped to what was forwarded carries no id: an id stays paired with the
            // seq it came with.
            let msg = msg_id.clone().filter(|_| through == seq);
            self.record(room, journal.clone(), journal::Record::Ack { seq: through, msg }, Then::Nothing);
            journal::point("ack_written");
            self.progress.insert(key, (through, msg_id.or(last_msg_id)));
        }
        self.settle(room, at, journal);
    }

    /// The child closed this room instance's post for the close `id`. Any other id, or one
    /// already closed, changes nothing.
    fn closed(&mut self, room: &str, created_at: Option<u64>, id: Option<String>) {
        let (Some(at), Some(id)) = (created_at, id) else {
            return;
        };
        let Some(batches) = self.draining.get_mut(room) else {
            return;
        };
        let Some((feed, _)) = batches.iter_mut().find(|(feed, _)| {
            feed.close_pending && feed.close_durable && !feed.close_acking && feed.created_at == Some(at) && feed.close_id.as_deref() == Some(id.as_str())
        }) else {
            return;
        };
        feed.close_acking = true;
        let (journal, feed_id) = (feed.journal.clone(), feed.id);
        self.record(room, journal, journal::Record::Closeack { id }, Then::CloseAcked { room: room.to_string(), at, feed: feed_id });
    }

    /// The one way a record reaches a journal when its effect can wait: it is written behind
    /// whatever this file still has pending, and its effect runs only once it is in. A refused
    /// write stays pending with the same record — the same close id — and is retried.
    fn record(&mut self, room: &str, file: Option<Arc<journal::File>>, record: journal::Record, then: Then) {
        match file {
            Some(file) => {
                self.pending.push_back(Pending { room: room.to_string(), file, record, then });
                self.flush_pending();
            }
            None => self.then(then),
        }
    }

    /// The same rule for a record whose item the caller still holds (a line the bridge will
    /// send again, a Connect): written now, behind nothing pending, or refused.
    fn write_now(&mut self, room: &str, file: &Arc<journal::File>, record: &journal::Record) -> bool {
        if self.waiting(Some(file)) {
            self.journal_blocked(room, "earlier records of this room are still waiting for the journal");
            return false;
        }
        match append_once(file, record) {
            Ok(()) => true,
            Err(error) => {
                self.journal_blocked(room, error);
                false
            }
        }
    }

    /// Whether any record of this file still waits for the journal: what it authorises has
    /// not happened, so nothing that must come after it may happen either.
    fn waiting(&self, file: Option<&Arc<journal::File>>) -> bool {
        file.is_some_and(|file| self.pending.iter().any(|pending| Arc::ptr_eq(&pending.file, file)))
    }

    /// Try every pending record, oldest first per file; a file stops at its first refusal.
    fn flush_pending(&mut self) {
        if self.flushing {
            return;
        }
        self.flushing = true;
        let mut refused: Vec<Arc<journal::File>> = Vec::new();
        let mut index = 0;
        while index < self.pending.len() {
            if refused.iter().any(|file| Arc::ptr_eq(file, &self.pending[index].file)) {
                index += 1;
                continue;
            }
            let written = {
                let pending = &self.pending[index];
                // A loss is synced before its fallback may go; anything else is in once
                // write(2) returns (C1).
                match &pending.record {
                    journal::Record::Loss { .. } => append_once(&pending.file, &pending.record).and_then(|()| {
                        journal::point("merge_appended");
                        pending.file.sync()
                    }),
                    record => append_once(&pending.file, record),
                }
            };
            match written {
                Ok(()) => {
                    if let Some(pending) = self.pending.remove(index) {
                        self.then(pending.then);
                    }
                }
                Err(error) => {
                    let (room, file) = (self.pending[index].room.clone(), Arc::clone(&self.pending[index].file));
                    self.journal_blocked(&room, error);
                    journal::point("record_refused");
                    refused.push(file);
                    index += 1;
                }
            }
        }
        self.flushing = false;
    }

    /// What a record authorised, now that it is in.
    fn then(&mut self, then: Then) {
        match then {
            Then::Nothing => {}
            Then::CloseLanded { room, feed } => {
                let Some((feed, reason)) = self.draining.get_mut(&room).and_then(|batches| batches.iter_mut().find(|(entry, _)| entry.id == feed)) else {
                    return;
                };
                feed.close_durable = true;
                journal::point("close_landed");
                if let (true, Some(id)) = (feed.close_pending, feed.close_id.clone()) {
                    let reason = *reason;
                    self.send(&ToChild::Disconnect { room, reason, id });
                }
            }
            Then::CloseAcked { room, at, feed } => {
                let found = self.draining.get_mut(&room).and_then(|batches| batches.iter_mut().find(|(entry, _)| entry.id == feed));
                let Some((feed, _)) = found else {
                    return;
                };
                feed.close_pending = false;
                let journal = feed.journal.clone();
                self.settle(&room, at, journal);
            }
            Then::LossLanded { room, at, feed, line } => {
                journal::point("merge_synced");
                if let Some(dir) = &self.journal_dir {
                    dir.drop_loss(&room, at);
                }
                self.drop_mark(&room, at);
                let draining = self.draining.get_mut(&room).into_iter().flat_map(|batches| batches.iter_mut().map(|(entry, _)| entry));
                let target = self.rooms.get_mut(&room).into_iter().chain(draining).find(|entry| entry.id == feed);
                if let Some(entry) = target {
                    let seq = line_seq(&line);
                    entry.bytes += line_bytes(&line);
                    entry.last_seq = entry.last_seq.max(seq);
                    entry.unacked.push_back(line);
                    let id = entry.id;
                    self.queue_feed(&room, id);
                }
            }
        }
    }

    /// The Mac is going to sleep (#318): each followed room is told once. A second notice before
    /// the wake adds nothing. Whether a 💤 is late is decided when it is handed (`let_go`).
    fn will_sleep(&mut self, now: u64, cycle: u64) {
        if self.asleep.is_some() {
            return;
        }
        let told: Vec<(String, Option<u64>)> = self.rooms.iter().map(|(room, feed)| (room.clone(), feed.created_at)).collect();
        self.asleep = Some((now, told.clone()));
        for (room, _) in told {
            self.say_power(&room, journal::PowerKind::Sleep, now, None, cycle);
        }
    }

    /// The Mac is back: a sleep notice Discord has not taken goes again marked delayed, and each
    /// room instance told of the sleep and still followed is told how long it slept. A wake with
    /// no sleep before it says nothing.
    fn has_powered_on(&mut self, now: u64) {
        let Some((since, told)) = self.asleep.take() else {
            return;
        };
        let mut late = Vec::new();
        let draining = self.draining.iter_mut().flat_map(|(room, batches)| batches.iter_mut().map(move |(feed, _)| (room, feed)));
        for (room, feed) in self.rooms.iter_mut().chain(draining) {
            for note in feed.power.iter_mut().filter(|note| note.power.kind == journal::PowerKind::Sleep && !note.delayed) {
                note.delayed = true;
                note.handed = false;
                late.push((room.clone(), feed.id));
            }
        }
        for (room, feed) in late {
            self.queue_feed(&room, feed);
        }
        let asleep = now.saturating_sub(since);
        for (room, created_at) in told {
            if self.rooms.get(&room).is_some_and(|feed| feed.created_at == created_at) {
                self.say_power(&room, journal::PowerKind::Wake, now, Some(asleep), 0);
            }
        }
    }

    /// A notice is handed at once and journalled behind whatever the file still has pending: a
    /// journal that refuses it (shown as `journal_blocked`) does not keep it from Discord, and a
    /// `powered` for it is written only after it, so the file never names a notice it lacks. A
    /// quit before the journal or Discord has taken it loses it.
    fn say_power(&mut self, room: &str, kind: journal::PowerKind, at: u64, asleep: Option<u64>, cycle: u64) {
        let Some(feed) = self.rooms.get_mut(room) else {
            return;
        };
        let power = journal::Power { id: close_id(), kind, at, after: feed.last_seq, asleep };
        let (journal, id) = (feed.journal.clone(), feed.id);
        let record = power.record();
        feed.power.push(PowerNote { power, delayed: false, cycle, handed: false });
        self.queue_feed(room, id);
        self.record(room, journal, record, Then::Nothing);
    }

    /// Discord took this notice of this room instance: journalled, then let go. Any other id,
    /// or one already taken, changes nothing.
    fn powered(&mut self, room: &str, created_at: Option<u64>, id: &str) {
        let Some(at) = created_at else {
            return;
        };
        let mut journal = None;
        let mut found = false;
        for feed in self.instance_feeds(room, at) {
            let before = feed.power.len();
            feed.power.retain(|note| note.power.id != id);
            if feed.power.len() < before {
                found = true;
                journal = journal.or_else(|| feed.journal.clone());
            }
        }
        if !found {
            return;
        }
        self.record(room, journal.clone(), journal::Record::Powered { id: id.to_string() }, Then::Nothing);
        self.settle(room, at, journal);
    }

    /// Whether a sleep is still worth waiting for: Discord is up and has not taken every 💤.
    fn sleep_owed(&self) -> bool {
        self.ready && self.sleep_unsaid()
    }

    /// A followed room's sleep notice Discord has not taken.
    fn sleep_unsaid(&self) -> bool {
        let is_sleep = |power: &journal::Power| power.kind == journal::PowerKind::Sleep;
        self.rooms.values().any(|feed| feed.power.iter().any(|note| is_sleep(&note.power)))
    }

    /// After an ACK or a close: let go of what is done; a room instance with nothing left
    /// followed or draining has its journal synced and deleted, which may make room for a
    /// parked one; one that grew past its size is compacted.
    fn settle(&mut self, room: &str, at: u64, journal: Option<Arc<journal::File>>) {
        self.flush_pending();
        if let Some(batches) = self.draining.get_mut(room) {
            batches.retain(|(feed, _)| !feed.done());
            if batches.is_empty() {
                self.draining.remove(room);
            }
        }
        let Some(file) = journal else {
            return;
        };
        if self.instance_feeds(room, at).is_empty() && !self.waiting(Some(&file)) {
            let finished = file.sync().and_then(|()| file.finish());
            if let Err(error) = finished {
                self.journal_blocked(room, error);
            }
            self.progress.remove(&(room.to_string(), at));
            self.refill();
            return;
        }
        let over = if self.compact_over == 0 { JOURNAL_COMPACT_FACTOR * ROOM_BUDGET_BYTES as u64 } else { self.compact_over };
        if file.size() > over {
            if let Err(error) = file.compact() {
                self.journal_blocked(room, error);
            }
        }
        // An ACK frees room in the window as a finished journal does.
        self.refill();
    }

    /// Sync every journal: before quitting, and before the bridge is told a position (I1).
    fn sync_all(&mut self) {
        self.flush_pending();
        let mut files: Vec<(String, Arc<journal::File>)> = Vec::new();
        let draining = self.draining.iter().flat_map(|(room, batches)| batches.iter().map(move |(feed, _)| (room, feed)));
        for (room, feed) in self.rooms.iter().chain(draining) {
            if let Some(file) = &feed.journal {
                if !files.iter().any(|(_, held)| Arc::ptr_eq(held, file)) {
                    files.push((room.clone(), Arc::clone(file)));
                }
            }
        }
        for (room, file) in files {
            if let Err(error) = file.sync() {
                self.journal_blocked(&room, error);
            }
        }
    }

    /// Remove: nothing will deliver these later, so every journal goes, parked ones included.
    fn discard_journals(&mut self) {
        self.pending.clear();
        let draining = self.draining.values().flatten().map(|(feed, _)| feed);
        let files: Vec<Arc<journal::File>> = self.rooms.values().chain(draining).filter_map(|feed| feed.journal.clone()).collect();
        let mut seen: Vec<Arc<journal::File>> = Vec::new();
        for file in files {
            if !seen.iter().any(|held| Arc::ptr_eq(held, &file)) {
                let _ = file.finish();
                seen.push(file);
            }
        }
        self.progress.clear();
        if let Some(dir) = &self.journal_dir {
            for name in self.parked.drain(..) {
                let _ = dir.discard(&name);
            }
            for name in std::mem::take(&mut self.refused) {
                let _ = dir.discard(&name);
                self.journal_errors.remove(&name);
            }
        }
    }

    fn refuse(&mut self, corrupt: journal::Corrupt) {
        if !corrupt.name.is_empty() && !self.refused.contains(&corrupt.name) {
            self.refused.push(corrupt.name.clone());
        }
        let at = if corrupt.line == 0 { String::new() } else { format!(" at line {}", corrupt.line) };
        self.journal_errors.insert(
            corrupt.name.clone(),
            DiscordError {
                code: JOURNAL_CORRUPT.to_string(),
                message: format!("The relay journal {} is not replayed: {}{at}. It is left as it is", corrupt.name, corrupt.why),
                forum_id: None,
            },
        );
    }

    /// Journals left by earlier launches, by name, oldest first. Only what the window holds is
    /// opened and read; the rest stay names until there is room (d26).
    fn recover(&mut self, names: Vec<String>) {
        self.parked.extend(names);
        self.refill();
    }

    /// Open and read one journal by name, and load it.
    fn load(&mut self, name: &str) {
        let Some(dir) = self.journal_dir.as_ref() else {
            return;
        };
        match dir.recover_one(name) {
            Ok(Some(recovered)) => self.install(recovered.parsed, Arc::new(recovered.file)),
            Ok(None) => {}
            Err(corrupt) => self.refuse(corrupt),
        }
    }

    /// Load parked journals, oldest first, while what is loaded — lines and closes still
    /// owed alike — is below the window. A close-only journal takes room too.
    fn refill(&mut self) {
        let window = if self.window == 0 { LAUNCH_WINDOW } else { self.window };
        while !self.parked.is_empty() {
            let loaded: usize = self.owed(true).values().sum();
            if loaded >= window {
                return;
            }
            if let Some(name) = self.parked.pop_front() {
                self.load(&name);
            }
        }
    }

    /// One recovered journal's batches into `draining`, each with its close: a tail the app
    /// ended under gets an `Ended` close, recorded behind anything still pending for it.
    fn install(&mut self, mut parsed: journal::Parsed, file: Arc<journal::File>) {
        let room = parsed.code.clone();
        let loss = match self.merge_loss(&mut parsed, &file) {
            Ok(loss) => loss,
            Err(corrupt) => {
                // Not replayed and not closed: a close now would say the room ended with its
                // loss unsaid. Both files stay as they are, shown, until Remove.
                self.refuse(corrupt);
                self.refuse(journal::Corrupt { name: journal::file_name(&parsed.code, parsed.created_at), line: 0, why: "its quit's loss record is unreadable".to_string() });
                return;
            }
        };
        self.progress.insert((room.clone(), parsed.created_at), (parsed.acked, parsed.last_msg_id.clone()));
        let tail = parsed.batches.len().saturating_sub(1);
        for (index, batch) in parsed.batches.into_iter().enumerate() {
            self.next_feed += 1;
            let last = batch.items.iter().map(journal::Item::seq).max().unwrap_or(0).max(batch.close.as_ref().map_or(0, |close| close.at));
            let mut feed = RoomFeed::new(self.next_feed, parsed.members.clone(), Some(parsed.created_at), last, Some(Arc::clone(&file)));
            feed.acked = parsed.acked;
            // A sleep notice still owed after a relaunch was not said before its sleep.
            feed.power = batch.powers.into_iter().map(|power| PowerNote { delayed: power.kind == journal::PowerKind::Sleep, cycle: 0, power, handed: false }).collect();
            for item in batch.items {
                let line = item_line(&room, item);
                feed.bytes += line_bytes(&line);
                feed.unacked.push_back(line);
            }
            let (id, reason, journalled) = match batch.close {
                Some(close) => {
                    feed.close_pending = !close.acked;
                    feed.close_durable = true;
                    (close.id, close.reason, true)
                }
                None => {
                    feed.close_pending = true;
                    (close_id(), DisconnectReason::Ended, false)
                }
            };
            feed.close_id = Some(id.clone());
            let connect = self.connect_line(&room, &feed, true);
            let (feed_id, pending) = (feed.id, feed.close_pending);
            self.draining.entry(room.clone()).or_default().push((feed, reason));
            if self.channel.is_some() {
                self.send(&connect);
                self.queue_feed(&room, feed_id);
            }
            // The fallback's loss goes into the journal first, its line handed on once it is
            // in; the tail's close is recorded behind it.
            if index == tail {
                if let Some((record, line)) = loss.clone() {
                    let at = parsed.created_at;
                    self.pending.push_back(Pending { room: room.clone(), file: Arc::clone(&file), record, then: Then::LossLanded { room: room.clone(), at, feed: feed_id, line } });
                }
            }
            if journalled {
                if pending {
                    self.send(&ToChild::Disconnect { room: room.clone(), reason, id });
                }
            } else {
                self.record(&room, Some(Arc::clone(&file)), journal::Record::Close { id, reason, at: last }, Then::CloseLanded { room: room.clone(), feed: feed_id });
            }
        }
    }

    /// A quit's loss record left in the fallback file belongs in the journal's open tail, before
    /// the tail's close. Answers it, with its line, when it is still to be written; a fallback
    /// already in the journal (a merge that crashed before the unlink) is let go.
    fn merge_loss(&mut self, parsed: &mut journal::Parsed, file: &journal::File) -> Result<Option<(journal::Record, ToChild)>, journal::Corrupt> {
        let Some(dir) = self.journal_dir.as_ref() else {
            return Ok(None);
        };
        let from_file = dir.read_loss(&parsed.code, parsed.created_at)?;
        let Some(record) = from_file.or_else(|| self.mark_of(&parsed.code, parsed.created_at)) else {
            return Ok(None);
        };
        let journal::Record::Loss { seq, n, label, through } = record.clone() else {
            return Ok(None);
        };
        let (code, at) = (parsed.code.clone(), parsed.created_at);
        let loss = journal::Item::Loss { seq, n, label, through };
        let refused = |why: &str| journal::Corrupt { name: format!("{code}@{at}.loss"), line: 1, why: why.to_string() };
        if seq <= parsed.last_seq {
            let present = seq <= parsed.acked || parsed.batches.iter().any(|batch| batch.items.contains(&loss));
            if !present {
                return Err(refused("its seq is one the journal already holds, with other content"));
            }
            // The journal's copy may sit in bytes the life that wrote it never synced: the
            // fallback goes only once this life has synced them, and stays for the next launch
            // otherwise (#199 r9).
            if file.sync().is_ok() {
                dir.drop_loss(&code, at);
                self.drop_mark(&code, at);
            }
            return Ok(None);
        }
        // After the last close (acknowledged or not) it starts a tail of its own.
        if parsed.batches.last().is_none_or(|batch| batch.close.is_some()) {
            parsed.batches.push(journal::Batch { items: Vec::new(), powers: Vec::new(), close: None });
        }
        Ok(Some((record, item_line(&code, loss))))
    }

    /// Lines handed to the child that Discord has not taken, followed or draining — a close not
    /// yet said counts as its closing line, since waiting for Discord means waiting for it too.
    fn undelivered(&self) -> BTreeMap<String, usize> {
        self.owed(true)
    }

    /// The room's own lines alone: what Remove says it could not send.
    fn undelivered_messages(&self) -> BTreeMap<String, usize> {
        self.owed(false)
    }

    fn owed(&self, closes: bool) -> BTreeMap<String, usize> {
        let mut out: BTreeMap<String, usize> = BTreeMap::new();
        let draining = self.draining.iter().flat_map(|(room, batches)| batches.iter().map(move |(feed, _)| (room, feed)));
        for (room, feed) in self.rooms.iter().chain(draining) {
            let owed = if closes { feed.owed() } else { feed.unacked.len() };
            if owed > 0 {
                *out.entry(room.clone()).or_default() += owed;
            }
        }
        out
    }

    /// Which lines Discord has not taken, per room, as seq ranges and senders (#199 I21).
    fn undelivered_lines(&self) -> BTreeMap<String, String> {
        let mut held: BTreeMap<String, Vec<&ToChild>> = BTreeMap::new();
        let draining = self.draining.iter().flat_map(|(room, batches)| batches.iter().map(move |(feed, _)| (room, feed)));
        for (room, feed) in self.rooms.iter().chain(draining) {
            held.entry(room.clone()).or_default().extend(feed.unacked.iter());
        }
        held.into_iter().filter_map(|(room, lines)| not_relayed(lines).map(|text| (room, text))).collect()
    }

    /// How many of a connected room's lines wait for Discord; `None` once it is not connected.
    #[cfg(test)]
    fn backlog(&self, room: &str) -> Option<usize> {
        self.rooms.get(room).map(|feed| feed.unacked.len())
    }

    /// Every line one room code holds in memory, followed and draining: the one budget (I14).
    fn owed_in(&self, room: &str) -> usize {
        let draining: usize = self.draining.get(room).map_or(0, |batches| batches.iter().map(|(feed, _)| feed.unacked.len()).sum());
        self.rooms.get(room).map_or(0, |feed| feed.unacked.len()) + draining
    }

    fn owed_bytes_in(&self, room: &str) -> usize {
        let draining: usize = self.draining.get(room).map_or(0, |batches| batches.iter().map(|(feed, _)| feed.bytes).sum());
        self.rooms.get(room).map_or(0, |feed| feed.bytes) + draining
    }

    fn cap(&self) -> usize {
        if self.cap == 0 { UNACKED_CAP } else { self.cap }
    }

    fn pairing_code(&self) -> Option<String> {
        self.pairing.as_ref().filter(|pairing| pairing.at.elapsed() < PAIRING_TTL).map(|pairing| pairing.code.clone())
    }

    /// Forget everything the last child said about Discord: its token changed, it failed for
    /// good, or it is gone. Nothing it said holds for the next one until that one is ready.
    fn forget_child(&mut self) {
        self.ready = false;
        self.bot = None;
        self.application_id = None;
        self.forums.clear();
        self.pairing = None;
        self.room_errors.clear();
        self.commands_error = None;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── what this side depends on, injectable for the tests ──

/// Where the bot token is kept: the Keychain, or a fake in the tests.
pub(crate) trait TokenStore: Send + Sync {
    /// `Ok(None)` only when nothing is saved; a value macOS would not hand over is `Err` (#288).
    fn read(&self) -> Result<Option<BotToken>, String>;
    fn write(&self, token: &BotToken) -> Result<(), String>;
    fn delete(&self) -> Result<(), String>;
}

/// The non-secret settings: the forum picked and the paired owner.
pub(crate) trait SettingsStore: Send + Sync {
    fn get(&self, key: &str) -> Option<serde_json::Value>;
    /// Every change in one write, or none of them.
    fn set(&self, changes: &[(&str, Option<serde_json::Value>)]) -> Result<(), String>;
}

fn text(value: Option<serde_json::Value>) -> Option<String> {
    value.and_then(|value| value.as_str().map(ToOwned::to_owned))
}

/// Where the paired owner is kept: one Keychain item, or a fake in the tests.
/// A quit's loss the journal and its fallback file both refused, kept off that disk path so a
/// relaunch still says it (#282). Bytes only; what they hold is `LossMarks`.
pub(crate) trait LossStore: Send + Sync {
    /// `Ok(None)` only when nothing is kept; one that cannot be read is `Err`.
    fn read(&self) -> Result<Option<Vec<u8>>, String>;
    fn write(&self, value: &[u8]) -> Result<(), String>;
    fn delete(&self) -> Result<(), String>;
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LossMarks {
    marks: Vec<LossMark>,
    /// Losses past `LOSS_MARKS_MAX`, oldest first: counted together, never dropped.
    #[serde(default)]
    overflow_instances: u64,
    #[serde(default)]
    overflow_lines: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LossMark {
    room: String,
    at: u64,
    record: journal::Record,
}

/// The Keychain's losses as this life knows them, or why they could not be read.
#[derive(Debug)]
struct Marks(Result<LossMarks, String>);

impl Default for Marks {
    fn default() -> Self {
        Self(Ok(LossMarks::default()))
    }
}

fn read_marks(store: &dyn LossStore) -> Marks {
    Marks(match store.read() {
        Ok(None) => Ok(LossMarks::default()),
        // Every entry must be a loss: anything else would be passed over by the merge and hidden
        // by the journal it names, so the whole record counts as unreadable (#282 audit).
        Ok(Some(bytes)) => serde_json::from_slice::<LossMarks>(&bytes)
            .ok()
            .filter(|marks| marks.marks.iter().all(|mark| matches!(mark.record, journal::Record::Loss { .. })))
            .ok_or_else(|| "the Keychain's record of lost lines is not one this app wrote".to_string()),
        Err(why) => Err(why),
    })
}

fn lost_lines(record: &journal::Record) -> u64 {
    match record {
        journal::Record::Loss { n, .. } => *n,
        _ => 0,
    }
}

/// The paired owner, read from its store every time, with the last answer held for when the
/// Mac is locked (#325). A locked Mac refuses the Keychain (-25308): the item is there and the
/// held owner stands in. Any other refusal, a record that is not an owner's included, is said
/// as it is. An answer always wins, "nobody" included, so an item deleted or replaced is obeyed
/// at once. A read that began before a write or a delete is not held: it may be the old owner.
const HELD_OWNER_TRIES: usize = 3;

pub(crate) struct HeldOwner {
    store: Arc<dyn OwnerStore>,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    owner: Option<Option<Owner>>,
    /// Moved on by every write and delete, before and after the store is touched.
    generation: u64,
}

impl HeldOwner {
    pub(crate) fn new(store: Arc<dyn OwnerStore>) -> Self {
        Self { store, held: Mutex::new(Held::default()) }
    }
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Forget what is held, so nothing read before this point can be held after it.
    fn forget(&self) {
        let mut held = self.held();
        held.owner = None;
        held.generation += 1;
    }
    fn hold(&self, owner: Option<Owner>) {
        let mut held = self.held();
        held.owner = Some(owner);
        held.generation += 1;
    }
}

impl OwnerStore for HeldOwner {
    fn read(&self) -> Result<Option<Owner>, Refusal> {
        // A read a write or a delete overlapped may be the owner before it: read again, and
        // past a few tries refuse rather than answer with it.
        for _ in 0..HELD_OWNER_TRIES {
            let began = self.held().generation;
            match self.store.read() {
                Ok(read) => {
                    let mut held = self.held();
                    if held.generation == began {
                        held.owner = Some(read.clone());
                        return Ok(read);
                    }
                }
                Err(refusal) if refusal.locked => return self.held().owner.clone().ok_or(refusal),
                Err(refusal) => return Err(refusal),
            }
        }
        Err(Refusal { why: "the paired owner changed while it was read".to_string(), locked: false })
    }
    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String> {
        // Whatever the store now holds is not known if the write failed: read it again then.
        self.forget();
        self.store.write(owner, paired_at)?;
        self.hold(Some(owner.clone()));
        Ok(())
    }
    fn delete(&self) -> Result<(), String> {
        self.forget();
        self.store.delete()?;
        self.hold(None);
        Ok(())
    }
}

/// Why the owner could not be read. `locked` is the Mac's lock alone (-25308), the one refusal
/// a held owner may stand in for (#325).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub why: String,
    pub locked: bool,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

pub(crate) trait OwnerStore: Send + Sync {
    /// `Ok(None)` only when nobody is paired; an unreadable record is `Err` (#288).
    fn read(&self) -> Result<Option<Owner>, Refusal>;
    /// The whole record in one call.
    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String>;
    fn delete(&self) -> Result<(), String>;
}

/// The owner record as stored; one that does not read as one is no owner.
fn owner_from_record(bytes: &[u8]) -> Option<Owner> {
    let record: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let id = record.get("id")?.as_str()?.to_string();
    let username = record.get("username")?.as_str()?.to_string();
    valid_snowflake(&id).then_some(Owner { id, username: Some(username) })
}

/// The owner item as read: none, a record, or what is wrong with it. An item that is there and
/// is not an owner record is said, never read as nobody paired, and is left as it is (#288 audit).
fn owner_record(bytes: Option<Vec<u8>>) -> Result<Option<Owner>, String> {
    match bytes {
        None => Ok(None),
        Some(bytes) => owner_from_record(&bytes).map(Some).ok_or_else(|| "the saved owner is not a valid owner record".to_string()),
    }
}

/// A room's members, and when this room — not its code — was created.
#[derive(Clone, Debug, Default)]
pub(crate) struct Roster {
    pub members: Vec<RoomMember>,
    pub created_at: Option<u64>,
    /// The room's last seq: what the relay has not read is counted from it at quit (I21).
    pub seq: Option<u64>,
}

/// A member as the room shows it.
#[derive(Clone, Debug)]
pub(crate) struct RoomMember {
    pub id: String,
    pub shown: String,
}

#[derive(Debug)]
pub(crate) enum SourceError {
    /// The room has ended.
    Gone,
    /// The relay is no longer in it.
    Removed,
    /// Not reachable just now; try again.
    Unavailable,
}

/// The bridge, as the reader needs it.
pub(crate) trait RoomSource: Send + Sync {
    /// On the app's word: without it the bridge refuses the roster (#344).
    fn members(&self, room: &str, as_id: &str, app_word: &str) -> Result<Roster, SourceError>;
    /// The room's stream after `since`, the last seq this side fully read and queued. The
    /// bridge takes it as the relay's read position, and never goes back before the relay
    /// joined, so 0 means "from when it joined".
    ///
    /// Read as the relay, which the bridge allows only on the app's word (`app_word`) with the
    /// machine token: the relay's position is the room's trim floor, which no member may move.
    fn open(&self, room: &str, as_id: &str, app_word: &str, since: u64) -> Result<Box<dyn Read + Send>, SourceError>;
    /// Tell the bridge Discord holds the room up to `seq`, so the relay's read position — the
    /// room's trim floor — follows Discord within a stream, not only at the next open.
    fn ack(&self, room: &str, as_id: &str, app_word: &str, seq: u64) -> Result<(), SourceError>;
    /// Which bridge is running; a different answer means every room has ended.
    fn generation(&self) -> u64;
    /// The bridge's event stream, which says what each session is doing (#205).
    fn events(&self) -> Result<Box<dyn Read + Send>, SourceError>;
    /// A room's agents with their providers, and each provider's usage as the app last read
    /// it (#206), on the app's word. Read only.
    fn status(&self, _room: &str, _app_word: &str) -> Result<serde_json::Value, SourceError> {
        Err(SourceError::Unavailable)
    }
}

/// One message the owner sends, as the bridge is asked to publish it (#205).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnerPost {
    /// The Discord message it came from: the bridge's key for telling two posts apart.
    pub discord_message_id: String,
    pub to: String,
    pub kind: String,
    pub text: String,
    pub in_reply_to: Option<u64>,
    /// What an approval code approved (#207); the bridge takes it only from the app.
    pub approved: Option<Approval>,
    /// Files in the room's attachments folder (#375); the bridge reads name, type and size itself.
    pub files: Vec<FileRef>,
}

/// Why the bridge did not publish an owner post, and who could have been written to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refused {
    pub message: String,
    pub names: Option<Vec<String>>,
}

/// The app's own acts on a room, which take the broker's secret.
pub(crate) trait RoomActs: Send + Sync {
    fn founded(&self, room: &str) -> bool;
    fn join_relay(&self, room: &str, member: &str, app_word: &str) -> Result<(), String>;
    fn leave(&self, room: &str, member: &str, app_word: &str) -> Result<(), String>;
    /// Publish as [`OWNER_SENDER`], vouched by the app's word. Answers the seq.
    fn post_owner(&self, room: &str, post: &OwnerPost, app_word: &str) -> Result<u64, Refused>;
    /// Every provider's usage refreshed now, as the Usage panel refreshes it (#396).
    fn refresh_usage(&self) -> Vec<UsageRefresh>;
}

/// One provider's refresh for `/usage` (#396): what it answered — the snapshot and whether it
/// was read just now — and, when it failed, the last reading taken before it.
#[derive(Clone)]
pub(crate) struct UsageRefresh {
    pub display: String,
    pub refreshed: Result<(crate::CodexUsageSnapshot, bool), String>,
    pub last: Option<crate::CodexUsageSnapshot>,
}

/// One provider as `/usage` shows it (#396). `current` is true only for a reading this refresh
/// took just now; a kept, outdated or last reading is never current. Each window's percent is
/// left or used, as the app's Usage mode says; reset times and the reading's time are the
/// child's to word.
fn usage_entry(refresh: UsageRefresh, mode: crate::local_usage::UsageMode) -> serde_json::Value {
    // A kept placeholder with no numbers (a first fetch that met a 429) is no reading: the last
    // one stands in for it, as for a failure (#396 audit S6).
    let (snapshot, current) = match refresh.refreshed {
        Ok((snapshot, fresh)) if fresh || crate::has_usage_numbers(&snapshot) => (Some(snapshot), fresh),
        _ => (refresh.last, false),
    };
    let Some(snapshot) = snapshot else {
        return serde_json::json!({ "display": refresh.display, "current": false, "lines": [] });
    };
    let lines: Vec<serde_json::Value> = snapshot
        .lines
        .iter()
        .filter_map(|line| match line {
            crate::CodexMetricLine::Progress { label, used, limit, resets_at, .. } => {
                let used = if *limit > 0.0 && *limit != 100.0 { used / limit * 100.0 } else { *used };
                let used = used.round().clamp(0.0, 100.0);
                let pct = match mode {
                    crate::local_usage::UsageMode::Left => 100.0 - used,
                    crate::local_usage::UsageMode::Used => used,
                };
                Some(serde_json::json!({ "label": label, "pct": pct as u64, "resetsAt": resets_at }))
            }
            _ => None,
        })
        .collect();
    serde_json::json!({
        "display": snapshot.display_name,
        "plan": snapshot.plan,
        "source": snapshot.source,
        "fetchedAt": snapshot.fetched_at,
        "current": current,
        "lines": lines,
    })
}

pub(crate) struct Deps {
    pub tokens: Box<dyn TokenStore>,
    pub settings: Arc<dyn SettingsStore>,
    pub owners: Arc<dyn OwnerStore>,
    pub losses: Arc<dyn LossStore>,
    /// The approval code's record (#207), one JSON value like the losses'.
    pub approvals: Arc<dyn LossStore>,
    pub source: Arc<dyn RoomSource>,
    pub acts: Arc<dyn RoomActs>,
    pub state_path: PathBuf,
    pub log: SupervisorLog,
}

// ── the managed state ──

struct SupervisorHandle {
    stop_tx: mpsc::Sender<()>,
    join: JoinHandle<()>,
}

struct ReaderHandle {
    stop: Arc<AtomicBool>,
    join: JoinHandle<()>,
}

/// What the child's own requests reach as well as the app's commands (#205): the hub, the
/// room readers and the app's acts, so a `disconnect_request` is the same disconnect as the
/// button, and a `say` is checked against the owner in the Keychain.
pub(crate) struct Core {
    hub: Arc<Mutex<Hub>>,
    readers: Mutex<HashMap<String, ReaderHandle>>,
    presence: Mutex<Option<ReaderHandle>>,
    acts: Arc<dyn RoomActs>,
    source: Arc<dyn RoomSource>,
    owners: Arc<dyn OwnerStore>,
    /// A /status being answered; the next is refused until it is (#206 audit).
    status_busy: AtomicBool,
    /// A /usage being answered; the next is refused until it is (#396).
    usage_busy: AtomicBool,
    approvals: Arc<dyn LossStore>,
    /// Held from reading the approval record to the stamp, so two codes are never checked at
    /// once (#207). Holds the secret being set up, in hex, until a code from it verifies.
    approval_gate: Mutex<Option<String>>,
    /// `<dir of the state file>/attachments`, where a say's files must be (#375).
    attachments: PathBuf,
    /// One Connect, disconnect or close of a room at a time, from its join to its leave: an old
    /// leave let through after a new join takes the new connection's relay out (#377 r9), and a
    /// close let through mid-Connect is undone when the Connect takes the room (#377 r11).
    lifecycles: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Run at each gap of a Connect ("connect": the room read, not yet taken; "register": the room taken, its reader not yet registered;
    /// "presence": registered, presence not yet started) and of a disconnect ("leave": the room
    /// let go, the relay not yet taken out) and a close ("closed": closed on the bridge, not yet let go), so a test can act there (#377).
    #[cfg(test)]
    connect_gap: Mutex<Option<Box<dyn FnMut(&'static str) + Send>>>,
}

pub(crate) struct DiscordState {
    hub: Arc<Mutex<Hub>>,
    core: Arc<Core>,
    deps: Deps,
    supervisor: Mutex<Option<SupervisorHandle>>,
    launch: Mutex<Option<(PathBuf, PathBuf)>>,
    /// Whether a token is kept, as last read or written — so a status poll never asks the
    /// Keychain.
    configured: AtomicBool,
    /// The sleep and wake worker (#318), started on the first notice.
    power: Mutex<Option<mpsc::Sender<PowerJob>>>,
    /// The hub's `let_go`, raised here without its lock.
    let_go: Arc<AtomicU64>,
    /// Sleep calls so far: each one's cycle.
    sleeps: AtomicU64,
}

enum PowerJob {
    Sleep { at: u64, cycle: u64, deadline: Instant, done: mpsc::Sender<()> },
    Wake { at: u64 },
}

impl Default for DiscordState {
    fn default() -> Self {
        Self::with(Deps {
            tokens: Box::new(KeychainTokens),
            settings: Arc::new(ConfigSettings),
            owners: Arc::new(KeychainOwner),
            losses: Arc::new(KeychainLosses),
            approvals: Arc::new(KeychainApprovals),
            source: Arc::new(BridgeSource { target: None }),
            acts: Arc::new(BridgeActs),
            state_path: crate::home_dir()
                .map(|home| home.join(".config").join("gyredeck").join("discord-state.json"))
                .unwrap_or_else(|| PathBuf::from("discord-state.json")),
            log: SupervisorLog::at(standalone_bridge::supervisor_log_path()),
        })
    }
}

/// The member id the relay takes in a room: one per room, since a member is in one room.
pub(crate) fn relay_member(room: &str) -> String {
    format!("discord-{room}")
}

fn valid_sync_code(code: &str) -> bool {
    code.len() == 9
        && code.starts_with("sync-")
        && code[5..].bytes().all(|b| b.is_ascii_lowercase() || (b'2'..=b'9').contains(&b))
}

fn valid_snowflake(id: &str) -> bool {
    (17..=21).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

impl DiscordState {
    /// Told the followed room codes now, and every time one is followed or let go.
    pub(crate) fn on_rooms(&self, on_rooms: Arc<dyn Fn(Vec<String>) + Send + Sync>) {
        let mut hub = lock(&self.hub);
        hub.on_rooms = Some(on_rooms);
        hub.rooms_changed();
    }

    pub(crate) fn with(mut deps: Deps) -> Self {
        // The owner is held once read: a Mac whose screen is locked refuses the Keychain, and
        // every message from Discord asks who the owner is (#325).
        deps.owners = Arc::new(HeldOwner::new(Arc::clone(&deps.owners)));
        // An owner id an earlier build left in the config never counts; it is deleted.
        if LEGACY_OWNER_KEYS.iter().any(|key| deps.settings.get(key).is_some()) {
            let _ = deps.settings.set(&LEGACY_OWNER_KEYS.map(|key| (key, None)));
        }
        let owner = deps.owners.read();
        let mut hub = Hub {
            forum_id: text(deps.settings.get(CONFIG_FORUM)),
            owner: owner.clone().ok().flatten(),
            keychain_refused: owner.err().map(|refusal| keychain_refused("owner", &refusal.why)).into_iter().collect(),
            losses: Some(Arc::clone(&deps.losses)),
            marks: read_marks(deps.losses.as_ref()),
            ..Hub::default()
        };
        let journal_path = deps.state_path.parent().map(|dir| dir.join(JOURNAL_DIR)).unwrap_or_else(|| PathBuf::from(JOURNAL_DIR));
        match journal::Dir::open(&journal_path) {
            Ok(dir) => {
                let scanned = dir.scan();
                hub.journal_dir = Some(dir);
                let orphans = hub.journal_dir.as_ref().map(journal::Dir::orphan_losses).unwrap_or_default();
                for orphan in orphans {
                    hub.refuse(orphan);
                }
                match scanned {
                    Ok(names) => hub.recover(names),
                    Err(corrupt) => hub.refuse(corrupt),
                }
            }
            Err(error) => {
                let why = format!("{} is not a private directory this app can use ({error})", journal_path.display());
                hub.journal_errors.insert(String::new(), DiscordError { code: JOURNAL_BLOCKED.to_string(), message: why.clone(), forum_id: None });
                hub.journal_down = Some(why);
            }
        }
        // Losses only the Keychain kept, whose journal is gone or unreadable, are shown (#282).
        hub.show_marks();
        let hub = Arc::new(Mutex::new(hub));
        lock(&hub).me = Arc::downgrade(&hub);
        let core = Arc::new(Core {
            hub: Arc::clone(&hub),
            readers: Mutex::new(HashMap::new()),
            presence: Mutex::new(None),
            acts: Arc::clone(&deps.acts),
            source: Arc::clone(&deps.source),
            owners: Arc::clone(&deps.owners),
            status_busy: AtomicBool::new(false),
            usage_busy: AtomicBool::new(false),
            approvals: Arc::clone(&deps.approvals),
            approval_gate: Mutex::new(None),
            attachments: attachments_root(&deps.state_path),
            lifecycles: Mutex::default(),
            #[cfg(test)]
            connect_gap: Mutex::new(None),
        });
        let let_go = Arc::clone(&lock(&hub).let_go);
        Self {
            hub,
            core,
            deps,
            supervisor: Mutex::new(None),
            launch: Mutex::new(None),
            configured: AtomicBool::new(false),
            power: Mutex::new(None),
            let_go,
            sleeps: AtomicU64::new(0),
        }
    }

    /// Remember how to launch the connector, and launch it if a token is kept. With none,
    /// nothing starts: no process, no thread, no timer.
    pub(crate) fn start(&self, node: PathBuf, script: PathBuf) -> Result<(), String> {
        if let Ok(mut launch) = self.launch.lock() {
            *launch = Some((node, script));
        }
        self.start_supervisor()
    }

    fn start_supervisor(&self) -> Result<(), String> {
        let Some((node, script)) = self.launch.lock().ok().and_then(|launch| launch.clone()) else {
            return Err("The Discord connector is not part of this build".to_string());
        };
        let token = match self.deps.tokens.read() {
            Ok(token) => {
                lock(&self.hub).keychain_refused.remove("token");
                token
            }
            Err(why) => {
                // Not "not set up": the token may be saved and macOS would not hand it over.
                self.configured.store(false, Ordering::SeqCst);
                lock(&self.hub).keychain_refused.extend([keychain_refused("token", &why)]);
                return Ok(());
            }
        };
        self.configured.store(token.is_some(), Ordering::SeqCst);
        let Some(token) = token else {
            return Ok(());
        };
        if !script.is_file() {
            return Err(format!("The Discord connector is missing: {}", script.display()));
        }
        let mut supervisor = self
            .supervisor
            .lock()
            .map_err(|_| "The Discord supervisor is unavailable".to_string())?;
        if supervisor.is_some() {
            return Ok(());
        }
        let (stop_tx, stop_rx) = mpsc::channel();
        let core = Arc::clone(&self.core);
        let state_path = self.deps.state_path.display().to_string();
        let log = self.deps.log.clone();
        let join = thread::Builder::new()
            .name("gyredeck-discord-supervisor".to_string())
            .spawn(move || supervise(Launch { node, script, token, state_path }, core, stop_rx, log))
            .map_err(|error| format!("Could not start the Discord supervisor: {error}"))?;
        *supervisor = Some(SupervisorHandle { stop_tx, join });
        Ok(())
    }

    fn stop_supervisor(&self) {
        let handle = self.supervisor.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.stop_tx.send(());
            let _ = handle.join.join();
        }
    }

    fn is_running(&self) -> bool {
        self.supervisor.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    /// The app is quitting, and its bridge — every room — goes with it. What Rust holds is
    /// journalled and stays for the next launch; what the bridge held unread for the relay is
    /// counted as a `loss`; every close is journalled; all of it is synced before the child is
    /// stopped. No `End`: these lines are late, not lost (#199 C3, d18).
    pub(crate) fn shutdown(&self) {
        let rooms: Vec<(String, String)> = lock(&self.hub).rooms.iter().map(|(room, feed)| (room.clone(), feed.word.clone())).collect();
        self.stop_readers();
        for (room, word) in rooms {
            let room_seq = self.deps.source.members(&room, &relay_member(&room), &word).ok().and_then(|roster| roster.seq);
            let mut hub = lock(&self.hub);
            hub.lose_unread(&room, room_seq);
            hub.disconnect(&room, DisconnectReason::Closed);
        }
        lock(&self.hub).sync_all();
        self.wait_drained(QUIT_DRAIN);
        self.stop_supervisor();
    }

    /// Give a running child up to `limit` to take what it holds to Discord.
    fn wait_drained(&self, limit: Duration) {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            {
                let hub = lock(&self.hub);
                if hub.channel.is_none() || hub.undelivered().is_empty() {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop_readers(&self) {
        let mut readers: Vec<ReaderHandle> = self
            .core
            .readers
            .lock()
            .map(|mut readers| readers.drain().map(|(_, handle)| handle).collect())
            .unwrap_or_default();
        readers.extend(self.core.presence.lock().ok().and_then(|mut slot| slot.take()));
        for reader in &readers {
            reader.stop.store(true, Ordering::SeqCst);
        }
        for reader in readers {
            let _ = reader.join.join();
        }
    }

    pub(crate) fn status(&self) -> DiscordStatus {
        let configured = self.configured.load(Ordering::SeqCst);
        let hub = lock(&self.hub);
        DiscordStatus {
            configured,
            running: self.is_running() && hub.channel.is_some(),
            ready: hub.ready && hub.channel.is_some(),
            bot: hub.bot.clone(),
            forums: hub.forums.clone(),
            forum_id: hub.forum_id.clone(),
            owner: hub.owner.clone(),
            invite_url: hub.application_id.as_ref().map(|id| {
                format!("https://discord.com/oauth2/authorize?client_id={id}&scope=bot%20applications.commands&permissions={INVITE_PERMISSIONS}")
            }),
            connected_rooms: hub.rooms.keys().cloned().collect(),
            leaving: hub.leaving.clone(),
            behind: hub.undelivered(),
            dropped: hub.dropped.clone(),
            dropped_lines: hub.dropped_lines.clone(),
            pairing_code: hub.pairing_code(),
            error: hub.error.clone().or_else(|| hub.commands_error.clone()),
            held: hub.parked.len(),
            journal_errors: hub.journal_errors.clone(),
            room_errors: hub.room_errors.clone(),
            keychain_refused: hub.keychain_refused.clone(),
        }
    }

    pub(crate) fn set_token(&self, raw: &str, app_word: Option<&str>) -> Result<DiscordStatus, String> {
        let token = BotToken::parse(raw)?;
        if let Err(error) = self.deps.tokens.write(&token) {
            // A failed replace may have taken the old token with it: believe the Keychain, and
            // stop following every room the way Remove does, relay members out included.
            if !matches!(self.deps.tokens.read(), Ok(Some(_))) {
                self.configured.store(false, Ordering::SeqCst);
                let failed = self.stop_following(app_word);
                if !failed.is_empty() {
                    return Err(format!("{error}; and {}", failed.join("; ")));
                }
            }
            return Err(error);
        }
        self.configured.store(true, Ordering::SeqCst);
        self.stop_supervisor();
        {
            let mut hub = lock(&self.hub);
            hub.error = None;
            hub.dropped.clear();
            hub.dropped_lines.clear();
            hub.forget_child();
        }
        self.start_supervisor()?;
        Ok(self.status())
    }

    /// Reconnect (#459): a fresh child at once, with no backoff. Rooms stay followed and the new
    /// child is handed what they hold, as after any restart. The last child's error is cleared
    /// once it is stopped, so nothing it says can land after the clear (the UI relies on this).
    pub(crate) fn reconnect(&self) -> Result<DiscordStatus, String> {
        self.stop_supervisor();
        {
            let mut hub = lock(&self.hub);
            hub.error = None;
            hub.commands_error = None;
        }
        self.start_supervisor()?;
        Ok(self.status())
    }

    pub(crate) fn set_forum(&self, forum_id: &str) -> Result<DiscordStatus, String> {
        if !valid_snowflake(forum_id) {
            return Err("That is not a Discord channel id".to_string());
        }
        self.deps.settings.set(&[(CONFIG_FORUM, Some(serde_json::Value::from(forum_id)))])?;
        let mut hub = lock(&self.hub);
        hub.forum_id = Some(forum_id.to_string());
        hub.send(&ToChild::Forum { forum_id: forum_id.to_string() });
        // Every followed room's `connect` again, so a room the child parked for want of a
        // forum takes up again — a no-op for a room already posting. Its lines are not sent a
        // second time: a seq goes to a child once (I4).
        let again: Vec<ToChild> = hub.rooms.iter().map(|(room, feed)| hub.connect_line(room, feed, false)).collect();
        for line in &again {
            hub.send(line);
        }
        drop(hub);
        Ok(self.status())
    }

    pub(crate) fn start_pairing(&self) -> Result<String, String> {
        let code = pairing_code()?;
        let mut hub = lock(&self.hub);
        if hub.channel.is_none() {
            return Err("Discord is not running. Save a bot token first".to_string());
        }
        let round = random_hex(16)?;
        hub.pairing = Some(Pairing { code: code.clone(), round: round.clone(), at: Instant::now() });
        hub.send(&ToChild::Pair { code: code.clone(), round });
        Ok(code)
    }

    /// Stop following every room, stop the connector, forget the token, the forum and the
    /// owner. The posts already made stay on Discord.
    /// Stop following every room: disconnect each (the relay leaves), let the connector take
    /// what it holds, stop it, and keep what it could not take as `dropped`. The one path for
    /// Remove and for a token the Keychain lost (#199 r6). Answers the leaves that failed.
    fn stop_following(&self, app_word: Option<&str>) -> Vec<String> {
        let rooms: Vec<String> = {
            let hub = lock(&self.hub);
            hub.rooms.keys().chain(hub.leaving.keys()).cloned().collect()
        };
        let mut failed = Vec::new();
        for room in rooms {
            if let Err(error) = self.disconnect(&room, app_word) {
                failed.push(error);
            }
        }
        self.wait_drained(REMOVE_DRAIN);
        lock(&self.hub).send(&ToChild::End {});
        self.stop_supervisor();
        let mut hub = lock(&self.hub);
        let dropped = hub.undelivered_messages();
        hub.dropped.extend(dropped);
        let lines = hub.undelivered_lines();
        hub.dropped_lines.extend(lines);
        // No token is left to deliver them later (C3): the journals go with what was said.
        hub.discard_journals();
        hub.draining.clear();
        hub.forget_child();
        failed
    }

    pub(crate) fn remove(&self, app_word: Option<&str>) -> Result<DiscordStatus, String> {
        let failed = self.stop_following(app_word);
        self.deps.tokens.delete()?;
        self.configured.store(false, Ordering::SeqCst);
        self.deps.owners.delete()?;
        // Remove is the one way a kept loss is let go unsaid.
        self.deps.losses.delete()?;
        // Multi-factor authentication is its own setting (#442): removing the bot leaves it set up.
        self.deps.settings.set(&[(CONFIG_FORUM, None)])?;
        let mut hub = lock(&self.hub);
        let leaving = std::mem::take(&mut hub.leaving);
        // Whatever Discord had not taken when the connector stopped is said, per room.
        let dropped = std::mem::take(&mut hub.dropped);
        let dropped_lines = std::mem::take(&mut hub.dropped_lines);
        // Epochs only go up, so a dead child's last lines never count as a later one's.
        let epoch = hub.epoch;
        // The journal directory and the stdin writer's bookkeeping outlive the reset: a writer
        // still handing over the last lines (the `end`) finishes them.
        let (me, wake, journal_dir, journal_down, writer, outbox) =
            (hub.me.clone(), Arc::clone(&hub.wake), hub.journal_dir.take(), hub.journal_down.take(), hub.writer, std::mem::take(&mut hub.outbox));
        let losses = hub.losses.take();
        *hub = Hub { leaving, dropped, dropped_lines, epoch, me, wake, journal_dir, journal_down, writer, outbox, losses, ..Hub::default() };
        drop(hub);
        if !failed.is_empty() {
            return Err(format!("Discord was removed, but {}", failed.join("; ")));
        }
        Ok(self.status())
    }

    pub(crate) fn setup_approvals(&self) -> Result<ApprovalSetup, String> {
        self.core.setup_approvals()
    }

    pub(crate) fn confirm_approvals(&self, code: &str) -> Result<(), String> {
        self.core.confirm_approvals(code)
    }

    pub(crate) fn unlock_approvals(&self) -> Result<(), String> {
        self.core.unlock_approvals()
    }

    pub(crate) fn approvals_state(&self) -> Result<ApprovalState, String> {
        self.core.approvals_state()
    }

    pub(crate) fn remove_approvals(&self) -> Result<(), String> {
        self.core.forget_approvals()
    }

    /// Follow a room this app founded on Discord: join it as the relay, then read it.
    pub(crate) fn connect(&self, room: &str, app_word: &str) -> Result<DiscordStatus, String> {
        if !valid_sync_code(room) {
            return Err("Not a room code".to_string());
        }
        if !self.configured.load(Ordering::SeqCst) {
            return Err("Discord is not set up. Add a bot token in Settings → Permission".to_string());
        }
        // The reader reads on the app's word; founding the room is what lets it follow one.
        if !self.deps.acts.founded(room) {
            return Err("Only a room this app created can be followed on Discord".to_string());
        }
        let lifecycle = self.core.lifecycle(room);
        let _lifecycle = lock(&lifecycle);
        let followed = {
            let hub = lock(&self.hub);
            if !(hub.ready && hub.channel.is_some()) {
                return Err("Discord is not ready yet. Check the bot token and its Message Content intent in Settings → Permission".to_string());
            }
            if hub.forum_id.is_none() {
                return Err("Pick a Discord forum channel first".to_string());
            }
            hub.rooms.contains_key(room)
        };
        // Read with the hub let go: `status` takes it again (#377 r10).
        if followed {
            return Ok(self.status());
        }
        let member = relay_member(room);
        let generation = self.deps.source.generation();
        self.deps.acts.join_relay(room, &member, app_word)?;
        // Followed again: the member that could not be taken out is the one now reading.
        lock(&self.hub).leaving.remove(room);
        // The room's members and, above all, which room instance it is: without that, a code
        // reused after a restart could be posted into the earlier room's post. No guess is
        // made — the relay is taken out again and the connect fails (#199 r4).
        let roster = match self.deps.source.members(room, &member, app_word) {
            Ok(roster) if roster.created_at.is_some() => roster,
            _ => {
                if let Err(error) = self.deps.acts.leave(room, &member, app_word) {
                    lock(&self.hub).leaving.insert(room.to_string(), error);
                }
                return Err("Could not read the room from Gyredeck's bridge, so Discord does not follow it. Try again".to_string());
            }
        };
        let names: HashMap<String, String> =
            roster.members.iter().map(|entry| (entry.id.clone(), entry.shown.clone())).collect();
        let room_seq = roster.seq;
        #[cfg(test)]
        self.core.gap("connect");
        // The feed this Connect made, read under the lock that made it: taken from the room
        // later, it could be a newer Connect's after a close in between (#377 r8).
        let connected = {
            let mut hub = lock(&self.hub);
            hub.connect(room, roster.members.iter().map(|entry| entry.shown.clone()).collect(), roster.created_at).map(|id| {
                if let Some(feed) = hub.rooms.get_mut(room) {
                    feed.bridge_seq = room_seq.unwrap_or(0);
                    // The word the owner's posts and a Discord disconnect go with (#205).
                    feed.word = app_word.to_string();
                }
                hub.set_agents(room, &roster);
                id
            })
        };
        let feed_id = match connected {
            Ok(id) => id,
            Err(error) => {
                if let Err(left) = self.deps.acts.leave(room, &member, app_word) {
                    lock(&self.hub).leaving.insert(room.to_string(), left);
                }
                return Err(error);
            }
        };
        // Over the room code's budget already (lines still draining from an earlier connection):
        // the reader starts paused, so nothing is opened and the bridge's floor holds (I14, d19).
        let paused = {
            let hub = lock(&self.hub);
            hub.owed_in(room) >= hub.cap()
        };

        let stop = Arc::new(AtomicBool::new(false));
        let reader = RoomReader {
            room: room.to_string(),
            member,
            app_word: app_word.to_string(),
            generation,
            feed: feed_id,
            names,
            shown_checked: HashMap::new(),
            names_stale: false,
            source: Arc::clone(&self.deps.source),
            hub: Arc::clone(&self.hub),
            stop: Arc::clone(&stop),
            acked_sent: 0,
            ack_at: Instant::now(),
            rechecked_at: Instant::now(),
            paused,
            gone: false,
            attachments: attachments_root(&self.deps.state_path),
        };
        #[cfg(test)]
        self.core.gap("register");
        // Registered under the readers' lock, and only while this very connection is still the
        // room's: a close or disconnect takes that lock before letting the room go, so it either
        // finds this reader or this Connect finds the room gone, never neither (#377).
        {
            let mut readers = lock(&self.core.readers);
            if lock(&self.hub).rooms.get(room).map(|feed| feed.id) != Some(feed_id) {
                return Err("The room was closed or disconnected while Discord was connecting to it".to_string());
            }
            let join = thread::Builder::new()
                .name(format!("gyredeck-discord-{room}"))
                .spawn(move || reader.run())
                .map_err(|error| format!("Could not start reading the room: {error}"))?;
            if let Some(old) = readers.insert(room.to_string(), ReaderHandle { stop, join }) {
                old.stop.store(true, Ordering::SeqCst);
            }
        }
        #[cfg(test)]
        self.core.gap("presence");
        self.core.watch_presence();
        Ok(self.status())
    }

    /// The app closes this room itself with `close`: once it has, stop following the room now,
    /// rather than wait for its reader to find out, which a reader waiting on Discord never does
    /// (#377). A close the bridge refused lets nothing go.
    pub(crate) fn room_closed(&self, room: &str, close: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        self.core.room_closed(room, close)
    }

    pub(crate) fn disconnect(&self, room: &str, app_word: Option<&str>) -> Result<DiscordStatus, String> {
        if !valid_sync_code(room) {
            return Err("Not a room code".to_string());
        }
        self.core.disconnect(room, app_word)?;
        Ok(self.status())
    }

    /// The Mac is going to sleep (#318). Returns within [`SLEEP_GRACE`] of being called, however
    /// long the hub's lock or the journal takes: that work runs on the power worker, and this
    /// waits for it only until the deadline, so the sleep is never held for long.
    pub(crate) fn will_sleep(&self) {
        self.will_sleep_within(SLEEP_GRACE);
    }

    fn will_sleep_within(&self, grace: Duration) {
        let deadline = Instant::now() + grace;
        let cycle = self.sleeps.fetch_add(1, Ordering::SeqCst) + 1;
        let (done, finished) = mpsc::channel();
        if self.power_job(PowerJob::Sleep { at: unix_ms(), cycle, deadline, done }) {
            let _ = finished.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
        self.let_go.fetch_max(cycle, Ordering::SeqCst);
    }

    pub(crate) fn woke(&self) {
        self.power_job(PowerJob::Wake { at: unix_ms() });
    }

    /// One worker takes sleep and wake in the order they came, so a wake never overtakes the
    /// sleep it ends, even while a sleep is still stuck on the hub.
    fn power_job(&self, job: PowerJob) -> bool {
        let mut worker = lock(&self.power);
        if worker.is_none() {
            let (jobs, queue) = mpsc::channel::<PowerJob>();
            let hub = Arc::clone(&self.hub);
            let started = thread::Builder::new().name("gyredeck-discord-power".to_string()).spawn(move || {
                for job in queue {
                    match job {
                        PowerJob::Sleep { at, cycle, deadline, done } => {
                            lock(&hub).will_sleep(at, cycle);
                            while Instant::now() < deadline {
                                if !lock(&hub).sleep_owed() {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            let _ = done.send(());
                        }
                        PowerJob::Wake { at } => lock(&hub).has_powered_on(at),
                    }
                }
            });
            if started.is_err() {
                return false;
            }
            *worker = Some(jobs);
        }
        worker.as_ref().is_some_and(|jobs| jobs.send(job).is_ok())
    }
}

impl Core {
    fn lifecycle(&self, room: &str) -> Arc<Mutex<()>> {
        Arc::clone(lock(&self.lifecycles).entry(room.to_string()).or_default())
    }

    #[cfg(test)]
    fn gap(&self, at: &'static str) {
        let gap = self.connect_gap.lock().unwrap().take();
        if let Some(mut gap) = gap {
            gap(at);
            *self.connect_gap.lock().unwrap() = Some(gap);
        }
    }

    /// Stop reading a room, close its post as Disconnected, and take the relay out: the one
    /// disconnect, for the button, Remove and the owner's ✅ on Discord (#205). The room
    /// itself goes on.
    /// A closed room has no relay left to take out, so nothing is asked of the bridge.
    fn room_closed(&self, room: &str, close: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        // After any Connect of the room in flight, so what it made is let go too: one that read
        // the room before the close would otherwise add it back after the close (#377 r11).
        // The close itself runs under the lock as well: the bridge may hand the code to a new
        // room as soon as it is closed, and that room's Connect must not come before this let-go
        // (#377 r12).
        let lifecycle = self.lifecycle(room);
        let _lifecycle = lock(&lifecycle);
        close()?;
        #[cfg(test)]
        self.gap("closed");
        {
            // Held until the room is let go, so a Connect between its two halves sees it (#377).
            let mut readers = lock(&self.readers);
            if let Some(reader) = readers.remove(room) {
                reader.stop.store(true, Ordering::SeqCst);
                let _ = reader.join.join();
            }
            let mut hub = lock(&self.hub);
            hub.disconnect(room, DisconnectReason::Closed);
            hub.leaving.remove(room);
        }
        self.stop_presence_if_idle();
        Ok(())
    }

    fn disconnect(&self, room: &str, app_word: Option<&str>) -> Result<(), String> {
        let lifecycle = self.lifecycle(room);
        let _lifecycle = lock(&lifecycle);
        let (was_connected, was_leaving) = {
            let mut readers = lock(&self.readers);
            if let Some(reader) = readers.remove(room) {
                reader.stop.store(true, Ordering::SeqCst);
                let _ = reader.join.join();
            }
            let mut hub = lock(&self.hub);
            (hub.disconnect(room, DisconnectReason::Disconnected), hub.leaving.contains_key(room))
        };
        self.stop_presence_if_idle();
        if !was_connected && !was_leaving {
            return Ok(());
        }
        #[cfg(test)]
        self.gap("leave");
        let left = match app_word {
            Some(word) => self.acts.leave(room, &relay_member(room), word),
            None => Err("Gyredeck could not vouch for itself to its own bridge".to_string()),
        };
        let mut hub = lock(&self.hub);
        match left {
            Ok(()) => {
                hub.leaving.remove(room);
                Ok(())
            }
            Err(error) => {
                let said = format!("the Discord member is still in room {room} ({error}). Disconnect it again to retry");
                hub.leaving.insert(room.to_string(), error);
                Err(said)
            }
        }
    }

    /// The owner in the Keychain, read now: never a copy in the config, nor the child's word.
    /// An item that cannot be read is no owner, so nothing is taken from Discord (#205).
    fn keychain_owner(&self, owner_id: &str) -> Result<Owner, String> {
        let owner = match self.owners.read() {
            Ok(Some(owner)) => owner,
            Ok(None) => return Err("No Discord account is paired with Gyredeck, so nothing was sent".to_string()),
            Err(why) => return Err(format!("Gyredeck could not read the paired owner from the Keychain ({why}), so nothing was sent")),
        };
        if owner.id != owner_id {
            return Err("Only the paired owner speaks for Gyredeck here, so nothing was sent".to_string());
        }
        Ok(owner)
    }

    /// `/status` (#206), checked here as a disconnect is: the owner in the Keychain, and for one
    /// room its own post and the instance it was asked of. Built from what the app holds — the
    /// roster, what the event stream last said of each agent, the usage the app last read —
    /// with no turn and no refresh; every age is said, nothing is made up.
    fn status_requested(&self, request_id: String, owner_id: &str, thread_id: Option<&str>, room: Option<&str>, created_at: Option<u64>) -> ToChild {
        let refuse = |error: String| ToChild::Status { request_id: request_id.clone(), error: Some(error), room: None, rooms: None, hidden_rooms: None };
        if let Err(why) = self.keychain_owner(owner_id) {
            return refuse(why.replace("nothing was sent", "no status was shown"));
        }
        let Some(code) = room else {
            let hub = lock(&self.hub);
            // Each with its instance, so the child shows no numbers for a room reconnected since.
            let mut rooms: Vec<(&String, usize, Option<u64>)> = hub.rooms.iter().map(|(code, feed)| (code, feed.agents.len(), feed.created_at)).collect();
            rooms.sort();
            let hidden = rooms.len().saturating_sub(STATUS_ROOMS);
            let rooms = rooms.into_iter().take(STATUS_ROOMS).map(|(code, n, at)| serde_json::json!({ "room": code, "members": n, "createdAt": at })).collect();
            return ToChild::Status { request_id: request_id.clone(), error: None, room: None, rooms: Some(rooms), hidden_rooms: Some(hidden) };
        };
        let now = Instant::now();
        let (word, agents, connected_at, seen) = {
            let hub = lock(&self.hub);
            let Some(feed) = hub.rooms.get(code).filter(|feed| feed.thread_id.is_some() && feed.thread_id.as_deref() == thread_id && feed.created_at == created_at) else {
                return refuse("That room is no longer connected.".to_string());
            };
            let seen: HashMap<String, Seen> = feed.agents.iter().filter_map(|id| hub.presence.get(id).map(|s| (id.clone(), *s))).collect();
            (feed.word.clone(), feed.agents.clone(), feed.connected_at, seen)
        };
        let shown: HashMap<String, String> = self.source.members(code, &relay_member(code), &word).map(|roster| roster.members.into_iter().map(|m| (m.id, m.shown)).collect()).unwrap_or_default();
        let status = self.source.status(code, &word).ok();
        let members: Vec<serde_json::Value> = agents
            .iter()
            .take(STATUS_MEMBERS)
            .map(|id| {
                let name = shown.get(id).cloned().unwrap_or_else(|| id.clone());
                // Only what this Connect heard counts, as for the quiet prompt.
                match seen.get(id).filter(|s| s.at >= connected_at) {
                    Some(s) => {
                        let ago = now.saturating_duration_since(s.at);
                        let state = if s.busy && ago < BUSY_STALE { "working" } else { "idle" };
                        serde_json::json!({ "name": name, "state": state, "secondsAgo": ago.as_secs() })
                    }
                    None => serde_json::json!({ "name": name, "state": "unknown" }),
                }
            })
            .collect();
        let usage = status.as_ref().map(status_usage).unwrap_or_default();
        ToChild::Status {
            request_id,
            error: None,
            room: Some(serde_json::json!({
                "room": code,
                "createdAt": created_at,
                "members": members,
                "hiddenMembers": agents.len().saturating_sub(STATUS_MEMBERS),
                "usage": usage,
            })),
            rooms: None,
            hidden_rooms: None,
        }
    }

    /// `/usage` (#396): the owner in the Keychain, then every provider refreshed, then each
    /// shown as the Usage panel shows it. Nothing reaches a room.
    fn usage_requested(&self, request_id: String, owner_id: &str) -> ToChild {
        if let Err(why) = self.keychain_owner(owner_id) {
            return ToChild::Usage { request_id, error: Some(why.replace("nothing was sent", "no usage was shown")), mode: None, providers: None };
        }
        let refreshed = self.acts.refresh_usage();
        let mode = crate::local_usage::settings().mode;
        ToChild::Usage {
            request_id,
            error: None,
            mode: Some(match mode {
                crate::local_usage::UsageMode::Left => "left",
                crate::local_usage::UsageMode::Used => "used",
            }),
            providers: Some(refreshed.into_iter().map(|refresh| usage_entry(refresh, mode)).collect()),
        }
    }

    /// The child asked, on the owner's ✅: the same disconnect the button runs, with the word
    /// each room was connected with. Checked again here: the owner in the Keychain confirmed
    /// it, and a single room's request came from that room's own post.
    fn disconnect_requested(&self, room: Option<String>, all: bool, owner_id: &str, thread_id: Option<&str>, created_at: Option<u64>, quiet: bool) {
        if self.keychain_owner(owner_id).is_err() {
            return;
        }
        let rooms: Vec<(String, String)> = {
            let hub = lock(&self.hub);
            hub.rooms
                .iter()
                .filter(|(code, feed)| {
                    // Every room at once is the app's own button; Discord acts on one post's room (owner, 2026-11-02).
                    !all && (room.as_deref() == Some(code.as_str())
                        && feed.thread_id.is_some()
                        && feed.thread_id.as_deref() == thread_id
                        && created_at.is_none_or(|at| feed.created_at == Some(at))
                        && (!quiet || feed.quiet_said))
                })
                .map(|(code, feed)| (code.clone(), feed.word.clone()))
                .collect()
        };
        for (code, word) in rooms {
            let _ = self.disconnect(&code, Some(&word));
        }
    }

    /// Follow the bridge's event stream while any room is connected, for the quiet prompt.
    /// Both this and `stop_presence_if_idle` read the rooms under the presence lock, so the
    /// later of the two acts on what is true by then (#377).
    fn watch_presence(&self) {
        let Ok(mut slot) = self.presence.lock() else {
            return;
        };
        if lock(&self.hub).rooms.is_empty() || slot.as_ref().is_some_and(|handle| !handle.join.is_finished()) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let reader = PresenceReader { source: Arc::clone(&self.source), hub: Arc::clone(&self.hub), stop: Arc::clone(&stop) };
        if let Ok(join) = thread::Builder::new().name("gyredeck-discord-presence".to_string()).spawn(move || reader.run()) {
            *slot = Some(ReaderHandle { stop, join });
        }
    }

    fn stop_presence_if_idle(&self) {
        let Ok(mut slot) = self.presence.lock() else {
            return;
        };
        if !lock(&self.hub).rooms.is_empty() {
            return;
        }
        if let Some(presence) = slot.take() {
            presence.stop.store(true, Ordering::SeqCst);
            let _ = presence.join.join();
        }
    }

    /// The owner's `say`, checked again here, then published as the owner, vouched. The
    /// answer goes to the child in the order the says came; the hub is unlocked meanwhile.
    fn say(&self, say: Say) {
        let id = say.discord_message_id.clone();
        let answer = match self.check_say(&say) {
            Err(error) => ToChild::Said { discord_message_id: id, ok: false, seq: None, error: Some(error), names: None },
            Ok((word, post)) => match self.acts.post_owner(&say.room, &post, &word) {
                Ok(seq) => ToChild::Said { discord_message_id: id, ok: true, seq: Some(seq), error: None, names: None },
                Err(refused) => ToChild::Said { discord_message_id: id, ok: false, seq: None, error: Some(refused.message), names: refused.names },
            },
        };
        lock(&self.hub).send(&answer);
    }

    fn check_say(&self, say: &Say) -> Result<(String, OwnerPost), String> {
        // A say saved by a child that died before its receipt: its room may have gone since,
        // and whether the first try reached it cannot be told from here.
        let gone = if say.retry {
            "Gyredeck restarted before it could confirm this message, and this room is no longer connected to Discord, so it may or may not have reached the room. Nothing more was sent"
        } else {
            "This room is no longer connected to Discord, so nothing was sent"
        };
        if !valid_snowflake(&say.discord_message_id) {
            return Err("That is not a Discord message, so nothing was sent".to_string());
        }
        let (word, thread) = {
            let hub = lock(&self.hub);
            let Some(feed) = hub.rooms.get(&say.room) else {
                return Err(gone.to_string());
            };
            (feed.word.clone(), feed.thread_id.clone())
        };
        let Some(thread) = thread else {
            return Err("This post is not open for the room yet, so nothing was sent".to_string());
        };
        if say.thread_id != thread {
            return Err("This is not the room's post, so nothing was sent".to_string());
        }
        self.keychain_owner(&say.owner_id)?;
        if say.text.trim().is_empty() {
            return Err("There is nothing to send".to_string());
        }
        if word.is_empty() {
            return Err(gone.to_string());
        }
        // Only what Discord gave this room goes in: a path anywhere else is refused here, before
        // the bridge is asked (#375).
        if say.files.len() > FILES_MAX {
            return Err(format!("At most {FILES_MAX} files go in one message, so nothing was sent"));
        }
        if let Some(file) = say.files.iter().find(|file| !in_room_folder(&self.attachments, &say.room, &file.path)) {
            return Err(format!("{} is not a file this room was given, so nothing was sent", file.name));
        }
        let to = say.to.as_deref().map(str::trim).filter(|to| !to.is_empty()).unwrap_or("everyone").to_string();
        let kind = match say.kind.as_deref() {
            Some(kind @ ("ask" | "tell" | "reaction")) => kind.to_string(),
            _ if to == "everyone" => "tell".to_string(),
            _ => "ask".to_string(),
        };
        // A code that reached here as text never enters the room (#207).
        if let Some(seq) = say.reply_to_seq {
            let request = lock(&self.hub).rooms.get(&say.room).is_some_and(|feed| feed.approvals.contains_key(&seq));
            if request && holds_code(&say.text) {
                return Err("That looks like it holds an approval code, so it was not sent to the room. Reply with the 6 digits alone".to_string());
            }
        }
        Ok((word, OwnerPost { discord_message_id: say.discord_message_id.clone(), to, kind, text: say.text.clone(), in_reply_to: say.reply_to_seq, approved: None, files: say.files.clone() }))
    }

    /// The owner's approval code (#207): checked as a `say` is, then against the request it
    /// answers and the secret in the Keychain. The code goes no further than this: the room
    /// gets the stamp, and the child only whether it held.
    fn approve(&self, approve: Approve) {
        let id = approve.discord_message_id.clone();
        let answer = match self.check_approve(&approve) {
            Ok(seq) => ToChild::Said { discord_message_id: id, ok: true, seq: Some(seq), error: None, names: None },
            Err(error) => ToChild::Said { discord_message_id: id, ok: false, seq: None, error: Some(error), names: None },
        };
        lock(&self.hub).send(&answer);
    }

    fn check_approve(&self, approve: &Approve) -> Result<u64, String> {
        const GONE: &str = "This room is no longer connected to Discord, so the code was not checked";
        const STALE: &str = "That approval request has expired or was already answered, so the code was not checked. Ask for the approval again";
        if !valid_snowflake(&approve.discord_message_id) {
            return Err("That is not a Discord message, so the code was not checked".to_string());
        }
        let now_ms = unix_ms();
        if !approvals::snowflake_age_ms(&approve.discord_message_id, now_ms).is_some_and(|age| age <= approvals::CODE_FRESH_MS) {
            return Err("That code was sent too long ago, so it was not checked. Ask for the approval again".to_string());
        }
        let echo = Approval::parse(&approve.approval).ok_or(STALE)?;
        // Checked before anything else is read: no code is ever weighed against such a command (#374).
        if echo.terminal_only().is_some() {
            return Err("That command can be approved only at the terminal, so the code was not checked".to_string());
        }
        let (word, thread) = {
            let hub = lock(&self.hub);
            let feed = hub.rooms.get(&approve.room).ok_or(GONE)?;
            (feed.word.clone(), feed.thread_id.clone())
        };
        if thread.as_deref() != Some(approve.thread_id.as_str()) {
            return Err("This is not the room's post, so the code was not checked".to_string());
        }
        if word.is_empty() {
            return Err(GONE.to_string());
        }
        self.keychain_owner(&approve.owner_id)?;
        let gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Read under the gate: a code checked a moment ago may have used this request.
        let requested = lock(&self.hub)
            .rooms
            .get(&approve.room)
            .and_then(|feed| feed.approvals.get(&approve.reply_to_seq))
            .filter(|requested| requested.live(Instant::now()) && requested.approval == echo)
            .cloned()
            .ok_or(STALE)?;
        let mut record = match self.approvals.read() {
            Ok(Some(bytes)) => serde_json::from_slice::<totp::Record>(&bytes)
                .map_err(|_| "The saved multi-factor authentication secret cannot be read, so nothing was approved. Set it up again in Gyredeck's Settings → Connection".to_string())?,
            Ok(None) => return Err("Multi-factor authentication is not set up, so nothing was approved. Set it up in Gyredeck's Settings → Connection".to_string()),
            Err(why) => return Err(format!("Gyredeck could not read the approval code from the Keychain ({why}), so nothing was approved")),
        };
        let verdict = record.check(&approve.code.0, now_ms / 1000);
        if matches!(verdict, totp::Verdict::Approved | totp::Verdict::Wrong { .. }) {
            // The use is saved before anything is approved, so a relaunch cannot approve twice.
            let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
            self.approvals
                .write(&bytes)
                .map_err(|why| format!("Gyredeck could not save the approval code's use in the Keychain ({why}), so nothing was approved"))?;
        }
        match verdict {
            totp::Verdict::Approved => {}
            totp::Verdict::Reused => return Err("That code was already used, so nothing was approved. Wait for the next one".to_string()),
            totp::Verdict::Wrong { locked: false } => {
                let left = totp::LOCK_AFTER - record.failures;
                return Err(format!("That code is not right, so nothing was approved. {left} more wrong code{} lock{} approvals", plural(u64::from(left)), if left == 1 { "s" } else { "" }));
            }
            totp::Verdict::Wrong { locked: true } | totp::Verdict::Locked => {
                return Err("Approvals are locked after three wrong codes. Unlock multi-factor authentication in Gyredeck's Settings → Connection on the Mac".to_string());
            }
            totp::Verdict::Malformed => return Err("That is not a 6-digit code, so it was not checked".to_string()),
        }
        if let Some(entry) = lock(&self.hub).rooms.get_mut(&approve.room).and_then(|feed| feed.approvals.get_mut(&approve.reply_to_seq)) {
            entry.used = true;
        }
        let post = OwnerPost {
            discord_message_id: approve.discord_message_id.clone(),
            to: requested.requester,
            kind: "tell".to_string(),
            text: format!("Approved with the code: {}", echo.describe()),
            in_reply_to: Some(approve.reply_to_seq),
            approved: Some(echo),
            files: Vec::new(),
        };
        let posted = self.acts.post_owner(&approve.room, &post, &word);
        drop(gate);
        posted.map_err(|refused| format!("The code was right, but the room did not take the approval ({}). Ask for the approval again", refused.message))
    }

    /// Starts setting up the approval code (#207), or again: the saved record is deleted first,
    /// and nothing new is shown unless it went, so a relaunch before the new code verifies
    /// leaves approvals off rather than the old secret working (Gyre Audit, seq 18).
    fn setup_approvals(&self) -> Result<ApprovalSetup, String> {
        let mut gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *gate = None;
        self.approvals.delete()?;
        let secret_hex = random_hex(totp::SECRET_BYTES)?;
        let secret = totp::from_hex(&secret_hex).ok_or("No randomness for an approval code")?;
        let uri = totp::otpauth_uri(&secret);
        let qr = qrcode::QrCode::new(uri.as_bytes()).map_err(|error| error.to_string())?;
        let svg = qr.render::<qrcode::render::svg::Color<'_>>().min_dimensions(192, 192).quiet_zone(true).build();
        *gate = Some(secret_hex);
        Ok(ApprovalSetup { svg, secret: totp::base32(&secret) })
    }

    /// The first code from the secret being set up turns approvals on; its step is used.
    fn confirm_approvals(&self, code: &str) -> Result<(), String> {
        let mut gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let secret_hex = gate.clone().ok_or("Start the setup again: there is no code being set up")?;
        let mut record = totp::Record::new(secret_hex);
        match record.check(code.trim(), unix_ms() / 1000) {
            totp::Verdict::Approved => {}
            totp::Verdict::Malformed => return Err("Type the 6 digits your authenticator app shows".to_string()),
            _ => return Err("That code is not right. Check the time on your phone and try the next one".to_string()),
        }
        let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
        self.approvals.write(&bytes).map_err(|why| format!("Could not save the approval code in the Keychain: {why}"))?;
        *gate = None;
        Ok(())
    }

    fn unlock_approvals(&self) -> Result<(), String> {
        let _gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(bytes) = self.approvals.read()? else {
            return Err("Approval codes are not set up".to_string());
        };
        let mut record: totp::Record = serde_json::from_slice(&bytes).map_err(|_| "The saved approval code cannot be read. Set it up again".to_string())?;
        record.unlock();
        let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
        self.approvals.write(&bytes).map_err(|why| format!("Could not save the approval code in the Keychain: {why}"))
    }

    fn approvals_state(&self) -> Result<ApprovalState, String> {
        let gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.is_some() {
            return Ok(ApprovalState::SettingUp);
        }
        Ok(match self.approvals.read()? {
            None => ApprovalState::Off,
            Some(bytes) => match serde_json::from_slice::<totp::Record>(&bytes) {
                Ok(record) if record.locked => ApprovalState::Locked,
                Ok(_) => ApprovalState::On,
                Err(_) => ApprovalState::Unreadable,
            },
        })
    }

    /// Its own Remove (#442): the record goes, and a setup in progress with it.
    fn forget_approvals(&self) -> Result<(), String> {
        let mut gate = self.approval_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *gate = None;
        self.approvals.delete()
    }
}

/// "#41–#43, #47 from Codex, Gyre Assistant": the seqs as ranges, then each sender once, in
/// the order they spoke. The child writes the same shape (`notRelayed` in connector.mjs).
fn not_relayed<'a>(lines: impl IntoIterator<Item = &'a ToChild>) -> Option<String> {
    let mut seqs: Vec<u64> = Vec::new();
    let mut senders: Vec<&str> = Vec::new();
    for line in lines {
        if let ToChild::Message { seq, sender, .. } = line {
            seqs.push(*seq);
            if !senders.contains(&sender.as_str()) {
                senders.push(sender);
            }
        }
    }
    seqs.sort_unstable();
    seqs.dedup();
    let mut ranges: Vec<String> = Vec::new();
    let mut index = 0;
    while index < seqs.len() {
        let start = seqs[index];
        while index + 1 < seqs.len() && seqs[index + 1] == seqs[index] + 1 {
            index += 1;
        }
        let end = seqs[index];
        ranges.push(if start == end { format!("#{start}") } else { format!("#{start}–#{end}") });
        index += 1;
    }
    (!ranges.is_empty()).then(|| format!("{} from {}", ranges.join(", "), senders.join(", ")))
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|at| u64::try_from(at.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0_u8; bytes];
    security_framework::random::SecRandom::default()
        .copy_bytes(&mut buffer)
        .map_err(|error| format!("No randomness for a pairing round: {error}"))?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Six digits from the system's generator, without modulo bias.
fn pairing_code() -> Result<String, String> {
    loop {
        let mut bytes = [0_u8; 4];
        security_framework::random::SecRandom::default()
            .copy_bytes(&mut bytes)
            .map_err(|error| format!("No randomness for a pairing code: {error}"))?;
        let value = u32::from_le_bytes(bytes);
        if value < 4_294_000_000 {
            return Ok(format!("{:06}", value % 1_000_000));
        }
    }
}

// ── the child process ──

struct Launch {
    node: PathBuf,
    script: PathBuf,
    token: BotToken,
    state_path: String,
}

fn supervise(launch: Launch, core: Arc<Core>, stop_rx: mpsc::Receiver<()>, log: SupervisorLog) {
    let Launch { node, script, token, state_path } = launch;
    let hub = Arc::clone(&core.hub);
    let mut child: Option<(Child, Instant)> = None;
    let mut backoff = Duration::from_secs(1);
    let mut next_start = Instant::now();
    loop {
        if let Some((process, started)) = child.as_mut() {
            let broken = lock(&hub).channel.as_ref().map(ChildChannel::is_broken).unwrap_or(true);
            let exited = matches!(process.try_wait(), Ok(Some(_)) | Err(_));
            if exited || broken {
                let ran = started.elapsed();
                let mut fields = serde_json::Map::new();
                fields.insert("pid".to_string(), serde_json::Value::from(process.id()));
                fields.insert("uptimeMs".to_string(), serde_json::Value::from(ran.as_millis() as u64));
                fields.insert("stuck".to_string(), serde_json::Value::Bool(!exited));
                log.record("discord_exited", fields);
                {
                    let mut hub = lock(&hub);
                    hub.channel = None;
                    hub.ready = false;
                }
                let _ = process.kill();
                let _ = process.wait();
                child = None;
                backoff = if ran >= HEALTHY_RUN { Duration::from_secs(1) } else { (backoff * 2).min(RESTART_BACKOFF_MAX) };
                next_start = Instant::now() + backoff;
            }
        }
        // A token Discord refused, or an intent not switched on, is not mended by starting
        // again: the child says so once and idles, and only a new token restarts it.
        let fatal = lock(&hub).error.as_ref().is_some_and(|error| FATAL_ERRORS.contains(&error.code.as_str()));
        if child.is_none() && !fatal && Instant::now() >= next_start {
            let epoch = {
                let mut hub = lock(&hub);
                hub.epoch += 1;
                hub.epoch
            };
            match spawn_child(&node, &script, &core, epoch) {
                Ok((process, channel)) => {
                    let mut fields = serde_json::Map::new();
                    fields.insert("pid".to_string(), serde_json::Value::from(process.id()));
                    log.record("discord_started", fields);
                    lock(&hub).attach(channel, token.clone(), state_path.clone());
                    child = Some((process, Instant::now()));
                }
                Err(error) => {
                    let mut fields = serde_json::Map::new();
                    fields.insert("error".to_string(), serde_json::Value::String(error.clone()));
                    log.record("discord_spawn_failed", fields);
                    lock(&hub).error = Some(DiscordError { code: "internal".to_string(), message: error, forum_id: None });
                    backoff = (backoff * 2).min(RESTART_BACKOFF_MAX);
                    next_start = Instant::now() + backoff;
                }
            }
        }
        if child.is_some() {
            lock(&hub).check_quiet(Instant::now());
        }
        match stop_rx.recv_timeout(SUPERVISOR_INTERVAL) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    // Dropping the channel ends the child's stdin, which is its signal to shut down.
    let channel = lock(&hub).channel.take();
    if let Some((mut process, _)) = child {
        // The writer thread drains what was queued (a closing room's `disconnect`) before
        // the pipe closes; the child gets a moment to tell Discord.
        drop(channel);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(process.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = process.kill();
        let _ = process.wait();
    }
}

fn spawn_child(node: &Path, script: &Path, core: &Arc<Core>, epoch: u64) -> Result<(Child, ChildChannel), String> {
    // Nothing of the app's environment goes with it, and the token is not in argv either.
    let mut command = Command::new(node);
    command
        .arg(script)
        .arg("--parent-stdio")
        .env_clear()
        .env("PATH", crate::enriched_cli_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(home) = crate::home_dir() {
        command.env("HOME", home);
    }
    let mut process = command.spawn().map_err(|error| format!("Could not start the Discord connector: {error}"))?;
    let (Some(stdin), Some(stdout)) = (process.stdin.take(), process.stdout.take()) else {
        let _ = process.kill();
        let _ = process.wait();
        return Err("The Discord connector was started without its pipes".to_string());
    };
    let core = Arc::clone(core);
    let _ = thread::Builder::new()
        .name("gyredeck-discord-stdout".to_string())
        .spawn(move || read_child(stdout, &core, epoch));
    Ok((process, ChildChannel::new(Box::new(stdin))))
}

fn read_child(stdout: impl Read, core: &Arc<Core>, epoch: u64) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.by_ref().take(CHILD_LINE_MAX_BYTES as u64).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.last() != Some(&b'\n') {
            // Longer than any line the protocol has: skip to its end.
            let mut rest = Vec::new();
            if reader.read_until(b'\n', &mut rest).unwrap_or(0) == 0 {
                return;
            }
            continue;
        }
        if let Ok(event) = serde_json::from_slice::<FromChild>(&line) {
            on_core_event_from(core, epoch, event);
        }
    }
}

/// What child `epoch` said, with what the hub alone cannot do: a `say` is published and a
/// `disconnect_request` disconnects, each with the hub unlocked while the bridge answers.
fn on_core_event_from(core: &Arc<Core>, epoch: u64, event: FromChild) {
    match event {
        FromChild::Say(say) => {
            if lock(&core.hub).epoch == epoch {
                core.say(say);
            }
        }
        FromChild::Approve(approve) => {
            if lock(&core.hub).epoch == epoch {
                core.approve(approve);
            }
        }
        FromChild::DisconnectRequest { room, all, owner_id, thread_id, created_at, quiet } => {
            if lock(&core.hub).epoch == epoch {
                core.disconnect_requested(room, all, &owner_id, thread_id.as_deref(), created_at, quiet);
            }
        }
        FromChild::StatusRequest { request_id, owner_id, thread_id, room, created_at } => {
            if lock(&core.hub).epoch != epoch {
                return;
            }
            // Answered off this reader and one at a time: the bridge may be slow, and a say or a
            // disconnect read after it never waits behind it (#206 audit).
            if core.status_busy.swap(true, Ordering::SeqCst) {
                lock(&core.hub).send(&ToChild::Status { request_id, error: Some(STATUS_BUSY.to_string()), room: None, rooms: None, hidden_rooms: None });
                return;
            }
            let core = Arc::clone(core);
            thread::spawn(move || {
                let answer = core.status_requested(request_id, &owner_id, thread_id.as_deref(), room.as_deref(), created_at);
                core.status_busy.store(false, Ordering::SeqCst);
                if lock(&core.hub).epoch == epoch {
                    lock(&core.hub).send(&answer);
                }
            });
        }
        FromChild::UsageRequest { request_id, owner_id } => {
            if lock(&core.hub).epoch != epoch {
                return;
            }
            // A refresh asks every provider and can take seconds: off this reader, one at a time.
            if core.usage_busy.swap(true, Ordering::SeqCst) {
                lock(&core.hub).send(&ToChild::Usage { request_id, error: Some(USAGE_BUSY.to_string()), mode: None, providers: None });
                return;
            }
            let core = Arc::clone(core);
            thread::spawn(move || {
                let answer = {
                    let _busy = ClearOnDrop(&core.usage_busy);
                    core.usage_requested(request_id, &owner_id)
                };
                if lock(&core.hub).epoch == epoch {
                    lock(&core.hub).send(&answer);
                }
            });
        }
        other => on_child_event_from(&core.hub, core.owners.as_ref(), epoch, other),
    }
}

/// Clears the flag however the work ends, a panic included, so `/usage` is never refused for good.
struct ClearOnDrop<'a>(&'a AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// What the current child said, through the core; the tests' way in for #205's lines.
#[cfg(test)]
fn on_core_event(core: &Arc<Core>, event: FromChild) {
    let epoch = lock(&core.hub).epoch;
    on_core_event_from(core, epoch, event);
}

/// What the current child said; the tests' way in.
#[cfg(test)]
fn on_child_event(hub: &Mutex<Hub>, owners: &dyn OwnerStore, event: FromChild) {
    let epoch = lock(hub).epoch;
    on_child_event_from(hub, owners, epoch, event);
}

/// What child `epoch` said. A child that is no longer the current one is not heard: its late
/// `posted` must not trim a feed the next child was handed.
fn on_child_event_from(hub: &Mutex<Hub>, owners: &dyn OwnerStore, epoch: u64, event: FromChild) {
    let mut hub = lock(hub);
    if epoch != hub.epoch {
        return;
    }
    match event {
        FromChild::Ready { bot, application_id, forums } => {
            hub.ready = true;
            hub.bot = Some(bot);
            hub.application_id = Some(application_id);
            hub.forums = forums
                .into_iter()
                .map(|forum| Forum { id: forum.id, name: forum.name, guild_name: forum.guild_name })
                .collect();
            // Ready does not mean the state file can be stored: that refusal stays shown.
            if hub.error.as_ref().is_none_or(|error| error.code != STORAGE_BLOCKED) {
                hub.error = None;
            }
        }
        FromChild::Paired { owner_id, username, round } => {
            if !valid_snowflake(&owner_id) {
                return;
            }
            // Only the round the app holds now, and only while it is fresh by the app's own
            // clock: a code replaced by "New code", or one past its ten minutes, pairs nobody.
            let current = hub
                .pairing
                .as_ref()
                .is_some_and(|pairing| Some(&pairing.round) == round.as_ref() && pairing.at.elapsed() < PAIRING_TTL);
            if !current {
                eprintln!("Gyredeck ignored a Discord pairing for a round it no longer holds");
                return;
            }
            // Written down first, whole, in one Keychain call: an owner the app forgets at the
            // next launch is not paired, and half an owner is never left behind.
            let paired_at = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            let saved = owners.write(&Owner { id: owner_id.clone(), username: Some(username.clone()) }, &paired_at);
            if let Err(error) = saved {
                // Whatever the failed replace left is what the app believes — and the child is
                // told, so it does not go on treating a lost owner as paired (#199 r6).
                let had = hub.owner.is_some();
                hub.owner = owners.read().ok().flatten();
                hub.pairing = None;
                if had && hub.owner.is_none() {
                    hub.send(&ToChild::Owner { owner_id: None, round: None });
                }
                hub.error = Some(DiscordError {
                    code: "internal".to_string(),
                    message: format!("Pairing could not be saved, so it did not happen: {error}"),
                    forum_id: None,
                });
                return;
            }
            hub.owner = Some(Owner { id: owner_id.clone(), username: Some(username) });
            hub.keychain_refused.remove("owner");
            hub.pairing = None;
            hub.send(&ToChild::Owner { owner_id: Some(owner_id), round });
        }
        FromChild::Error { code, message, room, held, forum_id } => {
            // Five wrong codes: this pairing is over, and the owner starts another.
            if code == "pairing_locked" {
                hub.pairing = None;
            }
            if FATAL_ERRORS.contains(&code.as_str()) {
                hub.forget_child();
            }
            // Said once by the child per stall: kept until it says `unheld`, whatever `ready`
            // comes in between (#199 reopened).
            match room.filter(|_| held && !FATAL_ERRORS.contains(&code.as_str())) {
                Some(room) => {
                    hub.room_errors.insert(room, DiscordError { code, message, forum_id });
                }
                None => hub.error = Some(DiscordError { code, message, forum_id: None }),
            }
        }
        FromChild::Unheld { room } => {
            hub.room_errors.remove(&room);
        }
        FromChild::Commands { code, message } => {
            hub.commands_error = code.map(|code| DiscordError { message: message.unwrap_or_else(|| code.clone()), code, forum_id: None });
        }
        FromChild::Posted { room, seq, created_at, msg_id } => {
            hub.ack(&room, seq, created_at, msg_id);
        }
        FromChild::Closed { room, created_at, id } => {
            hub.closed(&room, created_at, id);
        }
        FromChild::Powered { room, created_at, id } => {
            hub.powered(&room, created_at, &id);
        }
        // The post of the room instance followed now; one of an earlier instance, replayed
        // while it drains, is not where the owner speaks to this one.
        FromChild::Connected { room: Some(room), thread_id: Some(thread_id), created_at } => {
            if let Some(feed) = hub.rooms.get_mut(&room) {
                if created_at.is_none() || created_at == feed.created_at {
                    feed.thread_id = Some(thread_id);
                }
            }
        }
        FromChild::Connected { .. } | FromChild::Say(_) | FromChild::Approve(_) | FromChild::DisconnectRequest { .. } | FromChild::StatusRequest { .. } | FromChild::UsageRequest { .. } => {}
    }
}

// ── reading a room ──

struct RoomReader {
    room: String,
    member: String,
    app_word: String,
    generation: u64,
    /// The hub's connection this reader serves; a later connection of the same code is not its
    /// to end (#377).
    feed: u64,
    names: HashMap<String, String>,
    /// Each (member, name it was shown under) already checked against the roster, so a
    /// replay of old lines asks the bridge once per name, not once per line.
    shown_checked: HashMap<String, String>,
    /// A roster read a changed name asked for failed: every next line retries it before any
    /// name, sender or recipient, is used.
    names_stale: bool,
    source: Arc<dyn RoomSource>,
    hub: Arc<Mutex<Hub>>,
    stop: Arc<AtomicBool>,
    /// The last ACK the bridge took, and when one was last sent.
    acked_sent: u64,
    ack_at: Instant,
    /// When a waiting reader last asked whether its room still exists.
    rechecked_at: Instant,
    /// Start in `wait_for_room`: the room code was over its budget at Connect.
    paused: bool,
    /// The bridge refused an ACK because the room is gone or the relay was taken out of it,
    /// while this reader was not opening a stream, the only other place either is seen (#377).
    gone: bool,
    /// Where a line's files must be before the child is handed their paths (#375).
    attachments: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDropped {
    #[serde(default)]
    dropped_through_seq: u64,
    #[serde(default)]
    relay_from: u64,
}

#[derive(Deserialize)]
struct WireMessage {
    seq: u64,
    from: String,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    text: String,
    #[serde(default)]
    ts: Option<String>,
    /// The sender as the room showed it when it spoke (#182): its declared name, if any.
    #[serde(default, rename = "fromShown")]
    from_shown: Option<String>,
    /// Kept only when it is `true` on an ask; any other value is no flag (#205).
    #[serde(default, rename = "yesNo")]
    yes_no: Option<serde_json::Value>,
    #[serde(default)]
    approval: Option<serde_json::Value>,
    #[serde(default)]
    files: Vec<FileRef>,
    /// What a room notice is about (#436); `heavy` marks a heavy-run notice.
    #[serde(default)]
    topic: Option<String>,
}

impl RoomReader {
    fn run(mut self) {
        let mut backoff = Duration::from_secs(1);
        if self.paused && !self.wait_for_room() {
            return;
        }
        loop {
            if self.stopped() {
                return;
            }
            if self.source.generation() != self.generation {
                self.end(DisconnectReason::Closed);
                return;
            }
            // Always the last line fully read and forwarded, never the bridge's own idea of how
            // far it wrote: a frame written to a connection that then dropped was never read.
            // After a Disconnect the bridge starts no earlier than the relay's new join, so what
            // went by unfollowed is counted by the gap notice, not replayed.
            let (since, journal) = lock(&self.hub).rooms.get(&self.room).map(|feed| (feed.last_seq, feed.journal.clone())).unwrap_or_default();
            // The open moves the relay's floor to `since` too, so it waits for the sync (I1).
            let opened = match journal.map(|file| file.sync()) {
                Some(Err(error)) => {
                    lock(&self.hub).journal_blocked(&self.room, error);
                    Err(SourceError::Unavailable)
                }
                _ => self.source.open(&self.room, &self.member, &self.app_word, since),
            };
            match opened {
                Ok(stream) => {
                    backoff = Duration::from_secs(1);
                    match self.follow(stream) {
                        FollowEnd::Ended => {}
                        FollowEnd::Closed => {
                            self.end(DisconnectReason::Closed);
                            return;
                        }
                        FollowEnd::LetGo => return,
                        FollowEnd::Full => {
                            if !self.wait_for_room() {
                                return;
                            }
                        }
                        FollowEnd::Blocked => {
                            if !self.pause(backoff) {
                                return;
                            }
                            backoff = (backoff * 2).min(READER_BACKOFF_MAX);
                        }
                    }
                }
                Err(SourceError::Gone) => {
                    self.end(DisconnectReason::Closed);
                    return;
                }
                Err(SourceError::Removed) => {
                    self.end(DisconnectReason::Disconnected);
                    return;
                }
                Err(SourceError::Unavailable) => {
                    if !self.pause(backoff) {
                        return;
                    }
                    backoff = (backoff * 2).min(READER_BACKOFF_MAX);
                }
            }
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Wait `backoff`, still telling the bridge what Discord took; false once stopped.
    fn pause(&mut self, backoff: Duration) -> bool {
        let until = Instant::now() + backoff;
        while Instant::now() < until {
            if self.stopped() {
                return false;
            }
            self.flush_ack();
            // A journal that cannot sync keeps this loop from ever opening, so the room is
            // asked here too (#377). An open that fails for any other reason asks it itself.
            if lock(&self.hub).journal_errors.contains_key(&self.room) {
                self.recheck_room();
            }
            if self.gone {
                return false;
            }
            thread::sleep(READER_POLL.min(until.saturating_duration_since(Instant::now())));
        }
        true
    }

    fn end(&self, reason: DisconnectReason) {
        if self.stopped() {
            return;
        }
        let mut hub = lock(&self.hub);
        if hub.rooms.get(&self.room).is_some_and(|feed| feed.id == self.feed) {
            hub.disconnect(&self.room, reason);
        }
    }

    /// With the stream closed, wait until Discord has taken half of what is held. Answers
    /// whether to go on reading; not when stopped or no longer connected.
    /// At most every `ACK_EVERY`, hand the bridge the highest seq Discord has accepted.
    fn flush_ack(&mut self) {
        if self.ack_at.elapsed() < ACK_EVERY {
            return;
        }
        self.ack_at = Instant::now();
        // Records a refused write left pending are tried again on the same beat.
        lock(&self.hub).flush_pending();
        let (acked, journal) = lock(&self.hub).rooms.get(&self.room).map(|feed| (feed.acked, feed.journal.clone())).unwrap_or_default();
        if acked <= self.acked_sent {
            return;
        }
        // Nothing past the last journal sync reaches the bridge (I1).
        if let Some(Err(error)) = journal.map(|file| file.sync()) {
            lock(&self.hub).journal_blocked(&self.room, error);
            return;
        }
        match self.source.ack(&self.room, &self.member, &self.app_word, acked) {
            Ok(()) => self.acked_sent = acked,
            Err(error) => self.ack_refused(error),
        }
    }

    /// The same reasons as a refused open: a room gone is Closed, a relay taken out is
    /// Disconnected and keeps its place to resume from.
    fn ack_refused(&mut self, error: SourceError) {
        let reason = match error {
            SourceError::Gone => DisconnectReason::Closed,
            SourceError::Removed => DisconnectReason::Disconnected,
            SourceError::Unavailable => return,
        };
        self.gone = true;
        self.end(reason);
    }

    /// While Discord takes nothing, no new ACK goes out and no stream is opened, so neither can
    /// learn of a close. The last ACK the bridge took is sent again (it never moves back), and
    /// its refusal is read as a refused ACK.
    fn recheck_room(&mut self) {
        if self.gone || self.rechecked_at.elapsed() < ROOM_RECHECK_EVERY {
            return;
        }
        self.rechecked_at = Instant::now();
        if let Err(error) = self.source.ack(&self.room, &self.member, &self.app_word, self.acked_sent) {
            self.ack_refused(error);
        }
    }

    fn wait_for_room(&mut self) -> bool {
        loop {
            if self.stopped() {
                return false;
            }
            self.flush_ack();
            self.recheck_room();
            let hub = lock(&self.hub);
            if !hub.rooms.contains_key(&self.room) {
                return false;
            }
            if hub.owed_in(&self.room) <= hub.cap() / 2 {
                return true;
            }
            drop(hub);
            thread::sleep(READER_POLL);
        }
    }

    /// Read one stream until it ends, the room ends, or the child is too far behind.
    fn follow(&mut self, mut stream: Box<dyn Read + Send>) -> FollowEnd {
        let mut parser = SseParser::default();
        let mut buffer = [0_u8; 8192];
        loop {
            if self.stopped() {
                return FollowEnd::Ended;
            }
            self.flush_ack();
            if self.gone {
                return FollowEnd::LetGo;
            }
            match stream.read(&mut buffer) {
                Ok(0) => return FollowEnd::Ended,
                Ok(read) => {
                    for event in parser.feed(&buffer[..read]) {
                        match event.name.as_str() {
                            "dropped" => {
                                if let Ok(dropped) = serde_json::from_str::<WireDropped>(&event.data) {
                                    match lock(&self.hub).on_dropped(&self.room, dropped.dropped_through_seq, dropped.relay_from) {
                                        Forwarded::Full => return FollowEnd::Full,
                                        Forwarded::Blocked => return FollowEnd::Blocked,
                                        Forwarded::Taken | Forwarded::Ignored => {}
                                    }
                                }
                            }
                            "mail" => {
                                if let Ok(message) = serde_json::from_str::<WireMessage>(&event.data) {
                                    // What is left in this read is read again from `since`.
                                    match self.relay(message) {
                                        Forwarded::Full => return FollowEnd::Full,
                                        Forwarded::Blocked => return FollowEnd::Blocked,
                                        Forwarded::Taken | Forwarded::Ignored => {}
                                    }
                                }
                                let hub = lock(&self.hub);
                                if hub.owed_in(&self.room) >= hub.cap() {
                                    return FollowEnd::Full;
                                }
                            }
                            "error" => {
                                let fatal = serde_json::from_str::<serde_json::Value>(&event.data)
                                    .ok()
                                    .and_then(|value| value.get("fatal").and_then(serde_json::Value::as_bool))
                                    == Some(true);
                                if fatal {
                                    return FollowEnd::Closed;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(_) => return FollowEnd::Ended,
            }
        }
    }

    /// Whether the roster could be read: a failed read leaves the names as they were.
    fn refresh_names(&mut self) -> bool {
        let Ok(roster) = self.source.members(&self.room, &self.member, &self.app_word) else {
            return false;
        };
        if let Some(seq) = roster.seq {
            if let Some(feed) = lock(&self.hub).rooms.get_mut(&self.room) {
                feed.bridge_seq = feed.bridge_seq.max(seq);
            }
        }
        lock(&self.hub).set_agents(&self.room, &roster);
        for member in roster.members {
            self.names.insert(member.id, member.shown);
        }
        true
    }

    fn name_of(&mut self, id: &str) -> String {
        match id {
            ROOM_SENDER => return "Room".to_string(),
            APP_SENDER => return "You (via Gyredeck)".to_string(),
            OWNER_SENDER => return OWNER_LABEL.to_string(),
            _ => {}
        }
        if !self.names.contains_key(id) {
            self.refresh_names();
        }
        self.names.get(id).cloned().unwrap_or_else(|| "Agent".to_string())
    }

    fn relay(&mut self, message: WireMessage) -> Forwarded {
        // Posted under the name the room showed when it was said, so a name declared after
        // Connect shows in Discord too, and later lines addressed to that member use it.
        // The line names its sender as it was then; who is who now is the roster's to say, so a
        // name unlike the one held sends the reader to the roster, never into the cache.
        if self.names_stale && self.refresh_names() {
            self.names_stale = false;
        }
        let sender = match message.from_shown.as_deref().map(str::trim).filter(|shown| !shown.is_empty()) {
            Some(shown) if ![ROOM_SENDER, APP_SENDER, OWNER_SENDER].contains(&message.from.as_str()) => {
                let held = self.names.get(&message.from).map(String::as_str);
                if held != Some(shown) && self.shown_checked.get(&message.from).map(String::as_str) != Some(shown) {
                    if self.refresh_names() {
                        self.shown_checked.insert(message.from.clone(), shown.to_string());
                    } else {
                        self.names_stale = true;
                    }
                }
                shown.to_string()
            }
            _ => self.name_of(&message.from),
        };
        let to = match message.to.as_deref() {
            None | Some("everyone") => "everyone".to_string(),
            Some(id) if self.names.contains_key(id) || [APP_SENDER, ROOM_SENDER, OWNER_SENDER].contains(&id) => self.name_of(id),
            Some(other) => {
                self.refresh_names();
                self.names.get(other).cloned().unwrap_or_else(|| other.to_string())
            }
        };
        let from_room = message.from == ROOM_SENDER;
        let kind = match message.kind.as_deref() {
            Some("notice") if from_room && message.topic.as_deref() == Some("heavy") => HEAVY_KIND.to_string(),
            Some(kind @ ("ask" | "tell" | "reaction" | "notice")) => kind.to_string(),
            _ => "tell".to_string(),
        };
        // The person, by either of their voices: an ask to them is the one that pings (#205).
        let to_owner = kind == "ask" && matches!(message.to.as_deref(), Some(OWNER_SENDER | APP_SENDER));
        let yes_no = kind == "ask" && message.yes_no == Some(serde_json::Value::Bool(true));
        let approval = if kind == "ask" && message.to.as_deref() == Some(OWNER_SENDER) {
            message.approval.as_ref().and_then(Approval::parse)
        } else {
            None
        };
        let mut hub = lock(&self.hub);
        let open = approval.is_some() && hub.rooms.get_mut(&self.room).is_some_and(|feed| approvals::make_room(&mut feed.approvals, Instant::now()));
        // A command only the terminal approves (#374) is withheld like one past the open cap: shown
        // as its act, asking for no code, and remembered as used so a code under it is refused.
        let terminal_only = approval.as_ref().and_then(Approval::terminal_only);
        let withheld = approval.is_some() && (!open || terminal_only.is_some());
        let requested = approval.clone().map(|approval| Requested { approval, requester: message.from.clone(), read_at: Instant::now(), used: withheld });
        let mut text = match &approval {
            Some(approval) if terminal_only.is_some() => approval.not_approvable(TERMINAL_ONLY),
            Some(approval) if withheld => approval.not_approvable(TOO_MANY_OPEN),
            _ => message.text,
        };
        // The child uploads what a path names, so a path outside the room's folder never
        // reaches it; the line says a file was left out (#375).
        let (files, outside): (Vec<FileRef>, Vec<FileRef>) = message.files.into_iter().partition(|file| in_room_folder(&self.attachments, &self.room, &file.path));
        for file in outside {
            text.push_str(&format!("\n(file not relayed: {})", file.name));
        }
        let forwarded = hub.forward(ToChild::Message {
            room: self.room.clone(),
            seq: message.seq,
            sender,
            to,
            kind,
            text,
            ts: message.ts.unwrap_or_default(),
            sender_id: Some(message.from),
            to_owner,
            yes_no,
            approval,
            withheld,
            files,
        });
        // Only a line taken now is a request: a seq seen before keeps what it had, used or not.
        if let (Forwarded::Taken, Some(requested), Some(feed)) = (&forwarded, requested, hub.rooms.get_mut(&self.room)) {
            feed.approvals.insert(message.seq, requested);
        }
        drop(hub);
        // The room's notices are where joins and departures are said.
        if from_room {
            self.refresh_names();
        }
        forwarded
    }
}

/// Follows the bridge's event stream and notes, per session, whether it is working (#205).
struct PresenceReader {
    source: Arc<dyn RoomSource>,
    hub: Arc<Mutex<Hub>>,
    stop: Arc<AtomicBool>,
}

impl PresenceReader {
    fn run(self) {
        let mut backoff = Duration::from_secs(1);
        while !self.stop.load(Ordering::SeqCst) {
            if let Ok(stream) = self.source.events() {
                backoff = Duration::from_secs(1);
                self.follow(stream);
                continue;
            }
            let until = Instant::now() + backoff;
            while Instant::now() < until {
                if self.stop.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(READER_POLL.min(until.saturating_duration_since(Instant::now())));
            }
            backoff = (backoff * 2).min(READER_BACKOFF_MAX);
        }
    }

    fn follow(&self, mut stream: Box<dyn Read + Send>) {
        let mut parser = SseParser::default();
        let mut buffer = [0_u8; 8192];
        while !self.stop.load(Ordering::SeqCst) {
            match stream.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    for event in parser.feed(&buffer[..read]) {
                        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
                            continue;
                        };
                        let kind = value.get("type").and_then(serde_json::Value::as_str).unwrap_or(&event.name);
                        if let Some(id) = value.get("conversationId").and_then(serde_json::Value::as_str) {
                            lock(&self.hub).note_presence(id, kind, Instant::now());
                        }
                    }
                }
                Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(_) => return,
            }
        }
    }
}

enum FollowEnd {
    /// The stream ended; open it again.
    Ended,
    /// The room said it has ended.
    Closed,
    /// A refused ACK already let the room go, with its own reason; nothing is left to end.
    LetGo,
    /// The child holds too much unacknowledged; stop reading until it catches up.
    Full,
    /// The journal refused a write; back off, then read again from `since`.
    Blocked,
}

struct SseEvent {
    name: String,
    data: String,
}

/// Server-sent events from bytes that may arrive cut anywhere.
#[derive(Default)]
struct SseParser {
    pending: Vec<u8>,
    name: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&raw[..raw.len() - 1]).trim_end_matches('\r').to_string();
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(SseEvent {
                        name: self.name.take().unwrap_or_else(|| "message".to_string()),
                        data: self.data.join("\n"),
                    });
                }
                self.name = None;
                self.data.clear();
            } else if let Some(value) = line.strip_prefix("event:") {
                self.name = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("data:") {
                self.data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
            }
        }
        events
    }
}

// ── the real dependencies ──

/// One value in the team's data-protection keychain group (#288).
#[cfg(target_os = "macos")]
struct TeamSlot(&'static str);

#[cfg(target_os = "macos")]
impl TeamSlot {
    fn options(&self) -> security_framework::passwords::PasswordOptions {
        let mut options = security_framework::passwords::PasswordOptions::new_generic_password(KEYCHAIN_SERVICE, self.0);
        options.use_protected_keychain();
        options
    }
}

#[cfg(target_os = "macos")]
impl secrets::Slot for TeamSlot {
    fn read(&self) -> Result<Option<Vec<u8>>, i32> {
        match security_framework::passwords::generic_password(self.options()) {
            Ok(bytes) => {
                // An item an earlier build wrote can be read only while the Mac is unlocked: moved
                // to after-first-unlock in place, once per launch, the first time it is read; a refused move is said.
                if let Err(status) = team_keychain::settle(self.0) {
                    eprintln!("Gyredeck could not make its Discord {} readable while the Mac is locked: {}", self.0, secrets::describe(status));
                }
                Ok(Some(bytes))
            }
            Err(error) if error.code() == secrets::NOT_FOUND => Ok(None),
            Err(error) => Err(error.code()),
        }
    }
    fn write(&self, value: &[u8]) -> Result<(), i32> {
        team_keychain::write(self.0, value)
    }
    fn delete(&self) -> Result<(), i32> {
        match security_framework::passwords::delete_generic_password_options(self.options()) {
            Err(error) if error.code() != secrets::NOT_FOUND => Err(error.code()),
            _ => Ok(()),
        }
    }
}

/// The same name in the file keychain, where ad-hoc builds kept it before #288. Only the
/// `SecKeychain*` calls reach it alone: for a build with a keychain access group, a `SecItem*`
/// query without the data-protection flag reaches the team's item too, and the first version
/// of this deleted the token it had just saved (found by the migration test on real builds).
#[cfg(target_os = "macos")]
struct FileSlot(&'static str);

/// The team's items, readable after the Mac's first unlock — a locked screen included — and on
/// this Mac only (#325). The crate's own write searches by every attribute it sets, so an item
/// already there with another accessibility is not found to update; these calls name the item
/// by class, service, account and keychain alone, and set the accessibility as an attribute.
#[cfg(target_os = "macos")]
mod team_keychain {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::{CFString, CFStringRef};
    use std::collections::HashSet;
    use std::ffi::c_void;
    use std::sync::Mutex;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecUseDataProtectionKeychain: CFStringRef;
        static kSecValueData: CFStringRef;
        static kSecAttrAccessible: CFStringRef;
        static kSecAttrAccessibleAfterFirstUnlock: CFStringRef;
        fn SecItemAdd(attributes: *const c_void, result: *mut *const c_void) -> i32;
        fn SecItemUpdate(query: *const c_void, attributes: *const c_void) -> i32;
    }

    const NOT_FOUND: i32 = super::secrets::NOT_FOUND;
    static SETTLED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

    fn key(name: CFStringRef) -> CFString {
        unsafe { CFString::wrap_under_get_rule(name) }
    }

    fn query(account: &str) -> Vec<(CFString, CFType)> {
        unsafe {
            vec![
                (key(kSecClass), key(kSecClassGenericPassword).as_CFType()),
                (key(kSecAttrService), CFString::new(super::KEYCHAIN_SERVICE).as_CFType()),
                (key(kSecAttrAccount), CFString::new(account).as_CFType()),
                (key(kSecUseDataProtectionKeychain), CFBoolean::true_value().as_CFType()),
            ]
        }
    }

    fn after_first_unlock() -> (CFString, CFType) {
        unsafe { (key(kSecAttrAccessible), key(kSecAttrAccessibleAfterFirstUnlock).as_CFType()) }
    }

    fn update(account: &str, mut attributes: Vec<(CFString, CFType)>) -> i32 {
        attributes.push(after_first_unlock());
        let query = CFDictionary::from_CFType_pairs(&query(account));
        let attributes = CFDictionary::from_CFType_pairs(&attributes);
        unsafe { SecItemUpdate(query.as_concrete_TypeRef() as *const c_void, attributes.as_concrete_TypeRef() as *const c_void) }
    }

    /// Replace the value in place, or add it: never a delete first, so no moment holds nothing.
    pub(super) fn write(account: &'static str, value: &[u8]) -> Result<(), i32> {
        let data = (unsafe { key(kSecValueData) }, CFData::from_buffer(value).as_CFType());
        match update(account, vec![data.clone()]) {
            0 => {}
            NOT_FOUND => {
                let mut attributes = query(account);
                attributes.push(data);
                attributes.push(after_first_unlock());
                let attributes = CFDictionary::from_CFType_pairs(&attributes);
                let status = unsafe { SecItemAdd(attributes.as_concrete_TypeRef() as *const c_void, std::ptr::null_mut()) };
                if status != 0 {
                    return Err(status);
                }
            }
            status => return Err(status),
        }
        settled(account);
        Ok(())
    }

    /// The accessibility of an item already there, moved once per launch. A refused move is
    /// said and tried again at the next read: `SecItemUpdate` changes nothing when it fails, so
    /// the value stays as it was, readable while the Mac is unlocked.
    pub(super) fn settle(account: &'static str) -> Result<(), i32> {
        settle_with(account, || update(account, Vec::new()))
    }

    pub(super) fn settle_with(account: &'static str, update: impl FnOnce() -> i32) -> Result<(), i32> {
        if is_settled(account) {
            return Ok(());
        }
        // Called once the item was read, so an update that finds nothing has moved nothing.
        match update() {
            0 => {
                settled(account);
                Ok(())
            }
            status => Err(status),
        }
    }

    fn is_settled(account: &'static str) -> bool {
        SETTLED.lock().map(|set| set.as_ref().is_some_and(|set| set.contains(account))).unwrap_or(false)
    }

    fn settled(account: &'static str) {
        if let Ok(mut set) = SETTLED.lock() {
            set.get_or_insert_with(HashSet::new).insert(account);
        }
    }
}

#[cfg(target_os = "macos")]
mod file_keychain {
    use std::ffi::c_void;
    use std::os::raw::c_char;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        fn SecKeychainFindGenericPassword(
            keychains: *const c_void,
            service_len: u32,
            service: *const c_char,
            account_len: u32,
            account: *const c_char,
            password_len: *mut u32,
            password: *mut *mut c_void,
            item: *mut *mut c_void,
        ) -> i32;
        fn SecKeychainItemDelete(item: *mut c_void) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(object: *const c_void);
    }

    /// Delete the item without asking for its data, so no ACL prompt; macOS answers for itself.
    pub(super) fn delete(service: &str, account: &str) -> Result<(), i32> {
        let mut item: *mut c_void = std::ptr::null_mut();
        // SAFETY: lengths match the buffers; no password is requested; the item is released below.
        let found = unsafe {
            SecKeychainFindGenericPassword(
                std::ptr::null(),
                service.len() as u32,
                service.as_ptr().cast(),
                account.len() as u32,
                account.as_ptr().cast(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut item,
            )
        };
        if found != 0 {
            return Err(found);
        }
        // SAFETY: `item` is the reference macOS just returned, released exactly once.
        let deleted = unsafe { SecKeychainItemDelete(item) };
        unsafe { CFRelease(item.cast_const()) };
        if deleted == 0 { Ok(()) } else { Err(deleted) }
    }
}

#[cfg(target_os = "macos")]
impl secrets::Slot for FileSlot {
    fn read(&self) -> Result<Option<Vec<u8>>, i32> {
        match security_framework::os::macos::passwords::find_generic_password(None, KEYCHAIN_SERVICE, self.0) {
            Ok((password, _)) => Ok(Some(password.to_vec())),
            Err(error) if error.code() == secrets::NOT_FOUND => Ok(None),
            Err(error) => Err(error.code()),
        }
    }
    fn write(&self, value: &[u8]) -> Result<(), i32> {
        let keychain = security_framework::os::macos::keychain::SecKeychain::default().map_err(|error| error.code())?;
        keychain.set_generic_password(KEYCHAIN_SERVICE, self.0, value).map_err(|error| error.code())
    }
    fn delete(&self) -> Result<(), i32> {
        match file_keychain::delete(KEYCHAIN_SERVICE, self.0) {
            Err(code) if code != secrets::NOT_FOUND => Err(code),
            _ => Ok(()),
        }
    }
}

/// Which saved item macOS would not hand over, and what to tell the person.
fn keychain_refused(what: &str, why: &str) -> (String, String) {
    (what.to_string(), format!("Gyredeck could not read its saved Discord {what}: {why}"))
}

#[cfg(target_os = "macos")]
fn keychain_read(account: &'static str, moved: &'static str) -> Result<Option<Vec<u8>>, Refusal> {
    match secrets::read(&TeamSlot(account), &TeamSlot(moved), &FileSlot(account)) {
        secrets::Read::Found(bytes) => Ok(Some(bytes)),
        secrets::Read::Absent => Ok(None),
        secrets::Read::Refused(why) => Err(Refusal { why, locked: false }),
        secrets::Read::Locked(why) => Err(Refusal { why, locked: true }),
    }
}

struct KeychainLosses;

impl LossStore for KeychainLosses {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        #[cfg(target_os = "macos")]
        {
            keychain_read(KEYCHAIN_LOSS_ACCOUNT, KEYCHAIN_LOSS_MOVED).map_err(|refusal| refusal.why)
        }
        #[cfg(not(target_os = "macos"))]
        Ok(None)
    }

    fn write(&self, value: &[u8]) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::write(&TeamSlot(KEYCHAIN_LOSS_ACCOUNT), &TeamSlot(KEYCHAIN_LOSS_MOVED), &FileSlot(KEYCHAIN_LOSS_ACCOUNT), value)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = value;
            Err("Keychain writes require macOS".to_string())
        }
    }

    fn delete(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::delete(&TeamSlot(KEYCHAIN_LOSS_ACCOUNT), &TeamSlot(KEYCHAIN_LOSS_MOVED), &FileSlot(KEYCHAIN_LOSS_ACCOUNT))
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }
}

struct KeychainApprovals;

impl LossStore for KeychainApprovals {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        #[cfg(target_os = "macos")]
        {
            keychain_read(KEYCHAIN_APPROVAL_ACCOUNT, KEYCHAIN_APPROVAL_MOVED).map_err(|refusal| refusal.why)
        }
        #[cfg(not(target_os = "macos"))]
        Ok(None)
    }

    fn write(&self, value: &[u8]) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::write(&TeamSlot(KEYCHAIN_APPROVAL_ACCOUNT), &TeamSlot(KEYCHAIN_APPROVAL_MOVED), &FileSlot(KEYCHAIN_APPROVAL_ACCOUNT), value)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = value;
            Err("Keychain writes require macOS".to_string())
        }
    }

    fn delete(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::delete(&TeamSlot(KEYCHAIN_APPROVAL_ACCOUNT), &TeamSlot(KEYCHAIN_APPROVAL_MOVED), &FileSlot(KEYCHAIN_APPROVAL_ACCOUNT))
                .map_err(|why| format!("Could not remove the approval code from the Keychain: {why}"))
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }
}

struct KeychainOwner;

impl OwnerStore for KeychainOwner {
    fn read(&self) -> Result<Option<Owner>, Refusal> {
        #[cfg(target_os = "macos")]
        {
            owner_record(keychain_read(KEYCHAIN_OWNER_ACCOUNT, KEYCHAIN_OWNER_MOVED)?).map_err(|why| Refusal { why, locked: false })
        }
        #[cfg(not(target_os = "macos"))]
        Ok(None)
    }

    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String> {
        let record = serde_json::json!({ "id": owner.id, "username": owner.username, "pairedAt": paired_at }).to_string();
        #[cfg(target_os = "macos")]
        {
            secrets::write(&TeamSlot(KEYCHAIN_OWNER_ACCOUNT), &TeamSlot(KEYCHAIN_OWNER_MOVED), &FileSlot(KEYCHAIN_OWNER_ACCOUNT), record.as_bytes())
                .map_err(|why| format!("Could not save the owner in the Keychain: {why}"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = record;
            Err("Keychain writes require macOS".to_string())
        }
    }

    fn delete(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::delete(&TeamSlot(KEYCHAIN_OWNER_ACCOUNT), &TeamSlot(KEYCHAIN_OWNER_MOVED), &FileSlot(KEYCHAIN_OWNER_ACCOUNT))
                .map_err(|why| format!("Could not remove the owner from the Keychain: {why}"))
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }
}

struct KeychainTokens;

impl TokenStore for KeychainTokens {
    fn read(&self) -> Result<Option<BotToken>, String> {
        #[cfg(target_os = "macos")]
        {
            let Some(bytes) = keychain_read(KEYCHAIN_ACCOUNT, KEYCHAIN_MOVED).map_err(|refusal| refusal.why)? else {
                return Ok(None);
            };
            let text = String::from_utf8(bytes).map_err(|_| "the saved token is not text".to_string())?;
            BotToken::parse(&text).map(Some).map_err(|_| "the saved token is not a bot token".to_string())
        }
        #[cfg(not(target_os = "macos"))]
        Ok(None)
    }

    fn write(&self, token: &BotToken) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::write(&TeamSlot(KEYCHAIN_ACCOUNT), &TeamSlot(KEYCHAIN_MOVED), &FileSlot(KEYCHAIN_ACCOUNT), token.0.as_bytes())
                .map_err(|why| format!("Could not save the token in the Keychain: {why}"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = token;
            Err("Keychain writes require macOS".to_string())
        }
    }

    fn delete(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            secrets::delete(&TeamSlot(KEYCHAIN_ACCOUNT), &TeamSlot(KEYCHAIN_MOVED), &FileSlot(KEYCHAIN_ACCOUNT))
                .map_err(|why| format!("Could not remove the token from the Keychain: {why}"))
        }
        #[cfg(not(target_os = "macos"))]
        Ok(())
    }
}

struct ConfigSettings;

impl SettingsStore for ConfigSettings {
    fn get(&self, key: &str) -> Option<serde_json::Value> {
        standalone_bridge::config_value(key)
    }

    fn set(&self, changes: &[(&str, Option<serde_json::Value>)]) -> Result<(), String> {
        standalone_bridge::write_config_values(changes)
    }
}

struct BridgeActs;

impl RoomActs for BridgeActs {
    fn founded(&self, room: &str) -> bool {
        standalone_bridge::founded_room(room)
    }

    fn join_relay(&self, room: &str, member: &str, app_word: &str) -> Result<(), String> {
        standalone_bridge::sync_join_relay(room, member, app_word).map(|_| ())
    }

    fn leave(&self, room: &str, member: &str, app_word: &str) -> Result<(), String> {
        standalone_bridge::sync_leave(room, member, app_word)
    }

    fn post_owner(&self, room: &str, post: &OwnerPost, app_word: &str) -> Result<u64, Refused> {
        let target = standalone_bridge::BridgeTarget::configured()
            .map_err(|error| Refused { message: format!("Gyredeck could not reach its bridge: {error}"), names: None })?;
        post_owner_to(&target, room, post, app_word)
    }

    fn refresh_usage(&self) -> Vec<UsageRefresh> {
        crate::refresh_all_usage()
    }
}

/// The body of one owner post: `files` only when there are some, each as its path alone (#375).
fn owner_post_body(post: &OwnerPost) -> serde_json::Value {
    let mut body = serde_json::json!({
        "from": OWNER_SENDER,
        "to": post.to,
        "kind": post.kind,
        "text": post.text,
        "discordMessageId": post.discord_message_id,
    });
    if let Some(seq) = post.in_reply_to {
        body["inReplyTo"] = serde_json::Value::from(seq);
    }
    if let Some(approved) = &post.approved {
        body["approved"] = serde_json::to_value(approved).unwrap_or_default();
    }
    if !post.files.is_empty() {
        body["files"] = post.files.iter().map(|file| serde_json::json!({ "path": file.path })).collect();
    }
    body
}

/// Publish one owner post on `target` with the machine token and the app's word (#205).
pub(crate) fn post_owner_to(target: &standalone_bridge::BridgeTarget, room: &str, post: &OwnerPost, app_word: &str) -> Result<u64, Refused> {
    if !valid_sync_code(room) {
        return Err(Refused { message: "Not a room code".to_string(), names: None });
    }
    let body = owner_post_body(post);
    let (status, value) = standalone_bridge::bridge_request_to(target, "POST", &format!("/mail/{room}"), Some(body.to_string()), Duration::from_secs(3), Some(app_word))
        .map_err(|error| Refused { message: format!("Gyredeck could not reach its bridge: {error}"), names: None })?;
    // 📨 only for a seq the bridge says it published.
    if status == 202 && value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        if let Some(seq) = value.get("seq").and_then(serde_json::Value::as_u64) {
            return Ok(seq);
        }
    }
    Err(Refused {
        message: value
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("The room did not take it (status {status})")),
        names: value.get("names").and_then(serde_json::Value::as_array).map(|names| names.iter().filter_map(serde_json::Value::as_str).map(ToOwned::to_owned).collect()),
    })
}

/// The running bridge; `target` names one a test started, `None` the configured one.
struct BridgeSource {
    target: Option<standalone_bridge::BridgeTarget>,
}

impl BridgeSource {
    fn target(&self) -> Result<standalone_bridge::BridgeTarget, SourceError> {
        match &self.target {
            Some(target) => Ok(target.clone()),
            None => standalone_bridge::BridgeTarget::configured().map_err(|_| SourceError::Unavailable),
        }
    }
}

impl RoomSource for BridgeSource {
    fn members(&self, room: &str, as_id: &str, app_word: &str) -> Result<Roster, SourceError> {
        let target = self.target()?;
        let (status, value) = standalone_bridge::bridge_request_to(
            &target,
            "GET",
            &format!("/sync/rooms?as={as_id}"),
            None,
            Duration::from_millis(1500),
            Some(app_word),
        )
        .map_err(|_| SourceError::Unavailable)?;
        if !(200..300).contains(&status) {
            return Err(SourceError::Unavailable);
        }
        if value.get("room").and_then(serde_json::Value::as_str) != Some(room) {
            return Err(SourceError::Removed);
        }
        Ok(Roster {
            members: parse_members(&value),
            created_at: value.get("createdAt").and_then(serde_json::Value::as_u64),
            seq: value.get("seq").and_then(serde_json::Value::as_u64),
        })
    }

    fn status(&self, room: &str, app_word: &str) -> Result<serde_json::Value, SourceError> {
        let target = self.target()?;
        let (status, value) = standalone_bridge::bridge_request_to(&target, "GET", &format!("/sync/rooms/{room}/status"), None, Duration::from_millis(1500), Some(app_word))
            .map_err(|_| SourceError::Unavailable)?;
        if status == 404 {
            return Err(SourceError::Removed);
        }
        if !(200..300).contains(&status) {
            return Err(SourceError::Unavailable);
        }
        Ok(value)
    }

    fn open(&self, room: &str, as_id: &str, app_word: &str, since: u64) -> Result<Box<dyn Read + Send>, SourceError> {
        let target = self.target()?;
        let (port, token) = (target.port, target.token);
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(1500)).map_err(|_| SourceError::Unavailable)?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        // HTTP/1.0, so the stream comes back unchunked and ends when the bridge ends it.
        let request = format!(
            "GET /mail/{room}/events?as={as_id}&since={since} HTTP/1.0\r\nHost: {}:{port}\r\nAccept: text/event-stream\r\nX-Gyredeck-Token: {token}\r\nX-Gyredeck-Broker: {app_word}\r\n\r\n",
            standalone_bridge::BRIDGE_HOST
        );
        stream.write_all(request.as_bytes()).map_err(|_| SourceError::Unavailable)?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 16 * 1024 || stream.read(&mut byte).map_err(|_| SourceError::Unavailable)? == 0 {
                return Err(SourceError::Unavailable);
            }
            head.push(byte[0]);
        }
        let status = String::from_utf8_lossy(&head)
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        match status {
            200 => {
                let _ = stream.set_read_timeout(Some(READER_POLL));
                Ok(Box::new(stream))
            }
            // A room with members answers a reader it does not let in with 403; 401 is the
            // answer for a code with no room behind it, which is how a closed room is met.
            401 | 404 => Err(SourceError::Gone),
            403 => Err(SourceError::Removed),
            _ => Err(SourceError::Unavailable),
        }
    }

    fn ack(&self, room: &str, as_id: &str, app_word: &str, seq: u64) -> Result<(), SourceError> {
        let target = self.target()?;
        let body = serde_json::json!({ "as": as_id, "seq": seq }).to_string();
        match standalone_bridge::bridge_request_to(&target, "POST", &format!("/mail/{room}/relay-ack"), Some(body), Duration::from_millis(1500), Some(app_word)) {
            Ok((200, _)) => Ok(()),
            Ok((404, value)) if value.get("error").and_then(serde_json::Value::as_str) == Some("no_such_room") => Err(SourceError::Gone),
            Ok((404, _)) => Err(SourceError::Removed),
            Ok(_) | Err(_) => Err(SourceError::Unavailable),
        }
    }

    fn events(&self) -> Result<Box<dyn Read + Send>, SourceError> {
        let target = self.target()?;
        let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), target.port);
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(1500)).map_err(|_| SourceError::Unavailable)?;
        let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
        let request = format!(
            "GET /events HTTP/1.0\r\nHost: {}:{}\r\nAccept: text/event-stream\r\nX-Gyredeck-Token: {}\r\n\r\n",
            standalone_bridge::BRIDGE_HOST,
            target.port,
            target.token
        );
        stream.write_all(request.as_bytes()).map_err(|_| SourceError::Unavailable)?;
        let _ = stream.set_read_timeout(Some(READER_POLL));
        Ok(Box::new(stream))
    }

    fn generation(&self) -> u64 {
        // A bridge a test started is not one this app spawns, so its count does not apply.
        if self.target.is_some() {
            return 0;
        }
        standalone_bridge::bridge_generation()
    }
}

/// The room's members as it shows them: the label, then ` / ` and the person's name.
fn parse_members(value: &serde_json::Value) -> Vec<RoomMember> {
    value
        .get("members")
        .and_then(serde_json::Value::as_array)
        .map(|members| {
            members
                .iter()
                .filter_map(|member| {
                    let id = member.get("conversationId")?.as_str()?.to_string();
                    let label = member.get("provider").and_then(serde_json::Value::as_str).unwrap_or("Agent");
                    // The bridge's own shown form (#383); an older bridge sends none, and then
                    // the label and name as it showed them.
                    let shown = match (member.get("shown").and_then(serde_json::Value::as_str), member.get("name").and_then(serde_json::Value::as_str)) {
                        (Some(shown), _) if !shown.is_empty() => shown.to_string(),
                        (_, Some(name)) if !name.is_empty() => format!("{label} / {name}"),
                        _ => label.to_string(),
                    };
                    Some(RoomMember { id, shown })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;

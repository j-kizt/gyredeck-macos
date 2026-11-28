//! The mailbox broker: verified process identity plus first-claim session binding.
//!
//! Every hook and every agent on this machine runs as the same Unix user, and a hook is a
//! process that lives for milliseconds, so nothing it can send — a token read from a file,
//! a `?as=` it chose — says *which* session is asking. The only party that can say anything
//! about the asker is the operating system: a Unix socket tells its listener who connected,
//! the kernel keeps every process's parent, and a signed binary carries an identity the
//! kernel will vouch for. This module listens on such a socket, asks the OS for the peer,
//! walks past any shell to the first real ancestor — the CLI that spawned the hook —
//! checks that ancestor is a known, signed CLI, and binds it to the session id the hook
//! names. A later `collect` from a hook of the same ancestor is served for the bound
//! session: the broker chooses the mailbox, the hook never names one.
//!
//! What this is, in the words agreed with Codex and Antigravity on 2026-10-10: **verified
//! process identity plus first-claim session binding**. The signature check says the
//! process is a genuine `claude` or `agy`; the binding says it was the first such process
//! to claim this id while it lives. Neither proves the id is *its* — a second genuine CLI
//! claiming an id before its owner, or after the owner exits, is the hole that remains, and
//! it is written down rather than papered over. Never call it proof of identity.
//!
//! Release 1 of three (#119): the broker exists and new hooks prefer it; the bridge still
//! serves `?as=` over TCP for hooks that do not. Codex needs no binding — its adapters never
//! read mail; the bridge pushes into the thread and harvests the reply — so its mailbox has
//! no legitimate external reader at all. macOS only: the OS calls are `LOCAL_PEERTOKEN`,
//! `proc_pidinfo`, `proc_pidpath` and the Security framework; elsewhere the listener is a
//! seam that answers `unsupported`, so a hook there falls back without guessing.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

/// The protocol version a request must carry and every answer carries.
pub(crate) const PROTOCOL_VERSION: u64 = 1;
/// The most a request line may carry. A hook sends a session id and a number.
const MAX_REQUEST_BYTES: usize = 4 * 1024;
/// How long one connection may take between connecting and finishing its line.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How many connections are served at once. A hook sends one line; a flood waits.
const MAX_IN_FLIGHT: usize = 8;
/// How many sessions may be bound at once. One per live CLI; a flood is refused, not grown.
const MAX_BINDINGS: usize = 512;
/// How many sessions the protection ledger holds before a new one is refused. It is
/// append-only for the life of the app — nothing in it is ever served the old path again
/// — so past the cap a bind fails closed rather than a member falling out.
const MAX_PROTECTED: usize = 65_536;
/// How many shells the walk steps past between the hook and the CLI that ran it.
const MAX_SHELL_DEPTH: usize = 4;
/// The most messages one collect may take, whatever the hook asks.
const MAX_COLLECT: u64 = 1_000;
/// How many entries (messages and missed notes) one session may have parked (#332). Past it
/// the oldest messages are folded into their room's missed count, so a loss is told, not hidden.
const MAX_PARKED: usize = MAX_COLLECT as usize;

/// Where the socket lives: its own directory, this user's alone, beside the bridge's config.
pub(crate) fn broker_socket_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("gyredeck")
            .join("broker")
            .join("gyredeck.broker.sock"),
    )
}

/// A process the OS can vouch for three times over: its pid, the unique id the kernel
/// assigns once and never reuses (`p_uniqueid`), and when it started. A pid the kernel has
/// handed to something else is a different process here however quickly it was reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ProcessKey {
    pub pid: i32,
    pub unique_id: u64,
    /// Microseconds since the epoch — the full precision the kernel keeps.
    pub start_time_us: u64,
}

/// The CLIs a hook may be bound through, and the signing identity each must carry.
///
/// Measured on 2026-10-10: `claude` is `com.anthropic.claude-code` under Anthropic PBC's
/// Developer ID (team Q6L2SF6YDW); `agy` is `cli` under Google LLC's (team EQHXZ8M8AV).
/// The requirement is the Developer ID form — identifier, Apple's anchor, the Developer
/// ID intermediate, a Developer ID leaf for that team — which is what each binary's own
/// designated requirement spells out. A team id alone would admit every other binary the
/// same vendor signs; the identifier narrows it to the CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownCli {
    Claude,
    Antigravity,
}

impl KnownCli {
    pub(crate) fn from_executable_name(name: &str) -> Option<Self> {
        match name {
            "claude" => Some(Self::Claude),
            // The npm package installs the same signed binary as `bin/claude.exe` (2.1.x,
            // measured 2026-11-02): that name is what the OS reports, and the signature is
            // still checked against Claude's requirement, so the name alone grants nothing.
            "claude.exe" => Some(Self::Claude),
            "agy" => Some(Self::Antigravity),
            // agy updates itself in place: the running binary is renamed `agy.<digits>.old`
            // and a session that was bound as `agy` keeps running from it. Its signature is
            // still checked against agy's requirement, so the name alone grants nothing
            // (#178 — the session was bound, then refused, and could read nowhere).
            _ if name
                .strip_prefix("agy.")
                .and_then(|rest| rest.strip_suffix(".old"))
                .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())) =>
            {
                Some(Self::Antigravity)
            }
            _ => None,
        }
    }

    pub(crate) fn requirement(self) -> &'static str {
        match self {
            Self::Claude => "identifier \"com.anthropic.claude-code\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"Q6L2SF6YDW\"",
            Self::Antigravity => "identifier \"cli\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"EQHXZ8M8AV\"",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Antigravity => "agy",
        }
    }
}

/// What the OS said about the far end of a connection and about the CLI behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    /// The connecting process — the hook.
    pub process: ProcessKey,
    /// The pid generation the kernel stamped into the peer's audit token. It is compared
    /// with the kernel's current generation for that pid before anything else is read: a
    /// pid handed to another process between the connect and the lookup fails right here.
    pub pid_version: u32,
    /// Every process between the hook and the CLI, hook first, ancestor last — the shells
    /// the walk stepped past included — each with the pid generation the kernel had for it
    /// when it was looked at. `exec` keeps a process's pid, unique id and start time and
    /// changes only its generation, so the generation is what pins the *code* that was
    /// checked: a CLI that exec'd into something else between the signature check and the
    /// grant is not the process that was verified. Each link and each edge is re-read
    /// before anything is granted.
    pub chain: Vec<(ProcessKey, u32)>,
    /// The first ancestor that is not a shell: the CLI, if the hook was spawned by one.
    pub ancestor: ProcessKey,
    /// What the ancestor's executable is called.
    pub ancestor_name: String,
}

/// Why an ancestor may not bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ineligible {
    /// Not a CLI this broker knows.
    UnknownExecutable(String),
    /// A known name whose running code does not carry that CLI's signing identity —
    /// an unsigned build, a build from source, or something else wearing the name.
    UnverifiedCode { cli: &'static str, reason: String },
}

/// The one question asked of an ancestor before it may bind, answered by the OS.
pub(crate) type Eligibility = Arc<dyn Fn(&Peer) -> Result<KnownCli, Ineligible> + Send + Sync>;
/// Whether a process the broker remembers is still the one it remembers.
pub(crate) type Liveness = Arc<dyn Fn(ProcessKey) -> bool + Send + Sync>;
/// Whether the whole chain a peer was described by still holds: the same processes, in
/// the same parent-child order, the peer's generation included.
pub(crate) type ChainCheck = Arc<dyn Fn(&Peer) -> bool + Send + Sync>;
/// What a collect does once the broker has decided whose mailbox it is: the bridge call.
/// The bool is `wakingOnly`: a wait's collect, which takes nothing until something in it
/// would wake the session (#244 r2), so quiet mail stays pending at the bridge.
pub(crate) type Collector = Arc<dyn Fn(&str, u64, bool) -> Result<Value, String> + Send + Sync>;
/// What a bind tells the bridge: that this session now reads through the broker, so a
/// collect for it that arrives the old way is an outdated hook (#136). A bind the bridge
/// did not acknowledge is not answered `ok`: the hook withholds the mail for that turn and
/// claims again on the next, rather than being told it is protected while the bridge
/// still serves the old path.
///
/// Told with the binding's generation (#332): a number the broker gives each new binding
/// and never reuses, so the bridge can tell a resumed session's new process from the same
/// process binding again, and an old report arriving late from a newer one.
pub(crate) type BoundReporter = Arc<dyn Fn(&str, u64) -> Result<(), String> + Send + Sync>;
/// What a confirm does once the broker has decided whose session it is (#294): the bridge
/// call that lets that session into a room with the password it was given, as
/// (session, room, password) -> (HTTP status, the bridge's answer). The session is the
/// broker's binding, never a name the caller wrote.
pub(crate) type Confirmer = Arc<dyn Fn(&str, &str, &str) -> Result<(u16, Value), String> + Send + Sync>;
/// What a use does once the broker has decided whose session it is (#374): the bridge call
/// that lets one exact command the owner approved from Discord through, once, as
/// (session, room, command) -> (HTTP status, the bridge's answer). The session is the
/// broker's binding, never a name the caller wrote, so one session's approval cannot be
/// spent by another.
pub(crate) type ApprovalUser = Arc<dyn Fn(&str, &str, &str) -> Result<(u16, Value), String> + Send + Sync>;

/// The room the bound session is in at this moment, as the bridge answers it (#397):
/// session -> (HTTP status, the bridge's answer). Asked with the broker's word, so a hook can
/// learn its own session's room without holding a key, and from the bridge rather than from a
/// batch held since an earlier turn. It reads; nothing is collected or acknowledged.
pub(crate) type RoomReader = Arc<dyn Fn(&str) -> Result<(u16, Value), String> + Send + Sync>;

/// Everything a running broker needs that is not the socket.
#[derive(Clone)]
pub(crate) struct Policy {
    pub eligible: Eligibility,
    pub alive: Liveness,
    pub chain_holds: ChainCheck,
    pub collect: Collector,
    pub report_bound: BoundReporter,
    pub confirm: Confirmer,
    pub use_approval: ApprovalUser,
    pub room_of: RoomReader,
    /// The broker secret the member key is derived from (#403 R2), the one the bridge was
    /// handed. With one, every batch the broker hands carries the key of the session's
    /// generation it is handed for; `None` only in tests that do not look at keys.
    pub member_key_secret: Option<String>,
}

/// The session's member key (#403 R2): HMAC-SHA256 keyed by the broker secret (lowercase hex,
/// as ASCII) over `gyredeck-member-key/v1 NUL session NUL generation`, as lowercase hex. The
/// bridge's `deriveMemberKey` computes the same; a pinned vector in both suites holds them to it.
pub(crate) fn derive_member_key(secret: &str, session: &str, generation: u64) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.to_ascii_lowercase().as_bytes());
    let tag = ring::hmac::sign(&key, format!("gyredeck-member-key/v1\0{session}\0{generation}").as_bytes());
    tag.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A batch is handed with the key of the generation it is handed for, never one it was stored
/// with (#403 R2): a held batch outlives the process, and a key copied into it would be the
/// dead process's.
fn stamp_member_key(batch: &mut Value, policy: &Policy, session: &str, generation: u64) {
    if let (Some(secret), Value::Object(map)) = (policy.member_key_secret.as_deref(), batch) {
        map.insert("memberKey".to_string(), Value::String(derive_member_key(secret, session, generation)));
    }
}

/// The sessions bound to processes, both ways, and the rules that govern them.
#[derive(Default)]
pub(crate) struct Parked {
    messages: Vec<Value>,
    missed: Vec<Value>,
    missed_note: Option<Value>,
    /// The room each parked entry came from, by the bridge's `roomInstance`: a code is
    /// issued again once its room closes, and the new room is no right to read the old one.
    /// Only rooms that still have something parked are kept.
    instances: HashMap<String, String>,
}

impl Parked {
    /// Keeps at most MAX_PARKED entries without losing count of anything: the oldest messages
    /// become their room's missed count, and past that the oldest room's count moves to the
    /// session's own entry, which says how many were lost without saying from where.
    fn bound(&mut self, session: &str) {
        while self.messages.len() + self.missed.len() > MAX_PARKED {
            let (room, count, through) = if !self.messages.is_empty() {
                let message = self.messages.remove(0);
                (message.get("room").and_then(Value::as_str).unwrap_or(session).to_string(), 1, message.get("seq").and_then(Value::as_u64))
            } else {
                let Some(oldest) = self.missed.iter().position(|e| e.get("room").and_then(Value::as_str) != Some(session)) else { break };
                let entry = self.missed.remove(oldest);
                (session.to_string(), entry.get("count").and_then(Value::as_u64).unwrap_or(1), None)
            };
            self.fold(&room, count, through);
        }
        self.forget_empty_rooms();
    }

    fn forget_empty_rooms(&mut self) {
        let held: std::collections::HashSet<&str> =
            self.messages.iter().chain(&self.missed).filter_map(|e| e.get("room").and_then(Value::as_str)).collect();
        self.instances.retain(|room, _| held.contains(room.as_str()));
    }

    /// Parks what a batch from `room` (that room, by `instance`) held for the session. What
    /// is already parked from an earlier room under the same code becomes a counted loss.
    fn park(&mut self, session: &str, room: Option<&str>, instance: Option<&str>, messages: Vec<Value>, missed: Vec<Value>) {
        if messages.is_empty() && missed.is_empty() {
            return;
        }
        if let Some(room) = room {
            if self.instances.get(room).map(String::as_str) != instance {
                self.lose_room(session, room);
            }
            match instance {
                Some(instance) => self.instances.insert(room.to_string(), instance.to_string()),
                None => self.instances.remove(room),
            };
        }
        self.messages.extend(messages);
        self.missed.extend(missed);
    }

    /// Turns everything parked from `room` into the session's own count: told, not handed.
    fn lose_room(&mut self, session: &str, room: &str) {
        if room == session {
            return;
        }
        let from = |entry: &Value| entry.get("room").and_then(Value::as_str) == Some(room);
        let lost_messages = self.messages.iter().filter(|e| from(e)).count() as u64;
        let lost_missed: u64 = self.missed.iter().filter(|e| from(e)).map(|e| e.get("count").and_then(Value::as_u64).unwrap_or(1)).sum();
        self.messages.retain(|e| !from(e));
        self.missed.retain(|e| !from(e));
        self.instances.remove(room);
        if lost_messages + lost_missed > 0 {
            self.fold(session, lost_messages + lost_missed, None);
        }
    }

    fn fold(&mut self, room: &str, count: u64, through: Option<u64>) {
        if self.missed_note.is_none() {
            self.missed_note = Some(json!(
                "Messages addressed to you were dropped while you were away from their room. They cannot be recovered. Ask whoever was speaking to repeat anything you needed."
            ));
        }
        let existing = self.missed.iter_mut().find(|e| e.get("room").and_then(Value::as_str) == Some(room));
        let Some(entry) = existing else {
            let mut entry = json!({ "room": room, "count": count });
            if let Some(seq) = through {
                entry["throughSeq"] = json!(seq);
            }
            self.missed.push(entry);
            return;
        };
        entry["count"] = json!(entry.get("count").and_then(Value::as_u64).unwrap_or(0) + count);
        if let Some(seq) = through {
            if entry.get("throughSeq").and_then(Value::as_u64).is_none_or(|was| seq > was) {
                entry["throughSeq"] = json!(seq);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Bindings {
    by_session: HashMap<String, ProcessKey>,
    by_process: HashMap<ProcessKey, String>,
    /// Processes that claimed a second session while bound to a first. The broker does not
    /// pick which of the two was meant: such a process is served nothing until it exits.
    ambiguous: std::collections::HashSet<ProcessKey>,
    /// The protection ledger: every session a bind ever admitted, whether or not its
    /// holder is still bound — a holder that turned ambiguous loses its binding, not the
    /// session's protection. Append-only; what a freshly spawned bridge is told to refuse
    /// the old path for. Written under the same lock as the binding and before the bridge
    /// is told, so a snapshot taken at any moment holds every session any bridge has
    /// acknowledged or will.
    protected: std::collections::HashSet<String>,
    /// The binding generation a bridge acknowledged for each session (#332). A request is
    /// served only when this is the session's current generation: a claim the bridge never
    /// heard is a pending claim, and an acknowledgement given to an earlier process is not
    /// one for the process bound now.
    acknowledged: HashMap<String, u64>,
    /// The batch each session was last handed and has not yet acknowledged, by delivery
    /// id. The bridge's cursor moved when the broker collected it; until a hook says it has
    /// the batch, this copy is the only one, so the next collect for that session gets it
    /// again instead of asking the bridge for more. Keyed by session, not process: a CLI
    /// that exits and resumes under a new process is the same session, and its mail must
    /// survive the change — only the session's current verified binding can read or
    /// acknowledge it, and an ambiguous process is refused, never handed it. At least once
    /// while the app runs: a hook that took the batch but whose acknowledgement did not
    /// land is handed it again. Not across an app restart: this lives in the app's memory,
    /// and the bridge's cursor has already moved, so a restart between collect and
    /// acknowledgement loses that batch.
    ///
    /// Each batch carries the generation it was collected for (#332): a new process is not
    /// handed an older one's batch whole, since the room it read may no longer be its own.
    outstanding: HashMap<String, (u64, u64, Value)>,
    /// Room messages and missed notes taken out of an older generation's batch (#332), kept
    /// for the session until a collect shows it confirmed back in **the room they came from**,
    /// then handed over ahead of what came after. Being let into another room is no right to
    /// read this one; mail for a room the session never returns to is never handed out.
    parked: HashMap<String, Parked>,
    /// Sessions with a collect in flight — reserved before the bridge is asked, so a retry
    /// while the first is still running is refused (`busy`, retryable) rather than let two
    /// collects take two batches and one replace the other.
    collecting: std::collections::HashSet<String>,
    next_delivery: u64,
    /// Each session's current binding, by generation (#332): a new process taking the
    /// session gets a new one, the same process binding again keeps its own. Kept after
    /// the holder exits, like the ledger, so the next holder is seen to be new.
    generation: HashMap<String, u64>,
    next_generation: u64,
}

/// Why a bind was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BindRefusal {
    /// Another live process holds this session id.
    Conflict { session: String, holder: ProcessKey },
    /// This process claimed two sessions. It has lost both and is served nothing until it
    /// exits: the broker does not guess which claim was the real one.
    Ambiguous,
    /// The table is full.
    Full,
}

impl Bindings {
    /// Bind a session to the process the OS vouched for.
    ///
    /// One session per process and one process per session. The same pair claiming again
    /// is nothing new. A holder that has exited is replaced — that is a resumed session in
    /// a new process. A live holder is never evicted, and a process already bound to
    /// another id cannot take a second.
    pub(crate) fn bind(
        &mut self,
        session: &str,
        holder: ProcessKey,
        alive: &dyn Fn(ProcessKey) -> bool,
    ) -> Result<(), BindRefusal> {
        self.sweep(alive);
        if self.ambiguous.contains(&holder) {
            return Err(BindRefusal::Ambiguous);
        }
        if let Some(current) = self.by_process.get(&holder).cloned() {
            if current == session {
                return Ok(());
            }
            // Two claims from one process: neither is believed from here on.
            self.by_process.remove(&holder);
            self.by_session.remove(&current);
            self.ambiguous.insert(holder);
            return Err(BindRefusal::Ambiguous);
        }
        if let Some(current) = self.by_session.get(session).copied() {
            return Err(BindRefusal::Conflict { session: session.to_string(), holder: current });
        }
        // The cap is on identities the broker remembers — bound and ambiguous alike. An
        // ambiguous process keeps its entry until it exits, so a flood of claim-then-claim
        // would otherwise grow the table past every bound (Codex measured 600 of them).
        if self.by_process.len() + self.ambiguous.len() >= MAX_BINDINGS {
            return Err(BindRefusal::Full);
        }
        if !self.protected.contains(session) && self.protected.len() >= MAX_PROTECTED {
            return Err(BindRefusal::Full);
        }
        self.by_session.insert(session.to_string(), holder);
        self.by_process.insert(holder, session.to_string());
        self.protected.insert(session.to_string());
        self.next_generation += 1;
        self.generation.insert(session.to_string(), self.next_generation);
        self.acknowledged.remove(session);
        Ok(())
    }

    /// The generation of the session's latest binding, if it was ever bound.
    pub(crate) fn generation_of(&self, session: &str) -> Option<u64> {
        self.generation.get(session).copied()
    }

    /// The ledger as a freshly spawned bridge is handed it: each protected session, with
    /// the generation of the process bound to it now, when one is (#332).
    pub(crate) fn ledger_lines(&self) -> Vec<String> {
        self.protected()
            .into_iter()
            .map(|session| match self.by_session.contains_key(&session).then(|| self.generation_of(&session)).flatten() {
                Some(generation) => format!("{session} {generation}"),
                None => session,
            })
            .collect()
    }

    /// The session a process is bound to.
    pub(crate) fn session_of(&self, holder: ProcessKey) -> Option<&str> {
        self.by_process.get(&holder).map(String::as_str)
    }

    /// Whether a process has disqualified itself by claiming two sessions.
    pub(crate) fn is_ambiguous(&self, holder: ProcessKey) -> bool {
        self.ambiguous.contains(&holder)
    }

    /// Drop every binding whose holder is gone. Entries die with the process they name —
    /// that is a cleanup boundary, not the session's life: a resumed session rebinds.
    pub(crate) fn sweep(&mut self, alive: &dyn Fn(ProcessKey) -> bool) {
        let dead: Vec<ProcessKey> = self
            .by_process
            .keys()
            .copied()
            .filter(|key| !alive(*key))
            .collect();
        for key in dead {
            if let Some(session) = self.by_process.remove(&key) {
                self.by_session.remove(&session);
            }
        }
        self.ambiguous.retain(|key| alive(*key));
    }

    pub(crate) fn len(&self) -> usize {
        self.by_session.len()
    }

    /// The protection ledger, sorted — what a freshly spawned bridge is told to refuse the
    /// old path for. Over-telling is safe: a session the broker admitted once reads
    /// through it.
    pub(crate) fn protected(&self) -> Vec<String> {
        let mut sessions: Vec<String> = self.protected.iter().cloned().collect();
        sessions.sort();
        sessions
    }

    /// The batch this session was handed and has not acknowledged, if any, as long as it
    /// was collected for the session's current generation.
    pub(crate) fn outstanding_for(&self, session: &str) -> Option<(u64, Value)> {
        let current = self.generation_of(session)?;
        self.outstanding
            .get(session)
            .filter(|(_, generation, _)| *generation == current)
            .map(|(delivery, _, batch)| (*delivery, batch.clone()))
    }

    /// Keep a batch for this session until it is acknowledged; answers its delivery id.
    pub(crate) fn hold(&mut self, session: &str, generation: u64, mut batch: Value) -> u64 {
        if let Value::Object(map) = &mut batch {
            map.remove("memberKey");
        }
        self.next_delivery += 1;
        self.outstanding.insert(session.to_string(), (self.next_delivery, generation, batch));
        self.next_delivery
    }

    /// A batch held from an earlier generation of this session is split (#332): its room
    /// messages are parked until the session is back in its room, and what is the session's
    /// own (its mailbox, the notices) is held again for the current generation.
    pub(crate) fn split_earlier_batch(&mut self, session: &str) {
        let Some(current) = self.generation_of(session) else { return };
        if self.outstanding.get(session).is_none_or(|(_, generation, _)| *generation == current) {
            return;
        }
        let Some((_, _, mut batch)) = self.outstanding.remove(session) else { return };
        if let Value::Object(map) = &mut batch {
            map.remove("memberKey");
            // A dead process's usage reading is not the new one's, so a batch that held only room
            // mail dissolves as before (#306 audit). The new process gets a line with its next new
            // mail or step; parked mail released alone carries none, and a step the dead process
            // took is not said again.
            map.remove("usageLine");
            map.remove("delivery");
            map.remove("redelivered");
            let from_mailbox = |entry: &Value| entry.get("room").and_then(Value::as_str) == Some(session);
            let parked = self.parked.entry(session.to_string()).or_default();
            let mut room_messages = Vec::new();
            let mut room_missed = Vec::new();
            if let Some(Value::Array(messages)) = map.get_mut("messages") {
                let (own, room): (Vec<Value>, Vec<Value>) = messages.drain(..).partition(from_mailbox);
                *messages = own;
                room_messages = room;
            }
            // The bridge has already moved past what a missed note reports, so a room's note
            // is parked with its mail rather than dropped: dropped, the loss is never told.
            if let Some(Value::Array(missed)) = map.get_mut("missed") {
                let (own, room): (Vec<Value>, Vec<Value>) = missed.drain(..).partition(from_mailbox);
                *missed = own;
                if !room.is_empty() {
                    room_missed = room;
                    parked.missed_note = map.get("missedNote").cloned().or(parked.missed_note.take());
                }
            }
            if map.get("missed").and_then(Value::as_array).is_none_or(Vec::is_empty) {
                map.remove("missed");
                map.remove("missedNote");
            }
            let batch_room = map.get("room").and_then(Value::as_str).map(str::to_string);
            let instance = map.get("roomInstance").and_then(Value::as_str).map(str::to_string);
            parked.park(session, batch_room.as_deref(), instance.as_deref(), room_messages, room_missed);
            // The room as the dead process saw it is not the new one's (#403 R2): the new
            // process is out of the room until it is let in again (#332), so a roster that says
            // it is confirmed would hand it a REPLY the room refuses. What stays is its own mail,
            // answered as mailbox mail.
            for key in ["roomInstance", "rules", "watching", "onWatch", "roster"] {
                map.remove(key);
            }
            map.insert("room".to_string(), Value::Null);
            map.insert("members".to_string(), json!([]));
            parked.bound(session);
            if parked.messages.is_empty() && parked.missed.is_empty() {
                self.parked.remove(session);
            }
        }
        if carries(&batch) {
            self.hold(session, current, batch);
        }
    }

    /// What is parked for this session from the room an answer from the bridge shows it
    /// confirmed in again — that room's only; what came from any other room stays parked.
    pub(crate) fn release_parked(&mut self, session: &str, answer: &mut Value) {
        let back_in = answer
            .get("members")
            .and_then(Value::as_array)
            .is_some_and(|members| members.iter().any(|m| m.get("you") == Some(&Value::Bool(true)) && m.get("confirmed") == Some(&Value::Bool(true))));
        let room = answer.get("room").and_then(Value::as_str).filter(|_| back_in).map(str::to_string);
        let Some(parked) = self.parked.get_mut(session) else { return };
        // The same code with another `roomInstance` is a new room: what was parked from the
        // closed one under that code is never its to read, and is told as a loss instead.
        let room = room.filter(|room| {
            let same = parked.instances.get(room).is_some_and(|was| answer.get("roomInstance").and_then(Value::as_str) == Some(was.as_str()));
            if !same {
                parked.lose_room(session, room);
            }
            same
        });
        // The session's own entry is a count with no room's words in it, so it is the
        // session's to read wherever it is.
        let of_room = |entry: &Value| {
            let from = entry.get("room").and_then(Value::as_str);
            from == Some(session) || (from.is_some() && from == room.as_deref())
        };
        let (messages, kept): (Vec<Value>, Vec<Value>) = parked.messages.drain(..).partition(of_room);
        parked.messages = kept;
        let (missed, kept): (Vec<Value>, Vec<Value>) = parked.missed.drain(..).partition(of_room);
        parked.missed = kept;
        parked.forget_empty_rooms();
        let note = parked.missed_note.clone();
        if parked.messages.is_empty() && parked.missed.is_empty() {
            self.parked.remove(session);
        }
        let Value::Object(map) = answer else { return };
        if !messages.is_empty() {
            let mut released = messages;
            if let Some(Value::Array(after)) = map.remove("messages") {
                released.extend(after);
            }
            map.insert("messages".to_string(), Value::Array(released));
        }
        if !missed.is_empty() {
            let mut released = missed;
            if let Some(Value::Array(after)) = map.remove("missed") {
                released.extend(after);
            }
            map.insert("missed".to_string(), Value::Array(released));
            if let (false, Some(note)) = (map.contains_key("missedNote"), note) {
                map.insert("missedNote".to_string(), note);
            }
        }
    }

    /// The session's binding says it has the batch with this id. Only that one, and only a
    /// batch collected for the session's current generation.
    pub(crate) fn delivered(&mut self, session: &str, delivery: u64) -> bool {
        let current = self.generation_of(session);
        match self.outstanding.get(session) {
            Some((id, generation, _)) if *id == delivery && Some(*generation) == current => {
                self.outstanding.remove(session);
                true
            }
            _ => false,
        }
    }

    /// The bridge acknowledged this binding. Taken only while `holder` still holds the
    /// session at `generation`: an answer to an earlier process's report that lands after a
    /// newer bind acknowledges nothing (#332).
    pub(crate) fn acknowledge(&mut self, session: &str, holder: ProcessKey, generation: u64) -> bool {
        if self.by_session.get(session) != Some(&holder) || self.generation_of(session) != Some(generation) {
            return false;
        }
        self.acknowledged.insert(session.to_string(), generation);
        true
    }

    pub(crate) fn is_acknowledged(&self, session: &str) -> bool {
        self.acknowledged.get(session).is_some_and(|generation| self.generation_of(session) == Some(*generation))
    }

    /// Everything the broker remembers: bound and ambiguous identities together.
    pub(crate) fn remembered(&self) -> usize {
        self.by_process.len() + self.ambiguous.len()
    }
}

fn refused(error: &str, message: String) -> Value {
    json!({ "v": PROTOCOL_VERSION, "ok": false, "error": error, "message": message })
}

/// The bridge's own rule for a mailbox name (`MAIL_ROOM_NAME`): a bind the bridge would
/// not serve must not succeed here either.
/// The notices a collect answer may carry beside its mail: said once by the bridge, and
/// gone from it once said (#259). `usageLine` alone is a 10-point step the bridge has marked
/// said (#306 audit M1).
const NOTICES: [&str; 3] = ["heavyNotice", "usageNotice", "usageLine"];

fn listed(answer: &Value, key: &str) -> bool {
    answer.get(key).and_then(Value::as_array).is_some_and(|list| !list.is_empty())
}

/// Whether a collect answer hands anything over, and so is kept until acknowledged. A notice
/// counts like mail: the bridge has already marked it said, so an answer holding only a
/// notice is the only copy, and a refusal after the collect must not discard it (#259).
pub(crate) fn carries(answer: &Value) -> bool {
    listed(answer, "messages")
        || listed(answer, "missed")
        || NOTICES.iter().any(|key| answer.get(*key).and_then(Value::as_str).is_some_and(|text| !text.is_empty()))
}

/// A held batch with notices and no mail. A wait is not handed one: it prints only what
/// wakes it, so it would take the batch again on every poll and never reach new mail.
fn notices_only(batch: &Value) -> bool {
    carries(batch) && !listed(batch, "messages") && !listed(batch, "missed")
}

/// A room name as the bridge takes them (its `MAIL_ROOM_NAME`): it says whether the room exists.
fn is_room_code(room: &str) -> bool {
    is_session_id(room)
}

/// A password as pasted: printable, without spaces, and short. The bridge decides if it is the room's.
fn is_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= 128 && password.bytes().all(|b| b.is_ascii_graphic())
}

fn is_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// The broker's answer to one request, before it is written as a line.
pub(crate) fn handle_request(
    request: &Value,
    peer: Option<&Peer>,
    bindings: &Mutex<Bindings>,
    policy: &Policy,
) -> Value {
    if request.get("v").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
        return refused("invalid", format!("A request carries \"v\": {PROTOCOL_VERSION}."));
    }
    let Some(peer) = peer else {
        return refused("unattested", "The operating system did not say who connected; the broker serves nobody it cannot name.".to_string());
    };
    // Eligibility is asked on every request, not remembered: the process behind a pid can
    // change between one hook and the next, and the answer is the OS's, not the table's.
    let cli = match (policy.eligible)(peer) {
        Ok(cli) => cli,
        Err(Ineligible::UnknownExecutable(name)) => {
            return refused("ineligible", format!("The hook was run by {name:?}, which is not a CLI this broker binds; it keeps its TCP path."));
        }
        Err(Ineligible::UnverifiedCode { cli, reason }) => {
            return refused("ineligible", format!("The running {cli} does not carry its signing identity ({reason}); an unsigned or locally built CLI keeps its TCP path."));
        }
    };
    // The chain the socket was described by must still hold: the same hook (by generation
    // and unique id), the same shells, the same CLI, each still the parent of the next. A
    // process that exited and had its pid handed on between the reads is not the one that
    // asked. Checked after the work above, so the window it closes is the whole of the
    // time spent deciding.
    if !(policy.chain_holds)(peer) {
        return refused("unattested", "The processes that connected are no longer the ones the operating system described; nothing is granted on their behalf.".to_string());
    }

    if let Some(bind) = request.get("bind") {
        let Some(session) = bind.get("conversationId").and_then(Value::as_str).filter(|id| is_session_id(id)) else {
            return refused("invalid", "bind needs a conversationId.".to_string());
        };
        let bound = {
            let Ok(mut table) = bindings.lock() else {
                return refused("busy", "The broker's table is unavailable.".to_string());
            };
            table.bind(session, peer.ancestor, &*policy.alive).map(|()| table.generation_of(session).unwrap_or(0))
        };
        return match bound {
            // The ledger already holds the session; the bridge is told without the table
            // locked, since telling it is a network call. Until the bridge acknowledges,
            // the claim is pending: not answered ok, and not served a collect.
            Ok(generation) => match (policy.report_bound)(session, generation) {
                Ok(()) => {
                    let current = bindings.lock().is_ok_and(|mut table| table.acknowledge(session, peer.ancestor, generation));
                    if !current {
                        return refused("bridge", format!("{session} was bound again while the bridge was told; this binding is no longer the current one."));
                    }
                    json!({
                        "v": PROTOCOL_VERSION, "ok": true,
                        "bound": { "conversationId": session, "pid": peer.ancestor.pid, "cli": cli.label() },
                    })
                }
                Err(message) => refused(
                    "bridge",
                    format!("The bridge did not acknowledge that {session} is bound ({message}); mail is withheld until it does."),
                ),
            },
            Err(BindRefusal::Conflict { session: held, holder }) => refused(
                "conflict",
                format!("Session {held} is bound to live process {}; a second process cannot take it while that one runs.", holder.pid),
            ),
            Err(BindRefusal::Ambiguous) => refused(
                "conflict",
                format!("Process {} claimed two sessions; it is served nothing until it exits.", peer.ancestor.pid),
            ),
            Err(BindRefusal::Full) => refused("full", "The broker holds as many bindings as it will.".to_string()),
        };
    }

    if let Some(collect) = request.get("collect") {
        let limit = collect
            .get("limit")
            .and_then(Value::as_u64)
            .map(|limit| limit.clamp(1, MAX_COLLECT))
            .unwrap_or(100);
        let waking_only = collect.get("wakingOnly").and_then(Value::as_bool).unwrap_or(false);
        let session = {
            let Ok(mut table) = bindings.lock() else {
                return refused("busy", "The broker's table is unavailable.".to_string());
            };
            table.sweep(&*policy.alive);
            if table.is_ambiguous(peer.ancestor) {
                return refused("conflict", format!("Process {} claimed two sessions; it is served nothing until it exits.", peer.ancestor.pid));
            }
            let session = match table.session_of(peer.ancestor) {
                Some(session) if !table.is_acknowledged(session) => {
                    return refused("bridge", format!("The bridge has not acknowledged that {session} is bound; bind again before collecting."));
                }
                session => session.map(str::to_string),
            };
            let Some(session) = session else {
                return refused("unbound", format!("Process {} ({}) is bound to no session; bind first, from a hook of the same process.", peer.ancestor.pid, cli.label()));
            };
            table.split_earlier_batch(&session);
            // What this session was handed and has not acknowledged comes first, and alone:
            // the bridge is not asked for more until it has been taken. Except notices alone,
            // to a wait: it asks the bridge, and they ride with the mail that wakes it.
            if let Some((delivery, mut batch)) = table.outstanding_for(&session) {
                if !(waking_only && notices_only(&batch)) {
                    if let Value::Object(map) = &mut batch {
                        map.insert("delivery".to_string(), json!(delivery));
                        map.insert("redelivered".to_string(), Value::Bool(true));
                    }
                    if let Some(generation) = table.generation_of(&session) {
                        stamp_member_key(&mut batch, policy, &session, generation);
                    }
                    return batch;
                }
            }
            // Reserved before the bridge is asked: a retry while this collect runs is told
            // to come back, and is then handed what this one took.
            if table.collecting.contains(&session) {
                return refused("busy", format!("A collect for {session} is already in flight; ask again in a moment."));
            }
            // Bounded by refusing, not by dropping: batches held for sessions are mail the
            // bridge no longer has. A collect in flight may become one, so it counts too, and
            // so does a session's parked mail (at most MAX_PARKED entries each). A session that
            // has mail parked is never refused here: its collect is the only way to hand that
            // mail back, so the held batches can reach the cap plus the parked sessions.
            if !table.parked.contains_key(&session)
                && table.outstanding.len() + table.collecting.len() + table.parked.len() >= MAX_BINDINGS
            {
                return refused("full", "The broker holds as many unacknowledged batches as it will; nothing was collected.".to_string());
            }
            table.collecting.insert(session.clone());
            let generation = table.generation_of(&session).unwrap_or(0);
            (session, generation)
        };
        let (session, generation) = session;
        let collected = (policy.collect)(&session, limit, waking_only);
        let Ok(mut table) = bindings.lock() else {
            return refused("busy", "The broker's table is unavailable.".to_string());
        };
        table.collecting.remove(&session);
        return match collected {
            Ok(mut answer) => {
                // Answered for this generation only: a newer binding's collect decides for itself.
                if table.generation_of(&session) == Some(generation) {
                    table.release_parked(&session, &mut answer);
                }
                if let Value::Object(map) = &mut answer {
                    map.insert("v".to_string(), json!(PROTOCOL_VERSION));
                    map.insert("boundTo".to_string(), Value::String(session.clone()));
                }
                // A wait passed over held notices: they go with what it collected, in the one
                // batch that replaces them. With nothing collected they stay held as they were.
                if carries(&answer) {
                    if let (Some((_, held)), Value::Object(map)) = (table.outstanding_for(&session), &mut answer) {
                        for key in NOTICES {
                            if let Some(text) = held.get(key).filter(|_| !map.contains_key(key)) {
                                map.insert(key.to_string(), text.clone());
                            }
                        }
                    }
                }
                // Anything handed over is kept until acknowledged; an empty answer moved
                // nothing and needs no acknowledgement.
                let carries = carries(&answer);
                // Kept for the session whatever happened to this process meanwhile: it is
                // the session's mail, and only that session's binding can take it.
                let delivery = carries.then(|| table.hold(&session, generation, answer.clone()));
                // The bridge was asked on the strength of a binding checked before the
                // call. Asked again now: a requester that turned ambiguous, lost or changed
                // its binding, or whose chain no longer holds while the call ran is
                // refused, and the batch waits for the session's next verified binding.
                table.sweep(&*policy.alive);
                if table.is_ambiguous(peer.ancestor) {
                    return refused("conflict", format!("Process {} claimed two sessions while its collect ran; it is served nothing until it exits.", peer.ancestor.pid));
                }
                if table.session_of(peer.ancestor) != Some(session.as_str()) {
                    return refused("unbound", format!("Process {} is no longer bound to {session}; its mail is kept for the session's next binding.", peer.ancestor.pid));
                }
                if !(policy.chain_holds)(peer) {
                    return refused("unattested", "The process that asked changed while its collect ran; the mail is kept for the session.".to_string());
                }
                if let (Some(delivery), Value::Object(map)) = (delivery, &mut answer) {
                    map.insert("delivery".to_string(), json!(delivery));
                }
                stamp_member_key(&mut answer, policy, &session, generation);
                answer
            }
            Err(message) => refused("bridge", message),
        };
    }

    if let Some(ack) = request.get("ack") {
        let Some(delivery) = ack.get("delivery").and_then(Value::as_u64) else {
            return refused("invalid", "An acknowledgement names the delivery it is for.".to_string());
        };
        let Ok(mut table) = bindings.lock() else {
            return refused("busy", "The broker's table is unavailable.".to_string());
        };
        table.sweep(&*policy.alive);
        if table.is_ambiguous(peer.ancestor) {
            return refused("conflict", format!("Process {} claimed two sessions; it is served nothing until it exits.", peer.ancestor.pid));
        }
        let Some(session) = table.session_of(peer.ancestor).map(str::to_string) else {
            return refused("unbound", format!("Process {} is bound to no session.", peer.ancestor.pid));
        };
        if !table.is_acknowledged(&session) {
            return refused("bridge", format!("The bridge has not acknowledged that {session} is bound; bind again before acknowledging."));
        }
        return if table.delivered(&session, delivery) {
            json!({ "v": PROTOCOL_VERSION, "ok": true, "acked": delivery })
        } else {
            refused("invalid", format!("{session} has no outstanding delivery {delivery}."))
        };
    }

    if let Some(confirm) = request.get("confirm") {
        // The room may be left out (#344): the app finds the bound session's own room, so a
        // hook never has to ask the bridge which room a session is in before it holds a key.
        let room = match confirm.get("room") {
            None => Some(""),
            Some(room) => room.as_str().filter(|room| is_room_code(room)),
        };
        let password = confirm.get("password").and_then(Value::as_str).filter(|password| is_password(password));
        let (Some(room), Some(password)) = (room, password) else {
            return refused("invalid", "A confirm carries the password it was given, and the room if it names one.".to_string());
        };
        return for_bound_session(peer, cli, bindings, policy, "confirm", "confirmed", |session| (policy.confirm)(session, room, password));
    }

    // One exact command the owner approved from Discord, let through once (#374): for the
    // session this process is bound to, never one the request names.
    if let Some(using) = request.get("use") {
        // No room is "the room the app finds the bound session in": the hook cannot look that up
        // itself once the machine token alone no longer reads another session's room (#344).
        let room = match using.get("room") { None => Some(""), Some(room) => room.as_str().filter(|room| is_room_code(room)) };
        let command = using.get("command").and_then(Value::as_str).filter(|command| !command.is_empty() && command.len() <= 4 * 1024);
        let (Some(room), Some(command)) = (room, command) else {
            return refused("invalid", "A use names the command it would run, and the room if it names one.".to_string());
        };
        return for_bound_session(peer, cli, bindings, policy, "use", "used", |session| (policy.use_approval)(session, room, command));
    }

    // The bound session's room now (#397): for the session this process is bound to, never
    // one the request names, read from the bridge and not from any batch held for it.
    if request.get("room").is_some() {
        return for_bound_session(peer, cli, bindings, policy, "read its room", "room", |session| (policy.room_of)(session));
    }

    refused("invalid", "A request is {\"v\":1,\"bind\":{\"conversationId\"}}, {\"v\":1,\"collect\":{\"limit\"}}, {\"v\":1,\"ack\":{\"delivery\"}}, {\"v\":1,\"confirm\":{\"password\"}}, {\"v\":1,\"use\":{\"command\"}} or {\"v\":1,\"room\":{}}.".to_string())
}

/// A bridge call made for the session this process is bound to and the bridge acknowledged:
/// a confirm (#294), a use (#374) or a room read (#397). The answer is `key` beside `boundTo`. Asked again after
/// the call, as a collect is: a requester whose binding or chain changed meanwhile is not told
/// the call went through.
fn for_bound_session(
    peer: &Peer,
    cli: KnownCli,
    bindings: &Mutex<Bindings>,
    policy: &Policy,
    verb: &str,
    key: &str,
    call: impl FnOnce(&str) -> Result<(u16, Value), String>,
) -> Value {
    let session = {
        let Ok(mut table) = bindings.lock() else {
            return refused("busy", "The broker's table is unavailable.".to_string());
        };
        table.sweep(&*policy.alive);
        if table.is_ambiguous(peer.ancestor) {
            return refused("conflict", format!("Process {} claimed two sessions; it is served nothing until it exits.", peer.ancestor.pid));
        }
        match table.session_of(peer.ancestor) {
            Some(session) if !table.is_acknowledged(session) => {
                return refused("bridge", format!("The bridge has not acknowledged that {session} is bound; bind again before asking to {verb}."));
            }
            Some(session) => session.to_string(),
            None => return refused("unbound", format!("Process {} ({}) is bound to no session; bind first, from a hook of the same process.", peer.ancestor.pid, cli.label())),
        }
    };
    let answered = call(&session);
    let Ok(mut table) = bindings.lock() else {
        return refused("busy", "The broker's table is unavailable.".to_string());
    };
    table.sweep(&*policy.alive);
    if table.session_of(peer.ancestor) != Some(session.as_str()) || !(policy.chain_holds)(peer) {
        return refused("unattested", format!("The process that asked changed while its {verb} ran."));
    }
    match answered {
        Ok((200, answer)) => json!({ "v": PROTOCOL_VERSION, "ok": true, "boundTo": session, key: answer }),
        Ok((status, answer)) => json!({ "v": PROTOCOL_VERSION, "ok": false, "error": "room", "status": status, "boundTo": session, "answer": answer, "message": format!("The bridge answered HTTP {status}.") }),
        Err(message) => refused("bridge", message),
    }
}

/// The session the broker has bound to this live process, if any: how an observed heavy run
/// (#245) is traced to the agent that started it. The key is read fresh, so a pid now used
/// by another process names nobody.
pub(crate) fn session_of_pid(bindings: &Mutex<Bindings>, pid: i32) -> Option<String> {
    let key = platform::process_key(pid)?;
    bindings.lock().ok()?.session_of(key).map(str::to_string)
}

/// A running broker: its socket, its thread, and the way to stop it.
pub(crate) struct BrokerHandle {
    stop_tx: mpsc::Sender<()>,
    join: JoinHandle<()>,
    path: PathBuf,
    /// The socket inode this broker created, so that only it is ever removed — never
    /// whatever somebody has since put at the same path.
    identity: platform::SocketIdentity,
}

#[derive(Default)]
pub(crate) struct BrokerState {
    handle: Mutex<Option<BrokerHandle>>,
    pub(crate) bindings: Arc<Mutex<Bindings>>,
    secret: Mutex<Option<String>>,
}

impl BrokerState {
    /// The broker's secret for this run: 32 random bytes as hex, minted once, kept in
    /// memory, handed to the bridge on its stdin and sent back on every vouched call.
    pub(crate) fn secret(&self) -> Result<String, String> {
        let mut slot = self.secret.lock().map_err(|_| "Broker state is unavailable".to_string())?;
        if let Some(secret) = slot.as_ref() {
            return Ok(secret.clone());
        }
        let secret = platform::random_hex(32)?;
        *slot = Some(secret.clone());
        Ok(secret)
    }

    /// Listen at the given path with the given policy.
    pub(crate) fn start(&self, path: PathBuf, policy: Policy) -> Result<(), String> {
        let mut handle = self
            .handle
            .lock()
            .map_err(|_| "Broker state is unavailable".to_string())?;
        if handle.is_some() {
            return Ok(());
        }
        let (listener, identity) = platform::listen(&path)?;
        let (stop_tx, stop_rx) = mpsc::channel();
        let bindings = Arc::clone(&self.bindings);
        let socket_path = path.clone();
        let own = identity;
        let join = thread::Builder::new()
            .name("gyredeck-broker".to_string())
            .spawn(move || serve(listener, socket_path, own, bindings, policy, stop_rx))
            .map_err(|error| format!("Failed to start the broker: {error}"))?;
        *handle = Some(BrokerHandle { stop_tx, join, path, identity });
        Ok(())
    }

    /// The production policy: the OS answers eligibility and liveness, the bridge collects.
    pub(crate) fn start_default(&self, collect: Collector, report_bound: BoundReporter, confirm: Confirmer, use_approval: ApprovalUser, room_of: RoomReader, secret: String) -> Result<(), String> {
        let path = broker_socket_path().ok_or_else(|| "HOME is not set".to_string())?;
        self.start(
            path,
            Policy {
                eligible: Arc::new(platform::eligible),
                alive: Arc::new(|key: ProcessKey| platform::process_key(key.pid).is_some_and(|now| now == key)),
                chain_holds: Arc::new(platform::chain_holds),
                collect,
                report_bound,
                confirm,
                use_approval,
                room_of,
                member_key_secret: Some(secret),
            },
        )
    }

    pub(crate) fn stop(&self) {
        let handle = self
            .handle
            .lock()
            .ok()
            .and_then(|mut handle| handle.take());
        if let Some(handle) = handle {
            // The accept loop polls for this between accepts; nothing has to reach the
            // socket for the stop to land, so a path that no longer points at the listener
            // cannot keep the broker alive.
            let _ = handle.stop_tx.send(());
            let _ = handle.join.join();
            platform::remove_own_socket(&handle.path, handle.identity);
        }
    }
}

fn serve(
    listener: platform::Listener,
    path: PathBuf,
    identity: platform::SocketIdentity,
    bindings: Arc<Mutex<Bindings>>,
    policy: Policy,
    stop_rx: mpsc::Receiver<()>,
) {
    let in_flight = Arc::new(Mutex::new(0_usize));
    loop {
        // Non-blocking accept with a bounded wait between tries, so a stop is seen within
        // a tenth of a second whether or not anything ever connects again.
        let connection = match platform::accept(&listener) {
            Ok(connection) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                match stop_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
            Err(_) => {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                continue;
            }
        };
        if stop_rx.try_recv().is_ok() {
            break;
        }
        let admitted = in_flight
            .lock()
            .map(|mut count| {
                if *count < MAX_IN_FLIGHT {
                    *count += 1;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if !admitted {
            let _ = platform::answer(connection, &refused("busy", "The broker is serving as many hooks as it will at once; try again.".to_string()));
            continue;
        }
        let bindings = Arc::clone(&bindings);
        let policy = policy.clone();
        let counter = Arc::clone(&in_flight);
        let spawned = thread::Builder::new()
            .name("gyredeck-broker-conn".to_string())
            .spawn(move || {
                serve_one(connection, &bindings, &policy);
                if let Ok(mut count) = counter.lock() {
                    *count = count.saturating_sub(1);
                }
            });
        if spawned.is_err() {
            if let Ok(mut count) = in_flight.lock() {
                *count = count.saturating_sub(1);
            }
        }
    }
    platform::remove_own_socket(&path, identity);
}

fn serve_one(connection: platform::Connection, bindings: &Mutex<Bindings>, policy: &Policy) {
    // Who connected is read before anything is read from them: the credential belongs to
    // the connection, and a peer that exits mid-request still answered for itself.
    let peer = platform::peer_of(&connection);
    let (mut reader, mut writer) = match platform::split(connection) {
        Ok(pair) => pair,
        Err(_) => return,
    };
    // The whole request has one deadline, from accept to the end of its line. A read
    // timeout alone is an idle timeout: a client sending a byte every few seconds would
    // hold a worker for as long as it liked.
    let started = std::time::Instant::now();
    let mut line = Vec::new();
    let answer = loop {
        if started.elapsed() >= REQUEST_TIMEOUT {
            break refused("timeout", "A request is one line, within five seconds of connecting.".to_string());
        }
        let mut chunk = [0_u8; 512];
        match reader.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                line.extend_from_slice(&chunk[..n]);
                if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
                    line.truncate(end);
                    break match serde_json::from_slice::<Value>(&line) {
                        Ok(request) => handle_request(&request, peer.as_ref(), bindings, policy),
                        Err(_) => refused("invalid", "A request is one JSON object per line.".to_string()),
                    };
                }
                if line.len() >= MAX_REQUEST_BYTES {
                    break refused("too_long", "A request is one line under 4 KiB.".to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock || error.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => return,
        }
    };
    let _ = writer.write_all(format!("{answer}\n").as_bytes());
    let _ = writer.flush();
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{Ineligible, KnownCli, Peer, ProcessKey, MAX_SHELL_DEPTH, REQUEST_TIMEOUT};
    use std::io::{BufReader, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    pub(super) type Listener = UnixListener;
    pub(super) type Connection = UnixStream;
    /// Device and inode of the socket this broker created.
    pub(super) type SocketIdentity = (u64, u64);

    /// `n` random bytes from the system's generator, as lowercase hex.
    pub(super) fn random_hex(n: usize) -> Result<String, String> {
        let mut bytes = vec![0_u8; n];
        security_framework::random::SecRandom::default()
            .copy_bytes(&mut bytes)
            .map_err(|error| format!("No randomness for the broker's secret: {error}"))?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "fish", "ksh"];

    /// Remove the socket at `path` only if it is the very inode this broker created. A
    /// socket that was moved away, or a file somebody put in its place, is not ours to
    /// delete — Codex renamed the socket, planted a regular file, and watched the first
    /// version of this remove it.
    pub(super) fn remove_own_socket(path: &Path, identity: SocketIdentity) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() && (meta.dev(), meta.ino()) == identity => {
                let _ = std::fs::remove_file(path);
            }
            _ => {}
        }
    }

    pub(super) fn listen(path: &Path) -> Result<(UnixListener, SocketIdentity), String> {
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
        let dir = path.parent().ok_or_else(|| "Broker socket has no directory".to_string())?;
        // The directory is this user's alone, created so, and never followed through a
        // link: a symlink planted at this path would point the socket somewhere another
        // process could reach, and `metadata` would happily describe the target instead.
        match std::fs::symlink_metadata(dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(dir)
                    .map_err(|error| format!("Broker directory: {error}"))?;
            }
            Err(error) => return Err(format!("Broker directory: {error}")),
            Ok(_) => {}
        }
        let meta = std::fs::symlink_metadata(dir).map_err(|error| format!("Broker directory: {error}"))?;
        if !meta.file_type().is_dir() {
            return Err("Broker directory is not a directory (a link or a file is in its place)".to_string());
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err("Broker directory is not owned by this user".to_string());
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("Broker directory mode: {error}"))?;
        }
        // A socket left by a previous run is an inode nothing listens on; it is removed,
        // not reused — only if it is a socket, and only after asking: a listener that
        // answers is another app's.
        match std::fs::symlink_metadata(path) {
            Ok(existing) if existing.file_type().is_socket() => {
                if UnixStream::connect(path).is_ok() {
                    return Err("Another broker is already listening on this socket".to_string());
                }
                let _ = std::fs::remove_file(path);
            }
            Ok(_) => return Err("Something that is not a socket sits at the broker's path".to_string()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Broker socket: {error}")),
        }
        let listener = UnixListener::bind(path).map_err(|error| format!("Broker socket: {error}"))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("Broker socket mode: {error}"))?;
        listener.set_nonblocking(true).map_err(|error| format!("Broker socket: {error}"))?;
        let meta = std::fs::symlink_metadata(path).map_err(|error| format!("Broker socket: {error}"))?;
        Ok((listener, (meta.dev(), meta.ino())))
    }

    pub(super) fn accept(listener: &UnixListener) -> std::io::Result<UnixStream> {
        let (stream, _) = listener.accept()?;
        stream.set_nonblocking(false)?;
        // Short per-read waits; the elapsed deadline is kept by the reader loop.
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(250)));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        Ok(stream)
    }

    pub(super) fn split(stream: UnixStream) -> std::io::Result<(BufReader<UnixStream>, UnixStream)> {
        let writer = stream.try_clone()?;
        Ok((BufReader::new(stream), writer))
    }

    pub(super) fn answer(mut stream: UnixStream, answer: &serde_json::Value) -> std::io::Result<()> {
        stream.write_all(format!("{answer}\n").as_bytes())?;
        stream.flush()
    }

    /// The far end of the socket, as the kernel reports it, and the CLI behind it.
    ///
    /// `LOCAL_PEERTOKEN` hands back the peer's audit token, which carries the pid *and* the
    /// pid version; `LOCAL_PEERPID` is the fallback. The ancestry is then read from
    /// `proc_pidinfo`, never from anything the peer wrote, and walks past shells: Antigravity
    /// runs hooks through `sh -c`, which execs a single command away but stays for `&&` or
    /// a pipe, and the process the hook speaks for is the one behind the shell.
    pub(super) fn peer_of(stream: &UnixStream) -> Option<Peer> {
        let (pid, pid_version) = peer_pid(stream)?;
        // The kernel's generation for this pid must be the one stamped into the token:
        // otherwise the pid has already been handed to something else, and nothing read
        // about it from here on would be about the peer.
        let (_, current_version) = unique_info(pid)?;
        if current_version != pid_version {
            return None;
        }
        let process = process_key(pid)?;
        let mut chain = vec![(process, pid_version)];
        let mut ancestor_pid = bsd_info(pid)?.pbi_ppid as i32;
        let mut ancestor_name = executable_name(ancestor_pid)?;
        let mut depth = 0;
        while SHELLS.contains(&ancestor_name.as_str()) && depth < MAX_SHELL_DEPTH {
            chain.push((process_key(ancestor_pid)?, unique_info(ancestor_pid)?.1));
            ancestor_pid = bsd_info(ancestor_pid)?.pbi_ppid as i32;
            ancestor_name = executable_name(ancestor_pid)?;
            depth += 1;
        }
        let ancestor = process_key(ancestor_pid)?;
        chain.push((ancestor, unique_info(ancestor_pid)?.1));
        let peer = Peer { process, pid_version, chain, ancestor, ancestor_name };
        // The walk took time; everything it read must still be so.
        chain_holds(&peer).then_some(peer)
    }

    /// Whether every process in the chain is still the one described, still in that
    /// order. Each link is re-read: the child's unique id and start time, its parent pid
    /// being the next link's pid, and for the peer its token generation.
    pub(super) fn chain_holds(peer: &Peer) -> bool {
        let Some((_, version)) = unique_info(peer.process.pid) else { return false };
        if version != peer.pid_version {
            return false;
        }
        for (index, (link, generation)) in peer.chain.iter().enumerate() {
            if process_key(link.pid) != Some(*link) {
                return false;
            }
            // The same process, but is it still running the same code? An exec keeps the
            // key and bumps the generation.
            match unique_info(link.pid) {
                Some((_, now)) if now == *generation => {}
                _ => return false,
            }
            if let Some((parent, _)) = peer.chain.get(index + 1) {
                match bsd_info(link.pid) {
                    Some(info) if info.pbi_ppid as i32 == parent.pid => {}
                    _ => return false,
                }
            }
        }
        peer.chain.last().map(|(key, _)| key) == Some(&peer.ancestor)
    }

    /// Whether the ancestor is a known CLI running its vendor's signed code.
    ///
    /// Asked of the live process through the Security framework, in this process — no
    /// `codesign` is forked — against the Developer ID requirement for that CLI. A known
    /// name whose code does not verify is a build from source, an unsigned copy, or
    /// something wearing the name; all three keep the TCP path and are told so.
    pub(super) fn eligible(peer: &Peer) -> Result<KnownCli, Ineligible> {
        use security_framework::os::macos::code_signing::{Flags, GuestAttributes, SecCode, SecRequirement};

        let Some(cli) = KnownCli::from_executable_name(&peer.ancestor_name) else {
            return Err(Ineligible::UnknownExecutable(peer.ancestor_name.clone()));
        };
        let unverified = |reason: String| Ineligible::UnverifiedCode { cli: cli.label(), reason };
        let mut attributes = GuestAttributes::new();
        attributes.set_pid(peer.ancestor.pid);
        let code = SecCode::copy_guest_with_attribues(None, &attributes, Flags::NONE)
            .map_err(|error| unverified(format!("no code object for pid {}: {error}", peer.ancestor.pid)))?;
        let requirement: SecRequirement = cli
            .requirement()
            .parse()
            .map_err(|error| unverified(format!("requirement did not parse: {error}")))?;
        code.check_validity(Flags::NONE, &requirement)
            .map_err(|error| unverified(format!("{error}")))?;
        // The process the signature was checked for must still be the one that connected.
        if process_key(peer.ancestor.pid) != Some(peer.ancestor) {
            return Err(unverified("the process changed while it was being checked".to_string()));
        }
        Ok(cli)
    }

    /// The peer's pid and pid generation from its audit token. Only the token will do: a
    /// bare `LOCAL_PEERPID` carries no generation, so a pid reused between the connect and
    /// the first lookup could not be told from the peer — the broker fails closed instead.
    fn peer_pid(stream: &UnixStream) -> Option<(i32, u32)> {
        let fd = stream.as_raw_fd();
        let mut token = [0_u32; 8];
        let mut length = std::mem::size_of_val(&token) as libc::socklen_t;
        let read = unsafe {
            libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERTOKEN, token.as_mut_ptr().cast(), &mut length)
        };
        // audit_token_t: val[5] is the pid, val[7] the pid version.
        (read == 0 && length as usize == std::mem::size_of_val(&token) && token[5] > 0).then_some((token[5] as i32, token[7]))
    }

    /// `PROC_PIDUNIQIDENTIFIERINFO`, which the libc crate does not carry, in the layout
    /// xnu's `bsd/sys/proc_info_private.h` gives it: the unique id the kernel assigns once
    /// and never hands to another process, and the pid generation the audit token carries.
    const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;
    #[repr(C)]
    struct ProcUniqIdentifierInfo {
        p_uuid: [u8; 16],
        p_uniqueid: u64,
        p_puniqueid: u64,
        p_idversion: i32,
        p_orig_ppidversion: i32,
        p_reserve2: u64,
        p_reserve3: u64,
    }

    #[cfg(test)]
    pub(super) fn unique_info_for_tests(pid: i32) -> Option<(u64, u32)> {
        unique_info(pid)
    }

    /// The process's unique id and its pid generation, or nothing if it is gone.
    fn unique_info(pid: i32) -> Option<(u64, u32)> {
        if pid <= 0 {
            return None;
        }
        let mut info = unsafe { std::mem::zeroed::<ProcUniqIdentifierInfo>() };
        let expected = std::mem::size_of::<ProcUniqIdentifierInfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(pid, PROC_PIDUNIQIDENTIFIERINFO, 0, (&mut info as *mut ProcUniqIdentifierInfo).cast(), expected)
        };
        (read == expected && info.p_uniqueid != 0).then_some((info.p_uniqueid, info.p_idversion as u32))
    }

    fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
        if pid <= 0 {
            return None;
        }
        let mut info = unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
        let expected = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), expected)
        };
        (read == expected && info.pbi_pid != 0).then_some(info)
    }

    /// The executable's file name — from the kernel's path for the process, not its argv.
    fn executable_name(pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        let mut bytes = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let read = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
        if read <= 0 {
            return None;
        }
        bytes.truncate(read as usize);
        let path = String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string();
        Path::new(&path).file_name().map(|name| name.to_string_lossy().into_owned())
    }

    /// A process as the OS knows it now: pid and start time, or nothing if it is gone.
    pub(super) fn process_key(pid: i32) -> Option<ProcessKey> {
        let info = bsd_info(pid)?;
        let (unique_id, _) = unique_info(pid)?;
        Some(ProcessKey {
            pid,
            unique_id,
            start_time_us: info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec),
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    //! The seam: no attestation here yet. Listening fails with a reason the app prints
    //! once, so hooks find no socket and fall back to TCP without guessing.
    use super::{Ineligible, KnownCli, Peer, ProcessKey};
    use std::io::BufReader;
    use std::path::Path;

    pub(super) struct Listener;
    pub(super) struct Connection;
    pub(super) type SocketIdentity = (u64, u64);

    pub(super) fn remove_own_socket(_path: &Path, _identity: SocketIdentity) {}
    pub(super) fn random_hex(_n: usize) -> Result<String, String> {
        Err("The mailbox broker is only available on macOS".to_string())
    }

    pub(super) fn listen(_path: &Path) -> Result<(Listener, SocketIdentity), String> {
        Err("The mailbox broker is only available on macOS".to_string())
    }
    pub(super) fn accept(_listener: &Listener) -> std::io::Result<Connection> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no broker on this platform"))
    }
    pub(super) fn split(_c: Connection) -> std::io::Result<(BufReader<std::io::Empty>, std::io::Sink)> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no broker on this platform"))
    }
    pub(super) fn answer(_c: Connection, _answer: &serde_json::Value) -> std::io::Result<()> {
        Ok(())
    }
    pub(super) fn peer_of(_c: &Connection) -> Option<Peer> {
        None
    }
    pub(super) fn eligible(peer: &Peer) -> Result<KnownCli, Ineligible> {
        Err(Ineligible::UnknownExecutable(peer.ancestor_name.clone()))
    }
    pub(super) fn chain_holds(_peer: &Peer) -> bool {
        false
    }
    pub(super) fn process_key(_pid: i32) -> Option<ProcessKey> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(pid: i32) -> ProcessKey {
        ProcessKey { pid, unique_id: 500_000 + pid as u64, start_time_us: 1_000_000 + pid as u64 }
    }

    fn peer(hook: i32, ancestor: i32, name: &str) -> Peer {
        Peer { process: key(hook), pid_version: 1, chain: vec![(key(hook), 1), (key(ancestor), 1)], ancestor: key(ancestor), ancestor_name: name.to_string() }
    }

    fn policy_accepting_everything() -> Policy {
        Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|p: &Peer| KnownCli::from_executable_name(&p.ancestor_name).ok_or_else(|| Ineligible::UnknownExecutable(p.ancestor_name.clone()))),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|session: &str, limit: u64, waking_only: bool| Ok(json!({ "ok": true, "messages": [], "askedFor": session, "limit": limit, "wakingOnly": waking_only }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        }
    }

    fn ask(request: Value, peer: Option<&Peer>, bindings: &Mutex<Bindings>, policy: &Policy) -> Value {
        handle_request(&request, peer, bindings, policy)
    }

    #[test]
    fn one_session_per_process_and_one_process_per_session() {
        let alive = |_: ProcessKey| true;
        let mut table = Bindings::default();
        assert_eq!(table.bind("s1", key(10), &alive), Ok(()));
        assert_eq!(table.bind("s1", key(10), &alive), Ok(()), "the holder claiming again is nothing new");
        assert_eq!(table.bind("s1", key(11), &alive), Err(BindRefusal::Conflict { session: "s1".into(), holder: key(10) }), "a second live process cannot take the id");
        assert_eq!(table.session_of(key(10)), Some("s1"));
        assert_eq!(table.session_of(key(11)), None);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn a_process_that_claims_two_sessions_loses_both_until_it_exits() {
        let alive = |_: ProcessKey| true;
        let mut table = Bindings::default();
        table.bind("s1", key(10), &alive).unwrap();
        assert_eq!(table.bind("s2", key(10), &alive), Err(BindRefusal::Ambiguous), "a second claim is ambiguity, not a choice");
        assert_eq!(table.session_of(key(10)), None, "and the first claim is gone with it");
        assert!(table.is_ambiguous(key(10)));
        assert_eq!(table.bind("s1", key(10), &alive), Err(BindRefusal::Ambiguous), "it cannot claim its way back");
        assert_eq!(table.bind("s1", key(11), &alive), Ok(()), "another process may now take s1");
        table.sweep(&|k| k.pid != 10);
        assert!(!table.is_ambiguous(key(10)), "ambiguity dies with the process");
        let reborn = ProcessKey { pid: 10, unique_id: 777, start_time_us: 9 };
        assert_eq!(table.bind("s3", reborn, &|_| true), Ok(()), "a new process on the old pid starts clean");
    }

    #[test]
    fn an_agy_that_updated_itself_is_still_agy_and_nothing_else_is() {
        assert_eq!(KnownCli::from_executable_name("agy.1792133654528639000.old"), Some(KnownCli::Antigravity));
        for name in ["agy.old", "agy..old", "agy.12x.old", "agy.123", "xagy.1.old", "agy.1.old.sh", "claude.1.old"] {
            assert_eq!(KnownCli::from_executable_name(name), None, "{name}");
        }
    }

    #[test]
    fn a_claude_installed_from_npm_is_claude_and_nothing_else_is() {
        assert_eq!(KnownCli::from_executable_name("claude.exe"), Some(KnownCli::Claude));
        for name in ["claude.exe.old", "xclaude.exe", "claude.EXE", "claude.ex", "agy.exe", "claude.exe "] {
            assert_eq!(KnownCli::from_executable_name(name), None, "{name}");
        }
    }

    #[test]
    fn a_binding_dies_with_its_process_and_a_resumed_session_rebinds() {
        let mut table = Bindings::default();
        table.bind("s1", key(10), &|_| true).unwrap();
        let only_eleven_lives = |k: ProcessKey| k.pid == 11;
        assert_eq!(table.bind("s1", key(11), &only_eleven_lives), Ok(()), "the old holder has exited: a resume");
        assert_eq!(table.session_of(key(11)), Some("s1"));
        assert_eq!(table.session_of(key(10)), None);
        table.sweep(&|_| false);
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn a_new_process_is_a_new_generation_and_the_same_process_keeps_its_own() {
        let mut table = Bindings::default();
        assert_eq!(table.generation_of("s1"), None);
        table.bind("s1", key(10), &|_| true).unwrap();
        let first = table.generation_of("s1").unwrap();
        table.bind("s1", key(10), &|_| true).unwrap();
        assert_eq!(table.generation_of("s1"), Some(first), "the holder binding again is the same binding");
        table.bind("s2", key(20), &|_| true).unwrap();
        table.sweep(&|k| k.pid != 10);
        assert_eq!(table.generation_of("s1"), Some(first), "kept after the holder exits, so the next one is seen to be new");
        table.bind("s1", key(11), &|k| k.pid != 10).unwrap();
        let resumed = table.generation_of("s1").unwrap();
        assert!(resumed > first && resumed > table.generation_of("s2").unwrap(), "a resume is newer than every binding before it");
    }

    #[test]
    fn the_ledger_carries_the_generation_of_a_live_binding_only() {
        let mut table = Bindings::default();
        table.bind("s1", key(10), &|_| true).unwrap();
        table.bind("s2", key(20), &|_| true).unwrap();
        table.sweep(&|k| k.pid != 20);
        let mut lines = table.ledger_lines();
        lines.sort();
        assert_eq!(lines, vec![format!("s1 {}", table.generation_of("s1").unwrap()), "s2".to_string()]);
    }

    #[test]
    fn a_reused_pid_is_a_different_process() {
        let mut table = Bindings::default();
        table.bind("s1", key(10), &|_| true).unwrap();
        let reborn = ProcessKey { pid: 10, unique_id: 999_999, start_time_us: 9_999_999 };
        assert_eq!(table.session_of(reborn), None, "same pid, different start: not the holder");
        let alive = |k: ProcessKey| k == reborn;
        assert_eq!(table.bind("s1", reborn, &alive), Ok(()), "and the old one is gone, so it may claim");
    }

    #[test]
    fn a_live_holder_is_never_evicted_by_a_full_table() {
        let mut table = Bindings::default();
        for pid in 0..MAX_BINDINGS as i32 {
            table.bind(&format!("s{pid}"), key(1_000 + pid), &|_| true).unwrap();
        }
        assert_eq!(table.bind("one-more", key(9_999), &|_| true), Err(BindRefusal::Full));
        assert_eq!(table.len(), MAX_BINDINGS, "nothing was dropped to make room");
    }

    #[test]
    fn ambiguous_identities_count_against_the_cap_and_stay_until_they_exit() {
        // Codex's harness: 600 processes each bind A then claim B. Counting only bindings
        // freed a slot on every conflict and left a permanent ambiguous entry behind it.
        let mut table = Bindings::default();
        let mut admitted = 0;
        for pid in 0..600_i32 {
            let holder = key(10_000 + pid);
            match table.bind(&format!("a{pid}"), holder, &|_| true) {
                Ok(()) => {
                    admitted += 1;
                    assert_eq!(table.bind(&format!("b{pid}"), holder, &|_| true), Err(BindRefusal::Ambiguous));
                }
                Err(BindRefusal::Full) => {}
                Err(other) => panic!("{other:?}"),
            }
        }
        assert_eq!(admitted, MAX_BINDINGS, "admission stops at the cap");
        assert_eq!(table.len(), 0, "every admitted identity is ambiguous now");
        assert_eq!(table.remembered(), MAX_BINDINGS, "and every one is still remembered");
        assert_eq!(table.bind("fresh", key(99_999), &|_| true), Err(BindRefusal::Full), "a new identity is refused while they live");
        table.sweep(&|_| false);
        assert_eq!(table.remembered(), 0);
        assert_eq!(table.bind("fresh", key(99_999), &|_| true), Ok(()), "and admitted once they have exited");
    }

    #[test]
    fn requests_are_versioned_attested_and_gated_on_eligibility() {
        let bindings = Mutex::new(Bindings::default());
        let policy = policy_accepting_everything();
        let claude = peer(42, 40, "claude");

        assert_eq!(ask(json!({ "bind": { "conversationId": "s" } }), Some(&claude), &bindings, &policy)["error"], "invalid", "no version");
        assert_eq!(ask(json!({ "v": 2, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "invalid", "wrong version");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), None, &bindings, &policy)["error"], "unattested");
        let python = peer(43, 41, "python3");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s" } }), Some(&python), &bindings, &policy)["error"], "ineligible", "not a CLI this broker binds");
        assert_eq!(ask(json!({ "v": 1, "hello": 1 }), Some(&claude), &bindings, &policy)["error"], "invalid");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "has space" } }), Some(&claude), &bindings, &policy)["error"], "invalid");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "codex:/tmp/x" } }), Some(&claude), &bindings, &policy)["error"], "invalid", "the bridge would not serve that name either");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "x".repeat(65) } }), Some(&claude), &bindings, &policy)["error"], "invalid");
    }

    /// A policy whose confirm records (session, room, password) and answers `status`.
    fn policy_confirming(status: u16) -> (Policy, Arc<Mutex<Vec<(String, String, String)>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut policy = policy_accepting_everything();
        policy.confirm = Arc::new({
            let asked = Arc::clone(&asked);
            move |session: &str, room: &str, password: &str| {
                asked.lock().unwrap().push((session.to_string(), room.to_string(), password.to_string()));
                Ok((status, json!({ "ok": status == 200, "room": room })))
            }
        });
        (policy, asked)
    }

    #[test]
    fn c374_a_use_spends_the_bound_sessions_approval_and_never_one_the_caller_named() {
        let bindings = Mutex::new(Bindings::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut policy = policy_accepting_everything();
        policy.use_approval = Arc::new({
            let asked = Arc::clone(&asked);
            move |session: &str, room: &str, command: &str| {
                asked.lock().unwrap().push((session.to_string(), room.to_string(), command.to_string()));
                if command == "gh issue close 160" { Ok((200, json!({ "ok": true, "allowed": true, "seq": 4, "command": command }))) } else { Ok((404, json!({ "ok": false, "allowed": false }))) }
            }
        });
        let claude = peer(42, 40, "claude");
        let use_ = |command: &str| json!({ "v": 1, "use": { "room": "sync-pz2p", "command": command, "conversationId": "sess-b", "as": "sess-b" } });
        assert_eq!(ask(use_("gh issue close 160"), Some(&claude), &bindings, &policy)["error"], "unbound", "nothing is spent for a process bound to no session");
        assert!(asked.lock().unwrap().is_empty());
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "sess-a" } }), Some(&claude), &bindings, &policy)["ok"], true, "premise: bound");
        let used = ask(use_("gh issue close 160"), Some(&claude), &bindings, &policy);
        assert_eq!(used["ok"], true, "{used}");
        assert_eq!(used["boundTo"], "sess-a");
        assert_eq!(used["used"]["allowed"], true);
        let refused = ask(use_("gh issue close 161"), Some(&claude), &bindings, &policy);
        assert_eq!((refused["ok"].clone(), refused["error"].clone(), refused["status"].clone()), (json!(false), json!("room"), json!(404)), "{refused}");
        assert_eq!(
            *asked.lock().unwrap(),
            vec![("sess-a".to_string(), "sync-pz2p".to_string(), "gh issue close 160".to_string()), ("sess-a".to_string(), "sync-pz2p".to_string(), "gh issue close 161".to_string())],
            "the bound session, never the one written"
        );
        for bad in [json!({ "room": "sync-pz2p" }), json!({ "room": 7, "command": "ls" }), json!({ "room": "has space", "command": "ls" }), json!({ "room": "sync-pz2p", "command": "" })] {
            assert_eq!(ask(json!({ "v": 1, "use": bad }), Some(&claude), &bindings, &policy)["error"], "invalid", "{bad}");
        }
        assert_eq!(asked.lock().unwrap().len(), 2, "nothing malformed reached the bridge");
    }

    #[test]
    fn c397_a_room_read_asks_the_bridge_for_the_bound_session_now_and_takes_nothing() {
        let bindings = Mutex::new(Bindings::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut policy = policy_accepting_everything();
        policy.room_of = Arc::new({
            let asked = Arc::clone(&asked);
            move |session: &str| {
                asked.lock().unwrap().push(session.to_string());
                Ok((200, json!({ "ok": true, "room": "sync-q397", "you": session, "members": [{ "conversationId": session, "confirmed": true }] })))
            }
        });
        let agy = peer(42, 40, "claude");
        let read = json!({ "v": 1, "room": { "conversationId": "sess-b" } });
        assert_eq!(ask(read.clone(), Some(&agy), &bindings, &policy)["error"], "unbound", "nothing is read for a process bound to no session");
        assert!(asked.lock().unwrap().is_empty());
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "sess-a" } }), Some(&agy), &bindings, &policy)["ok"], true, "premise: bound");
        let answer = ask(read, Some(&agy), &bindings, &policy);
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["boundTo"], "sess-a");
        assert_eq!(answer["room"]["room"], "sync-q397");
        assert_eq!(*asked.lock().unwrap(), vec!["sess-a".to_string()], "the bound session, never the one written");
        assert!(bindings.lock().unwrap().outstanding_for("sess-a").is_none(), "a read holds no batch for the session");
        assert_eq!(ask(json!({ "v": 1, "room": {} }), Some(&peer(62, 60, "python3")), &bindings, &policy)["error"], "ineligible");
    }

    #[test]
    fn c294_a_confirm_lets_in_the_session_the_broker_bound_and_no_name_the_caller_wrote() {
        let bindings = Mutex::new(Bindings::default());
        let (policy, asked) = policy_confirming(200);
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "sess-a" } }), Some(&claude), &bindings, &policy)["ok"], true, "premise: bound");
        let confirmed = ask(json!({ "v": 1, "confirm": { "room": "sync-pz2p", "password": "0b36", "conversationId": "sess-b" } }), Some(&claude), &bindings, &policy);
        assert_eq!(confirmed["ok"], true, "{confirmed}");
        assert_eq!(confirmed["boundTo"], "sess-a");
        assert_eq!(*asked.lock().unwrap(), vec![("sess-a".to_string(), "sync-pz2p".to_string(), "0b36".to_string())], "the bound session, never the one written");
    }

    #[test]
    fn c344_a_confirm_without_a_room_leaves_the_room_to_the_app() {
        let bindings = Mutex::new(Bindings::default());
        let (policy, asked) = policy_confirming(200);
        let claude = peer(42, 40, "claude");
        ask(json!({ "v": 1, "bind": { "conversationId": "sess-a" } }), Some(&claude), &bindings, &policy);
        let confirmed = ask(json!({ "v": 1, "confirm": { "password": "0b36" } }), Some(&claude), &bindings, &policy);
        assert_eq!(confirmed["ok"], true, "{confirmed}");
        assert_eq!(*asked.lock().unwrap(), vec![("sess-a".to_string(), String::new(), "0b36".to_string())]);
    }

    #[test]
    fn c294_a_confirm_from_no_bound_or_no_eligible_process_reaches_no_bridge() {
        let bindings = Mutex::new(Bindings::default());
        let (policy, asked) = policy_confirming(200);
        let request = json!({ "v": 1, "confirm": { "room": "sync-pz2p", "password": "0b36" } });
        assert_eq!(ask(request.clone(), Some(&peer(42, 40, "claude")), &bindings, &policy)["error"], "unbound");
        assert_eq!(ask(request.clone(), Some(&peer(62, 60, "python3")), &bindings, &policy)["error"], "ineligible");
        assert_eq!(ask(request, None, &bindings, &policy)["error"], "unattested");
        assert!(asked.lock().unwrap().is_empty(), "the bridge was asked nothing");
    }

    #[test]
    fn c294_a_confirm_the_room_refuses_is_said_as_the_room_said_it() {
        let bindings = Mutex::new(Bindings::default());
        let (policy, _) = policy_confirming(403);
        let claude = peer(42, 40, "claude");
        ask(json!({ "v": 1, "bind": { "conversationId": "sess-a" } }), Some(&claude), &bindings, &policy);
        let refused = ask(json!({ "v": 1, "confirm": { "room": "sync-pz2p", "password": "wrong" } }), Some(&claude), &bindings, &policy);
        assert_eq!((refused["ok"].clone(), refused["error"].clone(), refused["status"].clone()), (json!(false), json!("room"), json!(403)), "{refused}");
        for bad in [json!({ "room": "sync pz2p", "password": "x" }), json!({ "room": "sync-pz2p", "password": "has space" }), json!({ "room": "sync-pz2p" }), json!({ "room": 7, "password": "x" })] {
            assert_eq!(ask(json!({ "v": 1, "confirm": bad }), Some(&claude), &bindings, &policy)["error"], "invalid", "{bad}");
        }
    }

    #[test]
    fn the_broker_chooses_the_mailbox_for_the_bound_ancestor_and_nobody_else() {
        let bindings = Mutex::new(Bindings::default());
        let policy = policy_accepting_everything();
        let claude = peer(42, 40, "claude");

        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "unbound");
        let bound = ask(json!({ "v": 1, "bind": { "conversationId": "sess-1" } }), Some(&claude), &bindings, &policy);
        assert_eq!(bound["ok"], true, "{bound}");
        assert_eq!(bound["bound"]["pid"], 40, "bound to the ancestor, not the hook");
        assert_eq!(bound["bound"]["cli"], "claude");

        let served = ask(json!({ "v": 1, "collect": { "limit": 7 } }), Some(&claude), &bindings, &policy);
        assert_eq!(served["askedFor"], "sess-1", "the broker named the mailbox; the hook named nothing");
        assert_eq!(served["limit"], 7);
        assert_eq!(served["boundTo"], "sess-1");
        assert_eq!(served["v"], 1);
        // A wait's collect asks the bridge to take nothing until something would wake the
        // session (#244 r2); an ordinary collect does not.
        assert_eq!(served["wakingOnly"], false);
        let waiting = ask(json!({ "v": 1, "collect": { "limit": 7, "wakingOnly": true } }), Some(&claude), &bindings, &policy);
        assert_eq!(waiting["wakingOnly"], true, "{waiting}");
        let huge = ask(json!({ "v": 1, "collect": { "limit": 1_000_000 } }), Some(&claude), &bindings, &policy);
        assert_eq!(huge["limit"], MAX_COLLECT, "the limit is clamped");

        // Another hook of the same CLI but a different process: not this session's.
        let other = peer(52, 50, "agy");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "sess-1" } }), Some(&other), &bindings, &policy)["error"], "conflict");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&other), &bindings, &policy)["error"], "unbound");
        // The holder claiming a second id is ambiguous: refused, and it can no longer
        // collect the first either — a collect after that conflict is the regression.
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "sess-2" } }), Some(&claude), &bindings, &policy)["error"], "conflict");
        let after = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(after["error"], "conflict", "{after}");
        assert!(after["message"].as_str().unwrap().contains("claimed two sessions"));
    }

    #[test]
    fn a_peer_that_is_no_longer_the_described_process_is_served_nothing() {
        let bindings = Mutex::new(Bindings::default());
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            // The chain broke while it was being looked at — the hook exited, or a shell in
            // the middle was replaced; the OS no longer describes what connected.
            chain_holds: Arc::new(|_| false),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s" } }), Some(&claude), &bindings, &policy)["error"], "unattested");
        assert_eq!(bindings.lock().unwrap().len(), 0, "nothing was bound on its behalf");
    }

    #[test]
    fn a_bind_is_answered_ok_only_once_the_bridge_acknowledged_it() {
        let bindings = Mutex::new(Bindings::default());
        let reported = Arc::new(Mutex::new(Vec::new()));
        let generations = Arc::new(Mutex::new(Vec::new()));
        let fail_next = Arc::new(Mutex::new(false));
        let policy = Policy {
            member_key_secret: None,
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true }))),
            report_bound: Arc::new({
                let reported = Arc::clone(&reported);
                let fail_next = Arc::clone(&fail_next);
                let generations = Arc::clone(&generations);
                move |session: &str, generation: u64| {
                    reported.lock().unwrap().push(session.to_string());
                    generations.lock().unwrap().push(generation);
                    if *fail_next.lock().unwrap() { Err("bridge down".into()) } else { Ok(()) }
                }
            }),
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(*reported.lock().unwrap(), vec!["s1".to_string()], "the bridge is told which session is bound");
        assert_eq!(*generations.lock().unwrap(), vec![bindings.lock().unwrap().generation_of("s1").unwrap()], "with the binding's generation (#332)");
        *fail_next.lock().unwrap() = true;
        let unheard = ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy);
        assert_eq!(unheard["error"], "bridge", "a bind the bridge did not acknowledge is not answered ok");
        assert_eq!(reported.lock().unwrap().len(), 2);
        assert_eq!(bindings.lock().unwrap().protected(), vec!["s1".to_string()], "the ledger keeps the session for the next claim");
        *fail_next.lock().unwrap() = false;
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true, "and the next claim is reported again");
        assert_eq!(reported.lock().unwrap().len(), 3);
        let told = generations.lock().unwrap().clone();
        assert!(told.iter().all(|g| *g == told[0]), "the same process binding again is told as the same generation: {told:?}");
        let other = peer(52, 50, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&other), &bindings, &policy)["error"], "conflict");
        assert_eq!(reported.lock().unwrap().len(), 3, "a refused bind is not reported");
    }

    #[test]
    fn a_claim_the_bridge_never_acknowledged_is_served_no_collect() {
        // A bind during a bridge restart: the claim is in the ledger, the bridge did not
        // hear it. Until a later claim is acknowledged, a collect is refused — the hook
        // withholds rather than reading through a binding the bridge does not enforce.
        let bindings = Mutex::new(Bindings::default());
        let bridge_up = Arc::new(Mutex::new(false));
        let policy = Policy {
            member_key_secret: None,
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true, "messages": [] }))),
            report_bound: Arc::new({
                let bridge_up = Arc::clone(&bridge_up);
                move |_: &str, _: u64| if *bridge_up.lock().unwrap() { Ok(()) } else { Err("connection refused".into()) }
            }),
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["error"], "bridge");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "bridge", "a pending claim is not a binding to read through");
        *bridge_up.lock().unwrap() = true;
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["boundTo"], "s1");
    }

    #[test]
    fn a_bind_that_spans_a_bridge_restart_is_in_the_snapshot_or_acknowledged_by_the_new_bridge() {
        // The transition itself: bridge A acknowledges s1; A dies; s2 is claimed while
        // nothing listens; B is spawned from a snapshot; B acknowledges the next claim.
        // Both sessions are in the snapshot B was handed, and neither hook read through a
        // claim no bridge enforced.
        let bindings = Mutex::new(Bindings::default());
        let bridge = Arc::new(Mutex::new(Some("A")));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let policy = Policy {
            member_key_secret: None,
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true, "messages": [] }))),
            report_bound: Arc::new({
                let bridge = Arc::clone(&bridge);
                let heard = Arc::clone(&heard);
                move |session: &str, _: u64| match *bridge.lock().unwrap() {
                    Some(name) => { heard.lock().unwrap().push(format!("{name}:{session}")); Ok(()) }
                    None => Err("connection refused".into()),
                }
            }),
        };
        let one = peer(42, 40, "claude");
        let two = peer(52, 50, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&one), &bindings, &policy)["ok"], true);
        *bridge.lock().unwrap() = None;
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s2" } }), Some(&two), &bindings, &policy)["error"], "bridge");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&two), &bindings, &policy)["error"], "bridge", "the pending claim reads nothing");
        // The supervisor spawns B only once A is reaped and the port is silent; the
        // snapshot it hands B is the ledger as of that moment.
        let snapshot = bindings.lock().unwrap().protected();
        assert_eq!(snapshot, vec!["s1".to_string(), "s2".to_string()], "the claim that spanned the restart is in the snapshot");
        *bridge.lock().unwrap() = Some("B");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&two), &bindings, &policy)["error"], "bridge", "still nothing until B acknowledged a claim");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s2" } }), Some(&two), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&two), &bindings, &policy)["boundTo"], "s2");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&one), &bindings, &policy)["boundTo"], "s1", "s1 was acknowledged by A and carried to B in the snapshot");
        assert_eq!(*heard.lock().unwrap(), vec!["A:s1".to_string(), "B:s2".to_string()]);
    }

    #[test]
    fn the_ledger_outlives_the_binding_that_turned_ambiguous() {
        // What a respawned bridge is told: every session ever admitted. A process that
        // claimed a second id loses both bindings, and neither session's old path reopens.
        let alive = |_: ProcessKey| true;
        let mut table = Bindings::default();
        assert_eq!(table.bind("s1", key(10), &alive), Ok(()));
        assert_eq!(table.bind("s2", key(10), &alive), Err(BindRefusal::Ambiguous));
        assert_eq!(table.len(), 0, "the ambiguous process holds nothing");
        assert_eq!(table.protected(), vec!["s1".to_string()], "but s1 stays protected");
        assert_eq!(table.bind("s3", key(11), &alive), Ok(()));
        table.sweep(&|_| false);
        assert_eq!(table.len(), 0);
        assert_eq!(table.protected(), vec!["s1".to_string(), "s3".to_string()], "exits do not thin the ledger either");
    }

    #[test]
    fn the_ledger_refuses_past_its_cap_rather_than_dropping_a_member() {
        let alive = |_: ProcessKey| true;
        let mut table = Bindings::default();
        for n in 0..MAX_PROTECTED {
            let holder = key(n as i32);
            assert_eq!(table.bind(&format!("s{n}"), holder, &alive), Ok(()));
            table.sweep(&|_| false);
        }
        assert_eq!(table.protected().len(), MAX_PROTECTED);
        assert_eq!(table.bind("one-more", key(1), &alive), Err(BindRefusal::Full), "a new session is refused, closed");
        assert_eq!(table.bind("s7", key(1), &alive), Ok(()), "a session already in the ledger is still admitted");
    }

    #[test]
    fn a_batch_handed_over_is_kept_until_the_same_process_acknowledges_it() {
        // The hook can give up on an answer the broker already collected — its deadline is
        // its own. The batch must survive that: the next collect from the same process gets
        // it again, and the bridge is not asked for more until it has been acknowledged.
        let bindings = Mutex::new(Bindings::default());
        let calls = Arc::new(Mutex::new(0_u32));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new({
                let calls = Arc::clone(&calls);
                move |_: &str, _, _| {
                    let mut n = calls.lock().unwrap();
                    *n += 1;
                    Ok(json!({ "ok": true, "messages": [{ "seq": *n, "text": format!("message-{n}") }] }))
                }
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        let other = peer(52, 50, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s2" } }), Some(&other), &bindings, &policy)["ok"], true);

        let first = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        let delivery = first["delivery"].as_u64().expect("a batch with messages carries a delivery id");
        assert_eq!(first["messages"][0]["text"], "message-1");
        // The hook timed out: no acknowledgement. The same batch comes back, and the bridge is not asked.
        let again = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(again["messages"][0]["text"], "message-1");
        assert_eq!(again["delivery"], delivery);
        assert_eq!(again["redelivered"], true);
        assert_eq!(*calls.lock().unwrap(), 1, "nothing more is collected while a batch is outstanding");
        // Only its own process may acknowledge it, and only by its id.
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": delivery } }), Some(&other), &bindings, &policy)["error"], "invalid", "another process cannot acknowledge it");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": delivery + 99 } }), Some(&claude), &bindings, &policy)["error"], "invalid", "nor a wrong id");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["messages"][0]["text"], "message-1", "still kept");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": delivery } }), Some(&claude), &bindings, &policy)["ok"], true);
        // Acknowledged: the next collect asks the bridge, and later mail is not lost.
        let next = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(next["messages"][0]["text"], "message-2");
        assert_ne!(next["delivery"], delivery);
        // An acknowledgement retried after it landed is refused, and takes nothing with it.
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": delivery } }), Some(&claude), &bindings, &policy)["error"], "invalid");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["messages"][0]["text"], "message-2", "the newer batch is untouched");
    }

    #[test]
    fn an_empty_collect_needs_no_acknowledgement_and_an_exit_keeps_the_batch_for_the_resumed_session() {
        let bindings = Mutex::new(Bindings::default());
        let alive = Arc::new(Mutex::new(true));
        let full = Arc::new(Mutex::new(false));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new({ let alive = Arc::clone(&alive); move |_| *alive.lock().unwrap() }),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new({
                let full = Arc::clone(&full);
                move |_: &str, _, _| Ok(if *full.lock().unwrap() { json!({ "ok": true, "messages": [{ "room": "s1", "seq": 1, "text": "x" }] }) } else { json!({ "ok": true, "messages": [] }) })
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let empty = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert!(empty.get("delivery").is_none(), "nothing handed over, nothing to acknowledge");
        *full.lock().unwrap() = true;
        assert!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["delivery"].is_u64());
        let held = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["delivery"].clone();
        // The CLI exits; the session resumes under a new process, which binds the same id.
        *alive.lock().unwrap() = false;
        bindings.lock().unwrap().sweep(&|_| false);
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_some(), "an exit does not take the session's mail with it");
        *alive.lock().unwrap() = true;
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let recovered = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(recovered["messages"][0]["text"], "x", "the resumed session recovers its own mail");
        assert_eq!(recovered["redelivered"], true);
        // Held again for the new process (#332): the old process's delivery id is not its to spend.
        assert_ne!(recovered["delivery"], held);
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": held } }), Some(&resumed), &bindings, &policy)["error"], "invalid");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": recovered["delivery"] } }), Some(&resumed), &bindings, &policy)["ok"], true);
    }

    #[test]
    fn a_notice_is_carried_like_mail() {
        assert!(carries(&json!({ "messages": [], "heavyNotice": "HEAVY RUNS: x" })), "the heavy line alone");
        assert!(carries(&json!({ "messages": [], "usageNotice": "USAGE: x" })), "the usage line alone");
        assert!(carries(&json!({ "messages": [], "usageLine": "USAGE (yours, Claude Code): x" })), "a step's own line alone (#306)");
        assert!(carries(&json!({ "messages": [{ "seq": 1 }] })));
        assert!(carries(&json!({ "messages": [], "missed": [{ "count": 1 }] })));
        assert!(!carries(&json!({ "messages": [] })), "an empty answer moved nothing");
        assert!(!carries(&json!({ "messages": [], "heavyNotice": "" })), "an empty notice is none");
        assert!(!carries(&json!({ "messages": [], "heavyNotice": null })));
    }

    /// The bridge marks a notice said when it answers (#259 r1), so a refusal after the
    /// collect must keep it as it keeps mail; a wait passes over it, and takes it with mail.
    #[test]
    fn a_notice_only_batch_survives_a_refusal_after_the_collect_and_a_wait_takes_it_only_with_mail() {
        let bindings = Mutex::new(Bindings::default());
        let chain = Arc::new(Mutex::new(true));
        let round = Arc::new(Mutex::new(0u32));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Antigravity)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new({ let chain = Arc::clone(&chain); move |_| *chain.lock().unwrap() }),
            collect: Arc::new({
                let chain = Arc::clone(&chain);
                let round = Arc::clone(&round);
                move |_: &str, _, _| {
                    let mut round = round.lock().unwrap();
                    *round += 1;
                    Ok(match *round {
                        // The requester changes while the bridge answers with the line alone.
                        1 => { *chain.lock().unwrap() = false; json!({ "ok": true, "messages": [], "heavyNotice": "HEAVY RUNS: once" }) }
                        3 => json!({ "ok": true, "messages": [{ "seq": 7, "text": "wakes it" }] }),
                        _ => json!({ "ok": true, "messages": [] }),
                    })
                }
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let agy = peer(42, 40, "agy");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&agy), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&agy), &bindings, &policy)["error"], "unattested", "premise: refused after the collect");
        assert_eq!(*round.lock().unwrap(), 1, "premise: the bridge was asked");
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_some(), "the line alone is kept");
        *chain.lock().unwrap() = true;
        // A wait is not handed the notices alone, and they stay held.
        let waited = ask(json!({ "v": 1, "collect": { "wakingOnly": true } }), Some(&agy), &bindings, &policy);
        assert_eq!(*round.lock().unwrap(), 2, "the wait asked the bridge");
        assert!(waited.get("heavyNotice").is_none() && waited.get("delivery").is_none(), "and got nothing to hold");
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_some(), "still kept");
        // Mail that wakes it carries them, in the one batch that replaces them.
        let woke = ask(json!({ "v": 1, "collect": { "wakingOnly": true } }), Some(&agy), &bindings, &policy);
        assert_eq!(woke["heavyNotice"], "HEAVY RUNS: once");
        assert_eq!(woke["messages"][0]["seq"], 7);
        let delivery = woke["delivery"].clone();
        assert!(delivery.is_u64());
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": delivery } }), Some(&agy), &bindings, &policy)["ok"], true);
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_none());
        let after = ask(json!({ "v": 1, "collect": {} }), Some(&agy), &bindings, &policy);
        assert!(after.get("heavyNotice").is_none(), "not again after the ack");
    }

    #[test]
    fn a_notice_only_batch_refused_after_the_collect_is_redelivered_to_the_drain_once() {
        let bindings = Mutex::new(Bindings::default());
        let chain = Arc::new(Mutex::new(true));
        let round = Arc::new(Mutex::new(0u32));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new({ let chain = Arc::clone(&chain); move |_| *chain.lock().unwrap() }),
            collect: Arc::new({
                let chain = Arc::clone(&chain);
                let round = Arc::clone(&round);
                move |_: &str, _, _| {
                    let mut round = round.lock().unwrap();
                    *round += 1;
                    if *round == 1 { *chain.lock().unwrap() = false; }
                    Ok(if *round == 1 { json!({ "ok": true, "messages": [], "heavyNotice": "HEAVY RUNS: once" }) } else { json!({ "ok": true, "messages": [] }) })
                }
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "unattested", "premise: refused after the collect");
        *chain.lock().unwrap() = true;
        let again = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(*round.lock().unwrap(), 1, "redelivered, not collected again");
        assert_eq!(again["heavyNotice"], "HEAVY RUNS: once");
        assert_eq!(again["redelivered"], true);
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": again["delivery"].clone() } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy).get("heavyNotice").is_none(), "not again after the ack");
    }

    #[test]
    fn an_ambiguous_process_is_refused_the_batch_and_the_batch_survives_it() {
        let bindings = Mutex::new(Bindings::default());
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_: &str, _, _| Ok(json!({ "ok": true, "messages": [{ "seq": 1, "text": "for-s1" }] }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let held = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["delivery"].clone();
        // The process claims a second id: it is ambiguous, and is handed neither session's mail.
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s2" } }), Some(&claude), &bindings, &policy)["error"], "conflict");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "conflict");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": held } }), Some(&claude), &bindings, &policy)["error"], "conflict", "nor may it acknowledge, and so destroy, the batch");
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_some(), "the batch is still s1's");
        assert!(bindings.lock().unwrap().outstanding_for("s2").is_none(), "and was never carried into s2");
    }

    #[test]
    fn a_retry_while_the_first_collect_is_in_flight_is_refused_and_then_handed_what_the_first_took() {
        // Reserved before the bridge is asked: two collects for one session at once must
        // not take two batches.
        let bindings = Arc::new(Mutex::new(Bindings::default()));
        let calls = Arc::new(Mutex::new(0_u32));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let policy = Arc::new(Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new({
                let calls = Arc::clone(&calls);
                let gate = Arc::clone(&gate);
                move |_: &str, _, _| {
                    *calls.lock().unwrap() += 1;
                    let (lock, cvar) = &*gate;
                    let mut open = lock.lock().unwrap();
                    while !*open { open = cvar.wait(open).unwrap(); }
                    Ok(json!({ "ok": true, "messages": [{ "seq": 1, "text": "THE-ONE-BATCH" }] }))
                }
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        });
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let first = {
            let (bindings, policy, claude) = (Arc::clone(&bindings), Arc::clone(&policy), claude.clone());
            std::thread::spawn(move || ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy))
        };
        while *calls.lock().unwrap() == 0 { std::thread::sleep(Duration::from_millis(5)); }
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "busy", "a retry while the first runs is told to come back");
        { let (lock, cvar) = &*gate; *lock.lock().unwrap() = true; cvar.notify_all(); }
        let _ = first.join().unwrap();
        let retried = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(retried["messages"][0]["text"], "THE-ONE-BATCH", "and is then handed what the first took");
        assert_eq!(*calls.lock().unwrap(), 1, "only one batch was ever taken from the bridge");
    }

    #[test]
    fn a_requester_that_turns_ambiguous_while_its_collect_runs_is_refused_and_the_batch_waits_for_the_session() {
        let bindings = Arc::new(Mutex::new(Bindings::default()));
        let started = Arc::new(Mutex::new(false));
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let policy = Arc::new(Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new({
                let started = Arc::clone(&started);
                let gate = Arc::clone(&gate);
                move |_: &str, _, _| {
                    *started.lock().unwrap() = true;
                    let (lock, cvar) = &*gate;
                    let mut open = lock.lock().unwrap();
                    while !*open { open = cvar.wait(open).unwrap(); }
                    Ok(json!({ "ok": true, "messages": [{ "room": "s1", "seq": 1, "text": "PRIVATE-S1" }] }))
                }
            }),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        });
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let pending = {
            let (bindings, policy, claude) = (Arc::clone(&bindings), Arc::clone(&policy), claude.clone());
            std::thread::spawn(move || ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy))
        };
        while !*started.lock().unwrap() { std::thread::sleep(Duration::from_millis(5)); }
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s2" } }), Some(&claude), &bindings, &policy)["error"], "conflict");
        { let (lock, cvar) = &*gate; *lock.lock().unwrap() = true; cvar.notify_all(); }
        let late = pending.join().unwrap();
        assert_eq!(late["error"], "conflict", "the late result is not handed to a requester that turned ambiguous: {late}");
        assert!(late.get("messages").is_none());
        // Kept for s1, and recovered by the session's next verified binding.
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let recovered = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(recovered["messages"][0]["text"], "PRIVATE-S1");
        assert_eq!(recovered["redelivered"], true);
    }

    /// A bridge that answers each generation's report only when that generation's gate opens,
    /// on a table where the processes in `dead` have exited.
    fn gated_reports(dead: &Arc<Mutex<Vec<i32>>>, gates: &Arc<(Mutex<Vec<u64>>, std::sync::Condvar)>, reported: &Arc<Mutex<Vec<u64>>>) -> Policy {
        Policy {
            member_key_secret: None,
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new({ let dead = Arc::clone(dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|session: &str, _, _| Ok(json!({ "ok": true, "messages": [{ "room": session, "seq": 1, "text": "OWN" }] }))),
            report_bound: Arc::new({
                let (gates, reported) = (Arc::clone(gates), Arc::clone(reported));
                move |_, generation| {
                    reported.lock().unwrap().push(generation);
                    let (open, cvar) = &*gates;
                    let mut open = open.lock().unwrap();
                    while !open.contains(&generation) { open = cvar.wait(open).unwrap(); }
                    Ok(())
                }
            }),
        }
    }

    fn open_gate(gates: &Arc<(Mutex<Vec<u64>>, std::sync::Condvar)>, generation: u64) {
        let (open, cvar) = &**gates;
        open.lock().unwrap().push(generation);
        cvar.notify_all();
    }

    fn wait_reported(reported: &Arc<Mutex<Vec<u64>>>, generation: u64) {
        while !reported.lock().unwrap().contains(&generation) { std::thread::sleep(Duration::from_millis(5)); }
    }

    #[test]
    fn an_earlier_process_acknowledgement_does_not_serve_a_newer_binding_whose_report_is_pending() {
        let (dead, gates, reported) = (Arc::new(Mutex::new(vec![])), Arc::new((Mutex::new(vec![1]), std::sync::Condvar::new())), Arc::new(Mutex::new(vec![])));
        let (bindings, policy) = (Arc::new(Mutex::new(Bindings::default())), Arc::new(gated_reports(&dead, &gates, &reported)));
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        let binding = {
            let (bindings, policy, resumed) = (Arc::clone(&bindings), Arc::clone(&policy), resumed.clone());
            std::thread::spawn(move || ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy))
        };
        wait_reported(&reported, 2);
        for request in [json!({ "v": 1, "collect": {} }), json!({ "v": 1, "ack": { "delivery": 1 } }), json!({ "v": 1, "confirm": { "password": "p" } })] {
            assert_eq!(ask(request.clone(), Some(&resumed), &bindings, &policy)["error"], "bridge", "{request} while the new binding's report is unanswered");
        }
        open_gate(&gates, 2);
        assert_eq!(binding.join().unwrap()["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy)["messages"][0]["text"], "OWN");
    }

    #[test]
    fn a_late_answer_to_an_earlier_process_report_acknowledges_nothing() {
        let (dead, gates, reported) = (Arc::new(Mutex::new(vec![])), Arc::new((Mutex::new(vec![]), std::sync::Condvar::new())), Arc::new(Mutex::new(vec![])));
        let (bindings, policy) = (Arc::new(Mutex::new(Bindings::default())), Arc::new(gated_reports(&dead, &gates, &reported)));
        let spawn_bind = |who: &Peer| {
            let (bindings, policy, who) = (Arc::clone(&bindings), Arc::clone(&policy), who.clone());
            std::thread::spawn(move || ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&who), &bindings, &policy))
        };
        let first = peer(42, 40, "claude");
        let first_bind = spawn_bind(&first);
        wait_reported(&reported, 1);
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        let resumed_bind = spawn_bind(&resumed);
        wait_reported(&reported, 2);
        open_gate(&gates, 1);
        let late = first_bind.join().unwrap();
        assert_eq!(late["error"], "bridge", "the earlier process is not told it is protected: {late}");
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy)["error"], "bridge", "and its answer did not acknowledge the newer binding");
        open_gate(&gates, 2);
        assert_eq!(resumed_bind.join().unwrap()["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy)["messages"][0]["text"], "OWN");
    }

    #[test]
    fn a_step_line_alone_survives_a_refusal_and_a_fresher_one_wins_on_a_wait() {
        let bindings = Mutex::new(Bindings::default());
        let chain = Arc::new(Mutex::new(true));
        let round = Arc::new(Mutex::new(0u32));
        let policy = Policy {
            chain_holds: Arc::new({ let chain = Arc::clone(&chain); move |_| *chain.lock().unwrap() }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            collect: Arc::new({
                let chain = Arc::clone(&chain);
                let round = Arc::clone(&round);
                move |_: &str, _, _| {
                    let mut round = round.lock().unwrap();
                    *round += 1;
                    Ok(match *round {
                        1 => { *chain.lock().unwrap() = false; json!({ "ok": true, "messages": [], "usageLine": "USAGE (yours, Claude Code): STEP" }) }
                        3 => json!({ "ok": true, "messages": [{ "seq": 7, "text": "wakes it" }], "usageLine": "USAGE (yours, Claude Code): FRESH" }),
                        _ => json!({ "ok": true, "messages": [] }),
                    })
                }
            }),
            ..policy_accepting_everything()
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "unattested");
        *chain.lock().unwrap() = true;
        let waited = ask(json!({ "v": 1, "collect": { "wakingOnly": true } }), Some(&claude), &bindings, &policy);
        assert!(waited.get("usageLine").is_none(), "#306 a wait is not handed the step line alone: {waited}");
        let woke = ask(json!({ "v": 1, "collect": { "wakingOnly": true } }), Some(&claude), &bindings, &policy);
        assert_eq!(woke["usageLine"], "USAGE (yours, Claude Code): FRESH", "#306 the fresher line wins over the held one: {woke}");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": woke["delivery"] } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert!(bindings.lock().unwrap().outstanding_for("s1").is_none());
    }

    #[test]
    fn a_step_line_alone_refused_after_the_collect_is_redelivered_to_a_plain_collect() {
        let bindings = Mutex::new(Bindings::default());
        let chain = Arc::new(Mutex::new(true));
        let round = Arc::new(Mutex::new(0u32));
        let policy = Policy {
            chain_holds: Arc::new({ let chain = Arc::clone(&chain); move |_| *chain.lock().unwrap() }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            collect: Arc::new({
                let chain = Arc::clone(&chain);
                let round = Arc::clone(&round);
                move |_: &str, _, _| {
                    let mut round = round.lock().unwrap();
                    *round += 1;
                    Ok(match *round {
                        1 => { *chain.lock().unwrap() = false; json!({ "ok": true, "messages": [], "usageLine": "USAGE (yours, Claude Code): STEP" }) }
                        _ => json!({ "ok": true, "messages": [] }),
                    })
                }
            }),
            ..policy_accepting_everything()
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "unattested");
        *chain.lock().unwrap() = true;
        let again = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(again["usageLine"], "USAGE (yours, Claude Code): STEP", "#306: the step line comes back: {again}");
        assert_eq!(again["redelivered"], true);
        assert_eq!(*round.lock().unwrap(), 1, "the bridge was not asked again");
    }

    #[test]
    fn an_earlier_process_usage_line_is_dropped_so_the_new_process_gets_its_mail_first() {
        let bindings = Mutex::new(Bindings::default());
        let dead = Arc::new(Mutex::new(vec![]));
        let asked = Arc::new(Mutex::new(0u32));
        let answers = Arc::new(Mutex::new(vec![
            json!({ "ok": true, "messages": [{ "room": "room-x", "seq": 8, "text": "NEW-MAIL" }], "usageLine": "USAGE FRESH", "room": "room-x", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
            json!({ "ok": true, "messages": [{ "room": "room-x", "seq": 7, "text": "ROOM-MAIL" }], "usageLine": "USAGE OLD", "room": "room-x", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
        ]));
        let policy = Policy {
            collect: Arc::new({ let answers = Arc::clone(&answers); let asked = Arc::clone(&asked); move |_: &str, _, _| { *asked.lock().unwrap() += 1; Ok(answers.lock().unwrap().pop().unwrap()) } }),
            alive: Arc::new({ let dead = Arc::clone(&dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            ..policy_accepting_everything()
        };
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        let taken = ask(json!({ "v": 1, "collect": {} }), Some(&first), &bindings, &policy);
        assert_eq!(taken["messages"][0]["text"], "ROOM-MAIL");
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let handed = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(*asked.lock().unwrap(), 2, "#306 audit r3: the resumed process's first collect reaches the bridge");
        assert_eq!(handed["messages"][0]["text"], "ROOM-MAIL", "#306 audit r3: and is handed its mail");
        assert_eq!(handed["usageLine"], "USAGE FRESH", "#306 audit r3: with the fresh line, never the dead process's: {handed}");
    }

    #[test]
    fn an_earlier_process_held_batch_keeps_room_mail_from_a_new_process_until_it_is_back_in() {
        let bindings = Mutex::new(Bindings::default());
        let dead = Arc::new(Mutex::new(vec![]));
        let answers = Arc::new(Mutex::new(vec![
            json!({ "ok": true, "messages": [], "room": "room-x", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
            json!({ "ok": true, "messages": [], "room": "room-x", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": false }] }),
            json!({ "ok": true, "memberKey": "OLD-KEY", "messages": [
                { "room": "s1", "seq": 1, "text": "OWN-MAIL" },
                { "room": "room-x", "seq": 7, "text": "ROOM-SECRET" },
            ], "room": "room-x", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
        ]));
        let policy = Policy {
            collect: Arc::new({ let answers = Arc::clone(&answers); move |_: &str, _, _| Ok(answers.lock().unwrap().pop().unwrap()) }),
            alive: Arc::new({ let dead = Arc::clone(&dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            ..policy_accepting_everything()
        };
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        let taken = ask(json!({ "v": 1, "collect": {} }), Some(&first), &bindings, &policy);
        assert_eq!(taken["messages"][1]["text"], "ROOM-SECRET");
        // Taken and never acknowledged; the process exits and the session reopens in another.
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": taken["delivery"] } }), Some(&resumed), &bindings, &policy)["error"], "invalid", "the earlier process's delivery is not the new one's to discard");
        let handed = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(handed["messages"], json!([{ "room": "s1", "seq": 1, "text": "OWN-MAIL" }]), "only the session's own mail: {handed}");
        assert!(handed.get("memberKey").is_none(), "nor the earlier process's key");
        assert_eq!(ask(json!({ "v": 1, "ack": { "delivery": handed["delivery"] } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let still_out = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert!(!still_out.to_string().contains("ROOM-SECRET"), "not while the session is not back in its room: {still_out}");
        let back_in = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(back_in["messages"][0]["text"], "ROOM-SECRET", "handed over once it is: {back_in}");
    }

    const VECTOR_SECRET: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    #[test]
    fn the_member_key_matches_the_pinned_vector_the_bridge_suite_also_holds() {
        // tests/room-reader-key.test.mjs pins the same three values for deriveMemberKey (#403 R2).
        assert_eq!(derive_member_key(VECTOR_SECRET, "vector-session-0001", 7), "3074d15e8e18cbf4e514d1888bf3cba55c27b1c6ad34f0cb824d3c2859c7913e");
        assert_eq!(derive_member_key(VECTOR_SECRET, "vector-session-0001", 8), "4959655343fac8c919f3edaf6f17255ad3a2bef148749527a0d6f0db7e18b5d9", "another generation, another key");
        assert_eq!(derive_member_key(VECTOR_SECRET, "vector-session-0002", 7), "8ded41c80625e95762fdfe82cdeb5cf5efba40123d47a9bcd008701a69756059", "another session, another key");
        assert_eq!(derive_member_key(&VECTOR_SECRET.to_ascii_uppercase(), "vector-session-0001", 7), derive_member_key(VECTOR_SECRET, "vector-session-0001", 7), "the secret is read as the bridge reads it, lowercase");
    }

    #[test]
    fn a_batch_handed_again_carries_the_key_of_the_generation_it_is_handed_to_never_a_stored_one() {
        let bindings = Mutex::new(Bindings::default());
        let policy = Policy {
            collect: Arc::new(|_: &str, _, _| Ok(json!({ "ok": true, "memberKey": "BRIDGE-KEY", "messages": [{ "room": "s1", "seq": 1, "text": "ASK" }], "room": null, "members": [] }))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            member_key_secret: Some(VECTOR_SECRET.to_string()),
            ..policy_accepting_everything()
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let generation = bindings.lock().unwrap().generation_of("s1").expect("premise: bound with a generation");
        let expected = derive_member_key(VECTOR_SECRET, "s1", generation);
        let first = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(first["memberKey"], expected.as_str(), "the fresh answer carries the derived key: {first}");
        let (_, held) = bindings.lock().unwrap().outstanding_for("s1").expect("premise: the batch is held, unacknowledged");
        assert!(held.get("memberKey").is_none(), "nothing stored with the batch: {held}");
        let again = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(again["redelivered"], true, "premise: handed again from the broker's hold");
        assert_eq!(again["memberKey"], expected.as_str(), "and stamped again at hand-out: {again}");
    }

    #[test]
    fn a_batch_held_for_an_earlier_process_reaches_the_new_one_with_its_key_and_no_room_view() {
        let bindings = Mutex::new(Bindings::default());
        let dead = Arc::new(Mutex::new(vec![]));
        let policy = Policy {
            collect: Arc::new(|_: &str, _, _| Ok(json!({ "ok": true, "memberKey": "OLD-KEY", "messages": [
                { "room": "s1", "seq": 1, "replyTo": "sender-1", "text": "OWN-ASK" },
                { "room": "room-x", "seq": 7, "text": "ROOM-MAIL" },
            ], "room": "room-x", "roomInstance": "i-1", "rules": { "version": 1 }, "watching": true, "onWatch": [7], "roster": { "version": 3 },
               "members": [{ "conversationId": "s1", "you": true, "confirmed": true }] }))),
            alive: Arc::new({ let dead = Arc::clone(&dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            member_key_secret: Some(VECTOR_SECRET.to_string()),
            ..policy_accepting_everything()
        };
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        let old_generation = bindings.lock().unwrap().generation_of("s1").unwrap();
        let taken = ask(json!({ "v": 1, "collect": {} }), Some(&first), &bindings, &policy);
        assert_eq!(taken["messages"][0]["text"], "OWN-ASK", "premise: taken by the first process");
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let new_generation = bindings.lock().unwrap().generation_of("s1").unwrap();
        assert_ne!(new_generation, old_generation, "premise: a new process is a new generation");
        let handed = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(handed["redelivered"], true, "premise: the held batch, not a fresh collect: {handed}");
        assert_eq!(handed["messages"], json!([{ "room": "s1", "seq": 1, "replyTo": "sender-1", "text": "OWN-ASK" }]), "its own mail, sender kept: {handed}");
        assert_eq!(handed["memberKey"], derive_member_key(VECTOR_SECRET, "s1", new_generation).as_str(), "the new process's key: {handed}");
        assert_eq!(handed["room"], Value::Null, "no room the new process may no longer be in: {handed}");
        assert_eq!(handed["members"], json!([]), "nor its roster: {handed}");
        for key in ["roomInstance", "rules", "watching", "onWatch", "roster"] {
            assert!(handed.get(key).is_none(), "{key} is the dead process's view: {handed}");
        }
    }

    #[test]
    fn collects_in_flight_count_against_the_cap_on_held_batches() {
        let mut table = Bindings::default();
        for n in 0..MAX_BINDINGS - 1 {
            table.hold(&format!("held-{n}"), 0, json!({ "messages": [1] }));
        }
        table.collecting.insert("in-flight".to_string());
        assert_eq!(table.outstanding.len() + table.collecting.len(), MAX_BINDINGS, "one held short of the cap, plus one in flight, is the cap");
        let bindings = Mutex::new(table);
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_: &str, _, _| panic!("the bridge must not be asked past the cap")),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "another" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "full", "refused before anything is taken");
    }

    #[test]
    fn parked_mail_goes_back_only_to_the_room_it_came_from() {
        let bindings = Mutex::new(Bindings::default());
        let dead = Arc::new(Mutex::new(vec![]));
        let in_room = |room: &str| json!({ "ok": true, "messages": [], "room": room, "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] });
        let answers = Arc::new(Mutex::new(vec![
            in_room("room-a"),
            in_room("room-b"),
            json!({ "ok": true, "messages": [], "room": null, "members": [] }),
            json!({ "ok": true, "messages": [{ "room": "room-a", "seq": 7, "text": "A-SECRET" }],
                    "missed": [{ "room": "room-a", "count": 3, "throughSeq": 6 }], "missedNote": "A-NOTE",
                    "room": "room-a", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
        ]));
        let policy = Policy {
            collect: Arc::new({ let answers = Arc::clone(&answers); move |_: &str, _, _| Ok(answers.lock().unwrap().pop().unwrap()) }),
            alive: Arc::new({ let dead = Arc::clone(&dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            ..policy_accepting_everything()
        };
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&first), &bindings, &policy)["messages"][0]["text"], "A-SECRET");
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let out = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert!(!out.to_string().contains("A-"), "nothing of room A while in no room: {out}");
        let in_b = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert!(!in_b.to_string().contains("A-"), "being let into B is no right to read A: {in_b}");
        let in_a = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert_eq!(in_a["messages"][0]["text"], "A-SECRET", "handed over back in A: {in_a}");
        assert_eq!(in_a["missed"][0]["count"], 3, "and the loss is still told: {in_a}");
        assert_eq!(in_a["missedNote"], "A-NOTE");
    }

    #[test]
    fn a_new_room_under_a_reused_code_is_told_the_old_room_mail_was_lost_not_handed_it() {
        let bindings = Mutex::new(Bindings::default());
        let dead = Arc::new(Mutex::new(vec![]));
        let answers = Arc::new(Mutex::new(vec![
            json!({ "ok": true, "messages": [], "room": "room-a", "roomInstance": "i-2", "members": [{ "you": true, "confirmed": true }] }),
            json!({ "ok": true, "messages": [{ "room": "room-a", "seq": 7, "text": "OLD-A-SECRET" }],
                    "room": "room-a", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }),
        ]));
        let policy = Policy {
            collect: Arc::new({ let answers = Arc::clone(&answers); move |_: &str, _, _| Ok(answers.lock().unwrap().pop().unwrap()) }),
            alive: Arc::new({ let dead = Arc::clone(&dead); move |key: ProcessKey| !dead.lock().unwrap().contains(&key.pid) }),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            ..policy_accepting_everything()
        };
        let first = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&first), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&first), &bindings, &policy)["messages"][0]["text"], "OLD-A-SECRET");
        dead.lock().unwrap().push(40);
        let resumed = peer(62, 60, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&resumed), &bindings, &policy)["ok"], true);
        let in_new_a = ask(json!({ "v": 1, "collect": {} }), Some(&resumed), &bindings, &policy);
        assert!(!in_new_a.to_string().contains("OLD-A-SECRET"), "a new room under the old code is no right to the old room's mail: {in_new_a}");
        let told = in_new_a["missed"].as_array().unwrap().iter().find(|e| e["room"] == "s1").cloned().unwrap_or_default();
        assert_eq!(told["count"], 1, "the loss is told as the session's own count: {in_new_a}");
        assert!(bindings.lock().unwrap().parked.get("s1").is_none(), "and nothing of it is kept");
    }

    #[test]
    fn parked_mail_is_bounded_and_every_dropped_message_is_still_counted() {
        for rooms in [3usize, 5_000] {
            let mut parked = Parked::default();
            for n in 0..5_000usize {
                let room = format!("room-{}", n % rooms);
                parked.park("s1", Some(&room), Some("i-1"), vec![json!({ "room": room, "seq": n, "text": "x" })], vec![]);
                parked.bound("s1");
            }
            let counted: u64 = parked.missed.iter().map(|e| e["count"].as_u64().unwrap()).sum();
            assert!(parked.messages.len() + parked.missed.len() <= MAX_PARKED, "bounded with {rooms} rooms");
            assert!(parked.instances.len() <= MAX_PARKED, "the room table too, with {rooms} rooms: {}", parked.instances.len());
            assert_eq!(parked.messages.len() as u64 + counted, 5_000, "nothing lost without being counted, {rooms} rooms");
            assert!(parked.missed_note.is_some(), "and the loss carries a note");
        }
    }

    #[test]
    fn a_session_with_parked_mail_can_collect_it_when_the_broker_is_full() {
        let mut table = Bindings::default();
        for n in 0..MAX_BINDINGS - 1 {
            table.hold(&format!("held-{n}"), 0, json!({ "messages": [1] }));
        }
        table.parked.insert("s1".to_string(), Parked {
            messages: vec![json!({ "room": "room-a", "seq": 7, "text": "A-MAIL" })],
            instances: HashMap::from([("room-a".to_string(), "i-1".to_string())]),
            ..Parked::default()
        });
        let bindings = Mutex::new(table);
        let policy = Policy {
            collect: Arc::new(|_: &str, _, _| Ok(json!({ "ok": true, "messages": [], "room": "room-a", "roomInstance": "i-1", "members": [{ "you": true, "confirmed": true }] }))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            ..policy_accepting_everything()
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s1" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let back = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(back["messages"][0]["text"], "A-MAIL", "the full broker still hands parked mail back: {back}");
    }

    #[test]
    fn parked_mail_counts_against_the_cap_on_held_batches() {
        let mut table = Bindings::default();
        for n in 0..MAX_BINDINGS - 1 {
            table.hold(&format!("held-{n}"), 0, json!({ "messages": [1] }));
        }
        table.parked.insert("out-of-room".to_string(), Parked { messages: vec![json!({ "text": "parked" })], ..Parked::default() });
        let bindings = Mutex::new(table);
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_: &str, _, _| panic!("the bridge must not be asked past the cap")),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "another" } }), Some(&claude), &bindings, &policy)["ok"], true);
        assert_eq!(ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy)["error"], "full", "parked mail is mail the bridge no longer has");
    }

    #[test]
    fn a_collect_whose_response_timed_out_can_be_retried_without_losing_mail() {
        // Codex's regression, through the real socket: the collector takes a message and
        // answers after 1.8 s; the client's 1.5 s read gives up; the retry recovers it.
        let dir = std::env::temp_dir().join(format!("gyredeck-broker-unreceived-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broker").join("broker.sock");
        let drained = Arc::new(Mutex::new(false));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
            collect: Arc::new({
                let drained = drained.clone();
                move |_, _, _| {
                    let first = { let mut taken = drained.lock().unwrap(); let first = !*taken; *taken = true; first };
                    if first {
                        std::thread::sleep(Duration::from_millis(1800));
                        Ok(json!({ "ok": true, "messages": [{ "text": "MAIL-THAT-MUST-SURVIVE" }] }))
                    } else {
                        Ok(json!({ "ok": true, "messages": [] }))
                    }
                }
            }),
        };
        let state = BrokerState::default();
        if state.start(path.clone(), policy).is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            return; // not macOS: no peer attestation, nothing to serve
        }
        let roundtrip = |request: &str| {
            let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(stream), &mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        assert_eq!(roundtrip("{\"v\":1,\"bind\":{\"conversationId\":\"session-a\"}}\n")["ok"], true);
        let mut first = std::os::unix::net::UnixStream::connect(&path).unwrap();
        first.set_read_timeout(Some(Duration::from_millis(1500))).unwrap();
        first.write_all(b"{\"v\":1,\"collect\":{}}\n").unwrap();
        let mut line = String::new();
        assert!(std::io::BufRead::read_line(&mut std::io::BufReader::new(&first), &mut line).is_err(), "the hook's deadline expired before the broker answered");
        drop(first);
        // The retry is the hook's "ask again in a moment": while the first collect is still
        // in flight the broker answers busy, and on a loaded machine a fixed 400 ms was not
        // always past it (seen 2026-10-26, #267). Ask until it is.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let retried = loop {
            let answer = roundtrip("{\"v\":1,\"collect\":{}}\n");
            if answer["error"] != "busy" || std::time::Instant::now() >= deadline {
                break answer;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        state.stop();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(retried["messages"][0]["text"], "MAIL-THAT-MUST-SURVIVE", "after withholding the first response, retry must recover it: {retried}");
    }

    #[test]
    fn eligibility_is_asked_on_every_request_not_remembered() {
        let bindings = Mutex::new(Bindings::default());
        let verdicts = Arc::new(Mutex::new(vec![Ok(KnownCli::Claude), Err(Ineligible::UnverifiedCode { cli: "claude", reason: "replaced".into() })]));
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new({
                let verdicts = Arc::clone(&verdicts);
                move |_: &Peer| verdicts.lock().unwrap().remove(0)
            }),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let claude = peer(42, 40, "claude");
        assert_eq!(ask(json!({ "v": 1, "bind": { "conversationId": "s" } }), Some(&claude), &bindings, &policy)["ok"], true);
        let later = ask(json!({ "v": 1, "collect": {} }), Some(&claude), &bindings, &policy);
        assert_eq!(later["error"], "ineligible", "the same pid, no longer verified: refused, binding or not");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn over_the_socket_the_os_names_the_peer_and_its_ancestor() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("gyredeck-broker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // The config directory exists before the broker does; the broker makes only its own.
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broker").join("broker.sock");
        let state = BrokerState::default();
        // Eligibility is stubbed to "a known CLI": the test runner is not one, and the
        // real check is exercised below.
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|key: ProcessKey| platform::process_key(key.pid).is_some_and(|now| now == key)),
            chain_holds: Arc::new(platform::chain_holds),
            collect: Arc::new(|session: &str, _, _| Ok(json!({ "ok": true, "messages": [], "askedFor": session }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        state.start(path.clone(), policy).unwrap();

        let ask = |line: &str| -> Value {
            let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
            stream.write_all(format!("{line}\n").as_bytes()).unwrap();
            let mut answer = String::new();
            BufReader::new(stream).read_line(&mut answer).unwrap();
            serde_json::from_str(answer.trim()).unwrap()
        };
        // This test process is the peer; the OS reports its parent, which is what gets bound.
        let me = std::process::id() as i32;
        let parent_pid = unsafe { libc::getppid() };
        let bound = ask(r#"{"v":1,"bind":{"conversationId":"sock-1"}}"#);
        assert_eq!(bound["ok"], true, "{bound}");
        let bound_pid = bound["bound"]["pid"].as_i64().unwrap() as i32;
        assert_ne!(bound_pid, me, "never the hook itself");
        assert!(bound_pid == parent_pid || bound_pid > 0, "an ancestor the OS reported");
        let served = ask(r#"{"v":1,"collect":{"limit":3}}"#);
        assert_eq!(served["askedFor"], "sock-1");
        assert_eq!(served["boundTo"], "sock-1");

        let socket_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(socket_mode, 0o600, "the socket is this user's alone");
        let dir_mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "and so is its directory");

        let too_long = format!("{{\"v\":1,\"bind\":{{\"conversationId\":\"{}\"}}}}", "x".repeat(MAX_REQUEST_BYTES));
        assert_eq!(ask(&too_long)["error"], "too_long");
        assert_eq!(ask("not json")["error"], "invalid");

        // A client that keeps dribbling — a byte every 100 ms, well inside the 250 ms the
        // socket waits per read — never goes idle, and is still cut off at the elapsed
        // deadline. An idle client alone would prove only the read timeout.
        let mut slow = UnixStream::connect(&path).unwrap();
        let slow_started = std::time::Instant::now();
        let _ = slow.set_read_timeout(Some(Duration::from_secs(8)));
        let mut reader = BufReader::new(slow.try_clone().unwrap());
        let dribble = std::thread::spawn(move || {
            let mut last_write = Duration::ZERO;
            while slow_started.elapsed() < Duration::from_secs(7) {
                if slow.write_all(b" ").is_err() { break; }
                last_write = slow_started.elapsed();
                std::thread::sleep(Duration::from_millis(100));
            }
            last_write
        });
        let mut answer = String::new();
        reader.read_line(&mut answer).unwrap();
        let answered_at = slow_started.elapsed();
        let answer: Value = serde_json::from_str(answer.trim()).unwrap();
        assert_eq!(answer["error"], "timeout", "{answer}");
        assert!(answered_at >= Duration::from_millis(4_500) && answered_at < Duration::from_secs(7), "answered at the deadline ({answered_at:?}), not at an idle gap and not later");
        // When it last wrote, not how often: a loaded CI runner sleeps past 100 ms and made 26
        // writes where 30 were counted on (#329).
        let last_write = dribble.join().unwrap();
        assert!(last_write + Duration::from_millis(250) >= answered_at, "the client really was writing all along (last at {last_write:?}, answered at {answered_at:?})");

        state.stop();
        assert!(!path.exists(), "stopping removes the socket");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Not run by `cargo test` alone: it needs a real `claude` or `agy` on the machine.
    /// `GYREDECK_BROKER_LIVE_PID=<pid> GYREDECK_BROKER_LIVE_NAME=<claude|agy> cargo test --lib broker -- --ignored`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn the_real_check_accepts_a_live_signed_cli() {
        let pid: i32 = std::env::var("GYREDECK_BROKER_LIVE_PID").expect("GYREDECK_BROKER_LIVE_PID").parse().unwrap();
        let name = std::env::var("GYREDECK_BROKER_LIVE_NAME").expect("GYREDECK_BROKER_LIVE_NAME");
        let ancestor = platform::process_key(pid).expect("the CLI is alive");
        let me = platform::process_key(std::process::id() as i32).unwrap();
        let peer = Peer { process: me, pid_version: 0, chain: vec![(me, 0), (ancestor, 0)], ancestor, ancestor_name: name.clone() };
        let verdict = platform::eligible(&peer);
        assert!(verdict.is_ok(), "{name} at pid {pid}: {verdict:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_chain_check_reads_the_kernel_and_fails_closed_on_any_broken_link() {
        let me_pid = std::process::id() as i32;
        let me = platform::process_key(me_pid).unwrap();
        let parent_pid = unsafe { libc::getppid() };
        let parent = platform::process_key(parent_pid).unwrap();
        let (_, my_version) = platform_unique_version(me_pid);
        let (_, parent_version) = platform_unique_version(parent_pid);
        let honest = Peer { process: me, pid_version: my_version, chain: vec![(me, my_version), (parent, parent_version)], ancestor: parent, ancestor_name: "cargo".to_string() };
        assert!(platform::chain_holds(&honest), "this process, its parent, and the edge between them, as the kernel sees them now");
        let wrong_generation = Peer { pid_version: my_version.wrapping_add(1), ..honest.clone() };
        assert!(!platform::chain_holds(&wrong_generation), "a token from another generation of this pid is not this peer");
        let ancestor_regenerated = Peer { chain: vec![(me, my_version), (parent, parent_version.wrapping_add(1))], ..honest.clone() };
        assert!(!platform::chain_holds(&ancestor_regenerated), "an ancestor whose generation moved is not the code that was checked");
        let wrong_edge = Peer { chain: vec![(me, my_version), (me, my_version)], ancestor: me, ..honest.clone() };
        assert!(!platform::chain_holds(&wrong_edge), "a parent that is not the parent");
        let dead_link = ProcessKey { pid: me_pid, unique_id: me.unique_id + 1, start_time_us: me.start_time_us };
        let replaced = Peer { process: dead_link, chain: vec![(dead_link, my_version), (parent, parent_version)], ..honest.clone() };
        assert!(!platform::chain_holds(&replaced), "a different process on this pid");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_ancestor_that_execs_into_other_code_is_no_longer_the_process_that_was_checked() {
        // `exec` keeps pid, unique id and start time and changes only the generation, so a
        // chain pinned by keys alone would still hold for a CLI that became something else
        // after its signature was checked. Codex measured it; this is the regression.
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 1; exec /bin/sleep 30"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let before = platform::process_key(pid).unwrap();
        let (_, generation_before) = platform_unique_version(pid);
        let me = platform::process_key(std::process::id() as i32).unwrap();
        let (_, my_version) = platform_unique_version(std::process::id() as i32);
        // The child plays the CLI: this test process stands in for the hook it "spawned" is
        // not true — so the chain is checked link by link rather than through the edge.
        let pinned = Peer { process: me, pid_version: my_version, chain: vec![(before, generation_before)], ancestor: before, ancestor_name: "sh".to_string() };
        assert!(platform::chain_holds(&pinned), "before the exec the pinned chain holds");
        // Wait for the exec: the executable name changes while the key does not.
        let started = std::time::Instant::now();
        loop {
            let (_, now) = platform_unique_version(pid);
            if now != generation_before { break; }
            assert!(started.elapsed() < Duration::from_secs(10), "the child never exec'd");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(platform::process_key(pid), Some(before), "pid, unique id and start time survive exec");
        assert!(!platform::chain_holds(&pinned), "but the generation moved, and the chain no longer holds");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(target_os = "macos")]
    fn platform_unique_version(pid: i32) -> (u64, u32) {
        platform::unique_info_for_tests(pid).expect("alive")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shutdown_removes_only_the_socket_it_created_and_needs_no_path_to_stop() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixStream;

        let dir = std::env::temp_dir().join(format!("gyredeck-broker-shutdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broker").join("broker.sock");
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };

        // Codex's fixture: the socket is moved away and a regular file is put in its place.
        // The listener still answers at its new path; the stop must land without the old
        // path pointing anywhere useful, and the file must survive the shutdown.
        let state = BrokerState::default();
        state.start(path.clone(), policy.clone()).unwrap();
        let moved = dir.join("broker").join("moved.sock");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"not a socket").unwrap();
        let mut stream = UnixStream::connect(&moved).unwrap();
        stream.write_all(b"{\"v\":1,\"collect\":{}}\n").unwrap();
        let mut answer = String::new();
        BufReader::new(stream).read_line(&mut answer).unwrap();
        assert!(answer.contains("unbound"), "still serving at the moved path: {answer}");
        let stopped = std::time::Instant::now();
        state.stop();
        assert!(stopped.elapsed() < Duration::from_secs(3), "stopped without anything connecting through the old path");
        assert_eq!(std::fs::read(&path).unwrap(), b"not a socket", "the replacement file is not ours and was left alone");
        assert!(moved.exists(), "the moved socket was not found by path either; nothing else was removed");

        // The ordinary case: our own socket, at our own path, is removed on stop.
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&moved);
        let again = BrokerState::default();
        again.start(path.clone(), policy).unwrap();
        assert!(path.exists());
        again.stop();
        assert!(!path.exists(), "our socket, our path: removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_link_in_place_of_the_broker_directory_is_refused() {
        let dir = std::env::temp_dir().join(format!("gyredeck-broker-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("broker")).unwrap();
        let state = BrokerState::default();
        let policy = Policy {
            confirm: Arc::new(|_, _, _| Ok((200, json!({})))),
            use_approval: Arc::new(|_, _, _| Ok((404, json!({ "ok": false, "allowed": false })))),
            room_of: Arc::new(|_| Ok((200, json!({ "ok": true, "room": null, "members": [], "you": null })))),
            eligible: Arc::new(|_: &Peer| Ok(KnownCli::Claude)),
            alive: Arc::new(|_| true),
            chain_holds: Arc::new(|_| true),
            collect: Arc::new(|_, _, _| Ok(json!({ "ok": true }))),
            report_bound: Arc::new(|_, _| Ok(())),
            member_key_secret: None,
        };
        let refused = state.start(dir.join("broker").join("broker.sock"), policy);
        assert!(matches!(refused, Err(ref message) if message.contains("not a directory")), "{refused:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_real_check_refuses_an_ancestor_that_is_not_a_signed_known_cli() {
        // The test runner's parent is cargo or a shell — never `claude` or `agy` — so the
        // production gate must say so. This is the gate that keeps a script from binding.
        let parent_pid = unsafe { libc::getppid() };
        let parent = platform::process_key(parent_pid).expect("the parent is alive");
        let me = platform::process_key(std::process::id() as i32).unwrap();
        let peer = Peer { process: me, pid_version: 0, chain: vec![(me, 0), (parent, 0)], ancestor: parent, ancestor_name: "cargo".to_string() };
        assert!(matches!(platform::eligible(&peer), Err(Ineligible::UnknownExecutable(_))));
        // A known name on a process that is not that CLI: the signature check refuses it.
        let impostor = Peer { ancestor_name: "claude".to_string(), ..peer };
        assert!(matches!(platform::eligible(&impostor), Err(Ineligible::UnverifiedCode { cli: "claude", .. })));
    }
}

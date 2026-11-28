use super::*;
use std::{
    fs,
    io::{BufReader, Cursor},
    os::fd::FromRawFd,
    sync::atomic::AtomicU64,
    time::{SystemTime, UNIX_EPOCH},
};

// A made-up token in a real token's shape, put together from parts so a secret scanner does
// not take the test file for a leak.
const TOKEN: &str = concat!("MTIzNDU2Nzg5MDEyMzQ1Njc4", ".", "GaBcDe", ".", "abcdefghijklmnopqrstuvwxyz0123456789AB");
const APP_WORD: &str = "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5";
const ROOM: &str = "sync-ab23";
/// The room instance the fake bridge reports.
const CREATED: u64 = 1_761_559_200_000;
const OTHER: &str = "sync-cd45";

// ── fakes ──

#[derive(Default)]
struct MemTokens {
    token: Mutex<Option<BotToken>>,
    deleted: AtomicBool,
    /// A replace whose delete landed and whose write — and putting the old one back — did not.
    wipe_on_write: AtomicBool,
    /// A write that failed and left the old token in place.
    fail_write: AtomicBool,
    /// macOS would not hand the saved token over (#288).
    refuse_read: AtomicBool,
}

impl TokenStore for Arc<MemTokens> {
    fn read(&self) -> Result<Option<BotToken>, String> {
        if self.refuse_read.load(Ordering::SeqCst) {
            return Err("macOS did not allow it (OSStatus -25293)".to_string());
        }
        Ok(self.token.lock().unwrap().clone())
    }
    fn write(&self, token: &BotToken) -> Result<(), String> {
        if self.fail_write.load(Ordering::SeqCst) {
            return Err("Could not save the token in the Keychain".to_string());
        }
        if self.wipe_on_write.load(Ordering::SeqCst) {
            *self.token.lock().unwrap() = None;
            return Err("Could not save the token in the Keychain".to_string());
        }
        *self.token.lock().unwrap() = Some(token.clone());
        Ok(())
    }
    fn delete(&self) -> Result<(), String> {
        *self.token.lock().unwrap() = None;
        self.deleted.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// The owner's Keychain item in memory; `fail` refuses every write.
#[derive(Default)]
struct MemOwner {
    record: Mutex<Option<(Owner, String)>>,
    /// macOS would not hand the owner record over (#288).
    refuse_read: AtomicBool,
    /// The Mac is locked: -25308 (#325).
    locked: AtomicBool,
    /// The item is there and is not an owner record.
    corrupt: AtomicBool,
    fail: AtomicBool,
    /// The failed write also took the old item.
    wipe: AtomicBool,
}

/// The Keychain's record of lost lines (#282), and whether macOS refuses it.
#[derive(Default)]
struct MemLoss {
    bytes: Mutex<Option<Vec<u8>>>,
    refuse_read: AtomicBool,
    refuse_write: AtomicBool,
    refuse_delete: AtomicBool,
    writes: std::sync::atomic::AtomicUsize,
}

impl LossStore for MemLoss {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        if self.refuse_read.load(Ordering::SeqCst) {
            return Err("macOS did not allow it (OSStatus -25293)".to_string());
        }
        Ok(self.bytes.lock().unwrap().clone())
    }
    fn write(&self, value: &[u8]) -> Result<(), String> {
        if self.refuse_write.load(Ordering::SeqCst) {
            return Err("macOS refused (OSStatus -61)".to_string());
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        *self.bytes.lock().unwrap() = Some(value.to_vec());
        Ok(())
    }
    fn delete(&self) -> Result<(), String> {
        if self.refuse_delete.load(Ordering::SeqCst) {
            return Err("macOS refused (OSStatus -61)".to_string());
        }
        *self.bytes.lock().unwrap() = None;
        Ok(())
    }
}

impl OwnerStore for MemOwner {
    fn read(&self) -> Result<Option<Owner>, Refusal> {
        if self.locked.load(Ordering::SeqCst) {
            return Err(Refusal { why: "macOS needed to ask and could not (OSStatus -25308)".to_string(), locked: true });
        }
        if self.refuse_read.load(Ordering::SeqCst) {
            return Err(Refusal { why: "macOS did not allow it (OSStatus -25293)".to_string(), locked: false });
        }
        if self.corrupt.load(Ordering::SeqCst) {
            return Err(Refusal { why: "the saved owner is not a valid owner record".to_string(), locked: false });
        }
        Ok(self.record.lock().unwrap().as_ref().map(|(owner, _)| owner.clone()))
    }
    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String> {
        if self.wipe.load(Ordering::SeqCst) {
            *self.record.lock().unwrap() = None;
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err("The user name or passphrase you entered is not correct".to_string());
        }
        *self.record.lock().unwrap() = Some((owner.clone(), paired_at.to_string()));
        Ok(())
    }
    fn delete(&self) -> Result<(), String> {
        *self.record.lock().unwrap() = None;
        Ok(())
    }
}

/// Settings in memory; a key named in `unwritable` refuses every write.
#[derive(Default)]
struct MemSettings(Mutex<HashMap<String, serde_json::Value>>, Mutex<Vec<String>>);

impl SettingsStore for MemSettings {
    fn get(&self, key: &str) -> Option<serde_json::Value> {
        self.0.lock().unwrap().get(key).cloned()
    }
    /// All or nothing, as the config file is written.
    fn set(&self, changes: &[(&str, Option<serde_json::Value>)]) -> Result<(), String> {
        if changes.iter().any(|(key, _)| self.1.lock().unwrap().iter().any(|blocked| blocked == key)) {
            return Err("Could not write Gyredeck config: Permission denied".to_string());
        }
        let mut map = self.0.lock().unwrap();
        for (key, value) in changes {
            match value {
                Some(value) => map.insert((*key).to_string(), value.clone()),
                None => map.remove(*key),
            };
        }
        Ok(())
    }
}

/// The rooms founded here, and every join and leave, written down.
struct FakeActs {
    fail_leave: AtomicBool,
    founded: Mutex<Vec<String>>,
    joins: Mutex<Vec<(String, String, String)>>,
    leaves: Mutex<Vec<String>>,
    /// The word each leave went with (#205: a Discord disconnect uses the room's own).
    leave_words: Mutex<Vec<(String, String)>>,
    /// Every owner post the bridge was asked to publish, and what it answers.
    posts: Mutex<Vec<(String, OwnerPost, String)>>,
    answer: Mutex<Option<Result<u64, Refused>>>,
    /// What each /usage refresh answers (#396), and how many were asked.
    usage: Mutex<Vec<UsageRefresh>>,
    usage_refreshes: AtomicU64,
}

impl Default for FakeActs {
    fn default() -> Self {
        Self {
            fail_leave: AtomicBool::new(false),
            founded: Mutex::new(vec![ROOM.to_string()]),
            joins: Mutex::default(),
            leaves: Mutex::default(),
            leave_words: Mutex::default(),
            posts: Mutex::default(),
            answer: Mutex::default(),
            usage: Mutex::default(),
            usage_refreshes: AtomicU64::new(0),
        }
    }
}

impl RoomActs for Arc<FakeActs> {
    fn founded(&self, room: &str) -> bool {
        self.founded.lock().unwrap().iter().any(|code| code == room)
    }
    fn join_relay(&self, room: &str, member: &str, app_word: &str) -> Result<(), String> {
        self.joins.lock().unwrap().push((room.to_string(), member.to_string(), app_word.to_string()));
        Ok(())
    }
    fn post_owner(&self, room: &str, post: &OwnerPost, app_word: &str) -> Result<u64, Refused> {
        self.posts.lock().unwrap().push((room.to_string(), post.clone(), app_word.to_string()));
        self.answer.lock().unwrap().clone().unwrap_or(Ok(7))
    }
    fn refresh_usage(&self) -> Vec<UsageRefresh> {
        self.usage_refreshes.fetch_add(1, Ordering::SeqCst);
        self.usage.lock().unwrap().clone()
    }
    fn leave(&self, room: &str, _member: &str, app_word: &str) -> Result<(), String> {
        self.leaves.lock().unwrap().push(room.to_string());
        self.leave_words.lock().unwrap().push((room.to_string(), app_word.to_string()));
        if self.fail_leave.load(Ordering::SeqCst) {
            return Err("Bridge is not reachable".to_string());
        }
        Ok(())
    }
}

/// The bridge as a script: each room's streams in order, then nothing reachable. A room
/// given a `log` is served like the bridge serves it instead: everything after `since`.
#[derive(Default)]
struct FakeSource {
    /// How long a room status takes to answer, as a slow bridge would (#206).
    status_delay: Mutex<Duration>,
    members: Mutex<HashMap<String, Vec<RoomMember>>>,
    streams: Mutex<HashMap<String, VecDeque<Vec<u8>>>>,
    logs: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    opens: Mutex<Vec<(String, String, String)>>,
    sinces: Mutex<Vec<u64>>,
    acks: Mutex<Vec<(String, String, u64)>>,
    roster_fails: AtomicBool,
    dropped: Arc<AtomicU64>,
    generation: AtomicU64,
    /// The room's last seq as `/sync/rooms` reports it.
    room_seq: Mutex<HashMap<String, u64>>,
    /// When set, every open and ACK records how far the room's journal was synced then (I1).
    probe: Mutex<Option<Weak<Mutex<Hub>>>>,
    synced_at: Mutex<Vec<(&'static str, u64, u64)>>,
    /// Streams stay open once their frames are read, as the bridge's do.
    hold: Arc<AtomicBool>,
    /// The bridge's `/events`, one stream per open (#205).
    events: Mutex<VecDeque<Vec<u8>>>,
    /// Rooms the bridge has closed: an open or an ACK is answered 404 (#377).
    gone: Mutex<std::collections::HashSet<String>>,
    /// Rooms that go on, with this relay taken out: an ACK is refused as Removed.
    removed: Mutex<std::collections::HashSet<String>>,
}

/// A stream that counts being closed, so a test can see the reader let go of it.
struct FakeStream {
    bytes: Cursor<Vec<u8>>,
    dropped: Arc<AtomicU64>,
    hold: Arc<AtomicBool>,
}

impl Read for FakeStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.bytes.read(buffer)?;
        if read == 0 && self.hold.load(Ordering::SeqCst) {
            // A stream the bridge keeps open: nothing new yet.
            thread::sleep(Duration::from_millis(50));
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        Ok(read)
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

fn frames(room: &str, messages: &[&serde_json::Value]) -> Vec<u8> {
    let mut bytes = format!(": gyredeck mail room {room} connected\n\n");
    for frame in messages {
        bytes.push_str(&format!("id: {}\nevent: mail\ndata: {}\n\n", frame["seq"], frame));
    }
    bytes.into_bytes()
}

impl RoomSource for Arc<FakeSource> {
    fn status(&self, _room: &str, _app_word: &str) -> Result<serde_json::Value, SourceError> {
        thread::sleep(*self.status_delay.lock().unwrap());
        Ok(serde_json::json!({ "ok": true, "members": [], "usage": {} }))
    }
    fn members(&self, room: &str, _as_id: &str, _app_word: &str) -> Result<Roster, SourceError> {
        if self.roster_fails.load(Ordering::SeqCst) {
            return Err(SourceError::Unavailable);
        }
        Ok(Roster {
            members: self.members.lock().unwrap().get(room).cloned().unwrap_or_default(),
            created_at: Some(CREATED),
            seq: self.room_seq.lock().unwrap().get(room).copied(),
        })
    }
    fn open(&self, room: &str, as_id: &str, app_word: &str, since: u64) -> Result<Box<dyn Read + Send>, SourceError> {
        self.probe_synced("open", room, since);
        if self.gone.lock().unwrap().contains(room) {
            return Err(SourceError::Gone);
        }
        self.opens.lock().unwrap().push((room.to_string(), as_id.to_string(), app_word.to_string()));
        self.sinces.lock().unwrap().push(since);
        let stream = |bytes| -> Box<dyn Read + Send> { Box::new(FakeStream { bytes: Cursor::new(bytes), dropped: Arc::clone(&self.dropped), hold: Arc::clone(&self.hold) }) };
        if let Some(log) = self.logs.lock().unwrap().get(room) {
            let after: Vec<&serde_json::Value> = log.iter().filter(|m| m["seq"].as_u64().unwrap() > since).collect();
            return if after.is_empty() { Err(SourceError::Unavailable) } else { Ok(stream(frames(room, &after))) };
        }
        match self.streams.lock().unwrap().get_mut(room).and_then(VecDeque::pop_front) {
            Some(bytes) => Ok(stream(bytes)),
            None => Err(SourceError::Unavailable),
        }
    }
    fn ack(&self, room: &str, _as_id: &str, app_word: &str, seq: u64) -> Result<(), SourceError> {
        self.probe_synced("ack", room, seq);
        if self.gone.lock().unwrap().contains(room) {
            return Err(SourceError::Gone);
        }
        if self.removed.lock().unwrap().contains(room) {
            return Err(SourceError::Removed);
        }
        self.acks.lock().unwrap().push((room.to_string(), app_word.to_string(), seq));
        Ok(())
    }
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    fn events(&self) -> Result<Box<dyn Read + Send>, SourceError> {
        match self.events.lock().unwrap().pop_front() {
            Some(bytes) => Ok(Box::new(Cursor::new(bytes))),
            None => Err(SourceError::Unavailable),
        }
    }
}

impl FakeSource {
    fn probe_synced(&self, what: &'static str, room: &str, told: u64) {
        let Some(hub) = self.probe.lock().unwrap().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let synced = lock(&hub).rooms.get(room).and_then(|feed| feed.journal.as_ref().map(|file| file.synced_through())).unwrap_or(0);
        self.synced_at.lock().unwrap().push((what, told, synced));
    }
}

#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SharedBuf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    fn lines(&self) -> Vec<serde_json::Value> {
        self.text().lines().map(|line| serde_json::from_str(line).expect("each line is one JSON object")).collect()
    }
}

struct Fixture {
    state: DiscordState,
    tokens: Arc<MemTokens>,
    settings: Arc<MemSettings>,
    owners: Arc<MemOwner>,
    losses: Arc<MemLoss>,
    approvals: Arc<MemLoss>,
    source: Arc<FakeSource>,
    acts: Arc<FakeActs>,
    dir: PathBuf,
}

fn scratch(name: &str) -> PathBuf {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("gyredeck-discord-{name}-{unique}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture(name: &str, token: Option<&str>) -> Fixture {
    fixture_with(name, token, &[])
}

/// With settings already saved, as a launch finds them.
fn fixture_with(name: &str, token: Option<&str>, saved: &[(&str, &str)]) -> Fixture {
    fixture_owned(name, token, saved, None)
}

/// And with an owner already in the (fake) Keychain.
fn fixture_owned(name: &str, token: Option<&str>, saved: &[(&str, &str)], owner: Option<Owner>) -> Fixture {
    fixture_built(name, token, saved, owner, false)
}

/// `refuse_owner`: the owner record is there and macOS will not hand it over at launch.
fn fixture_built(name: &str, token: Option<&str>, saved: &[(&str, &str)], owner: Option<Owner>, refuse_owner: bool) -> Fixture {
    let owners = Arc::new(MemOwner::default());
    let losses = Arc::new(MemLoss::default());
    let approvals = Arc::new(MemLoss::default());
    owners.refuse_read.store(refuse_owner, Ordering::SeqCst);
    *owners.record.lock().unwrap() = owner.map(|owner| (owner, "2026-10-27T00:00:00Z".to_string()));
    let tokens = Arc::new(MemTokens::default());
    if let Some(token) = token {
        *tokens.token.lock().unwrap() = Some(BotToken::parse(token).unwrap());
    }
    let settings = Arc::new(MemSettings::default());
    for (key, value) in saved {
        settings.set(&[(key, Some(serde_json::Value::from(*value)))]).unwrap();
    }
    let source = Arc::new(FakeSource::default());
    let acts = Arc::new(FakeActs::default());
    let dir = scratch(name);
    let state = DiscordState::with(Deps {
        tokens: Box::new(Arc::clone(&tokens)),
        settings: Arc::clone(&settings) as Arc<dyn SettingsStore>,
        owners: Arc::clone(&owners) as Arc<dyn OwnerStore>,
        losses: Arc::clone(&losses) as Arc<dyn LossStore>,
        approvals: Arc::clone(&approvals) as Arc<dyn LossStore>,
        source: Arc::new(Arc::clone(&source)),
        acts: Arc::new(Arc::clone(&acts)),
        state_path: dir.join("discord-state.json"),
        log: SupervisorLog::at(Some(dir.join("supervisor.log"))),
    });
    Fixture { state, tokens, settings, owners, losses, approvals, source, acts, dir }
}

impl Fixture {
    /// A child that is only a pipe the test reads, so every line can be inspected.
    fn attach_buffer(&self) -> SharedBuf {
        let buffer = SharedBuf::default();
        self.state.configured.store(true, Ordering::SeqCst);
        lock(&self.state.hub).attach(
            ChildChannel::new(Box::new(buffer.clone())),
            BotToken::parse(TOKEN).unwrap(),
            self.dir.join("discord-state.json").display().to_string(),
        );
        // The child said `ready`, and a forum is picked: a room is followed only into one.
        let mut hub = lock(&self.state.hub);
        hub.ready = true;
        hub.forum_id.get_or_insert_with(|| "223456789012345678".to_string());
        drop(hub);
        buffer
    }

    fn members(&self, room: &str, members: &[(&str, &str)]) {
        self.source.members.lock().unwrap().insert(
            room.to_string(),
            members.iter().map(|(id, shown)| RoomMember { id: id.to_string(), shown: shown.to_string() }).collect(),
        );
    }

    fn stream(&self, room: &str, frames: &[serde_json::Value]) {
        let mut bytes = format!(": gyredeck mail room {room} connected\n\n");
        for frame in frames {
            bytes.push_str(&format!("id: {}\nevent: mail\ndata: {}\n\n", frame["seq"], frame));
        }
        self.source.streams.lock().unwrap().entry(room.to_string()).or_default().push_back(bytes.into_bytes());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.shutdown();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mail(seq: u64, from: &str, to: &str, kind: &str, text: &str) -> serde_json::Value {
    serde_json::json!({ "seq": seq, "from": from, "to": to, "kind": kind, "text": text, "ts": "2026-10-27T10:00:00.000Z" })
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn of_kind<'a>(lines: &'a [serde_json::Value], t: &str) -> Vec<&'a serde_json::Value> {
    lines.iter().filter(|line| line["t"] == t).collect()
}

// ── the rules ──

#[test]
fn a_room_this_app_did_not_found_cannot_be_connected() {
    let f = fixture("founder", Some(TOKEN));
    let buffer = f.attach_buffer();

    let refused = f.state.connect(OTHER, APP_WORD);
    assert!(refused.is_err(), "a room this app did not found is refused");
    assert!(f.acts.joins.lock().unwrap().is_empty(), "nothing joined");
    assert!(f.source.opens.lock().unwrap().is_empty(), "nothing read");
    assert!(of_kind(&buffer.lines(), "connect").is_empty(), "nothing told to the child");

    // Premise: the founded room does connect, through the same path.
    f.state.connect(ROOM, APP_WORD).expect("a founded room connects");
    assert_eq!(f.acts.joins.lock().unwrap()[0], (ROOM.to_string(), relay_member(ROOM), APP_WORD.to_string()));
    wait_until("the connect line", || of_kind(&buffer.lines(), "connect").len() == 1);
}

#[test]
fn nothing_is_read_or_forwarded_for_a_room_that_is_not_connected() {
    let f = fixture("unconnected", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.stream(ROOM, &[mail(1, "peer-a", "everyone", "tell", "in the connected room")]);
    f.stream(OTHER, &[mail(1, "peer-a", "everyone", "tell", "in a room nobody connected")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the connected room's message", || of_kind(&buffer.lines(), "message").len() == 1);

    // A line for a room that is not connected — as a stale reader would produce — goes nowhere.
    lock(&f.state.hub).forward(ToChild::Message {
        room: OTHER.to_string(),
        seq: 1,
        sender: "Codex".to_string(),
        to: "everyone".to_string(),
        kind: "tell".to_string(),
        text: "in a room nobody connected".to_string(),
        ts: String::new(),
        sender_id: None,
        to_owner: false,
        yes_no: false,
        approval: None,
        withheld: false,
        files: Vec::new(),
    });
    thread::sleep(Duration::from_millis(200));
    assert!(f.source.opens.lock().unwrap().iter().all(|(room, ..)| room == ROOM), "only the connected room is read");
    let lines = buffer.lines();
    assert!(lines.iter().all(|line| line["room"].is_null() || line["room"] == ROOM), "{lines:?}");
    assert!(!buffer.text().contains("in a room nobody connected"));
}

#[test]
fn senders_and_recipients_are_named_as_the_room_shows_them() {
    let f = fixture("names", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    f.members(ROOM, &[("founder-1", "Claude Code / Lead"), ("peer-a", "Codex"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the connect line", || !of_kind(&buffer.lines(), "connect").is_empty());
    let connect = of_kind(&buffer.lines(), "connect")[0].clone();
    assert_eq!(connect["members"], serde_json::json!(["Claude Code / Lead", "Codex", "Discord"]));
    assert_eq!(connect["createdAt"], 1_761_559_200_000_u64, "the room instance, not only its code");
    // Premise: the reader found nothing to read yet, so what follows arrives after the
    // connect — with a member the roster read at connect did not have.
    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    assert!(of_kind(&buffer.lines(), "message").is_empty());
    f.members(ROOM, &[("founder-1", "Claude Code / Lead"), ("peer-a", "Codex"), ("peer-b", "Antigravity"), (relay.as_str(), "Discord")]);
    f.stream(ROOM, &[
        mail(1, "peer-a", "founder-1", "ask", "can you look?"),
        mail(2, "gyredeck-room", "everyone", "notice", "Antigravity joined this room."),
        mail(3, "peer-b", "everyone", "tell", "hello"),
        mail(4, "gyredeck", "peer-a", "tell", "from the app"),
    ]);

    wait_until("four messages", || of_kind(&buffer.lines(), "message").len() == 4);
    let lines = buffer.lines();
    let messages = of_kind(&lines, "message");
    let named: Vec<(String, String, String)> = messages
        .iter()
        .map(|m| (m["sender"].as_str().unwrap().into(), m["to"].as_str().unwrap().into(), m["kind"].as_str().unwrap().into()))
        .collect();
    assert_eq!(
        named,
        vec![
            ("Codex".into(), "Claude Code / Lead".into(), "ask".into()),
            ("Room".into(), "everyone".into(), "notice".into()),
            ("Antigravity".into(), "everyone".into(), "tell".into()),
            ("You (via Gyredeck)".into(), "Codex".into(), "tell".into()),
        ]
    );
    assert_eq!(messages[0]["text"], "can you look?", "the text goes word for word");
}

#[test]
fn order_is_kept_across_a_stream_reconnect_without_duplicates() {
    let f = fixture("order", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    // The stream ends (every 300 s) and the resumed one hands back two already seen.
    f.stream(ROOM, &[mail(1, "peer-a", "everyone", "tell", "one"), mail(2, "peer-a", "everyone", "tell", "two"), mail(3, "peer-a", "everyone", "tell", "three")]);
    f.stream(ROOM, &[mail(2, "peer-a", "everyone", "tell", "two"), mail(3, "peer-a", "everyone", "tell", "three"), mail(4, "peer-a", "everyone", "tell", "four"), mail(5, "peer-a", "everyone", "tell", "five")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    // Premise: the second stream was opened, i.e. there was a reconnect.
    wait_until("the reconnect", || f.source.opens.lock().unwrap().len() >= 2);
    wait_until("five messages", || of_kind(&buffer.lines(), "message").iter().any(|m| m["seq"] == 5));
    thread::sleep(Duration::from_millis(100));
    let lines = buffer.lines();
    let seqs: Vec<u64> = of_kind(&lines, "message").iter().map(|m| m["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5]);
    // Both opens read as the relay, on the app's word.
    for (room, as_id, word) in f.source.opens.lock().unwrap().iter() {
        assert_eq!((room.as_str(), as_id.as_str(), word.as_str()), (ROOM, relay_member(ROOM).as_str(), APP_WORD));
    }
}

#[test]
fn a_gap_in_the_room_is_said_once_as_a_count() {
    let f = fixture("gap", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    f.stream(ROOM, &[mail(1, "peer-a", "everyone", "tell", "one"), mail(2, "peer-a", "everyone", "tell", "two")]);
    f.stream(ROOM, &[mail(5, "peer-a", "everyone", "tell", "five"), mail(6, "peer-a", "everyone", "tell", "six")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("six", || of_kind(&buffer.lines(), "message").iter().any(|m| m["seq"] == 6));
    let lines = buffer.lines();
    let seen: Vec<(u64, String, String)> = of_kind(&lines, "message")
        .iter()
        .map(|m| (m["seq"].as_u64().unwrap(), m["sender"].as_str().unwrap().into(), m["text"].as_str().unwrap().into()))
        .collect();
    assert_eq!(
        seen,
        vec![
            (1, "Codex".into(), "one".into()),
            (2, "Codex".into(), "two".into()),
            (3, "Room".into(), "2 lines went by unfollowed".into()),
            (5, "Codex".into(), "five".into()),
            (6, "Codex".into(), "six".into()),
        ]
    );
    assert_eq!(of_kind(&lines, "message")[2]["kind"], "notice");
}

#[test]
fn a_heavy_run_notice_reaches_the_child_as_its_own_kind_only_from_the_room() {
    let f = fixture("heavy", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    let heavy = |seq: u64, from: &str, kind: &str| {
        let mut line = mail(seq, from, "everyone", kind, "HEAVY RUN: Codex started cargo test.");
        line["topic"] = "heavy".into();
        line
    };
    f.stream(ROOM, &[heavy(1, "gyredeck-room", "notice"), mail(2, "gyredeck-room", "everyone", "notice", "Codex joined."), heavy(3, "peer-a", "tell"), heavy(4, "peer-a", "notice")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("four", || of_kind(&buffer.lines(), "message").iter().any(|m| m["seq"] == 4));
    let lines = buffer.lines();
    let seen: Vec<(u64, String)> = of_kind(&lines, "message").iter().map(|m| (m["seq"].as_u64().unwrap(), m["kind"].as_str().unwrap().into())).collect();
    assert_eq!(seen, vec![(1, "heavy".into()), (2, "notice".into()), (3, "tell".into()), (4, "notice".into())]);
}

#[test]
fn no_line_to_the_child_carries_the_apps_word() {
    let f = fixture("secrets", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex")]);
    f.stream(ROOM, &[mail(1, "peer-a", "founder-1", "ask", "status?"), mail(2, "gyredeck-room", "everyone", "notice", "Codex left this room.")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.set_forum("123456789012345678").unwrap();
    let code = f.state.start_pairing().unwrap();
    wait_until("both messages", || of_kind(&buffer.lines(), "message").len() == 2);
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    wait_until("the disconnect", || !of_kind(&buffer.lines(), "disconnect").is_empty());

    let lines = buffer.lines();
    // Premise: the whole protocol went through this pipe.
    let kinds: Vec<&str> = lines.iter().map(|line| line["t"].as_str().unwrap()).collect();
    for kind in ["hello", "connect", "message", "forum", "pair", "disconnect"] {
        assert!(kinds.contains(&kind), "{kind} was written: {kinds:?}");
    }
    assert_eq!(of_kind(&lines, "pair")[0]["code"], code);
    for (index, line) in buffer.text().lines().enumerate() {
        assert!(!line.contains(APP_WORD), "line {index} carries the app's word: {line}");
        assert_eq!(line.contains(TOKEN), index == 0 && lines[0]["t"] == "hello", "the token rides in hello alone: {line}");
    }
    assert_eq!(lines[0]["token"], TOKEN);
    assert_eq!(of_kind(&lines, "disconnect")[0]["reason"], "disconnected");
}

#[test]
fn every_connected_room_is_told_closed_when_the_bridge_restarts() {
    let f = fixture("restart", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, APP_WORD).unwrap();
    wait_until("both readers to have tried the bridge", || {
        let opens = f.source.opens.lock().unwrap();
        opens.iter().any(|(room, ..)| room == ROOM) && opens.iter().any(|(room, ..)| room == OTHER)
    });
    assert!(of_kind(&buffer.lines(), "disconnect").is_empty(), "premise: nothing closed before the restart");

    f.source.generation.fetch_add(1, Ordering::SeqCst);
    wait_until("both rooms closed", || of_kind(&buffer.lines(), "disconnect").len() == 2);
    let lines = buffer.lines();
    let mut closed: Vec<(String, String)> = of_kind(&lines, "disconnect")
        .iter()
        .map(|line| (line["room"].as_str().unwrap().into(), line["reason"].as_str().unwrap().into()))
        .collect();
    closed.sort();
    assert_eq!(closed, vec![(ROOM.into(), "closed".into()), (OTHER.into(), "closed".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
}

// ── the child process ──

fn connector_script(dir: &Path) -> PathBuf {
    let script = dir.join("connector.mjs");
    fs::write(
        &script,
        r#"import { appendFileSync, writeFileSync } from 'node:fs'
const out = process.argv[1]
appendFileSync(out + '.spawns', JSON.stringify({ argv: process.argv, env: process.env }) + '\n')
let buffer = ''
process.stdin.setEncoding('utf8')
process.stdin.on('data', (chunk) => {
  buffer += chunk
  let at
  while ((at = buffer.indexOf('\n')) >= 0) { appendFileSync(out + '.lines', buffer.slice(0, at + 1)); buffer = buffer.slice(at + 1) }
})
process.stdin.on('end', () => { appendFileSync(out + '.eof', 'eof\n'); process.exit(0) })
process.stdout.write(JSON.stringify({ t: 'ready', v: 1, bot: { id: '42', username: 'Gyre Bot' }, applicationId: '123456789012345678', forums: [{ id: '223456789012345678', name: 'rooms', guildId: '1', guildName: 'Mine' }] }) + '\n')
"#,
    )
    .unwrap();
    script
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn node() -> PathBuf {
    standalone_bridge::find_node_binary().expect("these tests need Node.js, as the app does")
}

#[test]
fn the_token_never_reaches_argv_env_or_the_log_and_rides_only_in_hello() {
    let f = fixture("token", Some(TOKEN));
    let script = connector_script(&f.dir);
    f.state.start(node(), script.clone()).unwrap();
    let lines_path = PathBuf::from(format!("{}.lines", script.display()));
    wait_until("hello", || read(&lines_path).lines().count() >= 1);
    wait_until("ready", || f.state.status().bot.is_some());
    let status = f.state.status();
    assert!(status.running && status.configured);
    assert_eq!(status.bot, Some(Bot { id: "42".into(), username: "Gyre Bot".into() }));
    assert_eq!(
        status.invite_url.as_deref(),
        Some("https://discord.com/oauth2/authorize?client_id=123456789012345678&scope=bot%20applications.commands&permissions=326954454096")
    );
    f.state.shutdown();
    wait_until("the child's stdin to end", || !read(&PathBuf::from(format!("{}.eof", script.display()))).is_empty());

    let spawns = read(&PathBuf::from(format!("{}.spawns", script.display())));
    assert_eq!(spawns.lines().count(), 1);
    let spawn: serde_json::Value = serde_json::from_str(spawns.lines().next().unwrap()).unwrap();
    assert_eq!(spawn["argv"][2], "--parent-stdio");
    assert!(!spawns.contains(TOKEN), "the token is in neither argv nor env");
    let env_keys: Vec<&String> = spawn["env"].as_object().unwrap().keys().collect();
    assert!(env_keys.iter().all(|key| ["PATH", "HOME"].contains(&key.as_str()) || key.starts_with("__CF")), "nothing else of the app's environment: {env_keys:?}");
    let log = read(&f.dir.join("supervisor.log"));
    assert!(log.contains("discord_started"), "premise: the log was written: {log}");
    assert!(!log.contains(TOKEN));
    let lines = read(&lines_path);
    let first: serde_json::Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
    assert_eq!(first["t"], "hello");
    assert_eq!(first["token"], TOKEN);
    assert_eq!(lines.lines().filter(|line| line.contains(TOKEN)).count(), 1);
    assert_eq!(format!("{:?}", BotToken::parse(TOKEN).unwrap()), "BotToken(<redacted>)");
}

#[test]
fn no_child_is_spawned_when_the_keychain_has_no_token() {
    let f = fixture("notoken", None);
    let script = connector_script(&f.dir);
    f.state.start(node(), script.clone()).unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert!(read(&PathBuf::from(format!("{}.spawns", script.display()))).is_empty(), "no process");
    assert!(!f.state.is_running(), "no supervisor thread, so no timer");
    let status = f.state.status();
    assert!(!status.configured && !status.running);
    assert!(f.state.connect(ROOM, APP_WORD).is_err(), "and no room can be followed");
    assert!(f.acts.joins.lock().unwrap().is_empty());

    // Premise: the same fixture with a token does spawn.
    f.state.set_token(TOKEN, Some(APP_WORD)).unwrap();
    wait_until("a spawn once a token is saved", || !read(&PathBuf::from(format!("{}.spawns", script.display()))).is_empty());
    assert_eq!(f.tokens.read().unwrap().map(|token| token.expose().to_string()).as_deref(), Some(TOKEN));
}

#[test]
fn a_refused_token_is_not_restarted_in_a_loop_and_a_new_token_restarts() {
    let f = fixture("badtoken", Some(TOKEN));
    let script = f.dir.join("connector.mjs");
    fs::write(
        &script,
        r#"import { appendFileSync } from 'node:fs'
appendFileSync(process.argv[1] + '.spawns', 'spawn\n')
process.stdout.write(JSON.stringify({ t: 'error', code: 'bad_token', message: 'Discord refused the token' }) + '\n', () => process.exit(1))
"#,
    )
    .unwrap();
    let spawns = PathBuf::from(format!("{}.spawns", script.display()));
    f.state.start(node(), script.clone()).unwrap();
    wait_until("the refusal", || f.state.status().error.is_some());
    assert_eq!(f.state.status().error.unwrap().code, "bad_token");
    // A dead child is otherwise restarted after one second; this one is left alone.
    thread::sleep(Duration::from_millis(3000));
    assert_eq!(read(&spawns).lines().count(), 1, "started once");

    f.state.set_token(TOKEN, Some(APP_WORD)).unwrap();
    wait_until("a restart on a new token", || read(&spawns).lines().count() == 2);
}

/// Reconnect (#459): a connector stopped on an error is replaced at once, with no backoff, the
/// room still followed and what Discord had not taken handed to the new child.
#[test]
fn reconnect_starts_a_fresh_child_at_once_and_keeps_the_rooms() {
    let f = fixture_with("reconnect", Some(TOKEN), &[(CONFIG_FORUM, "223456789012345678")]);
    let script = f.dir.join("connector.mjs");
    fs::write(
        &script,
        r#"import { appendFileSync, readFileSync } from 'node:fs'
const out = process.argv[1]
appendFileSync(out + '.spawns', 'spawn\n')
const n = readFileSync(out + '.spawns', 'utf8').trim().split('\n').length
let buffer = ''
process.stdin.setEncoding('utf8')
process.stdin.on('data', (chunk) => {
  buffer += chunk
  let at
  while ((at = buffer.indexOf('\n')) >= 0) { appendFileSync(out + '.lines' + n, buffer.slice(0, at + 1)); buffer = buffer.slice(at + 1) }
})
process.stdin.on('end', () => process.exit(0))
process.stdout.write(JSON.stringify({ t: 'ready', v: 1, bot: { id: '42', username: 'Gyre Bot' }, applicationId: '123456789012345678', forums: [{ id: '223456789012345678', name: 'rooms', guildId: '1', guildName: 'Mine' }] }) + '\n')
"#,
    )
    .unwrap();
    let lines = |n: u32| read(&PathBuf::from(format!("{}.lines{n}", script.display())));
    let started = || read(&f.dir.join("supervisor.log")).matches("discord_started").count();
    f.state.start(node(), script.clone()).unwrap();
    wait_until("the first child ready", || f.state.status().ready);
    log_of(&f, ROOM, 1..=2);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("both lines handed to the first child", || lines(1).matches(r#""t":"message""#).count() == 2);
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "internal".into(), message: "Opening handshake has timed out".into(), room: None, held: false, forum_id: None });
    assert_eq!(f.state.status().error.map(|error| error.code).as_deref(), Some("internal"), "premise: stopped on an error");
    assert_eq!(started(), 1, "premise: one child so far");

    let pressed = Instant::now();
    let status = f.state.reconnect().unwrap();
    assert!(status.error.is_none(), "the last child's error goes with it");
    wait_until("a second child", || started() == 2);
    // A child that died after a short run waits two seconds before the next one.
    assert!(pressed.elapsed() < Duration::from_millis(1500), "started at once, not after the backoff: {:?}", pressed.elapsed());
    wait_until("the second child ready", || f.state.status().ready);
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()], "the room is still followed");
    wait_until("what Discord had not taken, handed again", || lines(2).matches(r#""t":"message""#).count() == 2);
    assert!(lines(2).contains(r#""t":"connect""#));
    f.state.shutdown();
}

#[test]
fn remove_deletes_the_keychain_item_stops_the_child_and_clears_the_settings() {
    let f = fixture_owned(
        "remove",
        Some(TOKEN),
        &[(CONFIG_FORUM, "123456789012345678")],
        Some(Owner { id: "323456789012345678".into(), username: Some("owner".into()) }),
    );
    let script = connector_script(&f.dir);
    f.state.start(node(), script.clone()).unwrap();
    let lines_path = PathBuf::from(format!("{}.lines", script.display()));
    wait_until("hello", || !read(&lines_path).is_empty());
    let hello: serde_json::Value = serde_json::from_str(read(&lines_path).lines().next().unwrap()).unwrap();
    assert_eq!((hello["forumId"].as_str(), hello["ownerId"].as_str()), (Some("123456789012345678"), Some("323456789012345678")));

    let status = f.state.remove(Some(APP_WORD)).unwrap();
    assert!(f.tokens.deleted.load(Ordering::SeqCst) && f.tokens.read().unwrap().is_none(), "the Keychain item is deleted");
    assert!(f.settings.get(CONFIG_FORUM).is_none(), "the forum is cleared");
    assert!(f.owners.read().unwrap().is_none(), "and the owner's Keychain item deleted");
    assert!(!status.configured && !status.running && status.forum_id.is_none() && status.owner.is_none());
    wait_until("the child's stdin to end", || !read(&PathBuf::from(format!("{}.eof", script.display()))).is_empty());
    assert!(!f.state.is_running(), "the supervisor is gone");
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(read(&PathBuf::from(format!("{}.spawns", script.display()))).lines().count(), 1, "and nothing started it again");
}

#[test]
fn the_paired_owner_and_its_name_survive_a_relaunch() {
    let f = fixture("paired", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.start_pairing().unwrap();
    let round = current_round(&f);
    paired_in(&f, Some(&round));
    let owner = Some(Owner { id: "323456789012345678".into(), username: Some("jkp".into()) });
    assert_eq!(f.state.status().owner, owner);
    wait_until("the owner line", || of_kind(&buffer.lines(), "owner").len() == 1);

    // A relaunch: a new state over the same saved settings.
    let relaunched = DiscordState::with(Deps {
        tokens: Box::new(Arc::clone(&f.tokens)),
        settings: Arc::clone(&f.settings) as Arc<dyn SettingsStore>,
        owners: Arc::clone(&f.owners) as Arc<dyn OwnerStore>,
        losses: Arc::clone(&f.losses) as Arc<dyn LossStore>,
        approvals: Arc::clone(&f.approvals) as Arc<dyn LossStore>,
        source: Arc::new(Arc::clone(&f.source)),
        acts: Arc::new(Arc::clone(&f.acts)),
        state_path: f.dir.join("discord-state.json"),
        log: SupervisorLog::at(None),
    });
    assert_eq!(relaunched.status().owner, owner);
}

// ── what Discord has not yet taken ──

fn message_seqs(buffer: &SharedBuf) -> Vec<u64> {
    of_kind(&buffer.lines(), "message").iter().map(|m| m["seq"].as_u64().unwrap()).collect()
}

fn ack(f: &Fixture, room: &str, seq: u64) {
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: room.to_string(), seq, created_at: Some(CREATED), msg_id: None });
}

/// The child says the oldest close it was handed of this room instance is done.
fn closed(f: &Fixture, room: &str) {
    let id = pending_close(f, room);
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: room.to_string(), created_at: Some(CREATED), id });
}

fn pending_close(f: &Fixture, room: &str) -> Option<String> {
    let hub = lock(&f.state.hub);
    let batches = hub.draining.get(room)?;
    batches.iter().map(|(feed, _)| feed).find(|feed| feed.close_pending && feed.created_at == Some(CREATED)).and_then(|feed| feed.close_id.clone())
}

fn log_of(f: &Fixture, room: &str, seqs: std::ops::RangeInclusive<u64>) {
    f.source.logs.lock().unwrap().insert(room.to_string(), seqs.map(|seq| mail(seq, "peer-a", "everyone", "tell", &format!("m{seq}"))).collect());
}

#[test]
fn an_ack_trims_exactly_the_seqs_it_names() {
    let f = fixture("ack", Some(TOKEN));
    let _first = f.attach_buffer();
    lock(&f.state.hub).connect(ROOM, vec![], Some(CREATED)).unwrap();
    for seq in 1..=5 {
        lock(&f.state.hub).forward(ToChild::Message {
            room: ROOM.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: format!("m{seq}"), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new(),
        });
    }
    assert_eq!(f.state.status().behind.get(ROOM), Some(&5));
    ack(&f, ROOM, 3);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2));
    ack(&f, ROOM, 2);
    ack(&f, OTHER, 5);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2), "a stale or foreign ack trims nothing");
    // A child started now is handed exactly what was not acknowledged, in order.
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || message_seqs(&second).len() == 2);
    assert_eq!(message_seqs(&second), vec![4, 5]);
    ack(&f, ROOM, 5);
    assert!(f.state.status().behind.is_empty());
}

#[test]
fn a_full_buffer_closes_the_stream_and_resumes_from_the_last_seq_forwarded() {
    let f = fixture("full", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 2;
    log_of(&f, ROOM, 1..=5);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the stream to be let go", || f.source.dropped.load(Ordering::SeqCst) == 1);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(message_seqs(&buffer), vec![1, 2], "nothing past the cap is read");
    assert_eq!(f.source.opens.lock().unwrap().len(), 1, "and the stream is not reopened while full");
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2));

    ack(&f, ROOM, 2);
    wait_until("the rest", || message_seqs(&buffer) == vec![1, 2, 3, 4]);
    assert_eq!(f.source.sinces.lock().unwrap()[..2], [0, 2], "reopened from the last seq forwarded");
}

fn closed_rooms(buffer: &SharedBuf) -> Vec<(String, String)> {
    of_kind(&buffer.lines(), "disconnect")
        .iter()
        .map(|line| (line["room"].as_str().unwrap().into(), line["reason"].as_str().unwrap().into()))
        .collect()
}

#[test]
fn a_room_closed_on_the_bridge_while_it_keeps_running_is_no_longer_followed() {
    let f = fixture("one-closed", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, APP_WORD).unwrap();
    wait_until("both readers to have tried the bridge", || {
        let opens = f.source.opens.lock().unwrap();
        opens.iter().any(|(room, ..)| room == ROOM) && opens.iter().any(|(room, ..)| room == OTHER)
    });

    f.source.gone.lock().unwrap().insert(ROOM.to_string());
    wait_until("the closed room let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "closed".into())]);
    assert_eq!(f.state.status().connected_rooms, vec![OTHER.to_string()]);
}

#[test]
fn a_room_the_app_closed_is_let_go_at_once_even_while_discord_is_behind() {
    let f = fixture("app-closed", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 2;
    log_of(&f, ROOM, 1..=5);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the reader to wait on Discord", || f.source.dropped.load(Ordering::SeqCst) == 1);
    f.source.gone.lock().unwrap().insert(ROOM.to_string());

    f.state.room_closed(ROOM, || Ok(())).unwrap();
    assert!(f.state.status().connected_rooms.is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "closed".into())]);
    assert!(f.acts.leaves.lock().unwrap().is_empty(), "a closed room has no relay to take out");
}

#[test]
fn a_room_closed_while_its_reader_waits_on_discord_is_let_go_at_the_next_ack() {
    let f = fixture("closed-full", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 4;
    log_of(&f, ROOM, 1..=10);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the reader to wait on Discord", || message_seqs(&buffer).len() == 4 && f.source.dropped.load(Ordering::SeqCst) == 1);
    f.source.gone.lock().unwrap().insert(ROOM.to_string());

    // Still over half the cap owed, so the reader keeps waiting rather than reopening.
    ack(&f, ROOM, 1);
    wait_until("the closed room let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "closed".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert_eq!(f.source.opens.lock().unwrap().len(), 1, "found by the ACK, not by reopening");
}

#[test]
fn a_room_closed_after_its_last_ack_is_let_go_while_discord_stays_behind() {
    let f = fixture("closed-after-ack", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 4;
    log_of(&f, ROOM, 1..=10);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the reader to wait on Discord", || message_seqs(&buffer).len() == 4 && f.source.dropped.load(Ordering::SeqCst) == 1);
    ack(&f, ROOM, 1);
    wait_until("the bridge to take the ACK", || f.source.acks.lock().unwrap().iter().any(|(room, _, seq)| room == ROOM && *seq == 1));

    // Closed after that ACK, and Discord takes nothing more: no new ACK, no reopen.
    f.source.gone.lock().unwrap().insert(ROOM.to_string());
    wait_until("the closed room let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "closed".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert_eq!(f.source.opens.lock().unwrap().len(), 1, "found while waiting, not by reopening");
}

#[test]
fn a_relay_taken_out_of_a_live_room_while_discord_stays_behind_is_disconnected_not_closed() {
    let f = fixture("removed-after-ack", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 4;
    log_of(&f, ROOM, 1..=10);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the reader to wait on Discord", || message_seqs(&buffer).len() == 4 && f.source.dropped.load(Ordering::SeqCst) == 1);
    ack(&f, ROOM, 1);
    wait_until("the bridge to take the ACK", || f.source.acks.lock().unwrap().iter().any(|(room, _, seq)| room == ROOM && *seq == 1));

    f.source.removed.lock().unwrap().insert(ROOM.to_string());
    wait_until("the removed relay let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "disconnected".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert!(lock(&f.state.hub).resume.contains_key(ROOM), "a live room keeps its place to resume from");
}

/// The reader retries a journal that cannot sync without opening the room, so only the repeated
/// ACK can tell it the room went; that ACK never carries a seq the journal has not synced.
fn blocked_journal_reader(name: &str) -> (Fixture, SharedBuf) {
    let f = fixture(name, Some(TOKEN));
    let buffer = f.attach_buffer();
    *f.source.probe.lock().unwrap() = Some(Arc::downgrade(&f.state.hub));
    f.state.connect(ROOM, APP_WORD).unwrap();
    // The new journal is synced once before the first open; failing that sync would keep the
    // reader from ever opening, and the lines below from ever arriving.
    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    // From here the journal takes lines in but never makes them durable.
    lock(&f.state.hub).rooms[ROOM].journal.as_ref().unwrap().fail_next_syncs(u32::MAX);
    log_of(&f, ROOM, 1..=2);
    wait_until("both lines", || message_seqs(&buffer) == vec![1, 2]);
    ack(&f, ROOM, 2);
    wait_until("the journal shown blocked", || f.state.status().journal_errors.contains_key(ROOM));
    // The recheck comes after several of the ACK's own beats, each of which met the failed sync.
    wait_until("the room asked again", || f.source.synced_at.lock().unwrap().iter().any(|(what, _, _)| *what == "ack"));
    (f, buffer)
}

fn assert_no_ack_past_the_sync(f: &Fixture) {
    let seen = f.source.synced_at.lock().unwrap().clone();
    for (what, told, synced) in &seen {
        assert!(*what != "ack" || told <= synced, "an ACK of {told} reached the bridge with the journal synced through {synced}: {seen:?}");
    }
}

#[test]
fn a_room_closed_while_its_journal_cannot_sync_is_let_go() {
    let (f, buffer) = blocked_journal_reader("blocked-closed");
    f.source.gone.lock().unwrap().insert(ROOM.to_string());
    wait_until("the closed room let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "closed".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert_no_ack_past_the_sync(&f);
}

/// Connect is held at the gap `at` (see `Core::connect_gap`); `between` runs there, and the
/// Connect's answer is returned once it is let go (#377). Only the first gap `at` is held, so a
/// Connect or disconnect started in `between` runs through its own.
fn connect_around(f: &Fixture, at: &'static str, between: impl FnOnce()) -> Result<DiscordStatus, String> {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    let mut held = false;
    *f.state.core.connect_gap.lock().unwrap() = Some(Box::new(move |gap| {
        if gap == at && !held {
            held = true;
            reached_tx.send(()).unwrap();
            go_rx.recv().unwrap();
        }
    }));
    thread::scope(|scope| {
        // Owned here, so a failed assert drops it and lets the held Connect go, not hang.
        let go = go;
        let connecting = scope.spawn(|| f.state.connect(ROOM, APP_WORD));
        if reached.recv_timeout(Duration::from_secs(8)).is_err() {
            panic!("the Connect never reached the gap {at}: {:?}", connecting.join().unwrap());
        }
        if at != "connect" {
            assert!(f.state.status().connected_rooms.contains(&ROOM.to_string()), "the gap is after the room was taken");
        }
        between();
        go.send(()).unwrap();
        connecting.join().unwrap()
    })
}

/// The app closes the room while a Connect is held at `at`: the close waits for that Connect,
/// which answers Ok, and then lets go of what it made (#377 r11).
fn closed_around(f: &Fixture, at: &'static str) {
    thread::scope(|scope| {
        let mut closing = None;
        let answer = connect_around(f, at, || {
            let close = scope.spawn(|| f.state.room_closed(ROOM, || Ok(())).unwrap());
            thread::sleep(Duration::from_millis(300));
            assert!(!close.is_finished(), "the close waits for the Connect in flight");
            closing = Some(close);
        });
        assert!(answer.is_ok(), "the Connect finishes first: {answer:?}");
        closing.unwrap().join().unwrap();
    });
}

fn assert_nothing_left_reading(f: &Fixture) {
    assert!(f.state.status().connected_rooms.is_empty());
    assert!(f.state.core.readers.lock().unwrap().is_empty(), "no reader for a room let go");
    assert!(f.state.core.presence.lock().unwrap().is_none(), "no presence with no room");
}

#[test]
fn a_room_closed_while_discord_is_connecting_leaves_no_reader_and_no_presence() {
    let f = fixture("closed-while-connecting", Some(TOKEN));
    let buffer = f.attach_buffer();
    // A close waits for the Connect it meets, then lets go of what that Connect made (#377 r11).
    closed_around(&f, "register");
    assert_nothing_left_reading(&f);
    wait_until("the close told", || closed_rooms(&buffer) == vec![(ROOM.to_string(), "closed".to_string())]);
    assert!(f.acts.leaves.lock().unwrap().is_empty(), "a closed room has no relay to take out");
}

#[test]
fn a_room_disconnected_while_discord_is_connecting_leaves_no_reader_and_no_presence() {
    let f = fixture("disconnected-while-connecting", Some(TOKEN));
    let buffer = f.attach_buffer();
    // A disconnect waits for the Connect it meets, then lets go of what that Connect made (#377 r9).
    thread::scope(|scope| {
        let mut disconnecting = None;
        let answer = connect_around(&f, "register", || {
            disconnecting = Some(scope.spawn(|| f.state.disconnect(ROOM, Some(APP_WORD))));
        });
        assert!(answer.is_ok(), "the Connect finishes first: {answer:?}");
        disconnecting.unwrap().join().unwrap().expect("the disconnect after it");
    });
    assert_nothing_left_reading(&f);
    wait_until("the disconnect told", || closed_rooms(&buffer) == vec![(ROOM.to_string(), "disconnected".to_string())]);
    assert_eq!(*f.acts.leaves.lock().unwrap(), vec![ROOM.to_string()], "the relay taken out once");
}

#[test]
fn a_connect_overtaken_by_a_close_and_a_new_connect_of_the_same_code_leaves_the_new_one_reading() {
    let f = fixture("reconnected-while-connecting", Some(TOKEN));
    let _buffer = f.attach_buffer();
    thread::scope(|scope| {
        let mut newer = None;
        let answer = connect_around(&f, "register", || {
            newer = Some(scope.spawn(|| {
                f.state.room_closed(ROOM, || Ok(())).unwrap();
                f.state.connect(ROOM, APP_WORD)
            }));
        });
        assert!(answer.is_ok(), "the first Connect finishes before the close: {answer:?}");
        newer.unwrap().join().unwrap().expect("the same code connects again");
    });
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()]);
    let readers = f.state.core.readers.lock().unwrap();
    assert!(!readers[ROOM].stop.load(Ordering::SeqCst), "the newer Connect's reader is the one still reading");
}

#[test]
fn a_connect_of_a_room_already_followed_answers_its_status() {
    // Leaked so a Connect that never answers fails the test instead of hanging it.
    let f: &'static Fixture = Box::leak(Box::new(fixture("connect-twice", Some(TOKEN))));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let (answered, answer) = std::sync::mpsc::channel();
    thread::spawn(move || answered.send(f.state.connect(ROOM, APP_WORD)).unwrap());
    let status = answer.recv_timeout(Duration::from_secs(8)).expect("the second Connect answers").unwrap();
    assert_eq!(status.connected_rooms, vec![ROOM.to_string()]);
    assert_eq!(f.acts.joins.lock().unwrap().len(), 1, "no second join for a room already followed");
}

#[test]
fn a_connect_while_an_old_disconnect_is_leaving_joins_only_after_the_leave() {
    let f = fixture("connect-while-leaving", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    *f.state.core.connect_gap.lock().unwrap() = Some(Box::new(move |gap| {
        if gap == "leave" {
            reached_tx.send(()).unwrap();
            go_rx.recv().unwrap();
        }
    }));
    thread::scope(|scope| {
        // Owned here, so a failed assert drops it and lets the held disconnect go, not hang.
        let go = go;
        let disconnecting = scope.spawn(|| f.state.disconnect(ROOM, Some(APP_WORD)));
        reached.recv_timeout(Duration::from_secs(8)).expect("the old disconnect reached its leave");
        let connecting = scope.spawn(|| f.state.connect(ROOM, APP_WORD));
        thread::sleep(Duration::from_millis(300));
        // The bridge reuses the relay's membership: a join here would be taken out by the leave.
        assert_eq!(f.acts.joins.lock().unwrap().len(), 1, "no new join while the old leave is pending");
        go.send(()).unwrap();
        disconnecting.join().unwrap().expect("the old disconnect");
        connecting.join().unwrap().expect("the new Connect");
    });
    assert_eq!(f.acts.joins.lock().unwrap().len(), 2);
    assert_eq!(*f.acts.leaves.lock().unwrap(), vec![ROOM.to_string()]);
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()]);
    let readers = f.state.core.readers.lock().unwrap();
    assert!(!readers[ROOM].stop.load(Ordering::SeqCst), "the new Connect's reader is reading");
}

#[test]
fn a_room_closed_by_the_app_lets_nothing_go_when_the_bridge_refuses() {
    let f = fixture("close-refused", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let refused = f.state.room_closed(ROOM, || Err("refused".to_string()));
    assert_eq!(refused, Err("refused".to_string()));
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()], "a room still open is still followed");
}

#[test]
fn a_code_reused_while_its_old_room_is_closing_is_connected_after_the_close() {
    let f = fixture("reused-while-closing", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    *f.state.core.connect_gap.lock().unwrap() = Some(Box::new(move |gap| {
        if gap == "closed" {
            reached_tx.send(()).unwrap();
            go_rx.recv().unwrap();
        }
    }));
    thread::scope(|scope| {
        // Owned here, so a failed assert drops it and lets the held close go, not hang.
        let go = go;
        let closing = scope.spawn(|| f.state.room_closed(ROOM, || Ok(())));
        reached.recv_timeout(Duration::from_secs(8)).expect("the old room closed on the bridge");
        // The bridge has handed the code to a new room, and the app connects it.
        let connecting = scope.spawn(|| f.state.connect(ROOM, APP_WORD));
        thread::sleep(Duration::from_millis(300));
        assert!(!connecting.is_finished(), "the new room's Connect waits for the old close's let-go");
        go.send(()).unwrap();
        closing.join().unwrap().expect("the old close");
        connecting.join().unwrap().expect("the new room's Connect");
    });
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()], "the new room is followed");
    assert_eq!(f.acts.joins.lock().unwrap().len(), 2);
    let readers = f.state.core.readers.lock().unwrap();
    assert!(!readers[ROOM].stop.load(Ordering::SeqCst), "the new room's reader is reading");
}

#[test]
fn a_room_closed_after_its_reader_is_registered_starts_no_presence() {
    let f = fixture("closed-before-presence", Some(TOKEN));
    let _buffer = f.attach_buffer();
    closed_around(&f, "presence");
    assert_nothing_left_reading(&f);
}

#[test]
fn a_room_closed_before_discord_takes_it_is_not_added_back_while_the_bridge_is_unreachable() {
    let f = fixture("closed-before-taken", Some(TOKEN));
    let buffer = f.attach_buffer();
    // The Connect has read the room and not yet taken it; after the close nothing answers the
    // reader (no stream), so only the close itself can let the room go (#377 r11).
    closed_around(&f, "connect");
    assert_nothing_left_reading(&f);
    wait_until("the close told", || closed_rooms(&buffer) == vec![(ROOM.to_string(), "closed".to_string())]);
    thread::sleep(Duration::from_millis(300));
    assert!(f.state.status().connected_rooms.is_empty(), "the room stays let go");
    assert!(f.acts.leaves.lock().unwrap().is_empty(), "a closed room has no relay to take out");
}

#[test]
fn a_relay_taken_out_while_its_journal_cannot_sync_is_disconnected_and_keeps_its_place() {
    let (f, buffer) = blocked_journal_reader("blocked-removed");
    f.source.removed.lock().unwrap().insert(ROOM.to_string());
    wait_until("the removed relay let go", || !closed_rooms(&buffer).is_empty());
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "disconnected".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert!(lock(&f.state.hub).resume.contains_key(ROOM), "a live room keeps its place to resume from");
    assert_no_ack_past_the_sync(&f);
}

#[test]
fn more_than_the_cap_pending_across_a_child_death_all_arrives_in_order() {
    let f = fixture("death", Some(TOKEN));
    let first = f.attach_buffer();
    lock(&f.state.hub).cap = 4;
    log_of(&f, ROOM, 1..=10);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the cap", || message_seqs(&first).len() == 4 && f.source.dropped.load(Ordering::SeqCst) == 1);

    // The child dies having acknowledged nothing; a new one starts.
    lock(&f.state.hub).channel = None;
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || message_seqs(&second) == vec![1, 2, 3, 4]);
    // It acknowledges selectively: up to 3, then up to 7, then everything.
    ack(&f, ROOM, 3);
    wait_until("five to seven", || message_seqs(&second).len() == 7);
    ack(&f, ROOM, 7);
    wait_until("all ten", || message_seqs(&second).len() == 10);
    ack(&f, ROOM, 10);
    assert_eq!(message_seqs(&second), (1..=10).collect::<Vec<_>>(), "every seq, once, in order");
    assert_eq!(f.source.sinces.lock().unwrap()[..3], [0, 4, 7]);
    assert!(f.state.status().behind.is_empty());
}

#[test]
fn a_stream_cut_mid_frame_reopens_from_the_last_frame_read_whole() {
    let f = fixture("cut", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    let mut bytes = frames(ROOM, &[&mail(1, "peer-a", "everyone", "tell", "one"), &mail(2, "peer-a", "everyone", "tell", "two")]);
    let third = frames(ROOM, &[&mail(3, "peer-a", "everyone", "tell", "three")]);
    // The connection drops halfway through seq 3's frame.
    bytes.extend_from_slice(&third[..third.len() - 20]);
    f.source.streams.lock().unwrap().entry(ROOM.to_string()).or_default().push_back(bytes);
    f.stream(ROOM, &[mail(3, "peer-a", "everyone", "tell", "three")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three", || message_seqs(&buffer) == vec![1, 2, 3]);
    assert_eq!(f.source.sinces.lock().unwrap()[..2], [0, 2], "reopened after the last whole frame, not from the bridge's cursor");
}

#[test]
fn what_discord_accepted_is_told_to_the_bridge_coalesced_on_the_apps_word() {
    let f = fixture("relay-ack", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=5);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("five", || message_seqs(&buffer).len() == 5);
    {
        // Four ACKs inside one lock, so no flush can fall between them.
        let mut hub = lock(&f.state.hub);
        for seq in 1..=4 {
            hub.ack(ROOM, seq, Some(CREATED), None);
        }
    }
    wait_until("an ack to the bridge", || !f.source.acks.lock().unwrap().is_empty());
    assert_eq!(f.source.acks.lock().unwrap()[0], (ROOM.to_string(), APP_WORD.to_string(), 4), "the highest, once, not one per seq");
    ack(&f, ROOM, 5);
    wait_until("the next", || f.source.acks.lock().unwrap().len() == 2);
    assert_eq!(f.source.acks.lock().unwrap()[1].2, 5);
    thread::sleep(Duration::from_millis(2500));
    assert_eq!(f.source.acks.lock().unwrap().len(), 2, "nothing new, nothing sent");
}

#[test]
fn a_late_ack_for_a_codes_earlier_room_never_trims_its_new_room() {
    let f = fixture("stale-ack", Some(TOKEN));
    let _buffer = f.attach_buffer();
    let line = |seq: u64| ToChild::Message { room: ROOM.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: format!("m{seq}"), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() };
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(100)).unwrap();
        hub.forward(line(100));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.connect(ROOM, vec![], Some(200)).unwrap();
        hub.forward(line(1));
    }
    // The old child finishes the old room's send late.
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 100, created_at: Some(100), msg_id: None });
    assert_eq!(lock(&f.state.hub).backlog(ROOM), Some(1), "the new room still holds its seq 1");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 100, created_at: None, msg_id: None });
    assert_eq!(lock(&f.state.hub).backlog(ROOM), Some(1), "an ACK naming no room instance trims nothing");
    // Its own ACK, even one past what was forwarded, trims only what exists.
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 100, created_at: Some(200), msg_id: None });
    assert_eq!(lock(&f.state.hub).backlog(ROOM), Some(0));
    assert_eq!(lock(&f.state.hub).rooms.get(ROOM).unwrap().acked, 1, "clamped to the forwarded range");
    // A child that is no longer current is not heard at all.
    lock(&f.state.hub).forward(line(2));
    let stale = lock(&f.state.hub).epoch.wrapping_sub(1);
    on_child_event_from(&f.state.hub, f.owners.as_ref(), stale, FromChild::Posted { room: ROOM.into(), seq: 2, created_at: Some(200), msg_id: None });
    assert_eq!(lock(&f.state.hub).backlog(ROOM), Some(1));
}

#[test]
fn a_room_whose_instance_cannot_be_read_is_not_followed_and_the_relay_is_taken_out() {
    let f = fixture("no-roster", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.source.roster_fails.store(true, Ordering::SeqCst);
    assert!(f.state.connect(ROOM, APP_WORD).is_err());
    assert_eq!(f.acts.joins.lock().unwrap().len(), 1, "premise: the relay had joined");
    assert_eq!(f.acts.leaves.lock().unwrap().as_slice(), [ROOM.to_string()], "and was taken out again");
    thread::sleep(Duration::from_millis(100));
    assert!(of_kind(&buffer.lines(), "connect").is_empty(), "no connect without the room's instance");
    assert!(f.state.status().connected_rooms.is_empty());
}

#[test]
fn a_disconnect_keeps_what_discord_has_not_taken_and_a_new_child_gets_it() {
    let f = fixture("drain", Some(TOKEN));
    let _first = f.attach_buffer();
    log_of(&f, ROOM, 1..=3);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 3));
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    assert_eq!(f.state.status().behind.get(ROOM), Some(&4), "still owed to Discord after the disconnect: three lines and the close");
    // The child dies with the lines only in its queue; a new one is handed them, then the close.
    lock(&f.state.hub).channel = None;
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || of_kind(&second.lines(), "disconnect").len() == 1);
    let kinds: Vec<String> = second.lines().iter().map(|line| line["t"].as_str().unwrap().to_string()).collect();
    assert_eq!(kinds, ["hello", "connect", "message", "message", "message", "disconnect"]);
    ack(&f, ROOM, 3);
    closed(&f, ROOM);
    assert!(f.state.status().behind.is_empty(), "taken by Discord and closed, so let go");
}

#[test]
fn a_second_disconnect_before_the_first_was_taken_keeps_both() {
    let f = fixture("two-disconnects", Some(TOKEN));
    let _first = f.attach_buffer();
    let line = |seq: u64| ToChild::Message { room: ROOM.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: format!("m{seq}"), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() };
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line(1));
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line(2));
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
    }
    assert_eq!(f.state.status().behind.get(ROOM), Some(&4), "two lines, two closes");
    // The child dies; a new one is handed both batches, in order, each with its close.
    lock(&f.state.hub).channel = None;
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("both batches", || of_kind(&second.lines(), "disconnect").len() == 2);
    let replay: Vec<String> = second.lines().iter().skip(1).map(|line| format!("{}{}", line["t"].as_str().unwrap(), line["seq"].as_u64().map(|seq| seq.to_string()).unwrap_or_default())).collect();
    assert_eq!(replay, ["connect", "message1", "disconnect", "connect", "message2", "disconnect"]);
    ack(&f, ROOM, 1);
    closed(&f, ROOM);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2), "the second batch's line and close");
    ack(&f, ROOM, 2);
    closed(&f, ROOM);
    assert!(f.state.status().behind.is_empty());
}

#[test]
fn a_token_write_that_lost_the_old_one_leaves_the_app_not_configured() {
    let f = fixture("token-wiped", Some(TOKEN));
    let script = connector_script(&f.dir);
    f.state.start(node(), script.clone()).unwrap();
    assert!(f.state.is_running() && f.state.status().configured, "premise: running on the old token");
    f.tokens.wipe_on_write.store(true, Ordering::SeqCst);
    assert!(f.state.set_token(&TOKEN.replace('G', "H"), Some(APP_WORD)).is_err());
    let status = f.state.status();
    assert!(!status.configured, "the Keychain has no token, so neither does the app");
    assert!(!f.state.is_running(), "and the connector is stopped");
}

#[test]
fn an_owner_write_that_lost_the_old_owner_leaves_the_app_not_paired() {
    let f = fixture_owned("owner-wiped", Some(TOKEN), &[], Some(Owner { id: "423456789012345678".into(), username: Some("old".into()) }));
    let _buffer = f.attach_buffer();
    f.owners.fail.store(true, Ordering::SeqCst);
    f.owners.wipe.store(true, Ordering::SeqCst);
    ack_paired(&f);
    let status = f.state.status();
    assert_eq!(status.owner, None, "the Keychain has no owner, so neither does the app");
    assert!(status.error.is_some());
}

#[test]
fn remove_says_what_discord_had_not_taken_when_it_stopped() {
    let f = fixture("dropped", Some(TOKEN));
    let _buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=2);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("two forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 2));
    let status = f.state.remove(Some(APP_WORD)).unwrap();
    assert_eq!(status.dropped.get(ROOM), Some(&2), "not silent: {:?}", status.dropped);
}

// ── leaving and pairing that did not happen ──

#[test]
fn a_leave_the_bridge_refused_is_shown_and_retried() {
    let f = fixture("leave", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.acts.fail_leave.store(true, Ordering::SeqCst);
    assert!(f.state.disconnect(ROOM, Some(APP_WORD)).is_err(), "the failure reaches the caller");
    let status = f.state.status();
    assert!(status.connected_rooms.is_empty());
    assert!(status.leaving.contains_key(ROOM), "the relay still in the room is shown: {:?}", status.leaving);
    // Without the app's word there is no leave at all; that too stays shown.
    assert!(f.state.disconnect(ROOM, None).is_err());
    assert!(f.state.status().leaving.contains_key(ROOM));

    f.acts.fail_leave.store(false, Ordering::SeqCst);
    f.state.disconnect(ROOM, Some(APP_WORD)).expect("the retry succeeds");
    assert!(f.state.status().leaving.is_empty());
    assert_eq!(f.acts.leaves.lock().unwrap().len(), 2, "tried, then retried");
}

#[test]
fn remove_reports_a_relay_it_could_not_take_out() {
    let f = fixture("remove-leave", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.acts.fail_leave.store(true, Ordering::SeqCst);
    assert!(f.state.remove(Some(APP_WORD)).is_err());
    assert!(f.state.status().leaving.contains_key(ROOM));
    f.acts.fail_leave.store(false, Ordering::SeqCst);
    f.state.disconnect(ROOM, Some(APP_WORD)).expect("a later disconnect retries");
    assert!(f.state.status().leaving.is_empty());
}

#[test]
fn a_pairing_that_cannot_be_saved_does_not_pair() {
    let f = fixture("pair-unsaved", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.owners.fail.store(true, Ordering::SeqCst);
    ack_paired(&f);
    let status = f.state.status();
    assert_eq!(status.owner, None);
    assert!(status.error.as_ref().is_some_and(|error| error.message.contains("Pairing could not be saved")), "{:?}", status.error);
    thread::sleep(Duration::from_millis(100));
    assert!(of_kind(&buffer.lines(), "owner").is_empty(), "the child is not told of an owner");

    // Nor after a relaunch: nothing half-written reads as an owner.
    assert_eq!(relaunch(&f).status().owner, None);
    // Premise: with the Keychain writable, the same event pairs.
    f.owners.fail.store(false, Ordering::SeqCst);
    ack_paired(&f);
    assert!(f.state.status().owner.is_some());
}

fn relaunch(f: &Fixture) -> DiscordState {
    DiscordState::with(Deps {
        tokens: Box::new(Arc::clone(&f.tokens)),
        settings: Arc::clone(&f.settings) as Arc<dyn SettingsStore>,
        owners: Arc::clone(&f.owners) as Arc<dyn OwnerStore>,
        losses: Arc::clone(&f.losses) as Arc<dyn LossStore>,
        approvals: Arc::clone(&f.approvals) as Arc<dyn LossStore>,
        source: Arc::new(Arc::clone(&f.source)),
        acts: Arc::new(Arc::clone(&f.acts)),
        state_path: f.dir.join("discord-state.json"),
        log: SupervisorLog::at(None),
    })
}

#[test]
fn the_owner_comes_only_from_the_keychain_never_from_the_config_file() {
    // Any process of this user can write the config: an id there is not an owner, and the
    // keys earlier builds used are deleted on start.
    let f = fixture_with("config-owner", Some(TOKEN), &[("discordOwner", "323456789012345678"), ("discordOwnerId", "323456789012345678"), ("discordOwnerName", "planted")]);
    assert_eq!(f.state.status().owner, None, "a config owner is not paired");
    for key in LEGACY_OWNER_KEYS {
        assert!(f.settings.get(key).is_none(), "{key} is deleted");
    }
    let _buffer = f.attach_buffer();
    f.state.start_pairing().unwrap();
    let round = current_round(&f);
    paired_in(&f, Some(&round));
    let (owner, paired_at) = f.owners.record.lock().unwrap().clone().expect("one Keychain record");
    assert_eq!(owner, Owner { id: "323456789012345678".into(), username: Some("jkp".into()) });
    assert!(paired_at.starts_with("20"));
    assert!(LEGACY_OWNER_KEYS.iter().all(|key| f.settings.get(key).is_none()), "nothing written to the config");
    assert_eq!(relaunch(&f).status().owner, Some(owner), "and it is read back from the Keychain");
}

fn ack_paired(f: &Fixture) {
    if lock(&f.state.hub).pairing.is_none() {
        f.state.start_pairing().unwrap();
    }
    let round = current_round(f);
    paired_in(f, Some(&round));
}

fn current_round(f: &Fixture) -> String {
    lock(&f.state.hub).pairing.as_ref().map(|pairing| pairing.round.clone()).expect("a pairing is held")
}

fn paired_in(f: &Fixture, round: Option<&str>) {
    on_child_event(
        &f.state.hub,
        f.owners.as_ref(),
        FromChild::Paired { owner_id: "323456789012345678".into(), username: "jkp".into(), round: round.map(str::to_string) },
    );
}

#[test]
fn only_the_round_held_now_and_fresh_pairs() {
    let f = fixture("rounds", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.start_pairing().unwrap();
    let a = current_round(&f);
    f.state.start_pairing().unwrap();
    let b = current_round(&f);
    assert_ne!(a, b, "each start draws its own round");
    wait_until("both pair lines", || of_kind(&buffer.lines(), "pair").len() == 2);
    let pairs = of_kind(&buffer.lines(), "pair").iter().map(|line| line["round"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(pairs, vec![a.clone(), b.clone()], "the child is told each round");

    // A's pairing arrives after "New code": the replaced code pairs nobody.
    paired_in(&f, Some(&a));
    assert_eq!(f.state.status().owner, None);
    paired_in(&f, None);
    assert_eq!(f.state.status().owner, None, "nor does a pairing that names no round");
    // B's does.
    paired_in(&f, Some(&b));
    assert!(f.state.status().owner.is_some());

    // A round past its ten minutes, by the app's clock, pairs nobody either.
    let g = fixture("rounds-expired", Some(TOKEN));
    let _buffer = g.attach_buffer();
    g.state.start_pairing().unwrap();
    let c = current_round(&g);
    lock(&g.state.hub).pairing.as_mut().unwrap().at = Instant::now() - PAIRING_TTL - Duration::from_secs(1);
    paired_in(&g, Some(&c));
    assert_eq!(g.state.status().owner, None);
}

#[test]
fn a_reconnect_says_how_many_went_by_while_discord_was_not_following() {
    let f = fixture("rejoin", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    f.stream(ROOM, &[mail(1, "peer-a", "everyone", "tell", "one"), mail(2, "peer-a", "everyone", "tell", "two"), mail(3, "peer-a", "everyone", "tell", "three")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three", || message_seqs(&buffer) == vec![1, 2, 3]);
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    // Seqs 4..6 go by unfollowed; the rejoined relay is handed its own join notice first.
    f.source.streams.lock().unwrap().clear();
    f.stream(ROOM, &[mail(7, "gyredeck-room", "everyone", "notice", "Discord joined this room."), mail(8, "peer-a", "everyone", "tell", "eight")]);
    let opened_before = f.source.sinces.lock().unwrap().len();
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("eight", || message_seqs(&buffer).contains(&8));
    let lines = buffer.lines();
    let after: Vec<(u64, String)> = of_kind(&lines, "message")
        .iter()
        .skip(3)
        .map(|m| (m["seq"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(
        after,
        vec![(4, "3 lines went by unfollowed".into()), (7, "Discord joined this room.".into()), (8, "eight".into())]
    );
    assert_eq!(f.source.sinces.lock().unwrap()[opened_before], 3, "the last seq it read; the bridge starts no earlier than the new join");
}

#[test]
fn connect_is_refused_until_the_current_child_is_ready_and_a_refused_token_undoes_it() {
    let f = fixture("ready", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(
        &f.state.hub,
        f.owners.as_ref(),
        FromChild::Ready { bot: Bot { id: "42".into(), username: "Gyre Bot".into() }, application_id: "123456789012345678".into(), forums: vec![] },
    );
    assert!(f.state.status().ready, "premise: a good token is ready");
    // The token changes and the new one is refused.
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "bad_token".into(), message: "refused".into(), room: None, held: false, forum_id: None });
    let status = f.state.status();
    assert!(!status.ready);
    assert_eq!((status.bot, status.invite_url), (None, None), "nothing of the old child is left showing");
    assert!(f.state.connect(ROOM, APP_WORD).is_err(), "Connect is refused");
    assert!(f.acts.joins.lock().unwrap().is_empty(), "and nothing joined");
}

// ── pieces ──

#[test]
fn server_sent_events_cut_anywhere_come_out_whole() {
    let stream = b": hello\n\nid: 1\nevent: mail\ndata: {\"seq\":1}\n\nevent: error\ndata: {\"fatal\":true}\r\n\r\n";
    for cut in 1..stream.len() {
        let mut parser = SseParser::default();
        let mut events = parser.feed(&stream[..cut]);
        events.extend(parser.feed(&stream[cut..]));
        let seen: Vec<(String, String)> = events.into_iter().map(|event| (event.name, event.data)).collect();
        assert_eq!(seen, vec![("mail".into(), "{\"seq\":1}".into()), ("error".into(), "{\"fatal\":true}".into())], "cut at {cut}");
    }
}

#[test]
fn a_token_is_checked_for_shape_before_it_is_kept() {
    assert!(BotToken::parse(TOKEN).is_ok());
    assert!(BotToken::parse(&format!("  {TOKEN}\n")).is_ok());
    for bad in ["", "abc", "a.b.c", &format!("{TOKEN}.x"), &TOKEN.replace('G', " "), &TOKEN.replace('a', "+")] {
        assert!(BotToken::parse(bad).is_err(), "{bad:?}");
    }
}

// ── against a real bridge ──

/// The app's acts against a bridge this test started.
struct LiveActs {
    target: standalone_bridge::BridgeTarget,
    room: String,
}

impl RoomActs for LiveActs {
    fn founded(&self, room: &str) -> bool {
        room == self.room
    }
    fn join_relay(&self, room: &str, member: &str, app_word: &str) -> Result<(), String> {
        standalone_bridge::sync_join_relay_to(&self.target, room, member, app_word).map(|_| ())
    }
    fn leave(&self, _room: &str, _member: &str, _app_word: &str) -> Result<(), String> {
        Ok(())
    }
    fn post_owner(&self, room: &str, post: &OwnerPost, app_word: &str) -> Result<u64, Refused> {
        post_owner_to(&self.target, room, post, app_word)
    }
    fn refresh_usage(&self) -> Vec<UsageRefresh> {
        Vec::new()
    }
}

struct LiveBridge {
    child: Child,
    home: PathBuf,
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.home);
    }
}

/// #377: the real bridge's refused ACK is read as the open's would be — a relay taken out of a
/// live room is Removed, a room that is gone is Gone.
#[test]
fn a_real_bridge_refuses_an_ack_as_removed_for_a_relay_taken_out_and_gone_for_a_closed_room() {
    let port = {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let home = scratch("live-bridge-ack");
    fs::create_dir_all(home.join(".config/gyredeck")).unwrap();
    fs::write(home.join(".config/gyredeck/gyredeck.config.json"), format!("{{\"host\":\"127.0.0.1\",\"port\":{port}}}")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../adapters/bridge/gyredeck-bridge.mjs");
    let mut child = Command::new(node())
        .arg(&script)
        .args(["--port", &port.to_string(), "--host", "127.0.0.1", "--parent-stdio", "--broker-handshake"])
        .env("HOME", &home)
        .env("GYREDECK_NO_AGENT_SPAWN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the bridge");
    child.stdin.as_mut().unwrap().write_all(format!("broker-secret {APP_WORD}\nbroker-ready\n").as_bytes()).unwrap();
    let _bridge = LiveBridge { child, home: home.clone() };
    let token_path = home.join(".config/gyredeck/gyredeck.ingest-token");
    wait_until("the bridge to serve", || token_path.exists() && TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok());
    let app = standalone_bridge::BridgeTarget { port, token: fs::read_to_string(&token_path).unwrap().trim().to_string() };
    let call = |method: &str, path: &str, body: serde_json::Value| standalone_bridge::bridge_request_to(&app, method, path, Some(body.to_string()), Duration::from_secs(2), Some(APP_WORD)).unwrap();

    let (status, created) = call("POST", "/sync/rooms", serde_json::json!({ "conversationId": "founder-1" }));
    assert_eq!(status, 201, "{created}");
    let room = created["room"].as_str().unwrap().to_string();
    let relay = format!("discord-{room}");
    let (status, joined) = call("POST", &format!("/sync/rooms/{room}/members"), serde_json::json!({ "conversationId": relay, "relay": "discord" }));
    assert_eq!(status, 200, "{joined}");
    let source = BridgeSource { target: Some(app.clone()) };
    assert!(source.ack(&room, &relay, APP_WORD, 0).is_ok());

    assert_eq!(call("DELETE", &format!("/sync/rooms/{room}/members/{relay}"), serde_json::json!({})).0, 200);
    assert!(matches!(source.ack(&room, &relay, APP_WORD, 0), Err(SourceError::Removed)));

    assert_eq!(call("DELETE", &format!("/sync/rooms/{room}"), serde_json::json!({})).0, 200);
    assert!(matches!(source.ack(&room, &relay, APP_WORD, 0), Err(SourceError::Gone)));
}

#[test]
fn a_real_bridge_room_reaches_the_child_in_order_named_and_closes() {
    let port = {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let home = scratch("live-bridge");
    fs::create_dir_all(home.join(".config/gyredeck")).unwrap();
    fs::write(home.join(".config/gyredeck/gyredeck.config.json"), format!("{{\"host\":\"127.0.0.1\",\"port\":{port}}}")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../adapters/bridge/gyredeck-bridge.mjs");
    let mut child = Command::new(node())
        .arg(&script)
        .args(["--port", &port.to_string(), "--host", "127.0.0.1", "--parent-stdio", "--broker-handshake"])
        .env("HOME", &home)
        .env("GYREDECK_NO_AGENT_SPAWN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the bridge");
    child.stdin.as_mut().unwrap().write_all(format!("broker-secret {APP_WORD}\nbroker-ready\n").as_bytes()).unwrap();
    let bridge = LiveBridge { child, home: home.clone() };
    let token_path = home.join(".config/gyredeck/gyredeck.ingest-token");
    wait_until("the bridge to serve", || {
        token_path.exists() && TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
    });
    let app = standalone_bridge::BridgeTarget { port, token: fs::read_to_string(&token_path).unwrap().trim().to_string() };
    let call = |target: &standalone_bridge::BridgeTarget, method: &str, path: &str, body: serde_json::Value, word: Option<&str>| {
        standalone_bridge::bridge_request_to(target, method, path, Some(body.to_string()), Duration::from_secs(2), word).unwrap()
    };

    let (status, created) = call(&app, "POST", "/sync/rooms", serde_json::json!({ "conversationId": "founder-1" }), Some(APP_WORD));
    assert_eq!(status, 201, "{created}");
    let room = created["room"].as_str().unwrap().to_string();
    for peer in ["peer-a", "peer-b"] {
        assert_eq!(call(&app, "POST", &format!("/sync/rooms/{room}/members"), serde_json::json!({ "conversationId": peer }), Some(APP_WORD)).0, 200);
        // Each peer is let in by its own one-time password, minted on the app's word (#331, #332).
        let (status, minted) = call(&app, "POST", &format!("/sync/rooms/{room}/members/{peer}/join-code"), serde_json::json!({}), Some(APP_WORD));
        assert_eq!(status, 200, "{minted}");
        let code = minted["code"].as_str().unwrap();
        assert_eq!(call(&app, "POST", &format!("/sync/rooms/{room}/confirm"), serde_json::json!({ "conversationId": peer, "password": code }), Some(APP_WORD)).0, 200);
    }

    let tokens = Arc::new(MemTokens::default());
    *tokens.token.lock().unwrap() = Some(BotToken::parse(TOKEN).unwrap());
    let state = DiscordState::with(Deps {
        tokens: Box::new(tokens),
        settings: Arc::new(MemSettings::default()),
        owners: Arc::new(MemOwner::default()),
        losses: Arc::new(MemLoss::default()),
        approvals: Arc::new(MemLoss::default()),
        source: Arc::new(BridgeSource { target: Some(app.clone()) }),
        acts: Arc::new(LiveActs { target: app.clone(), room: room.clone() }),
        state_path: home.join("discord-state.json"),
        log: SupervisorLog::at(None),
    });
    let buffer = SharedBuf::default();
    state.configured.store(true, Ordering::SeqCst);
    lock(&state.hub).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    lock(&state.hub).ready = true;
    lock(&state.hub).forum_id = Some("223456789012345678".to_string());
    state.connect(&room, APP_WORD).expect("connect through the real join");
    wait_until("the connect line", || !of_kind(&buffer.lines(), "connect").is_empty());
    let connect = of_kind(&buffer.lines(), "connect")[0].clone();
    assert_eq!(connect["members"], serde_json::json!(["Agent / #nder-1", "Agent / #peer-a", "Agent / #peer-b", "Discord"]));
    assert!(connect["createdAt"].as_u64().is_some());

    let speaker = app.clone();
    let post = |from: &str, to: &str, kind: &str, text: &str| {
        // In a member's name: the broker's word stands in for its own key (#294).
        let (status, body) = call(&speaker, "POST", &format!("/mail/{room}"), serde_json::json!({ "from": from, "to": to, "kind": kind, "text": text }), Some(APP_WORD));
        assert_eq!(status, 202, "{body}");
    };
    post("peer-a", "peer-b", "ask", "first, between two others");
    post("peer-b", "peer-a", "reaction", "second");
    post("founder-1", "everyone", "tell", "third, to everyone\nwith a second line");

    wait_until("three messages", || of_kind(&buffer.lines(), "message").iter().filter(|m| m["sender"] != "Room").count() == 3);
    let lines = buffer.lines();
    let said: Vec<(String, String, String, String)> = of_kind(&lines, "message")
        .iter()
        .filter(|m| m["sender"] != "Room")
        .map(|m| {
            (m["sender"].as_str().unwrap().into(), m["to"].as_str().unwrap().into(), m["kind"].as_str().unwrap().into(), m["text"].as_str().unwrap().into())
        })
        .collect();
    assert_eq!(
        said,
        vec![
            ("Agent / #peer-a".into(), "Agent / #peer-b".into(), "ask".into(), "first, between two others".into()),
            ("Agent / #peer-b".into(), "Agent / #peer-a".into(), "reaction".into(), "second".into()),
            ("Agent / #nder-1".into(), "everyone".into(), "tell".into(), "third, to everyone\nwith a second line".into()),
        ]
    );
    let seqs: Vec<u64> = of_kind(&lines, "message").iter().map(|m| m["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "in seq order: {seqs:?}");

    let (status, _) = standalone_bridge::bridge_request_to(&app, "DELETE", &format!("/sync/rooms/{room}?as=founder-1"), None, Duration::from_secs(2), Some(APP_WORD)).unwrap();
    assert_eq!(status, 200);
    wait_until("the room closed", || !of_kind(&buffer.lines(), "disconnect").is_empty());
    assert_eq!(of_kind(&buffer.lines(), "disconnect")[0]["reason"], "closed");
    assert!(state.status().connected_rooms.is_empty());
    drop(bridge);
}

// ── ported from the r4 and r5 stand-in audits ──

#[test]
fn standin_a_room_closed_while_no_child_runs_is_still_closed_by_the_next_child() {
    let f = fixture("standin-lost-close", Some(TOKEN));
    let _first = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(ToChild::Message { room: ROOM.into(), seq: 1, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: "m1".into(), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() });
        hub.ack(ROOM, 1, Some(CREATED), None);
        assert_eq!(hub.backlog(ROOM), Some(0), "premise: nothing owed to Discord");
        // The child is gone (died, or its pipe filled) and the room ends before the next is up.
        hub.channel = None;
        assert!(hub.disconnect(ROOM, DisconnectReason::Closed), "premise: the room was followed");
    }
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("hello", || !second.lines().is_empty());
    thread::sleep(Duration::from_millis(150));
    let kinds: Vec<String> = second.lines().iter().map(|line| line["t"].as_str().unwrap().to_string()).collect();
    assert!(kinds.iter().any(|kind| kind == "disconnect"), "the next child is never told the room closed, so its post stays open: {kinds:?}");
}

#[test]
fn standin_remove_keeps_the_child_epoch() {
    let f = fixture("standin-epoch", Some(TOKEN));
    let _buffer = f.attach_buffer();
    lock(&f.state.hub).epoch = 3;
    f.state.remove(Some(APP_WORD)).unwrap();
    assert_eq!(lock(&f.state.hub).epoch, 3, "a reset epoch lets a dead child's last lines count as the next child's");
}

fn audit_line(seq: u64) -> ToChild {
    ToChild::Message { room: ROOM.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: format!("m{seq}"), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() }
}

#[test]
fn audit_a_disconnect_then_a_close_keep_both_batches_and_one_ack_trims_both() {
    let f = fixture("audit-two-batches", Some(TOKEN));
    let _first = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(audit_line(1));
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        // Resumed at 1: seq 3 queues a gap notice (seq 2) ahead of it.
        hub.forward(audit_line(3));
        hub.disconnect(ROOM, DisconnectReason::Closed);
    }
    assert_eq!(f.state.status().behind.get(ROOM), Some(&5), "m1, close | notice2, m3, close");
    assert_eq!(lock(&f.state.hub).draining.get(ROOM).map(|b| b.len()), Some(2));
    assert!(!lock(&f.state.hub).resume.contains_key(ROOM), "Closed drops the resume point");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 3, created_at: Some(CREATED + 1), msg_id: None });
    assert_eq!(f.state.status().behind.get(ROOM), Some(&5), "another instance's ACK trims nothing");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 3, created_at: None, msg_id: None });
    assert_eq!(f.state.status().behind.get(ROOM), Some(&5), "an ACK naming no instance trims nothing");
    ack(&f, ROOM, 3);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2), "one ACK for the last seq trims both batches' lines; their closes wait");
    closed(&f, ROOM);
    closed(&f, ROOM);
    assert!(f.state.status().behind.is_empty());
    assert!(lock(&f.state.hub).draining.is_empty());
}

#[test]
fn audit_three_batches_replay_oldest_first_and_an_ack_in_the_middle_keeps_the_rest() {
    let f = fixture("audit-three-batches", Some(TOKEN));
    let _first = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        for seq in 1..=3 {
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            hub.forward(audit_line(seq));
            hub.disconnect(ROOM, DisconnectReason::Disconnected);
        }
    }
    assert_eq!(f.state.status().behind.get(ROOM), Some(&6), "three lines, three closes");
    ack(&f, ROOM, 2);
    closed(&f, ROOM);
    closed(&f, ROOM);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&2));
    assert_eq!(lock(&f.state.hub).draining.get(ROOM).map(|b| b.len()), Some(1), "the two taken and closed batches are gone");
    lock(&f.state.hub).channel = None;
    let second = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(second.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || of_kind(&second.lines(), "disconnect").len() == 1);
    let replay: Vec<String> = second.lines().iter().skip(1).map(|line| format!("{}{}", line["t"].as_str().unwrap(), line["seq"].as_u64().map(|seq| seq.to_string()).unwrap_or_default())).collect();
    assert_eq!(replay, ["connect", "message3", "disconnect"]);
}

#[test]
fn audit_a_token_write_that_failed_but_kept_the_old_one_leaves_the_app_configured_and_running() {
    let f = fixture("audit-token-kept", Some(TOKEN));
    let script = connector_script(&f.dir);
    f.state.start(node(), script).unwrap();
    assert!(f.state.is_running() && f.state.status().configured, "premise");
    f.tokens.fail_write.store(true, Ordering::SeqCst);
    assert!(f.state.set_token(&TOKEN.replace('G', "H"), Some(APP_WORD)).is_err());
    assert!(f.state.status().configured, "the Keychain still has the old token");
    assert!(f.state.is_running(), "and the connector on it keeps going");
    assert_eq!(f.tokens.read().unwrap().map(|t| t.expose().to_string()), Some(TOKEN.to_string()));
}

#[test]
fn audit_an_owner_write_that_failed_but_kept_the_old_owner_leaves_it_paired_to_the_old_one() {
    let old = Owner { id: "423456789012345678".into(), username: Some("old".into()) };
    let f = fixture_owned("audit-owner-kept", Some(TOKEN), &[], Some(old.clone()));
    let _buffer = f.attach_buffer();
    f.owners.fail.store(true, Ordering::SeqCst);
    ack_paired(&f);
    let status = f.state.status();
    assert_eq!(status.owner, Some(old));
    assert!(status.error.is_some());
}


#[test]
fn a_wiped_token_stops_following_every_room_the_way_remove_does() {
    let f = fixture("token-wiped-rooms", Some(TOKEN));
    let _buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    f.tokens.wipe_on_write.store(true, Ordering::SeqCst);
    assert!(f.state.set_token(&TOKEN.replace('G', "H"), Some(APP_WORD)).is_err());
    let status = f.state.status();
    assert!(!status.configured);
    assert!(status.connected_rooms.is_empty(), "no room is followed under \"not set up\"");
    assert_eq!(f.acts.leaves.lock().unwrap().as_slice(), [ROOM.to_string()], "the relay was taken out");
    assert_eq!(status.dropped.get(ROOM), Some(&1), "and what Discord had not taken is said");
}

#[test]
fn after_a_wiped_owner_the_child_is_told_and_the_round_is_let_go() {
    let old = Owner { id: "423456789012345678".into(), username: Some("old".into()) };
    let f = fixture_owned("owner-child", Some(TOKEN), &[], Some(old));
    let buffer = f.attach_buffer();
    f.owners.fail.store(true, Ordering::SeqCst);
    f.owners.wipe.store(true, Ordering::SeqCst);
    ack_paired(&f);
    wait_until("the owner line", || !of_kind(&buffer.lines(), "owner").is_empty());
    let lines = buffer.lines();
    assert!(of_kind(&lines, "owner")[0]["ownerId"].is_null(), "the child is told there is no owner");
    assert!(lock(&f.state.hub).pairing.is_none(), "and the failed round is not held");
}

#[test]
fn the_owner_line_names_the_round_it_accepts() {
    let f = fixture("owner-round", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.start_pairing().unwrap();
    let round = current_round(&f);
    paired_in(&f, Some(&round));
    wait_until("the owner line", || !of_kind(&buffer.lines(), "owner").is_empty());
    assert_eq!(of_kind(&buffer.lines(), "owner")[0]["round"].as_str(), Some(round.as_str()));
}

#[test]
fn a_storage_refusal_stays_shown_through_ready() {
    let f = fixture("storage-sticky", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "storage_blocked".into(), message: "The Discord state file could not be read".into(), room: None, held: false, forum_id: None });
    on_child_event(
        &f.state.hub,
        f.owners.as_ref(),
        FromChild::Ready { bot: Bot { id: "42".into(), username: "Gyre Bot".into() }, application_id: "123456789012345678".into(), forums: vec![] },
    );
    assert_eq!(f.state.status().error.map(|error| error.code).as_deref(), Some("storage_blocked"));
}

/// #454: where the slash commands stand is kept apart from the connector's other error. `ready`
/// (sent again on a forum change) leaves it, only the next `commands` replaces it, and in either
/// order neither condition hides or clears the other for good.
#[test]
fn the_commands_state_and_another_error_are_kept_apart_in_either_order() {
    let ready = || FromChild::Ready { bot: Bot { id: "42".into(), username: "Gyre Bot".into() }, application_id: "123456789012345678".into(), forums: vec![] };
    let commands = |code: Option<&str>| -> FromChild {
        serde_json::from_value(match code {
            Some(code) => serde_json::json!({ "t": "commands", "code": code, "message": format!("{code} said") }),
            None => serde_json::json!({ "t": "commands" }),
        })
        .unwrap()
    };
    let storage = || FromChild::Error { code: "storage_blocked".into(), message: "The Discord state file could not be read".into(), room: None, held: false, forum_id: None };
    let internal = || FromChild::Error { code: "internal".into(), message: "something else".into(), room: None, held: false, forum_id: None };
    let shown = |f: &Fixture| f.state.status().error.map(|error| error.code);

    let f = fixture("commands-alone", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("commands_unregistered")));
    on_child_event(&f.state.hub, f.owners.as_ref(), ready());
    assert_eq!(shown(&f).as_deref(), Some("commands_unregistered"), "ready leaves it");
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(None));
    assert_eq!(shown(&f), None);
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("commands_unregistered")));
    let _next = f.attach_buffer();
    assert_eq!(shown(&f), None, "a new child registers its own commands");

    // network, then a refusal that ends the retries: the refusal replaces "retrying" and a
    // ready after it neither clears it nor brings "retrying" back.
    let f = fixture("network-then-refused", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("commands_unregistered")));
    on_child_event(&f.state.hub, f.owners.as_ref(), internal());
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("missing_permission")));
    assert_eq!(shown(&f).as_deref(), Some("internal"), "the unrelated error leads and is kept");
    on_child_event(&f.state.hub, f.owners.as_ref(), ready());
    assert_eq!(shown(&f).as_deref(), Some("missing_permission"), "the refusal, never the old retrying");

    // storage first, then commands: the commands landing must not take the storage warning.
    let f = fixture("storage-then-commands", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), storage());
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("commands_unregistered")));
    assert_eq!(shown(&f).as_deref(), Some("storage_blocked"), "the connector's own refusal leads");
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(None));
    assert_eq!(shown(&f).as_deref(), Some("storage_blocked"), "commands landing clears only the commands");

    // commands first, then another error: a ready clearing that one brings the commands back.
    let f = fixture("commands-then-internal", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), commands(Some("commands_unregistered")));
    on_child_event(&f.state.hub, f.owners.as_ref(), internal());
    assert_eq!(shown(&f).as_deref(), Some("internal"));
    on_child_event(&f.state.hub, f.owners.as_ref(), ready());
    assert_eq!(shown(&f).as_deref(), Some("commands_unregistered"), "still unregistered after the other one cleared");
}

/// #199 reopened: a room held by a refusal (the bot lost access to the forum) stays shown
/// through a later `ready`, which the child sends again whenever the forums change, and goes
/// only when the child says that room is `unheld`. The child says it once per stall, so a
/// cleared one is lost.
#[test]
fn a_room_held_by_a_refusal_stays_shown_through_ready_until_it_is_unheld() {
    let f = fixture("room-error-sticky", Some(TOKEN));
    let _buffer = f.attach_buffer();
    // As the child writes it: the forum is the held post's, carried to the app as `forumId`.
    let held: FromChild = serde_json::from_str(&format!(r#"{{"t":"error","code":"missing_permission","message":"The bot lacks a permission it needs on the forum.","room":"{ROOM}","held":true,"forumId":"F2"}}"#)).unwrap();
    on_child_event(&f.state.hub, f.owners.as_ref(), held);
    on_child_event(
        &f.state.hub,
        f.owners.as_ref(),
        FromChild::Ready { bot: Bot { id: "42".into(), username: "Gyre Bot".into() }, application_id: "123456789012345678".into(), forums: vec![] },
    );
    let status = f.state.status();
    assert_eq!(status.room_errors.get(ROOM).map(|error| error.code.as_str()), Some("missing_permission"));
    assert!(status.error.is_none(), "a room's refusal is not the connector's error");
    assert_eq!(serde_json::to_value(&status.room_errors[ROOM]).unwrap()["forumId"], "F2");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Unheld { room: "sync-other".into() });
    assert!(f.state.status().room_errors.contains_key(ROOM), "another room passing says nothing about this one");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Unheld { room: ROOM.into() });
    assert!(f.state.status().room_errors.is_empty());
}

/// An error about a room that holds nothing (a reply Discord refused, a read-back it would not
/// allow) is not a held room: the queue went on.
#[test]
fn an_error_about_a_room_that_holds_nothing_is_not_a_held_room() {
    let f = fixture("room-error-not-held", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "missing_permission".into(), message: "Could not answer in Discord".into(), room: Some(ROOM.into()), held: false, forum_id: None });
    let status = f.state.status();
    assert!(status.room_errors.is_empty());
    assert_eq!(status.error.map(|error| error.code).as_deref(), Some("missing_permission"));
}

/// A fatal code names a room only by accident: it stops the connector, so it is the
/// connector's error, and what the gone child said held a room goes with it.
#[test]
fn a_fatal_error_is_the_connectors_and_forgets_the_held_rooms() {
    let f = fixture("room-error-fatal", Some(TOKEN));
    let _buffer = f.attach_buffer();
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "missing_permission".into(), message: "held".into(), room: Some("sync-other".into()), held: true, forum_id: None });
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Error { code: "bad_token".into(), message: "refused".into(), room: Some(ROOM.into()), held: true, forum_id: None });
    let status = f.state.status();
    assert_eq!(status.error.map(|error| error.code).as_deref(), Some("bad_token"));
    assert!(status.room_errors.is_empty());
}

// ── #199 r7: the invariants the audit found open (199-invariants.md §5), one proof each ──

fn held_line(seq: u64, sender: &str) -> ToChild {
    ToChild::Message { room: ROOM.to_string(), seq, sender: sender.into(), to: "everyone".into(), kind: "tell".into(), text: "x".repeat(1024), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() }
}

/// I18: an attach hands a fresh child everything held, however much, at the pace it reads.
#[test]
fn i18_an_attach_of_more_lines_than_any_queue_held_keeps_the_channel_while_the_child_starts() {
    let f = fixture("i18-attach", Some(TOKEN));
    let held = 5096;
    {
        let mut hub = lock(&f.state.hub);
        hub.cap = held + 1;
        // Five megabytes of text: past the byte budget, which this attach is not about.
        hub.cap_bytes = usize::MAX;
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=held as u64 {
            hub.forward(held_line(seq, "a"));
        }
        assert_eq!(hub.backlog(ROOM), Some(held), "premise: every line is held for the next child");
    }
    let mut process = Command::new("sh").arg("-c").arg("sleep 0.5; wc -l").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let stdin = process.stdin.take().unwrap();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(stdin)), BotToken::parse(TOKEN).unwrap(), "state".to_string());
    let channel = lock(&f.state.hub).channel.take();
    assert!(channel.as_ref().is_some_and(|channel| !channel.is_broken()), "the attach burst of {held} lines broke the channel");
    drop(channel);
    let mut counted = String::new();
    process.stdout.take().unwrap().read_to_string(&mut counted).unwrap();
    let _ = process.wait();
    assert_eq!(counted.trim().parse::<usize>().unwrap(), held + 3, "hello, connect, every held line and where the quiet spell stands reached the child");
}

/// I18: stuck is the child not reading — one write blocked past the bound — never the size.
#[test]
fn i18_a_child_that_never_reads_is_judged_stuck_by_the_blocked_write() {
    let mut process = Command::new("sh").arg("-c").arg("sleep 30").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let hub = Arc::new(Mutex::new(Hub::default()));
    lock(&hub).me = Arc::downgrade(&hub);
    let channel = ChildChannel::stuck_after(Box::new(process.stdin.take().unwrap()), Duration::from_millis(300));
    lock(&hub).attach(channel, BotToken::parse(TOKEN).unwrap(), String::new());
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=200 {
            assert_eq!(hub.forward(held_line(seq, "a")), Forwarded::Taken, "a line is never refused for being many");
        }
    }
    wait_until("the blocked pipe write is judged stuck", || lock(&hub).channel.as_ref().is_some_and(ChildChannel::is_broken));
    let _ = process.kill();
    let _ = process.wait();
}

/// I12: a close handed to a child is not done until the child says `closed`; a child that
/// dies in between is followed by one that is handed the close again.
#[test]
fn i12_a_close_is_kept_and_replayed_until_the_child_says_it_is_done() {
    let f = fixture("i12-close", Some(TOKEN));
    let first = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(held_line(1, "a"));
        hub.ack(ROOM, 1, Some(CREATED), None);
        assert!(hub.disconnect(ROOM, DisconnectReason::Closed));
    }
    wait_until("the first child was handed the close", || of_kind(&first.lines(), "disconnect").len() == 1);
    assert_eq!(f.state.status().behind.get(ROOM), Some(&1), "the closing line is owed, and counted");
    {
        let mut hub = lock(&f.state.hub);
        hub.channel = None;
        hub.ready = false;
    }
    let next = f.attach_buffer();
    wait_until("the next child is handed the close", || of_kind(&next.lines(), "disconnect").len() == 1);
    let id = pending_close(&f, ROOM);
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED + 1), id });
    assert_eq!(f.state.status().behind.get(ROOM), Some(&1), "another instance's close is not this one's");
    closed(&f, ROOM);
    assert!(f.state.status().behind.is_empty() && lock(&f.state.hub).draining.is_empty(), "said, so let go");
}

/// I19: a room is followed only into a forum, and picking one re-sends every followed room's
/// `connect` (never its lines, I4), so a room the child parked takes up again.
#[test]
fn i19_connect_needs_a_forum_and_set_forum_hands_each_room_over_again() {
    let f = fixture("i19-forum", Some(TOKEN));
    let buffer = f.attach_buffer();
    lock(&f.state.hub).forum_id = None;
    let error = f.state.connect(ROOM, APP_WORD).unwrap_err();
    assert!(error.contains("forum"), "{error}");
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(held_line(1, "a"));
        hub.forward(held_line(2, "a"));
        hub.ack(ROOM, 1, Some(CREATED), None);
    }
    f.state.set_forum("323456789012345678").unwrap();
    wait_until("the room handed over again", || of_kind(&buffer.lines(), "connect").len() == 2);
    let after: Vec<String> = buffer.lines().iter().skip_while(|line| line["t"] != "forum").map(|line| format!("{}{}", line["t"].as_str().unwrap(), line["seq"].as_u64().map(|seq| seq.to_string()).unwrap_or_default())).collect();
    assert_eq!(after, ["forum", "connect"]);
}

/// I20: a jump in seq is said for what it is, whatever dropped the lines.
#[test]
fn i20_a_jump_says_the_lines_went_by_unfollowed() {
    let f = fixture("i20-gap", Some(TOKEN));
    let buffer = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(held_line(1, "a"));
        hub.forward(held_line(9, "a"));
    }
    // The stdin writer hands lines over on its own thread.
    wait_until("three lines", || of_kind(&buffer.lines(), "message").len() == 3);
    let texts: Vec<String> = of_kind(&buffer.lines(), "message").iter().map(|line| line["text"].as_str().unwrap().to_string()).collect();
    assert_eq!(texts[1], "7 lines went by unfollowed");
}

/// I21: what Remove could not hand to Discord is said with its seqs and senders, and the
/// child is told the relay is ending before its stdin closes.
#[test]
fn i21_remove_says_which_lines_were_not_relayed_and_tells_the_child_it_is_the_end() {
    let f = fixture("i21-dropped", Some(TOKEN));
    let buffer = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for (seq, who) in [(41, "Codex"), (42, "Gyre Assistant"), (43, "Codex"), (47, "Codex")] {
            hub.forward(held_line(seq, who));
        }
    }
    f.state.remove(Some(APP_WORD)).unwrap();
    // The stdin writer hands the last lines over on its own thread, after Remove returns.
    wait_until("the end line", || !of_kind(&buffer.lines(), "end").is_empty());
    let kinds: Vec<String> = buffer.lines().iter().map(|line| line["t"].as_str().unwrap().to_string()).collect();
    assert_eq!(kinds.iter().rev().take(2).collect::<Vec<_>>(), ["end", "disconnect"], "{kinds:?}");
    let status = f.state.status();
    assert_eq!(status.dropped.get(ROOM), Some(&5), "four lines and the gap notice at 44; the close is not a room message");
    assert_eq!(status.dropped_lines.get(ROOM).map(String::as_str), Some("#41–#44, #47 from Codex, Gyre Assistant, Room"));
}

// ── #199 option B: the journal, the one budget, pull replay, the dropped prefix (v2 §8) ──

fn journal_path(f: &Fixture) -> PathBuf {
    f.dir.join(JOURNAL_DIR)
}

fn journal_names(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path).map(|dir| dir.filter_map(|entry| entry.ok()?.file_name().into_string().ok()).collect()).unwrap_or_default();
    names.sort();
    names
}

fn journal_of(path: &Path, room: &str, created_at: u64) -> journal::Parsed {
    let name = journal::file_name(room, created_at);
    journal::parse(&name, &fs::read(path.join(&name)).unwrap()).unwrap()
}

/// A Hub over its own journal directory, as `DiscordState::with` builds one.
fn journal_hub(name: &str) -> (Arc<Mutex<Hub>>, PathBuf) {
    let path = scratch(name).join(JOURNAL_DIR);
    let hub = Arc::new(Mutex::new(Hub { journal_dir: Some(journal::Dir::open(&path).unwrap()), ..Hub::default() }));
    lock(&hub).me = Arc::downgrade(&hub);
    (hub, path)
}

fn recovered_hub(path: &Path, window: usize) -> Arc<Mutex<Hub>> {
    let dir = journal::Dir::open(path).unwrap();
    let names = dir.scan().unwrap();
    let hub = Arc::new(Mutex::new(Hub { journal_dir: Some(dir), window, ..Hub::default() }));
    lock(&hub).me = Arc::downgrade(&hub);
    lock(&hub).recover(names);
    hub
}

fn line_in(room: &str, seq: u64) -> ToChild {
    ToChild::Message { room: room.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: format!("m{seq}"), ts: "2026-10-27T10:00:00.000Z".into(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() }
}

fn held_seqs(hub: &Hub, room: &str) -> Vec<u64> {
    let draining = hub.draining.get(room).into_iter().flatten().map(|(feed, _)| feed);
    hub.rooms.get(room).into_iter().chain(draining).flat_map(|feed| feed.unacked.iter().map(line_seq)).collect()
}

fn texts_of(hub: &Hub, room: &str) -> Vec<(u64, String)> {
    hub.rooms[room].unacked.iter().map(|line| match line {
        ToChild::Message { seq, text, .. } => (*seq, text.clone()),
        _ => unreachable!(),
    }).collect()
}

/// T1 (I1, ck1): the bridge is never told a position — an events-open `since` or a relay-ack —
/// past what the journal has synced.
#[test]
fn relay_ack_and_events_open_never_pass_the_journal_sync() {
    let f = fixture("b-sync-order", Some(TOKEN));
    let buffer = f.attach_buffer();
    *f.source.probe.lock().unwrap() = Some(Arc::downgrade(&f.state.hub));
    log_of(&f, ROOM, 1..=5);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("five", || message_seqs(&buffer).len() == 5);
    wait_until("a reopen from 5", || f.source.sinces.lock().unwrap().contains(&5));
    for seq in 1..=5 {
        ack(&f, ROOM, seq);
    }
    wait_until("the relay-ack", || f.source.acks.lock().unwrap().iter().any(|(_, _, seq)| *seq == 5));
    let seen = f.source.synced_at.lock().unwrap().clone();
    assert!(seen.iter().any(|(what, told, _)| *what == "open" && *told == 5), "premise: an open from 5 was probed: {seen:?}");
    assert!(seen.iter().any(|(what, told, _)| *what == "ack" && *told == 5), "premise: the ACK was probed: {seen:?}");
    for (what, told, synced) in &seen {
        assert!(told <= synced, "{what} told the bridge {told} with the journal synced only through {synced}: {seen:?}");
    }
}

/// T6 (I2, ck4): two instances of one code keep two journals, and recover apart.
#[test]
fn two_instances_of_one_code_recover_apart() {
    let (hub, path) = journal_hub("b-two-instances");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec!["Codex".into()], Some(100)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.forward(line_in(ROOM, 2));
        hub.ack(ROOM, 1, Some(100), Some("900000000000000001".into()));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.connect(ROOM, vec![], Some(200)).unwrap();
        for seq in 1..=3 {
            hub.forward(line_in(ROOM, seq));
        }
        hub.ack(ROOM, 2, Some(200), None);
    }
    assert_eq!(journal_names(&path), vec![journal::file_name(ROOM, 100), journal::file_name(ROOM, 200)]);
    // The app ends; the next launch finds both.
    let next = recovered_hub(&path, 0);
    let mut next = lock(&next);
    let batches: Vec<(Option<u64>, Vec<u64>, DisconnectReason)> =
        next.draining[ROOM].iter().map(|(feed, reason)| (feed.created_at, feed.unacked.iter().map(line_seq).collect(), *reason)).collect();
    assert_eq!(batches, vec![(Some(100), vec![2], DisconnectReason::Closed), (Some(200), vec![3], DisconnectReason::Ended)]);
    assert_eq!(next.resume_of(ROOM, Some(100)), Some(Resume { last_acked: 1, last_msg_id: Some("900000000000000001".into()) }));
    assert_eq!(next.resume_of(ROOM, Some(200)), Some(Resume { last_acked: 2, last_msg_id: None }));
    // An ACK and a close of one instance touch only its own.
    next.ack(ROOM, 3, Some(200), None);
    let id = next.draining[ROOM][1].0.close_id.clone();
    next.closed(ROOM, Some(200), id);
    assert_eq!(journal_names(&path), vec![journal::file_name(ROOM, 100)], "only instance 200's journal is done");
    assert_eq!(held_seqs(&next, ROOM), vec![2], "instance 100 still owes its line 2");
    assert_eq!(journal_of(&path, ROOM, 100).acked, 1);
}

/// T7 (I21, ck5, d18): a quit while Discord is offline leaves the held lines, the unread
/// count and the close on disk; the next launch says each once, and counts nothing twice.
#[test]
fn quit_offline_leaves_lines_loss_and_close_durable_and_relaunch_says_each_once() {
    let f = fixture("b-quit-offline", Some(TOKEN));
    let _first = f.attach_buffer();
    log_of(&f, ROOM, 1..=3);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 3));
    // Discord is unreachable: the child is gone, and the room has said two more lines the
    // relay has not read.
    lock(&f.state.hub).channel = None;
    f.source.room_seq.lock().unwrap().insert(ROOM.to_string(), 5);
    f.state.shutdown();

    let path = journal_path(&f);
    let on_disk = journal_of(&path, ROOM, CREATED);
    assert_eq!(on_disk.batches.len(), 1);
    let items: Vec<String> = on_disk.batches[0].items.iter().map(|item| format!("{item:?}")).collect();
    assert_eq!(on_disk.batches[0].items.len(), 4, "{items:?}");
    assert_eq!(on_disk.batches[0].items[3], journal::Item::Loss { seq: 4, n: 2, label: UNREAD_AT_QUIT.into(), through: Some(5) }, "the unread two, not the held three");
    assert_eq!(on_disk.batches[0].close.as_ref().map(|close| close.reason), Some(DisconnectReason::Closed));

    let next = relaunch(&f);
    let buffer = SharedBuf::default();
    lock(&next.hub).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || !of_kind(&buffer.lines(), "disconnect").is_empty());
    let lines = buffer.lines();
    let shape: Vec<String> = lines.iter().map(|line| format!("{}{}", line["t"].as_str().unwrap(), line["seq"].as_u64().map(|seq| seq.to_string()).unwrap_or_default())).collect();
    assert_eq!(shape, ["hello", "connect", "message1", "message2", "message3", "message4", "disconnect"]);
    assert_eq!(lines[1]["resume"], serde_json::json!({ "lastAcked": 0, "lastMsgId": null }), "a replay always carries resume");
    assert_eq!((lines[5]["kind"].as_str(), lines[5]["text"].as_str()), (Some("notice"), Some("2 lines were unread when Gyredeck quit")));
    assert_eq!(lines[2]["ts"], "2026-10-27T10:00:00.000Z", "ts is replayed as the bridge stamped it");
    assert_eq!(lines[6]["reason"], "closed");
    let id = lines[6]["id"].as_str().unwrap().to_string();
    on_child_event(&next.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 4, created_at: Some(CREATED), msg_id: Some("900000000000000004".into()) });
    on_child_event(&next.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: Some(id) });
    assert!(journal_names(&path).is_empty(), "every line, the loss and the close taken: the journal is gone");
}

/// T10 (I14, ck8, d19, Codex r7 finding 3, its repro with the assertion flipped): repeated
/// Disconnect/Connect while Discord takes nothing never holds more than the one budget.
#[test]
fn audit_repeated_disconnect_cycles_stay_inside_the_one_budget() {
    let mut hub = Hub { cap: 3, ..Hub::default() };
    for cycle in 0..4_u64 {
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in cycle * 3 + 1..=cycle * 3 + 3 {
            hub.forward(ToChild::Message { room: ROOM.into(), seq, sender: "Codex".into(), to: "everyone".into(), kind: "tell".into(), text: "x".into(), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() });
        }
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
    }
    assert!(hub.owed_in(ROOM) <= 3, "live and draining together: {}", hub.owed_in(ROOM));
    assert_eq!(hub.undelivered_messages().get(ROOM), Some(&3));
}

#[test]
fn a_connect_over_the_budget_starts_its_reader_paused() {
    let f = fixture("b-paused", Some(TOKEN));
    let _buffer = f.attach_buffer();
    lock(&f.state.hub).cap = 3;
    log_of(&f, ROOM, 1..=10);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the cap", || lock(&f.state.hub).owed_in(ROOM) == 3 && f.source.dropped.load(Ordering::SeqCst) == 1);
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    let opens = f.source.opens.lock().unwrap().len();
    f.state.connect(ROOM, APP_WORD).unwrap();
    thread::sleep(Duration::from_millis(800));
    assert_eq!(f.source.opens.lock().unwrap().len(), opens, "the second Connect's reader does not open while the code is over its budget");
    assert_eq!(lock(&f.state.hub).owed_in(ROOM), 3);
    ack(&f, ROOM, 3);
    closed(&f, ROOM);
    wait_until("the reader resumes once there is room", || f.source.opens.lock().unwrap().len() > opens);
}

/// T11 (I18, ck9): a replay of a large backlog to a child that is not reading holds
/// references, never the lines; then each line arrives once, in order, as it reads.
#[test]
fn attach_holds_references_not_lines() {
    let f = fixture("b-pull", Some(TOKEN));
    let held = 50_000_u64;
    {
        let mut hub = lock(&f.state.hub);
        hub.cap = held as usize + 1;
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=held {
            assert_eq!(hub.forward(ToChild::Message { room: ROOM.into(), seq, sender: "a".into(), to: "everyone".into(), kind: "tell".into(), text: "x".into(), ts: String::new(), sender_id: None, to_owner: false, yes_no: false, approval: None, withheld: false, files: Vec::new() }), Forwarded::Taken);
        }
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    }
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_end, write_end) = unsafe { (fs::File::from_raw_fd(fds[0]), fs::File::from_raw_fd(fds[1])) };
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(write_end)), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the writer blocked on the full pipe", || lock(&f.state.hub).channel.as_ref().is_some_and(|channel| channel.shared.writing_since.load(Ordering::SeqCst) != 0));
    {
        let hub = lock(&f.state.hub);
        let batches = hub.draining.values().map(Vec::len).sum::<usize>() + hub.rooms.len();
        assert!(hub.outbox.len() <= 2 + 2 * batches, "the outbox holds {} entries for {batches} batches", hub.outbox.len());
        assert!(hub.outbox.iter().all(|out| !matches!(out, Out::Control(ToChild::Message { .. }))), "no line is copied into the outbox");
    }
    let mut seqs = Vec::new();
    for line in BufReader::new(read_end).lines() {
        let line: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        if let Some(seq) = line["seq"].as_u64() {
            seqs.push(seq);
        }
        if line["t"] == "disconnect" {
            break;
        }
    }
    assert_eq!(seqs.len(), held as usize);
    assert!(seqs.iter().copied().eq(1..=held), "every line once, in order");
    lock(&f.state.hub).channel = None;
}

/// T12 (I20, I4, ck10, Codex r7 finding 2): the prefix the bridge dropped before the first
/// frame is said before it; pre-join history is not; a reconnect says gap and drop apart.
#[test]
fn the_dropped_prefix_is_said_before_the_first_line() {
    let mut hub = Hub::default();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 5, 0);
    hub.forward(line_in(ROOM, 6));
    assert_eq!(texts_of(&hub, ROOM), vec![(1, "5 lines the room dropped".into()), (6, "m6".into())]);
    hub.on_dropped(ROOM, 5, 0);
    assert_eq!(hub.rooms[ROOM].unacked.len(), 2, "the same watermark on the next open says nothing again");
}

#[test]
fn a_pre_join_prefix_is_not_said() {
    let mut hub = Hub::default();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 5, 5);
    hub.forward(line_in(ROOM, 6));
    assert_eq!(texts_of(&hub, ROOM), vec![(6, "m6".into())]);
}

#[test]
fn a_reconnect_says_the_unfollowed_gap_and_the_drop_apart() {
    let mut hub = Hub::default();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    for seq in 1..=3 {
        hub.forward(line_in(ROOM, seq));
    }
    hub.ack(ROOM, 3, Some(CREATED), None);
    hub.disconnect(ROOM, DisconnectReason::Disconnected);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 8, 6);
    hub.forward(line_in(ROOM, 9));
    assert_eq!(texts_of(&hub, ROOM), vec![(4, "3 lines went by unfollowed".into()), (7, "2 lines the room dropped".into()), (9, "m9".into())]);
}

/// Codex's Rust repro, adapted: the bridge's `event: dropped` frame comes first on the stream.
#[test]
fn audit_first_relay_frame_after_a_notice_cap_drop_reports_the_missing_prefix() {
    let f = fixture("b-dropped-frame", Some(TOKEN));
    let buffer = f.attach_buffer();
    let mut bytes = format!(": gyredeck mail room {ROOM} connected\n\nevent: dropped\ndata: {{\"droppedThroughSeq\":5,\"relayFrom\":0}}\n\n").into_bytes();
    bytes.extend(frames(ROOM, &[&mail(6, "gyredeck-room", "everyone", "notice", "n6")])[(": gyredeck mail room  connected\n\n".len() + ROOM.len())..].iter());
    f.source.streams.lock().unwrap().entry(ROOM.to_string()).or_default().push_back(bytes);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("six", || message_seqs(&buffer).contains(&6));
    let lines = buffer.lines();
    let said: Vec<(u64, String)> = of_kind(&lines, "message").iter().map(|m| (m["seq"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string())).collect();
    assert_eq!(said, vec![(1, "5 lines the room dropped".into()), (6, "n6".into())]);
}

/// T13 (I11, I12, ck11): a stale child changes no journal; ACKs out of order or twice keep the
/// watermark monotone; a close is matched by its id; the file goes only after the last close.
#[test]
fn stale_events_and_reordered_acks_leave_the_journal_monotone_and_deletion_last() {
    let f = fixture("b-epochs", Some(TOKEN));
    let _buffer = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=3 {
            hub.forward(line_in(ROOM, seq));
        }
    }
    let path = journal_path(&f);
    let file = path.join(journal::file_name(ROOM, CREATED));
    let before = fs::read(&file).unwrap();
    let stale = lock(&f.state.hub).epoch.wrapping_sub(1);
    on_child_event_from(&f.state.hub, f.owners.as_ref(), stale, FromChild::Posted { room: ROOM.into(), seq: 3, created_at: Some(CREATED), msg_id: Some("9".into()) });
    assert_eq!(fs::read(&file).unwrap(), before, "a stale child's ACK writes nothing");
    ack(&f, ROOM, 2);
    ack(&f, ROOM, 1);
    ack(&f, ROOM, 2);
    let acks = String::from_utf8(fs::read(&file).unwrap()).unwrap().lines().filter(|line| line.contains("\"t\":\"ack\"")).count();
    assert_eq!(acks, 1, "one ACK record: the late and repeated ones do not move the watermark");
    assert_eq!(journal_of(&path, ROOM, CREATED).acked, 2);
    lock(&f.state.hub).disconnect(ROOM, DisconnectReason::Closed);
    ack(&f, ROOM, 3);
    assert!(file.exists(), "every line taken, the close not yet: the journal stays");
    let id = pending_close(&f, ROOM);
    let at_close = fs::read(&file).unwrap();
    on_child_event_from(&f.state.hub, f.owners.as_ref(), stale, FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: id.clone() });
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: Some("0000000000000000".into()) });
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: None });
    assert_eq!(fs::read(&file).unwrap(), at_close, "a stale, a foreign or an id-less close writes nothing");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: id.clone() });
    assert!(!file.exists(), "the last close acknowledged: deleted");
    on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id });
    assert!(journal_names(&path).is_empty(), "a repeated close is a no-op");
}

/// T16 (d25): a journal that cannot be written takes nothing in, says so, and resumes.
#[test]
fn a_journal_write_error_stops_the_reader_and_is_shown() {
    let f = fixture("b-blocked", Some(TOKEN));
    let buffer = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
        assert_eq!(hub.forward(line_in(ROOM, 1)), Forwarded::Blocked);
        assert_eq!(hub.rooms[ROOM].last_seq, 0, "not taken in, so read again later");
        assert!(hub.rooms[ROOM].unacked.is_empty());
    }
    let status = f.state.status();
    assert_eq!(status.journal_errors.get(ROOM).map(|error| error.code.as_str()), Some(JOURNAL_BLOCKED));
    thread::sleep(Duration::from_millis(100));
    assert!(message_seqs(&buffer).is_empty(), "the child is handed nothing the journal does not hold");
    lock(&f.state.hub).rooms[ROOM].journal.as_ref().unwrap().fail_writes(false);
    assert_eq!(lock(&f.state.hub).forward(line_in(ROOM, 1)), Forwarded::Taken);
    assert!(f.state.status().journal_errors.is_empty());
    wait_until("the line", || message_seqs(&buffer) == vec![1]);
}

/// T17 (d26, Codex r1 finding 4): journals past the launch window stay names on disk —
/// never opened or read — and drain in order.
#[test]
fn journals_past_the_launch_window_stay_on_disk_and_drain_in_order() {
    let (hub, path) = journal_hub("b-window");
    {
        let mut hub = lock(&hub);
        hub.cap = 100;
        for at in 1..=5_u64 {
            hub.connect(ROOM, vec![], Some(at)).unwrap();
            for seq in 1..=3 {
                hub.forward(line_in(ROOM, seq));
            }
            hub.disconnect(ROOM, DisconnectReason::Closed);
        }
    }
    journal::tests::opened();
    let next = recovered_hub(&path, 4);
    let opened = journal::tests::opened();
    let mut next = lock(&next);
    // Each journal owes three lines and a close: four, the whole window.
    assert_eq!(opened, 1, "only the window's journals are opened and read at launch");
    assert_eq!(next.draining[ROOM].iter().map(|(feed, _)| feed.created_at).collect::<Vec<_>>(), vec![Some(1)]);
    assert_eq!(next.parked.iter().cloned().collect::<Vec<_>>(), (2..=5).map(|at| journal::file_name(ROOM, at)).collect::<Vec<_>>(), "the rest are names, oldest first");
    let mut most = 0;
    for at in 1..=5_u64 {
        most = most.max(next.owed(true).values().sum::<usize>());
        assert_eq!(next.draining[ROOM][0].0.created_at, Some(at), "oldest first");
        next.ack(ROOM, 3, Some(at), None);
        let id = next.draining[ROOM][0].0.close_id.clone();
        next.closed(ROOM, Some(at), id);
    }
    assert!(most <= 4 + 4, "never more loaded than the window plus one journal: {most}");
    assert!(next.draining.is_empty() && next.parked.is_empty());
    assert!(journal_names(&path).is_empty());
}

/// T18 (I21, Remove, C3): Remove says what it could not send, and deletes the journals.
#[test]
fn remove_deletes_the_journals_after_saying_what_was_not_relayed() {
    let f = fixture("b-remove", Some(TOKEN));
    let _buffer = f.attach_buffer();
    {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 41));
    }
    assert_eq!(journal_names(&journal_path(&f)).len(), 1, "premise: journalled");
    let status = f.state.remove(Some(APP_WORD)).unwrap();
    assert_eq!(status.dropped.get(ROOM), Some(&1));
    assert!(journal_names(&journal_path(&f)).is_empty());
}

/// The Rust half of every new wire field (v2 §7.5).
#[test]
fn every_new_wire_field_reads_and_writes_as_specified() {
    let connect = serde_json::to_value(ToChild::Connect { room: ROOM.into(), members: vec![], created_at: Some(1), resume: Some(Resume { last_acked: 4, last_msg_id: Some("900000000000000004".into()) }) }).unwrap();
    assert_eq!(connect["resume"], serde_json::json!({ "lastAcked": 4, "lastMsgId": "900000000000000004" }));
    let fresh = serde_json::to_value(ToChild::Connect { room: ROOM.into(), members: vec![], created_at: Some(1), resume: None }).unwrap();
    assert!(fresh["resume"].is_null());
    let disconnect = serde_json::to_value(ToChild::Disconnect { room: ROOM.into(), reason: DisconnectReason::Ended, id: "00ff00ff00ff00ff".into() }).unwrap();
    assert_eq!(disconnect, serde_json::json!({ "t": "disconnect", "room": ROOM, "reason": "ended", "id": "00ff00ff00ff00ff" }));
    let posted: FromChild = serde_json::from_str(r#"{"t":"posted","room":"sync-ab23","seq":3,"createdAt":1,"msgId":"900000000000000003"}"#).unwrap();
    assert!(matches!(posted, FromChild::Posted { msg_id: Some(ref id), .. } if id == "900000000000000003"));
    let dedupe: FromChild = serde_json::from_str(r#"{"t":"posted","room":"sync-ab23","seq":3,"createdAt":1,"msgId":null}"#).unwrap();
    assert!(matches!(dedupe, FromChild::Posted { msg_id: None, .. }));
    let closed: FromChild = serde_json::from_str(r#"{"t":"closed","room":"sync-ab23","createdAt":1,"id":"00ff00ff00ff00ff"}"#).unwrap();
    assert!(matches!(closed, FromChild::Closed { id: Some(ref id), .. } if id == "00ff00ff00ff00ff"));
    let unnamed: FromChild = serde_json::from_str(r#"{"t":"closed","room":"sync-ab23","createdAt":1,"id":null}"#).unwrap();
    assert!(matches!(unnamed, FromChild::Closed { id: None, .. }));
    let error: FromChild = serde_json::from_str(r#"{"t":"error","code":"readback_unavailable","message":"no history"}"#).unwrap();
    assert!(matches!(error, FromChild::Error { ref code, held: false, .. } if code == "readback_unavailable"));
    let held: FromChild = serde_json::from_str(r#"{"t":"error","code":"missing_permission","message":"m","room":"sync-ab23","held":true,"forumId":"F2"}"#).unwrap();
    assert!(matches!(held, FromChild::Error { room: Some(ref room), held: true, forum_id: Some(ref forum), .. } if room == ROOM && forum == "F2"));
    let unheld: FromChild = serde_json::from_str(r#"{"t":"unheld","room":"sync-ab23"}"#).unwrap();
    assert!(matches!(unheld, FromChild::Unheld { ref room } if room == ROOM));
    let dropped: WireDropped = serde_json::from_str(r#"{"droppedThroughSeq":5}"#).unwrap();
    assert_eq!((dropped.dropped_through_seq, dropped.relay_from), (5, 0));
    // A dedupe ACK with no id keeps the anchor an earlier one gave.
    let mut hub = Hub::default();
    hub.connect(ROOM, vec![], Some(1)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.forward(line_in(ROOM, 2));
    hub.ack(ROOM, 1, Some(1), Some("900000000000000001".into()));
    hub.ack(ROOM, 2, Some(1), None);
    assert_eq!(hub.resume_of(ROOM, Some(1)), Some(Resume { last_acked: 2, last_msg_id: Some("900000000000000001".into()) }));
}

/// T-IPC: the built connector (N's side, with the fake Discord in place of discord.js) and this
/// side's real `read_child`, through every new field: `connect.resume` on a replay, `posted.msgId`
/// journalled as the anchor, `disconnect.id` with `closed`/`ended`, and `closed.id` deleting the
/// journal.
#[test]
fn ipc_the_real_child_round_trips_every_new_field() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let bundle = root.join("adapters/discord/dist/gyredeck-discord.mjs");
    assert!(bundle.is_file(), "run `pnpm discord:build` first");
    let f = fixture("b-ipc", Some(TOKEN));
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    {
        // Held before any child runs, so the child meets them as a replay.
        let mut hub = lock(&f.state.hub);
        hub.forum_id = Some("F1".to_string());
        hub.connect(ROOM, vec!["Codex".into()], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.forward(line_in(ROOM, 2));
    }
    let mut process = Command::new(node())
        .arg(root.join("tests/discord/child.mjs"))
        .arg(&bundle)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (stdin, stdout) = (process.stdin.take().unwrap(), process.stdout.take().unwrap());
    let epoch = {
        let mut hub = lock(&f.state.hub);
        hub.epoch += 1;
        hub.epoch
    };
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(stdin)), BotToken::parse(TOKEN).unwrap(), f.dir.join("discord-state.json").display().to_string());
    let core = Arc::clone(&f.state.core);
    thread::spawn(move || read_child(stdout, &core, epoch));
    wait_until("ready", || lock(&f.state.hub).ready);
    // A roster the child must take without an error (#500): sent after `ready`, which would
    // clear an error said before it.
    lock(&f.state.hub).set_agents(ROOM, &roster_with(&[("agent-a1", "Codex")]));

    let anchor = || lock(&f.state.hub).resume_of(ROOM, Some(CREATED));
    wait_until("both posted, with their message id", || anchor().is_some_and(|resume| resume.last_acked == 2 && resume.last_msg_id.is_some()));
    let path = journal_path(&f);
    assert_eq!(journal_of(&path, ROOM, CREATED).last_msg_id, anchor().unwrap().last_msg_id, "the anchor is journalled");
    lock(&f.state.hub).disconnect(ROOM, DisconnectReason::Closed);
    wait_until("closed by id, so the journal goes", || !path.join(journal::file_name(ROOM, CREATED)).exists());

    {
        let mut hub = lock(&f.state.hub);
        hub.connect(OTHER, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(OTHER, 1));
        hub.disconnect(OTHER, DisconnectReason::Ended);
    }
    wait_until("an ended close, said and acknowledged", || journal_names(&path).is_empty());
    assert!(lock(&f.state.hub).draining.is_empty());
    assert!(lock(&f.state.hub).error.is_none(), "{:?}", lock(&f.state.hub).error);
    lock(&f.state.hub).channel = None;
    let _ = process.kill();
    let _ = process.wait();
}

// ── round 2: the deep audit's Hub findings ──

/// The relay-ack half of I1 on its own: lines read on a stream that stays open are synced
/// before Discord's ACK of them is told to the bridge, with no reopen to sync them first.
#[test]
fn a_relay_ack_on_an_open_stream_waits_for_the_journal_sync() {
    let f = fixture("r2-ack-sync", Some(TOKEN));
    let buffer = f.attach_buffer();
    *f.source.probe.lock().unwrap() = Some(Arc::downgrade(&f.state.hub));
    f.source.hold.store(true, Ordering::SeqCst);
    f.stream(ROOM, &(1..=5).map(|seq| mail(seq, "peer-a", "everyone", "tell", &format!("m{seq}"))).collect::<Vec<_>>());
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("five", || message_seqs(&buffer).len() == 5);
    for seq in 1..=5 {
        ack(&f, ROOM, seq);
    }
    wait_until("the relay-ack", || f.source.acks.lock().unwrap().iter().any(|(_, _, seq)| *seq == 5));
    let seen = f.source.synced_at.lock().unwrap().clone();
    assert_eq!(seen.iter().filter(|(what, ..)| *what == "open").count(), 1, "premise: one open, before any line was journalled: {seen:?}");
    for (what, told, synced) in seen.iter().filter(|(what, ..)| *what == "ack") {
        assert!(told <= synced, "{what} told the bridge {told} with the journal synced only through {synced}");
    }
}

/// #377: a relay taken out while its stream is open is let go once, as Disconnected, and keeps
/// its place to resume from; no second end wipes it.
#[test]
fn a_relay_taken_out_while_its_stream_is_open_keeps_its_place_to_resume_from() {
    let f = fixture("removed-open", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.source.hold.store(true, Ordering::SeqCst);
    f.stream(ROOM, &(1..=3).map(|seq| mail(seq, "peer-a", "everyone", "tell", &format!("m{seq}"))).collect::<Vec<_>>());
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three", || message_seqs(&buffer).len() == 3);
    f.source.removed.lock().unwrap().insert(ROOM.to_string());
    ack(&f, ROOM, 3);
    wait_until("the removed relay let go", || !closed_rooms(&buffer).is_empty());
    thread::sleep(Duration::from_millis(300));
    assert_eq!(closed_rooms(&buffer), vec![(ROOM.into(), "disconnected".into())]);
    assert!(f.state.status().connected_rooms.is_empty());
    assert!(lock(&f.state.hub).resume.contains_key(ROOM), "a live room keeps its place to resume from");
}

/// Finding 9: the bridge's join point moves no seq past what the journal holds.
#[test]
fn a_pre_join_floor_moves_no_seq_past_the_journal() {
    let (hub, _path) = journal_hub("r2-floor");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 0, 5);
    let written = hub.rooms[ROOM].journal.as_ref().unwrap().written_through();
    assert!(hub.rooms[ROOM].last_seq <= written, "the next open's since ({}) is past the journal ({written})", hub.rooms[ROOM].last_seq);
    hub.forward(line_in(ROOM, 5));
    hub.forward(line_in(ROOM, 6));
    hub.forward(line_in(ROOM, 9));
    assert_eq!(texts_of(&hub, ROOM), vec![(6, "m6".into()), (7, "2 lines went by unfollowed".into()), (9, "m9".into())], "pre-join history is not said; a later jump is");
}

/// Finding 10: Remove deletes a journal recovery refused, too.
#[test]
fn remove_deletes_a_journal_refused_as_corrupt() {
    let f = fixture("r2-remove-corrupt", Some(TOKEN));
    let path = journal_path(&f);
    let name = journal::file_name(ROOM, CREATED);
    fs::write(path.join(&name), b"{\"t\":\"open\"}\ngarbage\n").unwrap();
    let next = relaunch(&f);
    assert!(next.status().journal_errors.contains_key(&name), "premise: refused at launch");
    assert!(path.join(&name).exists());
    next.remove(Some(APP_WORD)).unwrap();
    assert!(!path.join(&name).exists(), "Remove deletes it");
    assert!(next.status().journal_errors.is_empty());
}

/// AUDIT-C, the Hub's half: a `posted` with no id journals no id.
#[test]
fn a_dedupe_posted_never_moves_the_journalled_anchor() {
    let (hub, path) = journal_hub("r2-anchor");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    for seq in 1..=3 {
        hub.forward(line_in(ROOM, seq));
    }
    hub.ack(ROOM, 1, Some(CREATED), Some("900000000000000001".into()));
    hub.ack(ROOM, 2, Some(CREATED), None);
    let on_disk = journal_of(&path, ROOM, CREATED);
    assert_eq!((on_disk.acked, on_disk.anchor_seq, on_disk.last_msg_id.as_deref()), (2, 1, Some("900000000000000001")));
    hub.ack(ROOM, 3, Some(CREATED), Some("900000000000000003".into()));
    assert_eq!(journal_of(&path, ROOM, CREATED).anchor_seq, 3);
}

/// Codex's re-check probe (audit_r3): a gap said at one reconnect is not said again at the next.
#[test]
fn audit_r3_two_reconnects_do_not_count_the_same_gap_twice() {
    let mut hub = Hub::default();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    for seq in 1..=3 {
        hub.forward(line_in(ROOM, seq));
    }
    hub.ack(ROOM, 3, Some(CREATED), None);
    hub.disconnect(ROOM, DisconnectReason::Disconnected);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 0, 6);
    hub.disconnect(ROOM, DisconnectReason::Disconnected);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.on_dropped(ROOM, 0, 9);
    hub.forward(line_in(ROOM, 10));
    let said: Vec<(u64, String)> = held_seqs_texts(&hub);
    assert_eq!(said, vec![(4, "3 lines went by unfollowed".to_string()), (7, "3 lines went by unfollowed".to_string()), (10, "m10".to_string())], "{said:?}");
    assert_eq!(hub.rooms[ROOM].last_seq, 10, "the open's since stays the last seq journalled");
    // A quit now counts from the same point: nothing at or below 10 again.
    hub.lose_unread(ROOM, Some(12));
    assert_eq!(held_seqs_texts(&hub).last().cloned(), Some((11, "2 lines were unread when Gyredeck quit".to_string())));
}

fn held_seqs_texts(hub: &Hub) -> Vec<(u64, String)> {
    let draining = hub.draining.get(ROOM).into_iter().flatten().map(|(feed, _)| feed);
    hub.rooms.get(ROOM).into_iter().chain(draining).flat_map(|feed| feed.unacked.iter()).map(|line| match line {
        ToChild::Message { seq, text, .. } => (*seq, text.clone()),
        _ => unreachable!(),
    }).collect::<std::collections::BTreeMap<_, _>>().into_iter().collect()
}

// ── r2: Codex's independent pass, ported ──

/// Codex r1 finding 1: empty Disconnect/Connect cycles while Discord is down stay bounded.
#[test]
fn auditor_empty_reconnects_stay_within_disk_and_memory_budget() {
    let (hub, path) = journal_hub("auditor-empty-cycles");
    {
        let mut hub = lock(&hub);
        hub.cap = 3;
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        assert!(hub.disconnect(ROOM, DisconnectReason::Disconnected));
        for _ in 0..1000 {
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            assert!(hub.disconnect(ROOM, DisconnectReason::Disconnected));
        }
        let batches = hub.draining.get(ROOM).map_or(0, Vec::len);
        let bytes = fs::metadata(path.join(journal::file_name(ROOM, CREATED))).unwrap().len();
        assert!(batches <= 3, "empty close intents accumulate without using the line budget: {batches} batches, {bytes} journal bytes");
        // The meaning is kept: the one owed close still closes the post, and a reconnect that
        // has something to say gets its own.
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 2));
        assert!(hub.disconnect(ROOM, DisconnectReason::Disconnected));
        assert_eq!(hub.draining[ROOM].len(), 2);
        hub.ack(ROOM, 2, Some(CREATED), None);
        for _ in 0..2 {
            let id = hub.draining[ROOM][0].0.close_id.clone();
            hub.closed(ROOM, Some(CREATED), id);
        }
        assert!(hub.draining.is_empty());
    }
    assert!(journal_names(&path).is_empty(), "every close acknowledged: the journal goes");
}

/// The same cycles from a fresh room, with nothing ever said, stay bounded too.
#[test]
fn auditor_empty_reconnects_from_nothing_stay_bounded() {
    let (hub, path) = journal_hub("auditor-empty-cycles-bare");
    let mut hub = lock(&hub);
    for _ in 0..1000 {
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        assert!(hub.disconnect(ROOM, DisconnectReason::Disconnected));
    }
    assert_eq!(hub.draining.get(ROOM).map_or(0, Vec::len), 1);
    assert!(fs::metadata(path.join(journal::file_name(ROOM, CREATED))).unwrap().len() < 4096);
}

/// Codex r1 finding 2: a quit whose roster query fails records a loss that never claims a
/// complete count — "at least" the bridge's last answer, or unknown.
#[test]
fn auditor_quit_records_unread_loss_when_roster_query_fails() {
    let f = fixture("auditor-quit-roster-fails", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    lock(&f.state.hub).channel = None;
    f.source.room_seq.lock().unwrap().insert(ROOM.to_string(), 5);
    f.source.roster_fails.store(true, Ordering::SeqCst);
    f.state.shutdown();
    let on_disk = journal_of(&journal_path(&f), ROOM, CREATED);
    let losses: Vec<&journal::Item> = on_disk.batches.iter().flat_map(|b| &b.items).filter(|item| matches!(item, journal::Item::Loss { .. })).collect();
    assert_eq!(losses, vec![&journal::Item::Loss { seq: 1, n: 0, label: UNREAD_AT_QUIT_UNKNOWN.into(), through: None }], "no count was ever known: said as unknown, not dropped");
}

#[test]
fn a_quit_whose_roster_fails_counts_at_least_the_bridges_last_answer() {
    let f = fixture("quit-roster-at-least", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.source.room_seq.lock().unwrap().insert(ROOM.to_string(), 5);
    f.state.connect(ROOM, APP_WORD).unwrap();
    lock(&f.state.hub).channel = None;
    f.source.roster_fails.store(true, Ordering::SeqCst);
    f.state.shutdown();
    let on_disk = journal_of(&journal_path(&f), ROOM, CREATED);
    let item = on_disk.batches.iter().flat_map(|b| &b.items).find(|item| matches!(item, journal::Item::Loss { .. })).cloned();
    assert_eq!(item, Some(journal::Item::Loss { seq: 1, n: 5, label: UNREAD_AT_QUIT_AT_LEAST.into(), through: Some(5) }));
    assert_eq!(loss_text(5, UNREAD_AT_QUIT_AT_LEAST), "At least 5 lines were unread when Gyredeck quit; the bridge could not say how many more");
    // Relaunched onto the same instance, the next line is not a second gap over 1–5 (#199 r9).
    let path = journal_path(&f);
    let (next, _) = launch_wire(&path, Moment::Launch).unwrap();
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    assert_eq!(hub.forward(line_in(ROOM, 6)), Forwarded::Taken);
    let notices: Vec<String> = records_in(&path).iter()
        .filter(|record| record["t"] == "line" && record["kind"] == "notice")
        .filter_map(|record| record["text"].as_str().map(str::to_string)).collect();
    assert!(notices.is_empty(), "the lines the loss already counted were counted again: {notices:?}");
}

/// A loss the journal cannot write is not handed on until it is in (r6: nothing leaves before
/// its record); it waits, pending, and the refusal is shown.
#[test]
fn a_quit_loss_the_journal_cannot_write_waits_and_is_shown() {
    let (hub, _path) = journal_hub("quit-loss-blocked");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
    hub.lose_unread(ROOM, Some(4));
    assert_eq!(held_seqs(&hub, ROOM), vec![1], "not handed on before it is durable");
    assert_eq!(hub.pending.len(), 1);
    assert_eq!(hub.journal_errors.get(ROOM).map(|error| error.code.as_str()), Some(JOURNAL_BLOCKED));
    hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(false);
    hub.flush_pending();
    assert_eq!(held_seqs(&hub, ROOM), vec![1, 2], "handed on once it is in");
}

// ── r3: Codex's second pass ──

/// Codex r2 finding 1: journals that owe only their close take room in the window too.
#[test]
fn auditor_close_only_journals_obey_the_launch_window() {
    let (hub, path) = journal_hub("auditor-close-only");
    {
        let mut hub = lock(&hub);
        for at in 1..=100_u64 {
            hub.connect(ROOM, vec![], Some(at)).unwrap();
            assert!(hub.disconnect(ROOM, DisconnectReason::Closed));
        }
    }
    assert_eq!(journal_names(&path).len(), 100, "premise: a hundred journals, each Open + Close");
    journal::tests::opened();
    let next = recovered_hub(&path, 3);
    let opened = journal::tests::opened();
    let mut next = lock(&next);
    let loaded = next.draining.get(ROOM).map_or(0, Vec::len);
    assert!(opened <= 3 && loaded <= 3, "opened {opened}, loaded {loaded}, with a window of 3");
    assert_eq!(next.parked.len(), 100 - loaded);
    let mut order = Vec::new();
    while let Some((feed, _)) = next.draining.get(ROOM).and_then(|batches| batches.first()) {
        let (at, id) = (feed.created_at, feed.close_id.clone());
        order.push(at.unwrap());
        assert!(next.draining[ROOM].len() <= 3, "never more than the window loaded");
        next.closed(ROOM, at, id);
    }
    assert_eq!(order, (1..=100).collect::<Vec<_>>(), "every one drained, oldest first");
    assert!(next.parked.is_empty() && journal_names(&path).is_empty());
}

fn quit_with_failing_loss_write(name: &str, failures: Option<u32>) -> Fixture {
    let f = fixture(name, Some(TOKEN));
    let _buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 journalled", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    lock(&f.state.hub).channel = None;
    f.source.room_seq.lock().unwrap().insert(ROOM.to_string(), 4);
    {
        let hub = lock(&f.state.hub);
        let file = hub.rooms[ROOM].journal.as_ref().unwrap();
        match failures {
            Some(count) => file.fail_next(count),
            None => file.fail_writes(true),
        }
    }
    f.state.shutdown();
    f
}

fn losses_in(parsed: &journal::Parsed) -> Vec<journal::Item> {
    parsed.batches.iter().flat_map(|batch| batch.items.iter()).filter(|item| matches!(item, journal::Item::Loss { .. })).cloned().collect()
}

/// Codex r2 finding 2, transient: a refused loss write that lands on a retry within the quit
/// leaves exactly one loss record, and no fallback.
#[test]
fn a_loss_write_refused_once_at_quit_lands_once_on_retry() {
    let f = quit_with_failing_loss_write("loss-transient", Some(1));
    let path = journal_path(&f);
    let on_disk = journal_of(&path, ROOM, CREATED);
    assert_eq!(losses_in(&on_disk), vec![journal::Item::Loss { seq: 2, n: 3, label: UNREAD_AT_QUIT.into(), through: Some(4) }]);
    assert_eq!(on_disk.batches[0].close.as_ref().map(|close| close.reason), Some(DisconnectReason::Closed));
    assert_eq!(journal_names(&path), vec![journal::file_name(ROOM, CREATED)], "no fallback file");
}

/// Codex r2 finding 2: a loss the journal refuses through the whole quit survives in the
/// fallback file, and the next launch says it once, before the close.
#[test]
fn auditor_failed_loss_write_stays_accounted_after_offline_quit() {
    let f = quit_with_failing_loss_write("loss-fallback", None);
    let path = journal_path(&f);
    assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: the journal refused it, the fallback holds it");
    assert!(losses_in(&journal_of(&path, ROOM, CREATED)).is_empty(), "premise: not in the journal");

    let next = relaunch(&f);
    let buffer = SharedBuf::default();
    lock(&next.hub).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || !of_kind(&buffer.lines(), "disconnect").is_empty());
    let lines = buffer.lines();
    let said: Vec<(u64, String)> = of_kind(&lines, "message").iter().map(|m| (m["seq"].as_u64().unwrap(), m["text"].as_str().unwrap().to_string())).collect();
    assert_eq!(said, vec![(1, "m1".to_string()), (2, "3 lines were unread when Gyredeck quit".to_string())], "the loss is said once, after the held line");
    assert_eq!(losses_in(&journal_of(&path, ROOM, CREATED)).len(), 1, "now in the journal");
    assert!(!path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "and the fallback is gone");
    let id = of_kind(&lines, "disconnect")[0]["id"].as_str().unwrap().to_string();
    on_child_event(&next.hub, f.owners.as_ref(), FromChild::Posted { room: ROOM.into(), seq: 2, created_at: Some(CREATED), msg_id: None });
    on_child_event(&next.hub, f.owners.as_ref(), FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: Some(id) });
    assert!(journal_names(&path).is_empty());
}

/// The loss refused through every try, the disk taking writes again right after: the close
/// queued behind it lands after it, so the journal holds loss then close, each once.
#[test]
fn a_loss_refused_through_every_try_still_comes_before_the_close() {
    let f = quit_with_failing_loss_write("loss-then-close", Some(QUIT_LOSS_TRIES));
    let path = journal_path(&f);
    assert_eq!(record_kinds(&path), ["open", "line", "loss", "close"], "loss, then close");
    assert!(!path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "landed, so the fallback went");
    let next = relaunch(&f);
    assert_eq!(held_seqs(&lock(&next.hub), ROOM), vec![1, 2]);
}

// ── r4: Codex's third pass, ported ──

/// Codex r3 finding 1: an acknowledged earlier close never lets recovery delete the journal
/// before its quit's loss is merged; the loss is said, then closed, then the journal goes.
#[test]
fn auditor_fallback_survives_an_acked_earlier_close() {
    let (hub, path) = journal_hub("audit-fallback-after-closeack");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.disconnect(ROOM, DisconnectReason::Closed);
        let old_id = hub.draining[ROOM][0].0.close_id.clone();
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.closed(ROOM, Some(CREATED), old_id);
        assert!(hub.draining.is_empty());
        hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
        hub.lose_unread(ROOM, Some(1));
        hub.disconnect(ROOM, DisconnectReason::Closed);
    }
    assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists());
    let next = recovered_hub(&path, 3);
    let mut next = lock(&next);
    assert_eq!(held_seqs(&next, ROOM), vec![1], "an acknowledged old close must not cause recovery to delete the journal before merging its fallback");
    assert!(!path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "merged and synced, so the fallback goes");
    assert_eq!(next.draining[ROOM][0].1, DisconnectReason::Ended);
    next.ack(ROOM, 1, Some(CREATED), None);
    assert!(path.join(journal::file_name(ROOM, CREATED)).exists(), "the loss taken, its close not yet: kept");
    let id = next.draining[ROOM][0].0.close_id.clone();
    next.closed(ROOM, Some(CREATED), id);
    assert!(journal_names(&path).is_empty());
}

/// Codex r3 finding 2: a clamped ACK never pairs a later line's id with an earlier seq.
#[test]
fn auditor_ack_clamp_keeps_the_message_id_paired_with_its_seq() {
    let (hub, path) = journal_hub("audit-ack-clamp-anchor");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.ack(ROOM, 1, Some(CREATED), Some("900000000000000001".into()));
    let file = hub.rooms[ROOM].journal.as_ref().unwrap().clone();
    file.fail_writes(true);
    hub.lose_unread(ROOM, Some(2));
    file.fail_writes(false);
    hub.ack(ROOM, 2, Some(CREATED), Some("900000000000000002".into()));
    let parsed = journal_of(&path, ROOM, CREATED);
    assert_eq!((parsed.anchor_seq, parsed.last_msg_id.as_deref()), (1, Some("900000000000000001")), "the journal must not pair a line-2 Discord id with its clamped line-1 ACK");
}

/// Codex r3 finding 3: a corrupt fallback is refused and shown, its instance neither replayed
/// nor closed, its bytes left as they are; another instance goes on.
#[test]
fn auditor_corrupt_loss_fallback_is_refused_and_shown() {
    let (hub, path) = journal_hub("audit-corrupt-loss-fallback");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
        hub.lose_unread(ROOM, Some(1));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.connect(OTHER, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(OTHER, 1));
    }
    let fallback = path.join(format!("{ROOM}@{CREATED}.loss"));
    assert!(fallback.exists());
    fs::write(&fallback, b"broken loss record\n").unwrap();
    let journal_before = fs::read(path.join(journal::file_name(ROOM, CREATED))).unwrap();
    let next = recovered_hub(&path, 10);
    let next = lock(&next);
    assert!(!next.journal_errors.is_empty(), "a malformed fallback must not silently turn an owed loss into an ordinary close");
    assert_eq!(next.journal_errors.values().filter(|error| error.code == JOURNAL_CORRUPT).count(), 2, "{:?}", next.journal_errors);
    assert!(fallback.exists(), "a corrupt fallback stays for inspection");
    assert_eq!(fs::read(&fallback).unwrap(), b"broken loss record\n");
    assert_eq!(fs::read(path.join(journal::file_name(ROOM, CREATED))).unwrap(), journal_before, "no close was written");
    assert!(!next.draining.contains_key(ROOM), "the instance is held, not replayed");
    assert_eq!(held_seqs(&next, OTHER), vec![1], "another instance goes on");
}

/// A fallback whose journal is gone is named, never silently left.
#[test]
fn an_orphan_loss_fallback_is_shown() {
    let f = fixture("orphan-loss", Some(TOKEN));
    let path = journal_path(&f);
    fs::write(path.join(format!("{ROOM}@{CREATED}.loss")), b"{}\n").unwrap();
    let next = relaunch(&f);
    assert!(next.status().journal_errors.contains_key(&format!("{ROOM}@{CREATED}.loss")));
    next.remove(Some(APP_WORD)).unwrap();
    assert!(journal_names(&path).is_empty(), "Remove deletes it");
}

/// A fallback whose loss is already in the journal (a merge that crashed before the unlink)
/// is the same loss, dropped; the same seq with other content is corruption, refused.
#[test]
fn a_fallback_already_merged_is_dropped_and_a_conflicting_one_refused() {
    for (text, refused) in [(UNREAD_AT_QUIT, false), ("something else", true)] {
        let (hub, path) = journal_hub(if refused { "loss-conflict" } else { "loss-merged" });
        {
            let mut hub = lock(&hub);
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            hub.forward(line_in(ROOM, 1));
            hub.lose_unread(ROOM, Some(4));
        }
        // As the quit wrote it: a loss of seqs 2–4 says it reaches 4 (#199 r9).
        let record = serde_json::json!({ "t": "loss", "seq": 2, "n": 3, "label": text, "through": 4 }).to_string() + "\n";
        fs::write(path.join(format!("{ROOM}@{CREATED}.loss")), &record).unwrap();
        let next = recovered_hub(&path, 10);
        let next = lock(&next);
        if refused {
            assert!(next.journal_errors.values().any(|error| error.code == JOURNAL_CORRUPT), "{:?}", next.journal_errors);
            assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "kept as evidence");
            assert!(!next.draining.contains_key(ROOM));
        } else {
            assert_eq!(held_seqs(&next, ROOM), vec![1, 2], "said once");
            assert!(!path.join(format!("{ROOM}@{CREATED}.loss")).exists());
        }
    }
}

/// A symlink at the fallback's name is refused and kept, its target untouched, other rooms
/// go on.
#[test]
fn a_symlinked_loss_fallback_is_refused_and_kept() {
    let (hub, path) = journal_hub("loss-symlink");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.connect(OTHER, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(OTHER, 1));
    }
    let target = path.parent().unwrap().join("target");
    fs::write(&target, b"{\"t\":\"loss\",\"seq\":2,\"n\":1,\"label\":\"x\"}\n").unwrap();
    std::os::unix::fs::symlink(&target, path.join(format!("{ROOM}@{CREATED}.loss"))).unwrap();
    let next = recovered_hub(&path, 10);
    let next = lock(&next);
    assert!(next.journal_errors.values().any(|error| error.code == JOURNAL_CORRUPT && error.message.contains(".loss")), "{:?}", next.journal_errors);
    assert!(fs::symlink_metadata(path.join(format!("{ROOM}@{CREATED}.loss"))).unwrap().file_type().is_symlink());
    assert!(!next.draining.contains_key(ROOM));
    assert_eq!(held_seqs(&next, OTHER), vec![1]);
}

/// A disk that refuses the journal and the fallback both: the loss is not claimed recorded;
/// it is shown, and said only while this child runs (the stated d18/I21 limit).
#[test]
fn a_loss_both_writes_refuse_is_never_reported_as_recorded() {
    let (hub, path) = journal_hub("loss-both-refused");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
    journal::tests::set_fail_loss_write(true);
    hub.lose_unread(ROOM, Some(4));
    journal::tests::set_fail_loss_write(false);
    assert_eq!(hub.journal_errors.get(ROOM).map(|error| error.code.as_str()), Some(JOURNAL_BLOCKED));
    assert_eq!(held_seqs(&hub, ROOM), vec![1], "not recorded anywhere, so not said: the stated limit");
    assert!(!path.join(format!("{ROOM}@{CREATED}.loss")).exists());
}

// ── r5: Codex's fourth pass ──

fn journal_with_fallback(name: &str) -> PathBuf {
    let (hub, path) = journal_hub(name);
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.rooms[ROOM].journal.as_ref().unwrap().fail_writes(true);
    hub.lose_unread(ROOM, Some(4));
    hub.disconnect(ROOM, DisconnectReason::Closed);
    path
}

fn record_kinds(path: &Path) -> Vec<String> {
    String::from_utf8(fs::read(path.join(journal::file_name(ROOM, CREATED))).unwrap()).unwrap().lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["t"].as_str().unwrap().to_string()).collect()
}

/// Codex r4: the merge refused once, the next write fine, then a relaunch: the loss is said
/// before the close, each once.
#[test]
fn auditor_a_merge_refused_once_never_journals_the_close_before_the_loss() {
    let path = journal_with_fallback("merge-refused-once");
    {
        journal::tests::fail_appends(1);
        let next = recovered_hub(&path, 10);
        let next = lock(&next);
        assert_eq!(held_seqs(&next, ROOM), vec![1], "the loss is not handed on before it is in");
        assert!(!next.pending.is_empty(), "premise: the merge was refused");
        assert_eq!(record_kinds(&path), ["open", "line"], "nothing journalled after the refused loss: no close ahead of it");
        assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists());
    }
    let again = recovered_hub(&path, 10);
    let again = lock(&again);
    assert_eq!(held_seqs(&again, ROOM), vec![1, 2]);
    assert_eq!(record_kinds(&path), ["open", "line", "loss", "close"], "loss, then close, each once");
    assert!(again.pending.is_empty());
}

/// The same within one life: the held loss lands at the next write, ACK and close after it,
/// and only then is the child told to close.
#[test]
fn a_held_loss_lands_before_its_close_is_written_or_sent() {
    let path = journal_with_fallback("merge-lands-later");
    journal::tests::fail_appends(1);
    let next = recovered_hub(&path, 10);
    let buffer = SharedBuf::default();
    lock(&next).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    // attach tried the merge again, and it landed: the loss, then the close.
    wait_until("the replay", || message_seqs(&buffer) == vec![1, 2]);
    wait_until("the close", || !of_kind(&buffer.lines(), "disconnect").is_empty());
    assert_eq!(record_kinds(&path), ["open", "line", "loss", "close"]);
    let id = of_kind(&buffer.lines(), "disconnect")[0]["id"].as_str().unwrap().to_string();
    {
        let mut hub = lock(&next);
        hub.ack(ROOM, 2, Some(CREATED), None);
        hub.closed(ROOM, Some(CREATED), Some(id));
    }
    assert!(journal_names(&path).is_empty());
}

/// Held for as long as the journal refuses: no close journalled, none sent, the refusal shown.
#[test]
fn a_loss_the_journal_keeps_refusing_holds_its_close() {
    let path = journal_with_fallback("merge-refused-long");
    journal::tests::fail_appends(100);
    let next = recovered_hub(&path, 10);
    let buffer = SharedBuf::default();
    lock(&next).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || message_seqs(&buffer) == vec![1]);
    thread::sleep(Duration::from_millis(200));
    journal::tests::fail_appends(0);
    assert!(of_kind(&buffer.lines(), "disconnect").is_empty(), "no close is sent while the loss is not in the journal");
    assert_eq!(record_kinds(&path), ["open", "line"]);
    assert_eq!(lock(&next).journal_errors.get(ROOM).map(|error| error.code.as_str()), Some(JOURNAL_BLOCKED));
}

/// Self-audit: a held loss cannot be taken by Discord before the journal has it, since it is
/// not handed on; an ACK that names it early is clamped to what was handed and carries no id,
/// and the loss is still said once, after the launch that lands it.
#[test]
fn a_held_loss_discord_already_took_is_not_said_again() {
    let path = journal_with_fallback("merge-acked-first");
    journal::tests::fail_appends(1);
    let next = recovered_hub(&path, 10);
    {
        let mut hub = lock(&next);
        assert!(!hub.pending.is_empty(), "premise: held");
        assert_eq!(held_seqs(&hub, ROOM), vec![1], "the loss is not handed on");
        hub.ack(ROOM, 2, Some(CREATED), Some("900000000000000002".into()));
    }
    let kinds = record_kinds(&path);
    assert_eq!(kinds, ["open", "line", "loss", "close", "ack"], "{kinds:?}");
    let parsed = journal_of(&path, ROOM, CREATED);
    assert_eq!((parsed.acked, parsed.last_msg_id), (1, None), "the early ACK is line 1's, without line 2's id");
    let again = recovered_hub(&path, 10);
    assert_eq!(held_seqs(&lock(&again), ROOM), vec![2], "the loss, once");
}

// ── r6: no effect leaves the process before the record that authorises it ──

/// A Hub whose child channel has no writer: what would leave the process stays in the outbox
/// to be counted.
fn quiet_hub(name: &str) -> (Arc<Mutex<Hub>>, PathBuf) {
    let (hub, path) = journal_hub(name);
    lock(&hub).channel = Some(ChildChannel::new(Box::new(std::io::sink())));
    (hub, path)
}

fn quiet_recovered(path: &Path) -> Arc<Mutex<Hub>> {
    let dir = journal::Dir::open(path).unwrap();
    let names = dir.scan().unwrap();
    let hub = Arc::new(Mutex::new(Hub { journal_dir: Some(dir), window: 10, ..Hub::default() }));
    lock(&hub).me = Arc::downgrade(&hub);
    lock(&hub).channel = Some(ChildChannel::new(Box::new(std::io::sink())));
    lock(&hub).recover(names);
    hub
}

fn disconnects_sent(hub: &Hub) -> Vec<String> {
    hub.outbox.iter().filter_map(|out| match out {
        Out::Control(ToChild::Disconnect { id, .. }) => Some(id.clone()),
        _ => None,
    }).collect()
}

fn connects_sent(hub: &Hub) -> usize {
    hub.outbox.iter().filter(|out| matches!(out, Out::Control(ToChild::Connect { .. }))).count()
}

fn kinds_or_none(path: &Path) -> Vec<String> {
    if path.join(journal::file_name(ROOM, CREATED)).exists() { record_kinds(path) } else { Vec::new() }
}

fn close_ids_in(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path.join(journal::file_name(ROOM, CREATED))).unwrap_or_default();
    text.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).filter(|record| record["t"] == "close").map(|record| record["id"].as_str().unwrap().to_string()).collect()
}

/// Codex r5: the Close write refused once. Nothing is sent until it is in; the retry writes
/// the same id; the child is told once; a relaunch closes with that same id.
#[test]
fn auditor_a_close_write_refused_once_sends_nothing_and_keeps_its_id() {
    let (hub, path) = quiet_hub("close-refused-once");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    journal::tests::fail_appends(1);
    hub.disconnect(ROOM, DisconnectReason::Closed);
    let minted = hub.draining[ROOM][0].0.close_id.clone().unwrap();
    assert!(disconnects_sent(&hub).is_empty(), "no close to the child before its record");
    assert!(close_ids_in(&path).is_empty());
    hub.flush_pending();
    assert_eq!(close_ids_in(&path), vec![minted.clone()], "the retry writes the same id");
    assert_eq!(disconnects_sent(&hub), vec![minted.clone()], "and only then is the child told, once");
    drop(hub);
    let next = quiet_recovered(&path);
    let next = lock(&next);
    assert_eq!(next.draining[ROOM][0].0.close_id.as_deref(), Some(minted.as_str()), "a relaunch closes with the same id");
    assert_eq!(close_ids_in(&path), vec![minted], "no second close minted");
}

/// The same crash before any retry: nothing was sent, so the relaunch's one close is the only.
#[test]
fn a_close_refused_then_a_crash_closes_once_at_the_next_launch() {
    let (hub, path) = quiet_hub("close-refused-crash");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        journal::tests::fail_appends(1);
        hub.disconnect(ROOM, DisconnectReason::Closed);
        assert!(disconnects_sent(&hub).is_empty());
    }
    let next = quiet_recovered(&path);
    let next = lock(&next);
    assert_eq!(close_ids_in(&path).len(), 1);
    assert_eq!(disconnects_sent(&next), close_ids_in(&path), "one close, said once");
}

/// How a site's write is refused: the append fails whole, or writes half its record and then
/// fails as a full disk does (ENOSPC).
#[derive(Clone, Copy, Debug)]
enum Fault {
    Append,
    Short,
}

fn fault(mode: Fault, count: u32) {
    match mode {
        Fault::Append => journal::tests::fail_appends(count),
        Fault::Short => journal::tests::short_appends(count),
    }
}

fn no_faults() {
    journal::tests::fail_appends(0);
    journal::tests::short_appends(0);
    journal::tests::fail_syncs(0);
    journal::tests::set_fail_loss_write(false);
}

type SiteCase = (&'static str, fn(Fault) -> Result<(), String>);

fn check(ok: bool, why: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(why.to_string()) }
}

/// Right after a refused write: the journal is whole records only, and parses.
fn whole(path: &Path) -> Result<(), String> {
    let name = journal::file_name(ROOM, CREATED);
    let Ok(bytes) = fs::read(path.join(&name)) else {
        return Ok(());
    };
    check(bytes.last().is_none_or(|last| *last == b'\n'), "a refused write left part of a record")?;
    journal::parse(&name, &bytes).map(|_| ()).map_err(|corrupt| format!("the journal no longer parses: {corrupt:?}"))
}

/// The crash after the retry, then the next launch: the journal is whole; no journalled close
/// changes id; at most one close is minted, for an open tail; every line and loss is in the
/// file once; and the child is handed nothing ahead of what authorises it (`check_wire`).
fn after_relaunch(path: &Path) -> Result<Vec<serde_json::Value>, String> {
    if !path.join(journal::file_name(ROOM, CREATED)).exists() {
        return Ok(Vec::new());
    }
    whole(path)?;
    let before = close_ids_in(path);
    let (_hub, handed) = launch_wire(path, Moment::Launch).map_err(|why| format!("relaunch: {why}"))?;
    let after = close_ids_in(path);
    check(after.starts_with(&before) && after.len() <= before.len() + 1, &format!("relaunch: closes {before:?} became {after:?}"))?;
    let closes_told: Vec<&str> = handed.iter().filter(|line| line["t"] == "disconnect").filter_map(|line| line["id"].as_str()).collect();
    check(closes_told.iter().all(|id| after.iter().any(|kept| kept == id)), "relaunch: a close told that the journal does not hold")?;
    let seqs: Vec<u64> = records_in(path).iter().filter(|record| record["t"] == "line" || record["t"] == "loss").filter_map(|record| record["seq"].as_u64()).collect();
    check(seqs.windows(2).all(|pair| pair[0] < pair[1]), &format!("relaunch: lines or losses out of order or twice: {seqs:?}"))?;
    Ok(handed)
}

fn messages_handed(handed: &[serde_json::Value]) -> Vec<u64> {
    handed.iter().filter(|line| line["t"] == "message").filter_map(|line| line["seq"].as_u64()).collect()
}

fn site_close(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-close-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    fault(mode, 1);
    hub.disconnect(ROOM, DisconnectReason::Closed);
    whole(&path)?;
    let id = hub.draining[ROOM][0].0.close_id.clone().unwrap();
    check(disconnects_sent(&hub).is_empty() && close_ids_in(&path).is_empty(), "close sent before its record")?;
    hub.flush_pending();
    check(close_ids_in(&path) == vec![id.clone()] && disconnects_sent(&hub) == vec![id.clone()], "close retried with another id, or not sent once")?;
    let handed = after_relaunch(&path)?;
    check(handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap()).collect::<Vec<_>>() == vec![id.as_str()], "relaunch: not the same close, once")
}

fn site_closeack(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-closeack-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.disconnect(ROOM, DisconnectReason::Closed);
    let id = hub.draining[ROOM][0].0.close_id.clone();
    fault(mode, 1);
    hub.closed(ROOM, Some(CREATED), id.clone());
    whole(&path)?;
    check(path.join(journal::file_name(ROOM, CREATED)).exists() && !hub.draining.is_empty(), "journal deleted before its closeack")?;
    hub.closed(ROOM, Some(CREATED), id);
    check(hub.pending.len() == 1, "a repeated closed queued a second closeack")?;
    hub.flush_pending();
    check(journal_names(&path).is_empty(), "the closeack's retry did not finish the journal")?;
    check(after_relaunch(&path)?.is_empty(), "relaunch: a finished journal replayed")
}

fn site_line(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-line-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    fault(mode, 1);
    let first = hub.forward(line_in(ROOM, 1));
    whole(&path)?;
    check(first == Forwarded::Blocked && held_seqs(&hub, ROOM).is_empty() && hub.rooms[ROOM].last_seq == 0, "line handed on before its record")?;
    let again = hub.forward(line_in(ROOM, 1));
    check(again == Forwarded::Taken && held_seqs(&hub, ROOM) == vec![1] && kinds_or_none(&path) == ["open", "line"], "the same line not taken once on retry")?;
    check(messages_handed(&after_relaunch(&path)?) == vec![1], "relaunch: the line not handed once")
}

/// A jump said as a gap notice, the notice's write refused (`skip` 0) or the line's after the
/// notice landed (`skip` 1): only what the journal took is taken in, and the retry says the
/// gap once, as the journal holds it.
fn site_gap_notice_after(mode: Fault, skip: u32) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-gap-{mode:?}-{skip}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    journal::tests::pass_appends(skip);
    fault(mode, 1);
    let first = hub.forward(line_in(ROOM, 4));
    journal::tests::pass_appends(0);
    whole(&path)?;
    // What the journal took is taken in, and nothing past it: the notice when it landed.
    let landed: Vec<u64> = if skip == 0 { vec![1] } else { vec![1, 2] };
    check(first == Forwarded::Blocked && held_seqs(&hub, ROOM) == landed && hub.rooms[ROOM].last_seq == *landed.last().unwrap(), "a record handed on before it was in, or one that was in not taken")?;
    held_matches_journal(&hub, &path)?;
    let again = hub.forward(line_in(ROOM, 4));
    check(again == Forwarded::Taken && held_seqs(&hub, ROOM) == vec![1, 2, 4], "the gap and its line not taken once on retry")?;
    let notice = texts_of(&hub, ROOM).into_iter().find(|(seq, _)| *seq == 2).map(|(_, text)| text);
    check(notice.as_deref() == Some("2 lines went by unfollowed"), "the retry said another gap")?;
    check(messages_handed(&after_relaunch(&path)?) == vec![1, 2, 4], "relaunch: the gap or its line not handed once")
}

fn site_gap_notice(mode: Fault) -> Result<(), String> {
    site_gap_notice_after(mode, 0)
}

fn site_gap_line(mode: Fault) -> Result<(), String> {
    site_gap_notice_after(mode, 1)
}

fn site_dropped_notice(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-dropped-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    fault(mode, 1);
    let first = hub.on_dropped(ROOM, 5, 0);
    whole(&path)?;
    check(first == Forwarded::Blocked && held_seqs(&hub, ROOM).is_empty() && hub.rooms[ROOM].skip == 0, "the dropped prefix handed on, or passed over, before its record")?;
    let again = hub.on_dropped(ROOM, 5, 0);
    check(again == Forwarded::Taken && texts_of(&hub, ROOM) == vec![(1, "5 lines the room dropped".to_string())], "the dropped prefix not said once on retry")?;
    check(messages_handed(&after_relaunch(&path)?) == vec![1], "relaunch: the dropped prefix not handed once")
}

fn site_open(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-open-{mode:?}"));
    let mut hub = lock(&hub);
    fault(mode, 1);
    let first = hub.connect(ROOM, vec![], Some(CREATED));
    check(first.is_err() && connects_sent(&hub) == 0 && !path.join(journal::file_name(ROOM, CREATED)).exists(), "connect sent before its open record")?;
    hub.connect(ROOM, vec![], Some(CREATED)).map_err(|error| error.to_string())?;
    check(connects_sent(&hub) == 1 && kinds_or_none(&path) == ["open"], "the retried connect not once")?;
    let handed = after_relaunch(&path)?;
    check(messages_handed(&handed).is_empty() && handed.iter().filter(|line| line["t"] == "disconnect").count() == 1, "relaunch: an empty instance not closed once")
}

fn site_ack(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-ack-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    // The ack's own write, the retry its settle makes, and the close's flush: all refused.
    fault(mode, 3);
    hub.ack(ROOM, 1, Some(CREATED), Some("900000000000000001".into()));
    whole(&path)?;
    check(kinds_or_none(&path) == ["open", "line"], "an ack record half-written")?;
    hub.disconnect(ROOM, DisconnectReason::Closed);
    check(disconnects_sent(&hub).is_empty(), "a close went ahead of the ack still pending")?;
    hub.flush_pending();
    let parsed = journal_of(&path, ROOM, CREATED);
    check((parsed.acked, parsed.anchor_seq, parsed.last_msg_id.as_deref()) == (1, 1, Some("900000000000000001")) && record_kinds(&path) == ["open", "line", "ack", "close"], "the ack retried out of order or re-paired")?;
    let id = close_ids_in(&path);
    let handed = after_relaunch(&path)?;
    check(messages_handed(&handed).is_empty(), "relaunch: an acked line handed again")?;
    check(handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap().to_string()).collect::<Vec<_>>() == id, "relaunch: not the same close")?;
    check(handed.iter().find(|line| line["t"] == "connect").map(|line| line["resume"].clone()) == Some(serde_json::json!({ "lastAcked": 1, "lastMsgId": "900000000000000001" })), "relaunch: the anchor not the retried ack's")
}

fn site_quit_loss(mode: Fault) -> Result<(), String> {
    let (hub, path) = quiet_hub(&format!("site-quit-loss-{mode:?}"));
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    // Every try in the quit's grace, and the flush the close's record makes.
    fault(mode, QUIT_LOSS_TRIES + 1);
    hub.lose_unread(ROOM, Some(4));
    hub.disconnect(ROOM, DisconnectReason::Closed);
    whole(&path)?;
    check(held_seqs(&hub, ROOM) == vec![1] && disconnects_sent(&hub).is_empty() && record_kinds(&path) == ["open", "line"], "loss or close let out before the loss record")?;
    check(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "no fallback while the journal refuses")?;
    hub.flush_pending();
    check(held_seqs(&hub, ROOM) == vec![1, 2] && record_kinds(&path) == ["open", "line", "loss", "close"] && disconnects_sent(&hub).len() == 1, "the loss and its close not in order, once")?;
    check(!path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "the fallback kept after the loss landed")?;
    let id = close_ids_in(&path);
    let handed = after_relaunch(&path)?;
    check(messages_handed(&handed) == vec![1, 2], "relaunch: the line and the loss not handed once each")?;
    check(handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap().to_string()).collect::<Vec<_>>() == id, "relaunch: not the same close")
}

fn site_merge_loss(mode: Fault) -> Result<(), String> {
    let path = journal_with_fallback(&format!("site-merge-loss-{mode:?}"));
    fault(mode, 1);
    let hub = quiet_recovered(&path);
    let mut hub = lock(&hub);
    whole(&path)?;
    check(held_seqs(&hub, ROOM) == vec![1] && disconnects_sent(&hub).is_empty() && record_kinds(&path) == ["open", "line"], "merged loss or its close let out before the record")?;
    check(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "fallback deleted before the merge landed")?;
    let id = hub.draining[ROOM][0].0.close_id.clone().unwrap();
    hub.flush_pending();
    check(record_kinds(&path) == ["open", "line", "loss", "close"] && close_ids_in(&path) == vec![id.clone()] && disconnects_sent(&hub) == vec![id.clone()], "the merge's retry out of order, or a new close id")?;
    check(!path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "the fallback kept after the merge landed")?;
    let handed = after_relaunch(&path)?;
    check(messages_handed(&handed) == vec![1, 2], "relaunch: the line and the loss not handed once each")?;
    check(handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap()).collect::<Vec<_>>() == vec![id.as_str()], "relaunch: not the same close")
}

fn site_ended_close(mode: Fault) -> Result<(), String> {
    let (hub, path) = journal_hub(&format!("site-ended-close-{mode:?}"));
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
    }
    fault(mode, 1);
    let next = quiet_recovered(&path);
    let mut next = lock(&next);
    whole(&path)?;
    let id = next.draining[ROOM][0].0.close_id.clone().unwrap();
    check(disconnects_sent(&next).is_empty() && close_ids_in(&path).is_empty(), "an ended close sent before its record")?;
    next.flush_pending();
    check(close_ids_in(&path) == vec![id.clone()] && disconnects_sent(&next) == vec![id.clone()], "the ended close's retry with another id, or not once")?;
    let handed = after_relaunch(&path)?;
    check(messages_handed(&handed) == vec![1], "relaunch: the line not handed once")?;
    check(handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap()).collect::<Vec<_>>() == vec![id.as_str()], "relaunch: not the same close")
}

/// Every journal write site (`.claude/context/discord-write-sites.md`), each refused once as a
/// failed append and as a short write: nothing it authorises leaves the process before the
/// record is in, the journal stays whole, the retry in the same process keeps the same record,
/// id and order, and a crash after it relaunches to the same ids with nothing lost or doubled.
#[test]
fn every_write_site_refused_once_lets_nothing_out_and_retries_the_same_record() {
    let table: [SiteCase; 11] = [
        ("open", site_open),
        ("line", site_line),
        ("gap notice", site_gap_notice),
        ("gap line after its notice", site_gap_line),
        ("dropped notice", site_dropped_notice),
        ("ack", site_ack),
        ("close", site_close),
        ("closeack", site_closeack),
        ("quit loss", site_quit_loss),
        ("merged loss", site_merge_loss),
        ("ended close at launch", site_ended_close),
    ];
    let mut failed = Vec::new();
    for mode in [Fault::Append, Fault::Short] {
        for (site, case) in &table {
            let outcome = std::panic::catch_unwind(|| case(mode)).unwrap_or_else(|panic| {
                let said = panic.downcast_ref::<String>().cloned().or_else(|| panic.downcast_ref::<&str>().map(|text| text.to_string()));
                Err(format!("panicked: {}", said.unwrap_or_default()))
            });
            no_faults();
            journal::tests::pass_appends(0);
            if let Err(why) = outcome {
                failed.push(format!("{site} ({mode:?}): {why}"));
            }
        }
    }
    assert!(failed.is_empty(), "{} of {} cases: {failed:#?}", failed.len(), table.len() * 2);
}

// ── r6b: the auditor's checklist on the durable-before-effect rule ──

/// A child that is only an outbox: attached, its writer never started, so what it would be
/// handed is read here in order with `wire`.
fn quiet_attach(hub: &mut Hub) {
    let mut channel = ChildChannel::new(Box::new(std::io::sink()));
    channel.out = None;
    hub.attach(channel, BotToken::parse(TOKEN).unwrap(), String::new());
}

/// Everything the current child is handed from here, in order.
fn wire(hub: &mut Hub) -> Vec<serde_json::Value> {
    std::iter::from_fn(|| hub.next_line()).map(|line| serde_json::from_str(&line).unwrap()).collect()
}

fn records_in(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path.join(journal::file_name(ROOM, CREATED))).unwrap_or_default().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

/// The oracle for durable-before-effect, over what one child was handed and the journal as it
/// is now: every Disconnect names a close the journal holds; every line or loss the journal
/// holds ahead of that close, not yet taken by Discord, was handed before it; and every loss
/// not yet taken is handed exactly once.
fn check_wire(path: &Path, wire: &[serde_json::Value]) -> Result<(), String> {
    let records = records_in(path);
    let acked = records.iter().filter(|record| record["t"] == "ack").filter_map(|record| record["seq"].as_u64()).max().unwrap_or(0);
    let handed_at = |seq: u64| wire.iter().position(|line| line["t"] == "message" && line["seq"].as_u64() == Some(seq));
    for (at, line) in wire.iter().enumerate().filter(|(_, line)| line["t"] == "disconnect") {
        let id = &line["id"];
        let Some(close) = records.iter().position(|record| record["t"] == "close" && record["id"] == *id) else {
            return Err(format!("disconnect {id} handed with no close in the journal: {records:?}"));
        };
        for record in &records[..close] {
            let Some(seq) = record["seq"].as_u64().filter(|seq| (record["t"] == "line" || record["t"] == "loss") && *seq > acked) else {
                continue;
            };
            if !handed_at(seq).is_some_and(|handed| handed < at) {
                return Err(format!("disconnect {id} handed before {} {seq}, which the journal holds ahead of its close", record["t"]));
            }
        }
    }
    for record in records.iter().filter(|record| record["t"] == "loss") {
        let seq = record["seq"].as_u64().unwrap();
        let times = wire.iter().filter(|line| line["t"] == "message" && line["seq"].as_u64() == Some(seq)).count();
        if seq > acked && times != 1 {
            return Err(format!("the loss at seq {seq} handed {times} times"));
        }
    }
    Ok(())
}

fn write_fallback(path: &Path, seq: u64, n: u64) {
    let record = serde_json::json!({ "t": "loss", "seq": seq, "n": n, "label": UNREAD_AT_QUIT }).to_string() + "\n";
    fs::write(path.join(format!("{ROOM}@{CREATED}.loss")), record).unwrap();
}

/// A journal whose only close is journalled and not yet done, with a quit's loss left in the
/// fallback after it: the shape the suspect at launch replay (`install`) reads.
fn journal_closed_then_fallback(name: &str) -> PathBuf {
    let (hub, path) = journal_hub(name);
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.disconnect(ROOM, DisconnectReason::Closed);
    }
    write_fallback(&path, 2, 3);
    path
}

#[derive(Clone, Copy, Debug)]
enum Moment {
    /// A child is running when the journal is loaded.
    Launch,
    /// None is; one is attached afterwards.
    Offline,
    /// One is running, and a second replaces it.
    Restart,
}

fn launch_wire(path: &Path, moment: Moment) -> Result<(Arc<Mutex<Hub>>, Vec<serde_json::Value>), String> {
    let dir = journal::Dir::open(path).unwrap();
    let names = dir.scan().unwrap();
    let hub = Arc::new(Mutex::new(Hub { journal_dir: Some(dir), window: 10, ..Hub::default() }));
    let mut guard = lock(&hub);
    guard.me = Arc::downgrade(&hub);
    if !matches!(moment, Moment::Offline) {
        quiet_attach(&mut guard);
    }
    guard.recover(names);
    let mut handed = wire(&mut guard);
    let running = !matches!(moment, Moment::Offline);
    if running {
        check_wire(path, &handed).map_err(|why| format!("{moment:?}, first child: {why}"))?;
    }
    guard.flush_pending();
    handed.extend(wire(&mut guard));
    if running {
        check_wire(path, &handed).map_err(|why| format!("{moment:?}, first child after the retry: {why}"))?;
    }
    if !matches!(moment, Moment::Launch) {
        quiet_attach(&mut guard);
        handed = wire(&mut guard);
        check_wire(path, &handed).map_err(|why| format!("{moment:?}, attached child: {why}"))?;
    }
    drop(guard);
    Ok((hub, handed))
}

/// Checklist 4, the suspect at launch replay: a batch whose close is already journalled and
/// still owed is told to close at once, while a quit's fallback loss of the same instance only
/// waits for the journal. At launch, offline, and after a child restart, with the loss landing
/// at once or refused once: no close leaves ahead of a line or loss the journal holds before
/// it, and the loss is handed exactly once.
#[test]
fn r6b_launch_replay_never_closes_a_post_ahead_of_its_loss() {
    let mut failed = Vec::new();
    for moment in [Moment::Launch, Moment::Offline, Moment::Restart] {
        for refused in [0, 1] {
            let path = journal_closed_then_fallback(&format!("r6b-suspect-{moment:?}-{refused}"));
            journal::tests::fail_appends(refused);
            let outcome = launch_wire(&path, moment).and_then(|(_, handed)| {
                let shape: Vec<String> = handed.iter().filter(|line| line["t"] != "hello").map(|line| format!("{}{}", line["t"].as_str().unwrap(), line["seq"].as_u64().map(|seq| seq.to_string()).unwrap_or_default())).collect();
                check(shape.iter().filter(|kind| *kind == "message2").count() == 1, &format!("the loss not handed once: {shape:?}"))?;
                check(shape.last().map(String::as_str) == Some("disconnect"), &format!("the post left open: {shape:?}"))
            });
            journal::tests::fail_appends(0);
            if let Err(why) = outcome {
                failed.push(format!("refused {refused}: {why}"));
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Checklist 4, the same rule where a close is folded over another: a connection with nothing
/// held, let go while its instance's last close is still owed, is told that same close again.
/// When its quit's loss is still waiting for the journal, that fold must not close the post
/// ahead of the loss, nor lose the loss when it lands.
#[test]
fn r6b_a_quit_never_folds_its_close_over_a_loss_still_waiting_for_the_journal() {
    let (hub, path) = quiet_hub("r6b-fold");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.disconnect(ROOM, DisconnectReason::Closed);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    let mut handed = wire(&mut hub);
    assert_eq!(handed.iter().filter(|line| line["t"] == "disconnect").count(), 1, "premise: the first close was told");
    // The quit: the loss refused through every try and the next flush.
    journal::tests::fail_appends(QUIT_LOSS_TRIES + 1);
    hub.lose_unread(ROOM, Some(3));
    hub.disconnect(ROOM, DisconnectReason::Closed);
    journal::tests::fail_appends(0);
    assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: the loss waits in the fallback");
    handed.extend(wire(&mut hub));
    assert_eq!(handed.iter().filter(|line| line["t"] == "disconnect").count(), 1, "a close left while the quit's loss was not in the journal: {handed:?}");
    hub.flush_pending();
    handed.extend(wire(&mut hub));
    check_wire(&path, &handed).unwrap();
    assert!(handed.iter().any(|line| line["t"] == "message" && line["seq"] == 1), "the loss landed but was never handed: {handed:?}");
    // The child says each close is done before Discord takes the loss: the journal stays.
    for id in handed.iter().filter(|line| line["t"] == "disconnect").map(|line| line["id"].as_str().unwrap().to_string()).collect::<Vec<_>>() {
        hub.closed(ROOM, Some(CREATED), Some(id));
    }
    assert!(path.join(journal::file_name(ROOM, CREATED)).exists(), "the journal went with its loss never taken");
}

/// The same fold crashed before the loss landed: the next launch says it once, before the
/// close that ends the post.
#[test]
fn r6b_a_folded_quit_crashed_before_its_loss_landed_says_it_once_at_launch() {
    let (hub, path) = quiet_hub("r6b-fold-crash");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        journal::tests::fail_appends(QUIT_LOSS_TRIES + 1);
        hub.lose_unread(ROOM, Some(3));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        journal::tests::fail_appends(0);
    }
    drop(hub);
    for moment in [Moment::Launch, Moment::Offline, Moment::Restart] {
        let copy = scratch(&format!("r6b-fold-crash-{moment:?}")).join(JOURNAL_DIR);
        journal::Dir::open(&copy).unwrap();
        for name in journal_names(&path) {
            fs::copy(path.join(&name), copy.join(&name)).unwrap();
        }
        let (_, handed) = launch_wire(&copy, moment).unwrap();
        assert_eq!(handed.iter().filter(|line| line["t"] == "message" && line["seq"] == 1).count(), 1, "{moment:?}: {handed:?}");
        assert_eq!(handed.last().map(|line| line["t"].clone()), Some(serde_json::json!("disconnect")), "{moment:?}");
    }
}

/// Checklist 2, the sync half, for the records whose effect waits on a sync rather than on
/// write(2) alone (C1): a quit's loss and a merged loss. The append lands and the sync is
/// refused: the loss is not handed on, its fallback stays, its close is not journalled; the
/// retry writes no second loss and hands it once; a crash before the retry says it once.
#[test]
fn r6b_a_refused_sync_holds_a_waiting_loss_and_its_close_then_says_it_once() {
    let mut failed = Vec::new();
    let fallback = |path: &Path| path.join(format!("{ROOM}@{CREATED}.loss")).exists();
    let losses = |path: &Path| records_in(path).iter().filter(|record| record["t"] == "loss").count();
    for (case, crash) in [("quit", false), ("quit", true), ("merged", false), ("merged", true)] {
        let outcome = std::panic::catch_unwind(|| -> Result<(), String> {
            let name = format!("r6b-sync-{case}-{crash}");
            let (hub, path) = if case == "quit" {
                let (hub, path) = quiet_hub(&name);
                {
                    let mut hub = lock(&hub);
                    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
                    hub.forward(line_in(ROOM, 1));
                    journal::tests::fail_appends(QUIT_LOSS_TRIES + 1);
                    hub.lose_unread(ROOM, Some(4));
                    hub.disconnect(ROOM, DisconnectReason::Closed);
                    journal::tests::fail_appends(0);
                    journal::tests::fail_syncs(1);
                    hub.flush_pending();
                }
                (hub, path)
            } else {
                let path = journal_with_fallback(&name);
                journal::tests::fail_syncs(1);
                (quiet_recovered(&path), path)
            };
            journal::tests::fail_syncs(0);
            {
                let hub = lock(&hub);
                check(record_kinds(&path) == ["open", "line", "loss"], &format!("premise: the loss written, its sync refused: {:?}", record_kinds(&path)))?;
                check(held_seqs(&hub, ROOM) == vec![1] && disconnects_sent(&hub).is_empty(), "the loss or its close let out before the loss was synced")?;
                check(fallback(&path), "the fallback went before the loss was synced")?;
                check(hub.journal_errors.get(ROOM).is_some_and(|error| error.message.contains("injected journal sync failure")), "the refused sync not shown")?;
            }
            if !crash {
                let mut hub = lock(&hub);
                hub.flush_pending();
                check(losses(&path) == 1 && record_kinds(&path) == ["open", "line", "loss", "close"], "the retry wrote the loss again, or the close not after it")?;
                check(held_seqs(&hub, ROOM) == vec![1, 2] && disconnects_sent(&hub).len() == 1 && !fallback(&path), "the loss not handed once after its sync, or its fallback kept")?;
            }
            drop(hub);
            let handed = after_relaunch(&path)?;
            check(messages_handed(&handed) == vec![1, 2] && losses(&path) == 1 && !fallback(&path), &format!("relaunch: the loss not said once: {:?}", messages_handed(&handed)))
        })
        .unwrap_or_else(|_| Err("panicked".to_string()));
        no_faults();
        if let Err(why) = outcome {
            failed.push(format!("{case}, crash {crash}: {why}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Checklist 2, sync before delete (C7 → C8): a done journal whose sync is refused is kept and
/// the refusal shown; the next launch finds it done and deletes it, replaying nothing.
#[test]
fn r6b_a_refused_sync_keeps_a_done_journal_until_it_can_be_finished() {
    let (hub, path) = quiet_hub("r6b-sync-finish");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.ack(ROOM, 1, Some(CREATED), None);
        let id = hub.draining[ROOM][0].0.close_id.clone();
        journal::tests::fail_syncs(1);
        hub.closed(ROOM, Some(CREATED), id);
        journal::tests::fail_syncs(0);
        assert_eq!(record_kinds(&path), ["open", "line", "close", "ack", "closeack"], "premise: done, the closeack written");
        assert!(path.join(journal::file_name(ROOM, CREATED)).exists(), "deleted before its closeack was synced");
        assert!(hub.journal_errors.get(ROOM).is_some_and(|error| error.message.contains("injected journal sync failure")), "the refused sync not shown");
    }
    let (_next, handed) = launch_wire(&path, Moment::Launch).unwrap();
    assert!(messages_handed(&handed).is_empty() && !handed.iter().any(|line| line["t"] == "disconnect"), "a done journal replayed: {handed:?}");
    assert!(journal_names(&path).is_empty(), "the next launch finishes it");
}

/// Checklist 2, the bridge's half of I1: an events-open whose journal sync is refused is not
/// made; the reader backs off, and opens from that seq only once a sync has covered it.
#[test]
fn r6b_a_refused_sync_opens_nothing_on_the_bridge() {
    let f = fixture("r6b-sync-open", Some(TOKEN));
    let _buffer = f.attach_buffer();
    *f.source.probe.lock().unwrap() = Some(Arc::downgrade(&f.state.hub));
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the first open", || !f.source.sinces.lock().unwrap().is_empty());
    let file = {
        let mut hub = lock(&f.state.hub);
        for seq in 1..=3 {
            assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
        }
        let file = hub.rooms[ROOM].journal.clone().unwrap();
        file.fail_next_syncs(1);
        file
    };
    wait_until("an open from 3", || f.source.sinces.lock().unwrap().contains(&3));
    let error = lock(&f.state.hub).journal_errors.get(ROOM).map(|error| error.message.clone()).unwrap_or_default();
    assert!(error.contains("injected journal sync failure"), "premise: the open's sync was refused: {error:?}");
    let seen = f.source.synced_at.lock().unwrap().clone();
    for (what, told, synced) in &seen {
        assert!(told <= synced, "{what} told the bridge {told} with the journal synced only through {synced}: {seen:?}");
    }
    assert_eq!(file.synced_through(), 3);
}

/// Checklist 2, the relay-ack: Discord's ACK of synced-nothing lines is not told to the bridge
/// while the sync is refused; it is told once a sync covers it.
#[test]
fn r6b_a_refused_sync_acks_nothing_on_the_bridge() {
    let f = fixture("r6b-sync-ack", Some(TOKEN));
    let buffer = f.attach_buffer();
    *f.source.probe.lock().unwrap() = Some(Arc::downgrade(&f.state.hub));
    f.source.hold.store(true, Ordering::SeqCst);
    f.stream(ROOM, &(1..=5).map(|seq| mail(seq, "peer-a", "everyone", "tell", &format!("m{seq}"))).collect::<Vec<_>>());
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("five", || message_seqs(&buffer).len() == 5);
    lock(&f.state.hub).rooms[ROOM].journal.as_ref().unwrap().fail_next_syncs(1);
    for seq in 1..=5 {
        ack(&f, ROOM, seq);
    }
    wait_until("the relay-ack", || f.source.acks.lock().unwrap().iter().any(|(_, _, seq)| *seq == 5));
    let error = lock(&f.state.hub).journal_errors.get(ROOM).map(|error| error.message.clone()).unwrap_or_default();
    assert!(error.contains("injected journal sync failure"), "premise: the ACK's sync was refused: {error:?}");
    let seen = f.source.synced_at.lock().unwrap().clone();
    for (what, told, synced) in seen.iter().filter(|(what, ..)| *what == "ack") {
        assert!(told <= synced, "{what} told the bridge {told} with the journal synced only through {synced}: {seen:?}");
    }
}

/// Checklist 5: a journal whose last record was torn by a crash mid-write. Only whole records
/// stand; nothing whole is lost, nothing torn is said, the post is closed once, and a torn
/// tail is not taken for a corrupt journal.
#[test]
fn r6b_a_torn_tail_replays_what_is_whole_and_closes_once() {
    let mut failed = Vec::new();
    for torn in ["line", "loss", "ack", "close", "closeack"] {
        let (hub, path) = journal_hub(&format!("r6b-torn-{torn}"));
        {
            let mut hub = lock(&hub);
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            hub.forward(line_in(ROOM, 1));
            match torn {
                "line" => drop(hub.forward(line_in(ROOM, 2))),
                "loss" => hub.lose_unread(ROOM, Some(3)),
                "ack" => hub.ack(ROOM, 1, Some(CREATED), Some("900000000000000001".into())),
                "close" => drop(hub.disconnect(ROOM, DisconnectReason::Closed)),
                _ => {
                    hub.ack(ROOM, 1, Some(CREATED), None);
                    hub.disconnect(ROOM, DisconnectReason::Disconnected);
                    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
                    hub.forward(line_in(ROOM, 2));
                    let id = hub.draining[ROOM][0].0.close_id.clone();
                    hub.closed(ROOM, Some(CREATED), id);
                }
            }
        }
        drop(hub);
        let name = path.join(journal::file_name(ROOM, CREATED));
        let bytes = fs::read(&name).unwrap();
        let last = bytes[..bytes.len() - 1].iter().rposition(|b| *b == b'\n').unwrap() + 1;
        let kind = serde_json::from_slice::<serde_json::Value>(&bytes[last..bytes.len() - 1]).unwrap()["t"].clone();
        let whole_before = records_in(&path).len() - 1;
        fs::write(&name, &bytes[..last + (bytes.len() - last) / 2]).unwrap();
        let outcome = (|| -> Result<(), String> {
            check(kind == torn, &format!("premise: the last record is a {torn}, not {kind}"))?;
            let (next, handed) = launch_wire(&path, Moment::Launch)?;
            check(lock(&next).journal_errors.is_empty(), "a torn tail taken for corruption")?;
            check(records_in(&path).len() >= whole_before, "a whole record lost with the torn tail")?;
            let said = messages_handed(&handed);
            let expect: Vec<u64> = match torn {
                "closeack" => vec![2],
                _ => vec![1],
            };
            check(said == expect, &format!("handed {said:?}, expected {expect:?}"))?;
            check(handed.last().is_some_and(|line| line["t"] == "disconnect"), "the post left open")
        })();
        if let Err(why) = outcome {
            failed.push(format!("torn {torn}: {why}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Checklist 5: a close told, the child restarted before it said the close was done, the old
/// child's `closed` arriving late, the new child's `closed` refused by the journal, then the app
/// relaunched: the late one writes nothing, the close is told again with the same id, and the
/// next `closed` finishes the journal. Nothing is taken as done early.
#[test]
fn r6b_a_close_ack_after_restarts_keeps_its_id_and_finishes_once() {
    let f = fixture("r6b-closeack-restart", Some(TOKEN));
    let _buffer = f.attach_buffer();
    let path = journal_path(&f);
    let id = {
        let mut hub = lock(&f.state.hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        hub.ack(ROOM, 1, Some(CREATED), None);
        hub.draining[ROOM][0].0.close_id.clone().unwrap()
    };
    let old = lock(&f.state.hub).epoch;
    lock(&f.state.hub).epoch += 1;
    let new = old + 1;
    let before = fs::read(path.join(journal::file_name(ROOM, CREATED))).unwrap();
    on_child_event_from(&f.state.hub, f.owners.as_ref(), old, FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: Some(id.clone()) });
    assert_eq!(fs::read(path.join(journal::file_name(ROOM, CREATED))).unwrap(), before, "the restarted-away child's late closed wrote something");
    assert!(lock(&f.state.hub).pending.is_empty(), "the late closed queued a closeack");
    journal::tests::fail_appends(1);
    on_child_event_from(&f.state.hub, f.owners.as_ref(), new, FromChild::Closed { room: ROOM.into(), created_at: Some(CREATED), id: Some(id.clone()) });
    journal::tests::fail_appends(0);
    assert_eq!(record_kinds(&path), ["open", "line", "close", "ack"], "premise: the closeack refused");
    let (next, handed) = launch_wire(&path, Moment::Launch).unwrap();
    let told: Vec<&str> = handed.iter().filter(|line| line["t"] == "disconnect").filter_map(|line| line["id"].as_str()).collect();
    assert_eq!(told, vec![id.as_str()], "the close not told again with its own id");
    assert!(messages_handed(&handed).is_empty(), "an acked line said again");
    lock(&next).closed(ROOM, Some(CREATED), Some(id));
    assert!(journal_names(&path).is_empty(), "the close's ACK after the relaunch did not finish it");
}

// ── r7: a retry never stands one record in for another (Codex r6b P2) ──

/// What the Hub holds for each seq is what the journal holds at it, word for word.
fn held_matches_journal(hub: &Hub, path: &Path) -> Result<(), String> {
    let records = records_in(path);
    let draining = hub.draining.get(ROOM).into_iter().flatten().map(|(feed, _)| feed);
    for line in hub.rooms.get(ROOM).into_iter().chain(draining).flat_map(|feed| feed.unacked.iter()) {
        let ToChild::Message { seq, text, .. } = line else { continue };
        let on_disk: Vec<&serde_json::Value> = records.iter().filter(|record| record["seq"].as_u64() == Some(*seq) && (record["t"] == "line" || record["t"] == "loss")).collect();
        let said = |record: &serde_json::Value| match record["t"].as_str() {
            Some("loss") => loss_text(record["n"].as_u64().unwrap(), record["label"].as_str().unwrap()),
            _ => record["text"].as_str().unwrap().to_string(),
        };
        if on_disk.len() != 1 || said(on_disk[0]) != *text {
            return Err(format!("seq {seq} held as {text:?}, journalled as {:?}", on_disk.iter().map(|record| said(record)).collect::<Vec<_>>()));
        }
    }
    Ok(())
}

/// A gap notice lands and the line after it is refused; the next line is a later seq.
fn gap_landed_line_refused(name: &str) -> (Arc<Mutex<Hub>>, PathBuf) {
    let (hub, path) = quiet_hub(name);
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        journal::tests::pass_appends(1);
        journal::tests::fail_appends(1);
        assert_eq!(hub.forward(line_in(ROOM, 4)), Forwarded::Blocked);
        journal::tests::pass_appends(0);
        journal::tests::fail_appends(0);
        assert_eq!(records_in(&path).iter().filter(|record| record["t"] == "line").count(), 2, "premise: the notice landed, its line did not");
    }
    (hub, path)
}

/// Codex r6b P2, first repro: the retry with a later seq says the gap the journal says.
#[test]
fn r7_a_retry_after_a_landed_gap_notice_says_what_the_journal_holds() {
    let (hub, path) = gap_landed_line_refused("r7-gap-retry");
    let mut hub = lock(&hub);
    assert_eq!(hub.forward(line_in(ROOM, 5)), Forwarded::Taken);
    held_matches_journal(&hub, &path).unwrap();
    let handed = after_relaunch(&path).unwrap();
    assert_eq!(*messages_handed(&handed).last().unwrap(), 5, "{handed:?}");
}

/// Codex r6b P2, second repro: a quit after that partial write states its loss, and the next
/// launch says it.
#[test]
fn r7_a_quit_after_a_landed_gap_notice_still_states_its_loss() {
    let (hub, path) = gap_landed_line_refused("r7-gap-quit");
    {
        let mut hub = lock(&hub);
        hub.lose_unread(ROOM, Some(4));
        hub.disconnect(ROOM, DisconnectReason::Closed);
        held_matches_journal(&hub, &path).unwrap();
    }
    assert_eq!(records_in(&path).iter().filter(|record| record["t"] == "loss").count(), 1, "the quit's loss not journalled: {:?}", records_in(&path));
    let handed = after_relaunch(&path).unwrap();
    let texts: Vec<&str> = handed.iter().filter(|line| line["t"] == "message").filter_map(|line| line["text"].as_str()).collect();
    assert!(texts.iter().any(|text| text.contains("unread when Gyredeck quit")), "relaunch says no loss: {texts:?}");
}

/// The one appender: the very record a refused sync left written is found and not written
/// again; any other record at a seq the file holds is refused, never taken for written.
#[test]
fn r7_a_different_record_at_a_written_seq_is_refused_never_skipped() {
    let (hub, path) = quiet_hub("r7-append-once");
    let mut hub = lock(&hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    let file = hub.rooms[ROOM].journal.clone().unwrap();
    let same = line_record(&line_in(ROOM, 1)).unwrap();
    let other = journal::Record::Loss { seq: 1, n: 3, label: UNREAD_AT_QUIT.into(), through: None };
    assert!(append_once(&file, &same).is_ok(), "the same record must be found written");
    assert!(append_once(&file, &other).is_err(), "another record at seq 1 was taken for written");
    assert_eq!(records_in(&path).len(), 2, "nothing more written: {:?}", records_in(&path));
}

// ── r8: a feed that joins an instance already journalled starts where the journal stands ──

#[derive(Clone, Copy, Debug)]
enum Rejoin {
    /// The app relaunched; the bridge outlived it and replays from the relay's old floor.
    RelaunchBridgeAlive,
    /// The app relaunched with a fresh bridge: the old instance is gone, a new one starts.
    RelaunchFreshBridge,
    /// The child restarted within one app life.
    ChildRestart,
    /// Disconnect, then Connect of the same instance within one life, by either reason.
    Reconnect(DisconnectReason),
}

/// One path through which a feed's in-memory position is lost, then the bridge replays what it
/// already sent and one new line: the replay is passed over (never Blocked, never journalled
/// again), the new line is taken, and the next child is handed each line once.
fn rejoin_case(path: Rejoin) -> Result<(), String> {
    let (hub, dir) = quiet_hub(&format!("r8-{path:?}"));
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        hub.forward(line_in(ROOM, 2));
        hub.forward(line_in(ROOM, 5));
        hub.ack(ROOM, 1, Some(CREATED), Some("900000000000000001".into()));
    }
    let (hub, created) = match path {
        Rejoin::RelaunchBridgeAlive | Rejoin::RelaunchFreshBridge => {
            drop(hub);
            let (next, _) = launch_wire(&dir, Moment::Launch)?;
            let created = if matches!(path, Rejoin::RelaunchFreshBridge) { CREATED + 1 } else { CREATED };
            lock(&next).connect(ROOM, vec![], Some(created)).map_err(|error| error.to_string())?;
            (next, created)
        }
        Rejoin::ChildRestart => {
            quiet_attach(&mut lock(&hub));
            (hub, CREATED)
        }
        Rejoin::Reconnect(reason) => {
            {
                let mut hub = lock(&hub);
                hub.disconnect(ROOM, reason);
                hub.connect(ROOM, vec![], Some(CREATED)).map_err(|error| error.to_string())?;
            }
            (hub, CREATED)
        }
    };
    let mut hub = lock(&hub);
    let held = hub.rooms[ROOM].journal.as_ref().map_or(0, |file| file.written_through());
    check(hub.rooms[ROOM].last_seq >= held, &format!("the reader would open the bridge from {} with the journal holding {held}", hub.rooms[ROOM].last_seq))?;
    if created == CREATED {
        check(hub.rooms[ROOM].acked == 1, &format!("the feed forgot what Discord took: acked {}", hub.rooms[ROOM].acked))?;
    }
    let replay: Vec<u64> = if created == CREATED { vec![1, 2, 5] } else { vec![] };
    for seq in replay {
        let taken = hub.forward(line_in(ROOM, seq));
        check(taken == Forwarded::Ignored, &format!("the bridge's replay of seq {seq} was {taken:?}, not passed over"))?;
    }
    let new = if created == CREATED { 6 } else { 1 };
    let taken = hub.forward(line_in(ROOM, new));
    check(taken == Forwarded::Taken, &format!("the new line {new} was {taken:?}"))?;
    let name = journal::file_name(ROOM, created);
    let seqs: Vec<u64> = fs::read_to_string(dir.join(&name)).unwrap().lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).filter(|record| record["t"] == "line").filter_map(|record| record["seq"].as_u64()).collect();
    let expect: Vec<u64> = if created == CREATED { vec![1, 2, 3, 5, 6] } else { vec![1] };
    check(seqs == expect, &format!("journalled {seqs:?}, expected {expect:?}"))?;
    held_matches_journal(&hub, &dir)?;
    quiet_attach(&mut hub);
    let handed = wire(&mut hub);
    let mut said = messages_handed(&handed);
    let total = said.len();
    said.sort_unstable();
    said.dedup();
    check(said.len() == total, &format!("a line handed twice to one child: {:?}", messages_handed(&handed)))?;
    check(said.contains(&new), "the new line never handed")?;
    if created == CREATED {
        let resume = handed.iter().filter(|line| line["t"] == "connect").map(|line| line["resume"]["lastAcked"].clone()).collect::<Vec<_>>();
        check(resume.iter().all(|acked| *acked == serde_json::json!(1)), &format!("an attach forgot the ACK watermark: {resume:?}"))?;
    }
    Ok(())
}

/// Codex r7 P2 and its class: every path that loses a feed's in-memory position — a relaunch
/// with the bridge alive or fresh, a child restart, a Disconnect/Connect for either reason —
/// still passes over the bridge's replay and reaches the next new line (liveness) without
/// journalling or handing any line twice (safety).
#[test]
fn r8_every_rejoin_passes_over_the_replay_and_reaches_a_new_line() {
    let mut failed = Vec::new();
    for path in [
        Rejoin::RelaunchBridgeAlive,
        Rejoin::RelaunchFreshBridge,
        Rejoin::ChildRestart,
        Rejoin::Reconnect(DisconnectReason::Disconnected),
        Rejoin::Reconnect(DisconnectReason::Closed),
    ] {
        let outcome = std::panic::catch_unwind(|| rejoin_case(path)).unwrap_or_else(|_| Err("panicked".to_string()));
        no_faults();
        if let Err(why) = outcome {
            failed.push(format!("{path:?}: {why}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

/// Codex r7 P2 through the real reader: the app crashes, the bridge outlives it and still has
/// the relay's old floor; after relaunch the same instance is followed again. The reader opens
/// from what the journal holds and reaches the new line, instead of reopening from zero.
#[test]
fn r8_a_relaunch_with_the_bridge_alive_reaches_the_next_new_line() {
    let f = fixture("r8-reader-relaunch", Some(TOKEN));
    let _first = f.attach_buffer();
    log_of(&f, ROOM, 1..=3);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("three journalled", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 3));
    // The crash: the readers stop where they are, nothing is closed or counted.
    f.state.stop_readers();
    log_of(&f, ROOM, 1..=4);
    f.source.sinces.lock().unwrap().clear();
    let next = relaunch(&f);
    let buffer = SharedBuf::default();
    next.configured.store(true, Ordering::SeqCst);
    {
        let mut hub = lock(&next.hub);
        hub.attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
        hub.ready = true;
        hub.forum_id = Some("223456789012345678".into());
    }
    next.connect(ROOM, APP_WORD).unwrap();
    wait_until("the new line 4", || message_seqs(&buffer).contains(&4));
    let sinces = f.source.sinces.lock().unwrap().clone();
    assert!(!sinces.contains(&0), "the reader opened the bridge from zero: {sinces:?}");
    let mut seqs = message_seqs(&buffer);
    let total = seqs.len();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), total, "a line handed twice: {:?}", message_seqs(&buffer));
    next.stop_readers();
}

#[test]
fn auditor_r8_relaunch_does_not_count_the_same_gap_twice() {
    let (hub, path) = gap_landed_line_refused("auditor-r8-gap-relaunch");
    let before: Vec<String> = records_in(&path).iter()
        .filter(|record| record["t"] == "line" && record["kind"] == "notice")
        .filter_map(|record| record["text"].as_str().map(str::to_string)).collect();
    assert_eq!(before.len(), 1, "premise: exactly one gap notice landed: {before:?}");
    drop(hub);
    let (next, _) = launch_wire(&path, Moment::Launch).unwrap();
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    let outcome = hub.forward(line_in(ROOM, 4));
    assert_eq!(outcome, Forwarded::Taken, "the new line must be accepted");
    let after: Vec<String> = records_in(&path).iter()
        .filter(|record| record["t"] == "line" && record["kind"] == "notice")
        .filter_map(|record| record["text"].as_str().map(str::to_string)).collect();
    assert_eq!(after, before, "recovery counted the same missing seq a second time");
}

#[test]
fn auditor_r8_recovered_position_needs_a_real_sync_before_open() {
    let (hub, path) = quiet_hub("auditor-r8-recovered-sync");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        assert_eq!(hub.forward(line_in(ROOM, 1)), Forwarded::Taken);
        hub.disconnect(ROOM, DisconnectReason::Closed);
        let file = hub.draining[ROOM][0].0.journal.as_ref().unwrap();
        assert_eq!(file.written_through(), 1);
        assert_eq!(file.synced_through(), 0, "premise: no full sync before crash");
    }
    drop(hub);
    let next = quiet_recovered(&path);
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    let feed = &hub.rooms[ROOM];
    assert_eq!(feed.last_seq, 1, "premise: r8 will open the bridge at recovered seq 1");
    let file = feed.journal.as_ref().unwrap();
    file.fail_next_syncs(1);
    assert!(file.sync().is_err(), "recovered unsynced bytes were counted as durable before opening the bridge at seq 1");
}

/// r9 sweep: every record that accounts for seqs past its own — a dropped-prefix notice, an
/// unfollowed-gap notice from a reconnect, a quit's loss — is resumed past after a relaunch onto
/// the same instance, so the next line says no second gap over what was already counted.
#[test]
fn r9_every_reaching_record_is_resumed_past_after_a_relaunch() {
    let said = |path: &Path| -> Vec<String> {
        records_in(path)
            .iter()
            .filter(|record| record["t"] == "loss" || (record["t"] == "line" && record["kind"] == "notice"))
            .map(|record| record.to_string())
            .collect()
    };
    type Setup = fn(&mut Hub);
    let cases: [(&str, Setup, Setup, u64); 3] = [
        ("dropped", |hub| assert_eq!(hub.on_dropped(ROOM, 5, 0), Forwarded::Taken), |hub| {
            hub.on_dropped(ROOM, 5, 0);
        }, 6),
        ("unfollowed", |hub| {
            for seq in 1..=3 {
                assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
            }
            hub.disconnect(ROOM, DisconnectReason::Disconnected);
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            assert_eq!(hub.on_dropped(ROOM, 0, 6), Forwarded::Taken);
        }, |hub| {
            hub.on_dropped(ROOM, 0, 6);
        }, 7),
        ("quit loss", |hub| {
            for seq in 1..=3 {
                assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
            }
            hub.lose_unread(ROOM, Some(8));
        }, |_| {}, 9),
    ];
    let mut recounted = Vec::new();
    for (name, before, reopen, next) in cases {
        let (hub, path) = quiet_hub(&format!("r9-reach-{}", name.replace(' ', "-")));
        {
            let mut hub = lock(&hub);
            hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
            before(&mut hub);
        }
        let counted = said(&path);
        assert_eq!(counted.len(), 1, "{name}: premise, one record says the reach: {counted:?}");
        drop(hub);
        let (relaunched, _) = launch_wire(&path, Moment::Launch).unwrap();
        let mut hub = lock(&relaunched);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        reopen(&mut hub);
        assert_eq!(hub.forward(line_in(ROOM, next)), Forwarded::Taken, "{name}: the next line is taken");
        if said(&path) != counted {
            recounted.push(format!("{name}: {:?}", said(&path)));
        }
    }
    assert!(recounted.is_empty(), "what was already counted was counted again: {recounted:?}");
}

/// Codex's r9 audit test: a compaction that drops every acknowledged line keeps how far the
/// room was accounted for, so a rejoin passes over the bridge's replay and takes the next line.
#[test]
fn r9_a_rejoin_after_a_compacted_ack_passes_over_the_replay() {
    let (hub, path) = quiet_hub("r9-compacted-ack-replay");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=50 {
            assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
        }
        let file = hub.rooms[ROOM].journal.as_ref().unwrap();
        file.append(&journal::Record::Ack { seq: 50, msg: None }).unwrap();
        assert!(file.compact().unwrap(), "premise: all acked lines compact away");
        let parsed = file.reload().unwrap();
        assert_eq!(parsed.acked, 50);
        assert_eq!(parsed.last_seq, 0, "premise: compacted file has no line records");
    }
    drop(hub);
    let (next, _) = launch_wire(&path, Moment::Launch).unwrap();
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    assert!(hub.rooms[ROOM].last_seq.max(hub.rooms[ROOM].skip) >= 50, "rejoin forgot the compacted ACK watermark");
    assert_eq!(hub.forward(line_in(ROOM, 1)), Forwarded::Ignored, "old replay was taken again");
    assert_eq!(hub.forward(line_in(ROOM, 51)), Forwarded::Taken, "new line did not progress");
    assert!(hub.rooms[ROOM].journal.as_ref().unwrap().reload().is_ok(), "old replay corrupted the compacted journal");
}

// ── stand-in r9 audit (Claude, 2026-11-01): audit-only tests ──

/// S1: a launch whose fallback loss the journal refuses once, the same instance reconnected
/// (bridge alive) before the loss lands. Once the disk works, the replay of a seq the loss
/// counted is passed over and the next new line is taken.
#[test]
fn standin_r9_reconnect_before_a_held_fallback_loss_lands_still_reaches_new_lines() {
    let path = journal_with_fallback("standin-r9-fallback-reconnect");
    journal::tests::fail_appends(1);
    let next = quiet_recovered(&path);
    let mut hub = lock(&next);
    assert!(!hub.pending.is_empty(), "premise: the fallback's loss waits for the journal");
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.flush_pending();
    assert!(hub.pending.is_empty(), "premise: the disk works again and the loss is in");
    assert_eq!(record_kinds(&path), ["open", "line", "loss", "close"], "premise");
    // The reader reopens at since = 1 and the bridge replays 2, 3, 4, 5 on every open.
    let outcomes: Vec<Forwarded> = (0..3).flat_map(|_| [hub.forward(line_in(ROOM, 2)), hub.forward(line_in(ROOM, 5))]).collect();
    assert_eq!(
        outcomes,
        vec![Forwarded::Ignored, Forwarded::Taken, Forwarded::Ignored, Forwarded::Ignored, Forwarded::Ignored, Forwarded::Ignored],
        "the replay of a seq the loss counted, and the first new line, are refused on every reopen: {:?}",
        hub.journal_errors.get(ROOM).map(|error| error.message.clone())
    );
}

/// S2: a fallback loss already in the journal, written by a life whose sync then failed, is
/// let go at launch only after this life has synced the journal (r9: recovered bytes count as
/// unsynced).
#[test]
fn standin_r9_a_merged_fallback_is_not_dropped_before_the_journal_is_synced() {
    let (hub, path) = journal_hub("standin-r9-fallback-unsynced");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        let file = hub.rooms[ROOM].journal.clone().unwrap();
        file.fail_next(QUIT_LOSS_TRIES);
        hub.lose_unread(ROOM, Some(4));
        assert!(path.join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: fallback written");
        file.fail_next_syncs(1);
        hub.disconnect(ROOM, DisconnectReason::Closed);
        assert_eq!(record_kinds(&path), ["open", "line", "loss"], "premise: the loss is appended, its sync failed");
        assert!(!hub.pending.is_empty(), "premise: still pending for its sync");
    }
    drop(hub);
    journal::tests::fail_syncs(100);
    let next = recovered_hub(&path, 10);
    journal::tests::fail_syncs(0);
    drop(next);
    assert!(
        path.join(format!("{ROOM}@{CREATED}.loss")).exists(),
        "the durable fallback was unlinked while the only other copy of the loss sits in journal bytes no sync of this life covered"
    );
}

/// S3: Disconnect, then Connect of the same instance after its journal finished, then a crash
/// before the reader's first open: at the relaunch (bridge alive) the lines that went by
/// unfollowed are still said, as they are within one life.
#[test]
fn standin_r9_a_recreated_journal_keeps_the_resume_gap_across_a_crash() {
    let (hub, path) = quiet_hub("standin-r9-recreated");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=3 {
            assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
        }
        hub.ack(ROOM, 3, Some(CREATED), Some("900000000000000003".into()));
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
        let id = hub.draining[ROOM][0].0.close_id.clone().unwrap();
        hub.closed(ROOM, Some(CREATED), Some(id));
        assert!(journal_names(&path).is_empty(), "premise: the journal finished");
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        assert_eq!(hub.rooms[ROOM].last_seq, 3, "premise: in this life the reconnect resumes at 3");
    }
    drop(hub);
    let next = quiet_recovered(&path);
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    // The bridge's first frame: the relay rejoined at 10, so 4-10 went by unfollowed.
    hub.on_dropped(ROOM, 0, 10);
    let notices: Vec<String> = records_in(&path).iter()
        .filter(|record| record["t"] == "line" && record["kind"] == "notice")
        .filter_map(|record| record["text"].as_str().map(str::to_string)).collect();
    assert_eq!(notices, vec!["7 lines went by unfollowed".to_string()], "the resume gap 4-10 was dropped in silence");
}

#[test]
fn auditor_r9_refused_reconnect_header_keeps_the_resume_gap() {
    let (hub, path) = quiet_hub("auditor-r9-refused-header-resume");
    {
        let mut hub = lock(&hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        for seq in 1..=3 {
            assert_eq!(hub.forward(line_in(ROOM, seq)), Forwarded::Taken);
        }
        hub.ack(ROOM, 3, Some(CREATED), Some("900000000000000003".into()));
        hub.disconnect(ROOM, DisconnectReason::Disconnected);
        let id = hub.draining[ROOM][0].0.close_id.clone().unwrap();
        hub.closed(ROOM, Some(CREATED), Some(id));
        assert!(journal_names(&path).is_empty(), "premise: earlier file finished");
        journal::tests::fail_appends(1);
        assert!(hub.connect(ROOM, vec![], Some(CREATED)).is_err(), "premise: header append refused");
        journal::tests::fail_appends(0);
        assert!(journal_names(&path).is_empty(), "failed header file was discarded");
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        assert_eq!(hub.rooms[ROOM].seen_through(), 3, "a refused header consumed the resume position");
    }
    drop(hub);
    let next = quiet_recovered(&path);
    let mut hub = lock(&next);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    assert_eq!(hub.on_dropped(ROOM, 0, 10), Forwarded::Taken);
    let notices: Vec<String> = records_in(&path).iter()
        .filter(|record| record["t"] == "line" && record["kind"] == "notice")
        .filter_map(|record| record["text"].as_str().map(str::to_string)).collect();
    assert_eq!(notices, vec!["7 lines went by unfollowed".to_string()], "the gap after a refused header was lost");
}

/// #182 in Discord: a line is posted under the name the room showed when it was said, so a name
/// declared after Connect shows there, and a line addressed to that member names it so too;
/// a line said before the declaration keeps the name it had.
#[test]
fn a_declared_name_is_the_poster_and_the_recipient_from_the_line_it_rides_on() {
    let f = fixture("declared-name", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    let with = |seq: u64, from: &str, to: &str, text: &str, shown: &str| {
        let mut line = mail(seq, from, to, "tell", text);
        line["fromShown"] = serde_json::json!(shown);
        line
    };
    f.stream(ROOM, &[with(1, "peer-a", "everyone", "before the name", "Codex")]);
    wait_until("the first message", || of_kind(&buffer.lines(), "message").len() == 1);
    // Both declare; the roster says so from now on.
    f.members(ROOM, &[("founder-1", "Claude Code / Gyre Assistant"), ("peer-a", "Codex / Gyre Audit"), (relay.as_str(), "Discord")]);
    f.stream(ROOM, &[
        with(2, "peer-a", "everyone", "with the name", "Codex / Gyre Audit"),
        with(3, "founder-1", "peer-a", "to the named one", "Claude Code / Gyre Assistant"),
    ]);
    wait_until("three messages", || of_kind(&buffer.lines(), "message").len() == 3);
    let named: Vec<(String, String)> = of_kind(&buffer.lines(), "message")
        .iter()
        .map(|m| (m["sender"].as_str().unwrap().into(), m["to"].as_str().unwrap().into()))
        .collect();
    assert_eq!(
        named,
        vec![
            ("Codex".into(), "everyone".into()),
            ("Codex / Gyre Audit".into(), "everyone".into()),
            ("Claude Code / Gyre Assistant".into(), "Codex / Gyre Audit".into()),
        ]
    );
}

#[test]
fn auditor_old_sender_snapshot_must_not_rename_a_current_recipient() {
    let f = fixture("old-sender-snapshot", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    // The name was already declared when Discord joins; backlog still contains an older line.
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex / Gyre Audit"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    let mut old = mail(1, "peer-a", "everyone", "tell", "before name");
    old["fromShown"] = serde_json::json!("Codex");
    let mut new = mail(2, "founder-1", "peer-a", "tell", "to named one");
    new["fromShown"] = serde_json::json!("Claude Code");
    f.stream(ROOM, &[old, new]);
    wait_until("two messages", || of_kind(&buffer.lines(), "message").len() == 2);
    let lines = buffer.lines();
    let named = of_kind(&lines, "message");
    assert_eq!(named[0]["sender"], "Codex", "the old sender snapshot must remain old");
    assert_eq!(named[1]["to"], "Codex / Gyre Audit", "an old sender snapshot must not replace the current recipient name");
}

#[test]
fn auditor_a_failed_name_refresh_must_retry_for_the_next_line() {
    let f = fixture("failed-name-refresh", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex / Gyre Audit"), (relay.as_str(), "Discord")]);
    f.source.roster_fails.store(true, Ordering::SeqCst);
    let mut named = mail(1, "peer-a", "everyone", "tell", "my new name");
    named["fromShown"] = serde_json::json!("Codex / Gyre Audit");
    f.stream(ROOM, &[named]);
    wait_until("first message", || of_kind(&buffer.lines(), "message").len() == 1);
    f.source.roster_fails.store(false, Ordering::SeqCst);
    let mut to_named = mail(2, "founder-1", "peer-a", "tell", "to your new name");
    to_named["fromShown"] = serde_json::json!("Claude Code");
    f.stream(ROOM, &[to_named]);
    wait_until("second message", || of_kind(&buffer.lines(), "message").len() == 2);
    let lines = buffer.lines();
    let messages = of_kind(&lines, "message");
    assert_eq!(messages[0]["sender"], "Codex / Gyre Audit");
    assert_eq!(messages[1]["to"], "Codex / Gyre Audit", "a failed roster read must not permanently mark this name checked");
}

// ── the owner's voice (#205), ported onto #199 r12 ──

const OWNER_ID: &str = "323456789012345678";
const THREAD: &str = "423456789012345678";
const OTHER_THREAD: &str = "523456789012345678";

fn the_owner() -> Option<Owner> {
    Some(Owner { id: OWNER_ID.to_string(), username: Some("jkp".to_string()) })
}

/// A Discord message id: a snowflake, as the child hands it.
fn msg_id(n: u64) -> String {
    format!("{}", 600_000_000_000_000_000 + n)
}

fn say_in(room: &str, thread: &str, id: &str, to: Option<&str>, kind: Option<&str>, text: &str, reply_to_seq: Option<u64>) -> FromChild {
    FromChild::Say(Say {
        room: room.to_string(),
        discord_message_id: id.to_string(),
        kind: kind.map(str::to_string),
        to: to.map(str::to_string),
        text: text.to_string(),
        reply_to_seq,
        thread_id: thread.to_string(),
        owner_id: OWNER_ID.to_string(),
        retry: false,
        files: Vec::new(),
    })
}

fn say(room: &str, id: &str, to: Option<&str>, kind: Option<&str>, text: &str, reply_to_seq: Option<u64>) -> FromChild {
    say_in(room, THREAD, id, to, kind, text, reply_to_seq)
}

fn said<'a>(lines: &'a [serde_json::Value], id: &str) -> Option<&'a serde_json::Value> {
    lines.iter().find(|line| line["t"] == "said" && line["discordMessageId"] == id)
}

fn connected(f: &Fixture, room: &str, thread: &str) {
    on_core_event(&f.state.core, FromChild::Connected { room: Some(room.into()), thread_id: Some(thread.into()), created_at: Some(CREATED) });
}

fn posted_texts(f: &Fixture) -> Vec<String> {
    f.acts.posts.lock().unwrap().iter().map(|(_, post, _)| post.text.clone()).collect()
}

#[test]
fn a_say_is_posted_as_the_owner_only_for_a_connected_room_its_own_post_and_the_keychain_owner() {
    let f = fixture_owned("say", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();

    // No post recorded yet for the room: the child cannot be speaking in it.
    on_core_event(&f.state.core, say(ROOM, &msg_id(1), None, None, "too early", None));
    // A room that is not connected.
    on_core_event(&f.state.core, say(OTHER, &msg_id(2), None, None, "elsewhere", None));
    connected(&f, ROOM, THREAD);
    // A post that is not the room's, and an author who is not the owner.
    on_core_event(&f.state.core, say_in(ROOM, OTHER_THREAD, &msg_id(3), None, None, "wrong post", None));
    let mut wrong_owner = say(ROOM, &msg_id(4), None, None, "not the owner", None);
    if let FromChild::Say(inner) = &mut wrong_owner {
        inner.owner_id = "999999999999999999".into();
    }
    on_core_event(&f.state.core, wrong_owner);
    // Premise: the same say, in the right place, is posted — plain text to everyone as a
    // tell, and a Reply as an ask to its sender with the seq it answers.
    on_core_event(&f.state.core, say(ROOM, &msg_id(5), None, None, "hello room", None));
    on_core_event(&f.state.core, say(ROOM, &msg_id(6), Some("peer-a"), None, "and you?", Some(3)));

    wait_until("six answers", || of_kind(&buffer.lines(), "said").len() == 6);
    let lines = buffer.lines();
    for n in 1..=4 {
        let answer = said(&lines, &msg_id(n)).unwrap();
        assert_eq!(answer["ok"], false, "{n}: {answer}");
        assert!(answer["error"].as_str().is_some_and(|error| error.contains("nothing was sent")), "{n}: {answer}");
        assert!(answer.get("seq").is_none(), "no seq, so no 📨");
    }
    assert_eq!(said(&lines, &msg_id(5)).unwrap()["ok"], true);
    assert_eq!(said(&lines, &msg_id(5)).unwrap()["seq"], 7);
    assert_eq!(
        f.acts.posts.lock().unwrap().clone(),
        vec![
            (ROOM.to_string(), OwnerPost { discord_message_id: msg_id(5), to: "everyone".into(), kind: "tell".into(), text: "hello room".into(), in_reply_to: None, approved: None, files: Vec::new() }, APP_WORD.to_string()),
            (ROOM.to_string(), OwnerPost { discord_message_id: msg_id(6), to: "peer-a".into(), kind: "ask".into(), text: "and you?".into(), in_reply_to: Some(3), approved: None, files: Vec::new() }, APP_WORD.to_string()),
        ],
        "only the two in the right place reached the bridge, with the word the room was connected with"
    );
    for (index, line) in buffer.text().lines().enumerate() {
        assert!(!line.contains(APP_WORD), "line {index}: {line}");
    }
}

#[test]
fn the_owner_is_read_from_the_keychain_at_each_say_never_from_config_or_memory() {
    // The config carries the owner's id, as an earlier build kept it; the Keychain does not.
    let f = fixture_with("say-keychain", Some(TOKEN), &[("discordOwnerId", OWNER_ID)]);
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    on_core_event(&f.state.core, say(ROOM, &msg_id(1), None, None, "from the config's owner", None));
    // The Keychain held the owner at launch, then the item was deleted: the copy in memory does
    // not speak for it. (A Keychain that cannot be read at all — a locked Mac — is #325's.)
    *f.owners.record.lock().unwrap() = Some((the_owner().unwrap(), "2026-10-27T00:00:00Z".into()));
    lock(&f.state.hub).owner = the_owner();
    *f.owners.record.lock().unwrap() = None;
    on_core_event(&f.state.core, say(ROOM, &msg_id(2), None, None, "keychain unreadable", None));
    wait_until("two answers", || of_kind(&buffer.lines(), "said").len() == 2);
    for n in [1, 2] {
        let answer = said(&buffer.lines(), &msg_id(n)).unwrap().clone();
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains("No Discord account is paired"), "{answer}");
    }
    assert!(f.acts.posts.lock().unwrap().is_empty());
    // Premise: the item readable again, the same say is posted.
    *f.owners.record.lock().unwrap() = Some((the_owner().unwrap(), "2026-10-27T00:00:00Z".into()));
    on_core_event(&f.state.core, say(ROOM, &msg_id(3), None, None, "readable", None));
    assert_eq!(posted_texts(&f), vec!["readable".to_string()]);
}

#[test]
fn a_say_line_that_does_not_name_its_post_and_author_is_never_posted() {
    let f = fixture_owned("say-unnamed", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let (a, b, c, d, e) = (msg_id(1), msg_id(2), msg_id(3), msg_id(4), "not-a-snowflake");
    let lines = [
        format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{a}","ownerId":"{OWNER_ID}","text":"no post named"}}"#),
        format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{b}","threadId":"{THREAD}","text":"no author named"}}"#),
        format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{c}","threadId":"","ownerId":"","text":"both empty"}}"#),
        format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{e}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"no message id"}}"#),
        // Premise: the same line with both is posted.
        format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{d}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"both named"}}"#),
    ];
    let epoch = lock(&f.state.hub).epoch;
    read_child(Cursor::new(lines.join("\n") + "\n"), &f.state.core, epoch);
    assert_eq!(posted_texts(&f), vec!["both named".to_string()]);
    wait_until("the answers", || said(&buffer.lines(), &d).is_some());
    assert_eq!(said(&buffer.lines(), &c).unwrap()["ok"], false);
    assert_eq!(said(&buffer.lines(), e).unwrap()["ok"], false);
}

#[test]
fn a_say_from_a_child_that_is_no_longer_current_is_not_heard() {
    let f = fixture_owned("say-stale", Some(TOKEN), &[], the_owner());
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let stale = lock(&f.state.hub).epoch;
    lock(&f.state.hub).epoch += 1;
    let line = format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"late"}}"#, msg_id(1));
    read_child(Cursor::new(line.clone() + "\n"), &f.state.core, stale);
    let request = format!(r#"{{"t":"disconnect_request","all":true,"ownerId":"{OWNER_ID}"}}"#);
    read_child(Cursor::new(request.clone() + "\n"), &f.state.core, stale);
    assert!(f.acts.posts.lock().unwrap().is_empty(), "an earlier child's say is not news");
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()]);
    // Premise: the current child's same lines are heard.
    read_child(Cursor::new(line + "\n"), &f.state.core, stale + 1);
    assert_eq!(posted_texts(&f), vec!["late".to_string()]);
}

#[test]
fn a_post_is_bound_to_its_own_room_when_two_rooms_have_the_same_members() {
    let f = fixture_owned("say-two-rooms", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    for room in [ROOM, OTHER] {
        f.members(room, &[("founder-1", "Claude Code"), ("peer-a", "Codex")]);
        f.state.connect(room, APP_WORD).unwrap();
    }
    connected(&f, ROOM, THREAD);
    connected(&f, OTHER, OTHER_THREAD);
    // Room B's post naming room A, and room A's post naming room B: neither is taken.
    on_core_event(&f.state.core, say_in(ROOM, OTHER_THREAD, &msg_id(1), Some("peer-a"), None, "crossed", None));
    on_core_event(&f.state.core, say_in(OTHER, THREAD, &msg_id(2), Some("peer-a"), None, "crossed back", None));
    on_core_event(&f.state.core, say_in(OTHER, OTHER_THREAD, &msg_id(3), Some("peer-a"), None, "in B", None));
    on_core_event(&f.state.core, say_in(ROOM, THREAD, &msg_id(4), Some("peer-a"), None, "in A", None));
    wait_until("four answers", || of_kind(&buffer.lines(), "said").len() == 4);
    let posts: Vec<(String, String)> = f.acts.posts.lock().unwrap().iter().map(|(room, post, _)| (room.clone(), post.text.clone())).collect();
    assert_eq!(posts, vec![(OTHER.to_string(), "in B".to_string()), (ROOM.to_string(), "in A".to_string())]);
}

#[test]
fn an_earlier_instances_post_is_not_where_the_owner_speaks_to_this_one() {
    let f = fixture_owned("say-instance", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    // The child replays an earlier instance of the code (draining) and says its post.
    on_core_event(&f.state.core, FromChild::Connected { room: Some(ROOM.into()), thread_id: Some(OTHER_THREAD.into()), created_at: Some(CREATED - 1) });
    on_core_event(&f.state.core, say_in(ROOM, OTHER_THREAD, &msg_id(1), None, None, "to the old post", None));
    connected(&f, ROOM, THREAD);
    on_core_event(&f.state.core, say_in(ROOM, OTHER_THREAD, &msg_id(2), None, None, "still the old post", None));
    on_core_event(&f.state.core, say(ROOM, &msg_id(3), None, None, "the live post", None));
    wait_until("three answers", || of_kind(&buffer.lines(), "said").len() == 3);
    assert_eq!(posted_texts(&f), vec!["the live post".to_string()]);
}

#[test]
fn a_refused_owner_post_hands_the_reason_and_the_names_back_and_no_seq() {
    let f = fixture_owned("say-refused", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    *f.acts.answer.lock().unwrap() = Some(Err(Refused {
        message: "Nobody in this room goes by \"Bob\".".into(),
        names: Some(vec!["Codex".into(), "Claude Code / Lead".into()]),
    }));
    on_core_event(&f.state.core, say(ROOM, &msg_id(1), Some("Bob"), None, "hi Bob", None));
    wait_until("the answer", || !of_kind(&buffer.lines(), "said").is_empty());
    let lines = buffer.lines();
    let answer = said(&lines, &msg_id(1)).unwrap();
    assert_eq!(answer["ok"], false);
    assert!(answer.get("seq").is_none());
    assert_eq!(answer["error"], "Nobody in this room goes by \"Bob\".");
    assert_eq!(answer["names"], serde_json::json!(["Codex", "Claude Code / Lead"]));
}

#[test]
fn a_retried_say_for_a_room_since_disconnected_says_it_cannot_tell() {
    let f = fixture_owned("say-retry", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    let line = |retry: bool, n: u64| format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"x","retry":{retry}}}"#, msg_id(n));
    let epoch = lock(&f.state.hub).epoch;
    read_child(Cursor::new(line(true, 1) + "\n" + &line(false, 2) + "\n"), &f.state.core, epoch);
    wait_until("two answers", || of_kind(&buffer.lines(), "said").len() == 2);
    let lines = buffer.lines();
    assert!(said(&lines, &msg_id(1)).unwrap()["error"].as_str().unwrap().contains("may or may not have reached the room"), "never claimed unsent");
    assert!(said(&lines, &msg_id(2)).unwrap()["error"].as_str().unwrap().contains("nothing was sent"));
}

#[test]
fn each_message_names_its_sender_id_and_an_ask_to_the_person_is_marked_live_and_after_relaunch() {
    let f = fixture("toowner", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex"), ("peer-b", "Antigravity")]);
    f.stream(ROOM, &[
        mail(1, "peer-a", OWNER_SENDER, "ask", "may I?"),
        mail(2, OWNER_SENDER, "peer-a", "tell", "yes"),
        mail(3, "peer-a", "peer-b", "ask", "and you?"),
        mail(4, "peer-b", OWNER_SENDER, "tell", "done"),
        mail(5, "peer-b", "gyredeck", "ask", "which one?"),
    ]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("five", || of_kind(&buffer.lines(), "message").len() == 5);
    let shape = |lines: &[serde_json::Value]| -> Vec<(String, String, String, bool)> {
        of_kind(lines, "message")
            .iter()
            .map(|m| (m["sender"].as_str().unwrap().into(), m["senderId"].as_str().unwrap_or("-").into(), m["to"].as_str().unwrap().into(), m["toOwner"].as_bool().unwrap()))
            .collect()
    };
    let expected: Vec<(String, String, String, bool)> = vec![
        ("Codex".into(), "peer-a".into(), "You (via Discord)".into(), true),
        ("You (via Discord)".into(), OWNER_SENDER.into(), "Codex".into(), false),
        ("Codex".into(), "peer-a".into(), "Antigravity".into(), false),
        ("Antigravity".into(), "peer-b".into(), "You (via Discord)".into(), false),
        ("Antigravity".into(), "peer-b".into(), "You (via Gyredeck)".into(), true),
    ];
    assert_eq!(shape(&buffer.lines()), expected);

    // Discord took none of them; the app quits and launches again: the journal hands the
    // next child the same sender ids and the same mention (#199 replay, #205 fields).
    lock(&f.state.hub).channel = None;
    f.state.shutdown();
    let next = relaunch(&f);
    let replay = SharedBuf::default();
    lock(&next.hub).attach(ChildChannel::new(Box::new(replay.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    wait_until("the replay", || of_kind(&replay.lines(), "message").len() >= 5);
    let replayed: Vec<(String, String, String, bool)> = shape(&replay.lines()).into_iter().take(5).collect();
    assert_eq!(replayed, expected);
}

#[test]
fn a_journal_written_before_205_replays_with_no_sender_id_and_no_mention() {
    let (hub, path) = journal_hub("pre205");
    let line = r#"{"t":"line","seq":1,"sender":"Codex","to":"everyone","kind":"ask","text":"old","ts":""}"#;
    let open = format!(r#"{{"t":"open","code":"{ROOM}","createdAt":{CREATED},"members":[],"v":1}}"#);
    fs::write(path.join(journal::file_name(ROOM, CREATED)), format!("{open}\n{line}\n")).unwrap();
    let parsed = journal_of(&path, ROOM, CREATED);
    assert_eq!(parsed.batches[0].items.len(), 1);
    let ToChild::Message { sender_id, to_owner, .. } = item_line(ROOM, parsed.batches[0].items[0].clone()) else { panic!("a line") };
    assert_eq!((sender_id, to_owner), (None, false));
    let wire = serde_json::to_value(item_line(ROOM, parsed.batches[0].items[0].clone())).unwrap();
    assert!(wire.get("senderId").is_none(), "{wire}");
    drop(hub);
}

fn disconnect_line(json: &str) -> FromChild {
    serde_json::from_str(json).unwrap()
}

#[test]
fn a_disconnect_request_runs_the_same_disconnect_as_the_button_for_the_named_post_only() {
    let f = fixture_owned("disconnect-request", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6").unwrap();
    connected(&f, ROOM, THREAD);
    connected(&f, OTHER, OTHER_THREAD);

    for refused in [
        // A room nobody connected.
        format!(r#"{{"t":"disconnect_request","room":"sync-zz99","ownerId":"{OWNER_ID}","threadId":"{THREAD}"}}"#),
        // Confirmed by someone other than the paired owner.
        format!(r#"{{"t":"disconnect_request","room":"{ROOM}","ownerId":"999999999999999999","threadId":"{THREAD}"}}"#),
        // Confirmed in another room's post, or in no post.
        format!(r#"{{"t":"disconnect_request","room":"{ROOM}","ownerId":"{OWNER_ID}","threadId":"{OTHER_THREAD}"}}"#),
        format!(r#"{{"t":"disconnect_request","room":"{ROOM}","ownerId":"{OWNER_ID}"}}"#),
    ] {
        on_core_event(&f.state.core, disconnect_line(&refused));
        assert_eq!(f.state.status().connected_rooms.len(), 2, "refused: {refused}");
    }
    // Naming no owner does not parse at all.
    assert!(serde_json::from_str::<FromChild>(r#"{"t":"disconnect_request","all":true}"#).is_err());
    assert!(f.acts.leaves.lock().unwrap().is_empty());

    on_core_event(&f.state.core, disconnect_line(&format!(r#"{{"t":"disconnect_request","room":"{ROOM}","ownerId":"{OWNER_ID}","threadId":"{THREAD}"}}"#)));
    assert_eq!(f.state.status().connected_rooms, vec![OTHER.to_string()], "that room alone");
    assert_eq!(f.acts.leave_words.lock().unwrap().clone(), vec![(ROOM.to_string(), APP_WORD.to_string())], "the relay left it, with its own word");
    wait_until("the disconnect line", || !of_kind(&buffer.lines(), "disconnect").is_empty());
    let lines = buffer.lines();
    let ended: Vec<(&str, &str)> = of_kind(&lines, "disconnect").iter().map(|line| (line["room"].as_str().unwrap(), line["reason"].as_str().unwrap())).collect();
    assert_eq!(ended, vec![(ROOM, "disconnected")], "the post is told Disconnected, not Room closed: the room stays open");
    assert!(!f.state.core.readers.lock().unwrap().contains_key(ROOM), "its reader stopped");

    // Every room at once is the app's own button now, never a request from Discord (owner, 2026-11-02).
    assert_eq!(f.acts.leave_words.lock().unwrap().len(), 1);
}

#[test]
fn a_disconnect_request_for_every_room_disconnects_none_discord_acts_only_on_its_own_post() {
    let f = fixture_owned("disconnect-all-gone", Some(TOKEN), &[], the_owner());
    let _buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6").unwrap();
    connected(&f, ROOM, THREAD);
    connected(&f, OTHER, OTHER_THREAD);
    on_core_event(&f.state.core, disconnect_line(&format!(r#"{{"t":"disconnect_request","all":true,"ownerId":"{OWNER_ID}"}}"#)));
    assert_eq!(f.state.status().connected_rooms.len(), 2, "all, naming no room: nothing");
    assert!(f.acts.leaves.lock().unwrap().is_empty());
}

#[test]
fn a_disconnect_request_carrying_all_is_refused_even_from_its_own_post() {
    let f = fixture_owned("disconnect-all-own-post", Some(TOKEN), &[], the_owner());
    let _buffer = f.attach_buffer();
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6").unwrap();
    connected(&f, ROOM, THREAD);
    connected(&f, OTHER, OTHER_THREAD);
    // Named with its own post, every other check passes: only `all` itself refuses it.
    on_core_event(&f.state.core, disconnect_line(&format!(r#"{{"t":"disconnect_request","all":true,"room":"{ROOM}","ownerId":"{OWNER_ID}","threadId":"{THREAD}"}}"#)));
    assert_eq!(f.state.status().connected_rooms.len(), 2, "no request from Discord carries all");
    assert!(f.acts.leaves.lock().unwrap().is_empty());
}

#[test]
fn a_disconnect_request_with_no_owner_in_the_keychain_does_nothing() {
    let f = fixture("disconnect-noowner", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    // An owner the app once held in memory is not the Keychain's word.
    lock(&f.state.hub).owner = the_owner();
    on_core_event(&f.state.core, disconnect_line(&format!(r#"{{"t":"disconnect_request","all":true,"ownerId":"{OWNER_ID}"}}"#)));
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()]);
}

fn ago(minutes: u64, seconds: u64) -> Instant {
    Instant::now().checked_sub(Duration::from_secs(minutes * 60 + seconds)).expect("an uptime longer than an hour")
}

#[test]
fn a_room_whose_agents_have_all_been_idle_ten_minutes_is_said_quiet_once_a_spell() {
    let f = fixture("quiet", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    let quiet = || of_kind(&buffer.lines(), "quiet").len();
    let now = Instant::now();
    {
        let mut hub = lock(&f.state.hub);
        hub.rooms.get_mut(ROOM).unwrap().connected_at = ago(20, 0);
        assert_eq!(hub.rooms[ROOM].agents, vec!["founder-1".to_string(), "peer-a".to_string()], "the relay is no agent");
        hub.note_presence("founder-1", "turn_complete", ago(12, 0));
        // One agent still mid-turn a minute ago: not quiet.
        hub.note_presence("peer-a", "tool_start", ago(1, 0));
        hub.check_quiet(now);
        // Done, but only nine minutes ago.
        hub.note_presence("peer-a", "turn_complete", ago(9, 0));
        hub.check_quiet(now);
    }
    thread::sleep(Duration::from_millis(100));
    assert_eq!(quiet(), 0, "{:?}", buffer.lines());
    {
        let mut hub = lock(&f.state.hub);
        hub.note_presence("peer-a", "turn_complete", ago(10, 30));
        hub.check_quiet(now);
        hub.check_quiet(now + Duration::from_secs(60));
    }
    wait_until("the quiet line", || quiet() == 1);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(quiet(), 1, "once a spell, not every tick");
    assert_eq!(of_kind(&buffer.lines(), "quiet")[0]["room"], ROOM);
    assert_eq!(f.state.status().connected_rooms, vec![ROOM.to_string()], "quiet never disconnects");
    {
        let mut hub = lock(&f.state.hub);
        hub.note_presence("founder-1", "turn_start", now);
        hub.check_quiet(now + Duration::from_secs(1));
        hub.note_presence("founder-1", "turn_complete", now + Duration::from_secs(2));
        hub.check_quiet(now + Duration::from_secs(5 * 60));
        hub.check_quiet(now + Duration::from_secs(11 * 60));
    }
    wait_until("a second spell", || quiet() == 2);
    let lines = buffer.lines();
    let order: Vec<&str> = lines.iter().filter_map(|line| line["t"].as_str()).filter(|t| *t == "quiet" || *t == "quiet_over").collect();
    assert_eq!(order, vec!["quiet", "quiet_over", "quiet"]);
}

#[test]
fn a_restarted_child_is_told_where_each_rooms_quiet_spell_stands() {
    let f = fixture("quiet-restart", Some(TOKEN));
    let _first = f.attach_buffer();
    f.members(ROOM, &[("founder-1", "Claude Code")]);
    f.members(OTHER, &[("peer-a", "Codex")]);
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6").unwrap();
    {
        let mut hub = lock(&f.state.hub);
        hub.rooms.get_mut(ROOM).unwrap().connected_at = ago(20, 0);
        hub.note_presence("founder-1", "turn_complete", ago(12, 0));
        hub.check_quiet(Instant::now());
        assert!(hub.rooms[ROOM].quiet_said && !hub.rooms[OTHER].quiet_said, "premise");
    }
    // The child dies; while none is attached `send` drops lines, so the new one is told afresh.
    let second = f.attach_buffer();
    wait_until("both rooms connected again", || of_kind(&second.lines(), "connect").len() == 2);
    wait_until("the quiet state", || of_kind(&second.lines(), "quiet").len() + of_kind(&second.lines(), "quiet_over").len() == 2);
    let lines = second.lines();
    let told: Vec<(&str, &str)> = lines
        .iter()
        .filter(|line| line["t"] == "quiet" || line["t"] == "quiet_over")
        .map(|line| (line["room"].as_str().unwrap(), line["t"].as_str().unwrap()))
        .collect();
    assert!(told.contains(&(ROOM, "quiet")) && told.contains(&(OTHER, "quiet_over")), "{told:?}");
    let at = |t: &str, room: &str| lines.iter().position(|line| line["t"] == t && line["room"] == room).unwrap();
    assert!(at("connect", ROOM) < at("quiet", ROOM), "after the room's connect, so the child knows the room");
}

#[test]
fn a_quiet_prompts_request_counts_only_while_the_room_is_quiet_and_for_its_own_instance() {
    let f = fixture_owned("disconnect-quiet", Some(TOKEN), &[], the_owner());
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let at = lock(&f.state.hub).rooms[ROOM].created_at.expect("premise: an instance");
    let request = |created_at: u64, quiet: bool| {
        on_core_event(
            &f.state.core,
            disconnect_line(&format!(r#"{{"t":"disconnect_request","room":"{ROOM}","ownerId":"{OWNER_ID}","threadId":"{THREAD}","createdAt":{created_at},"quiet":{quiet}}}"#)),
        );
    };
    request(at, true);
    assert_eq!(f.state.status().connected_rooms.len(), 1, "work resumed, or the child's word only: not quiet here");
    request(at + 1, false);
    assert_eq!(f.state.status().connected_rooms.len(), 1, "a prompt for another instance of the room");
    lock(&f.state.hub).rooms.get_mut(ROOM).unwrap().quiet_said = true;
    request(at, true);
    assert!(f.state.status().connected_rooms.is_empty(), "quiet here, its own instance");
}

#[test]
fn an_agent_not_heard_from_since_connect_is_not_counted_idle() {
    let f = fixture("quiet-unknown", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    let now = Instant::now();
    {
        let mut hub = lock(&f.state.hub);
        hub.rooms.get_mut(ROOM).unwrap().connected_at = ago(20, 0);
        hub.note_presence("founder-1", "turn_complete", ago(15, 0));
        hub.check_quiet(now);
        hub.check_quiet(now + Duration::from_secs(60 * 60));
    }
    thread::sleep(Duration::from_millis(100));
    assert!(of_kind(&buffer.lines(), "quiet").is_empty(), "an agent not heard from is not idle");
    let mut hub = lock(&f.state.hub);
    hub.note_presence("peer-a", "turn_complete", ago(11, 0));
    hub.check_quiet(now);
    drop(hub);
    wait_until("quiet", || of_kind(&buffer.lines(), "quiet").len() == 1);
}

#[test]
fn what_was_heard_before_connect_or_a_reconnect_does_not_make_a_room_quiet() {
    let f = fixture("quiet-before", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    let quiet = || of_kind(&buffer.lines(), "quiet").len();
    lock(&f.state.hub).note_presence("peer-a", "turn_complete", ago(20, 0));
    f.state.connect(ROOM, APP_WORD).unwrap();
    let now = Instant::now();
    {
        let mut hub = lock(&f.state.hub);
        hub.rooms.get_mut(ROOM).unwrap().connected_at = ago(11, 0);
        hub.check_quiet(now);
    }
    thread::sleep(Duration::from_millis(100));
    assert_eq!(quiet(), 0, "heard before Connect is not heard");
    {
        let mut hub = lock(&f.state.hub);
        hub.note_presence("peer-a", "turn_complete", ago(10, 30));
        hub.check_quiet(now);
    }
    wait_until("quiet", || quiet() == 1);
    // A reconnect starts again: what was heard before it does not count.
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    f.state.connect(ROOM, APP_WORD).unwrap();
    lock(&f.state.hub).check_quiet(Instant::now() + Duration::from_secs(11 * 60));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(quiet(), 1, "nothing heard since the reconnect");
}

#[test]
fn a_session_mid_turn_is_not_idle_until_its_silence_is_stale() {
    let f = fixture("quiet-busy", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("peer-a", "Codex")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    let now = Instant::now();
    {
        let mut hub = lock(&f.state.hub);
        hub.rooms.get_mut(ROOM).unwrap().connected_at = ago(40, 0);
        hub.note_presence("peer-a", "tool_start", ago(12, 0));
        hub.check_quiet(now);
    }
    thread::sleep(Duration::from_millis(100));
    assert!(of_kind(&buffer.lines(), "quiet").is_empty(), "a running tool is work");
    lock(&f.state.hub).check_quiet(now + BUSY_STALE);
    wait_until("quiet once the silence is stale", || of_kind(&buffer.lines(), "quiet").len() == 1);
}

#[test]
fn the_bridge_event_stream_says_who_is_working() {
    let f = fixture("presence", Some(TOKEN));
    let _buffer = f.attach_buffer();
    f.source.events.lock().unwrap().push_back(
        b": gyredeck standalone bridge connected\n\nevent: tool_start\ndata: {\"type\":\"tool_start\",\"conversationId\":\"peer-a\"}\n\nevent: turn_complete\ndata: {\"type\":\"turn_complete\",\"conversationId\":\"founder-1\"}\n\n".to_vec(),
    );
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("both sessions seen", || lock(&f.state.hub).presence.len() == 2);
    let hub = lock(&f.state.hub);
    assert!(hub.presence["peer-a"].busy);
    assert!(!hub.presence["founder-1"].busy);
}

#[test]
fn a_real_bridge_takes_the_owners_say_as_you_via_discord_and_no_one_else_can_speak_so() {
    let port = {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let home = scratch("live-owner");
    fs::create_dir_all(home.join(".config/gyredeck")).unwrap();
    fs::write(home.join(".config/gyredeck/gyredeck.config.json"), format!("{{\"host\":\"127.0.0.1\",\"port\":{port}}}")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../adapters/bridge/gyredeck-bridge.mjs");
    let mut child = Command::new(node())
        .arg(&script)
        .args(["--port", &port.to_string(), "--host", "127.0.0.1", "--parent-stdio", "--broker-handshake"])
        .env("HOME", &home)
        .env("GYREDECK_NO_AGENT_SPAWN", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the bridge");
    child.stdin.as_mut().unwrap().write_all(format!("broker-secret {APP_WORD}\nbroker-ready\n").as_bytes()).unwrap();
    let bridge = LiveBridge { child, home: home.clone() };
    let token_path = home.join(".config/gyredeck/gyredeck.ingest-token");
    wait_until("the bridge to serve", || token_path.exists() && TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok());
    let app = standalone_bridge::BridgeTarget { port, token: fs::read_to_string(&token_path).unwrap().trim().to_string() };
    let call = |target: &standalone_bridge::BridgeTarget, method: &str, path: &str, body: Option<serde_json::Value>, word: Option<&str>| {
        standalone_bridge::bridge_request_to(target, method, path, body.map(|body| body.to_string()), Duration::from_secs(2), word).unwrap()
    };
    let (status, created) = call(&app, "POST", "/sync/rooms", Some(serde_json::json!({ "conversationId": "founder-1" })), Some(APP_WORD));
    assert_eq!(status, 201, "{created}");
    let room = created["room"].as_str().unwrap().to_string();
    assert_eq!(call(&app, "POST", &format!("/sync/rooms/{room}/members"), Some(serde_json::json!({ "conversationId": "peer-a" })), Some(APP_WORD)).0, 200);
    let (status, minted) = call(&app, "POST", &format!("/sync/rooms/{room}/members/peer-a/join-code"), Some(serde_json::json!({})), Some(APP_WORD));
    assert_eq!(status, 200, "{minted}");
    let code = minted["code"].as_str().unwrap();
    assert_eq!(call(&app, "POST", &format!("/sync/rooms/{room}/confirm"), Some(serde_json::json!({ "conversationId": "peer-a", "password": code })), Some(APP_WORD)).0, 200);

    let tokens = Arc::new(MemTokens::default());
    *tokens.token.lock().unwrap() = Some(BotToken::parse(TOKEN).unwrap());
    let owners = Arc::new(MemOwner::default());
    *owners.record.lock().unwrap() = Some((the_owner().unwrap(), "2026-10-27T00:00:00Z".into()));
    let state = DiscordState::with(Deps {
        tokens: Box::new(tokens),
        settings: Arc::new(MemSettings::default()),
        owners: owners as Arc<dyn OwnerStore>,
        losses: Arc::new(MemLoss::default()),
        approvals: Arc::new(MemLoss::default()),
        source: Arc::new(BridgeSource { target: Some(app.clone()) }),
        acts: Arc::new(LiveActs { target: app.clone(), room: room.clone() }),
        state_path: home.join("discord-state.json"),
        log: SupervisorLog::at(None),
    });
    let buffer = SharedBuf::default();
    state.configured.store(true, Ordering::SeqCst);
    lock(&state.hub).attach(ChildChannel::new(Box::new(buffer.clone())), BotToken::parse(TOKEN).unwrap(), String::new());
    lock(&state.hub).ready = true;
    lock(&state.hub).forum_id = Some("223456789012345678".to_string());
    state.connect(&room, APP_WORD).expect("connect through the real join");
    on_core_event(&state.core, FromChild::Connected { room: Some(room.clone()), thread_id: Some(THREAD.into()), created_at: None });

    let speaker = app.clone();
    // In a member's name: the broker's word stands in for its own key (#294).
    let (status, asked) = call(&speaker, "POST", &format!("/mail/{room}"), Some(serde_json::json!({ "from": "peer-a", "to": OWNER_SENDER, "kind": "ask", "text": "may I start?" })), Some(APP_WORD));
    assert_eq!(status, 202, "{asked}");
    let asked_seq = asked["seq"].as_u64().unwrap();
    wait_until("the ask, relayed", || of_kind(&buffer.lines(), "message").iter().any(|m| m["seq"] == asked_seq));
    let relayed = of_kind(&buffer.lines(), "message").into_iter().find(|m| m["seq"] == asked_seq).unwrap().clone();
    assert_eq!((relayed["senderId"].as_str(), relayed["to"].as_str(), relayed["toOwner"].as_bool()), (Some("peer-a"), Some("You (via Discord)"), Some(true)));

    // A Discord Reply to that ask: addressed by the sender's raw id, answering its seq.
    let say_live = |id: &str, to: Option<&str>, kind: Option<&str>, text: &str, reply: Option<u64>| {
        on_core_event(&state.core, FromChild::Say(Say {
            room: room.clone(),
            discord_message_id: id.to_string(),
            kind: kind.map(str::to_string),
            to: to.map(str::to_string),
            text: text.to_string(),
            reply_to_seq: reply,
            thread_id: THREAD.to_string(),
            owner_id: OWNER_ID.to_string(),
            retry: false,
            files: Vec::new(),
        }));
    };
    let answers = |id: &str| -> Vec<serde_json::Value> { buffer.lines().into_iter().filter(|line| line["t"] == "said" && line["discordMessageId"] == id).collect() };
    let answer_n = |id: &str, nth: usize| -> serde_json::Value {
        wait_until("the answer", || answers(id).len() > nth);
        answers(id)[nth].clone()
    };
    say_live(&msg_id(1), Some("peer-a"), Some("ask"), "yes, go ahead", Some(asked_seq));
    let answer = answer_n(&msg_id(1), 0);
    assert_eq!(answer["ok"], true, "{answer}");
    let seq = answer["seq"].as_u64().unwrap();
    // An address nobody in the room goes by is refused, with the names that work.
    say_live(&msg_id(2), Some("Bob"), None, "hi Bob", None);
    let refused = answer_n(&msg_id(2), 0);
    assert_eq!(refused["ok"], false, "{refused}");
    let names: Vec<&str> = refused["names"].as_array().unwrap().iter().map(|name| name.as_str().unwrap()).collect();
    assert!(names.contains(&"Agent / #peer-a") && !names.contains(&"Discord"), "{names:?}");

    // What the room holds, read on the app's word (#274: a member's read takes its own key).
    let read = || call(&app, "GET", &format!("/mail/{room}?as={}&since=0", relay_member(&room)), None, Some(APP_WORD)).1;
    let messages = read()["messages"].as_array().unwrap().clone();
    let posted = messages.iter().find(|m| m["seq"] == seq).unwrap().clone();
    assert_eq!(posted["from"], OWNER_SENDER);
    assert_eq!(posted["to"], "peer-a");
    assert_eq!(posted["kind"], "ask");
    assert_eq!(posted["text"], "yes, go ahead");
    assert_eq!(posted["inReplyTo"], asked_seq);
    // It comes back to the child as itself, so the child can skip it and keep its count.
    wait_until("the owner's line, relayed", || of_kind(&buffer.lines(), "message").iter().any(|m| m["seq"] == seq));
    let echoed = of_kind(&buffer.lines(), "message").into_iter().find(|m| m["seq"] == seq).unwrap().clone();
    assert_eq!((echoed["sender"].as_str(), echoed["senderId"].as_str()), (Some("You (via Discord)"), Some(OWNER_SENDER)));

    // Two Discord messages with the same words are two messages; the same one sent again is
    // the first. Through the child's line, the app's check and the real bridge.
    let ping = |n: u64| {
        let line = format!(r#"{{"t":"say","room":"{room}","discordMessageId":"{}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","kind":"tell","to":"everyone","text":"ping"}}"#, msg_id(n));
        let epoch = lock(&state.hub).epoch;
        read_child(Cursor::new(line + "\n"), &state.core, epoch);
    };
    let seq_of = |n: u64, nth: usize| {
        let answer = answer_n(&msg_id(n), nth);
        assert_eq!(answer["ok"], true, "{answer}");
        answer["seq"].as_u64().unwrap()
    };
    ping(10);
    let first = seq_of(10, 0);
    ping(11);
    let second = seq_of(11, 0);
    assert_ne!(first, second, "two pings are two messages");
    ping(10);
    assert_eq!(seq_of(10, 1), first, "a retry of one is that one");
    let pings = read()["messages"].as_array().unwrap().iter().filter(|m| m["from"] == OWNER_SENDER && m["text"] == "ping").count();
    assert_eq!(pings, 2);

    // Nobody else speaks as the owner: not on the machine token alone.
    let (status, body) = call(&app, "POST", &format!("/mail/{room}"), Some(serde_json::json!({ "from": OWNER_SENDER, "to": "everyone", "text": "forged" })), None);
    assert_eq!((status, body["error"].as_str()), (403, Some("reserved_sender")), "{body}");
    drop(state);
    drop(bridge);
}

// The asker's yes/no flag (#205, owner 2026-11-02): carried from the room to the child on an
// ask only, and kept by the journal through a compaction and a relaunch.
fn yes_no_frame(seq: u64, kind: &str, yes_no: serde_json::Value) -> serde_json::Value {
    let mut frame = mail(seq, "peer-a", "everyone", kind, &format!("q{seq}"));
    frame["yesNo"] = yes_no;
    frame
}

#[test]
fn an_asks_yes_no_flag_reaches_the_child_and_nothing_else_carries_one() {
    let f = fixture("yes-no-wire", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.stream(ROOM, &[
        yes_no_frame(1, "ask", serde_json::json!(true)),
        mail(2, "peer-a", "everyone", "ask", "q2"),
        yes_no_frame(3, "tell", serde_json::json!(true)),
        yes_no_frame(4, "ask", serde_json::json!(false)),
    ]);
    wait_until("four lines", || of_kind(&buffer.lines(), "message").len() == 4);
    let all = buffer.lines();
    let lines = of_kind(&all, "message");
    let flag = |seq: u64| lines.iter().find(|line| line["seq"] == seq).map(|line| line.get("yesNo").cloned());
    assert_eq!(flag(1), Some(Some(serde_json::json!(true))), "a yes/no ask says so");
    for seq in [2, 3, 4] {
        assert_eq!(flag(seq), Some(None), "seq {seq}: no flag, a tell with one, or false: none reaches the child");
    }
}

#[test]
fn a_yes_no_flag_outlives_a_compaction_and_a_relaunch_and_old_lines_have_none() {
    let f = fixture("yes-no-journal", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.stream(ROOM, &[
        mail(1, "peer-a", "everyone", "tell", "one"),
        mail(2, "peer-a", "everyone", "tell", "two"),
        mail(3, "peer-a", "everyone", "tell", "three"),
        yes_no_frame(4, "ask", serde_json::json!(true)),
    ]);
    wait_until("four lines", || of_kind(&buffer.lines(), "message").len() == 4);
    {
        let hub = lock(&f.state.hub);
        let file = hub.rooms[ROOM].journal.as_ref().unwrap();
        file.append(&journal::Record::Ack { seq: 3, msg: None }).unwrap();
        assert!(file.compact().unwrap(), "premise: the acked lines compact away");
    }
    let path = journal_path(&f);
    let (_next, handed) = launch_wire(&path, Moment::Launch).unwrap();
    let replayed: Vec<&serde_json::Value> = handed.iter().filter(|line| line["t"] == "message").collect();
    assert_eq!(replayed.iter().map(|line| line["seq"].as_u64().unwrap()).collect::<Vec<_>>(), vec![4], "premise: only the unacked ask is replayed");
    assert_eq!(replayed[0]["yesNo"], serde_json::json!(true), "the flag came back from the journal");
    let old: journal::Record = serde_json::from_str(r#"{"t":"line","seq":9,"sender":"Codex","to":"everyone","kind":"ask","text":"x","ts":""}"#)
        .expect("a line written before the flag still parses");
    assert!(!serde_json::to_string(&old).unwrap().contains("yesNo"), "a line from before the flag has none");
}

// Files in a room (#375): a say names only files in its own room's attachments folder, the body
// to the bridge carries `files` only when there are some, and a line's files reach the child and
// the journal.

/// A file of `bytes` at `<fixture>/attachments/<room>/<name>`, as the connector downloads one.
fn attachment(f: &Fixture, room: &str, name: &str) -> FileRef {
    let folder = f.dir.join(ATTACHMENTS_DIR).join(room);
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join(name);
    fs::write(&path, b"hello").unwrap();
    file_ref(&path.display().to_string(), name)
}

fn file_ref(path: &str, name: &str) -> FileRef {
    FileRef { path: path.to_string(), name: name.to_string(), kind: "text/plain".to_string(), size: 5 }
}

fn say_files(id: &str, text: &str, files: Vec<FileRef>) -> FromChild {
    let mut line = say(ROOM, id, None, None, text, None);
    if let FromChild::Say(inner) = &mut line {
        inner.files = files;
    }
    line
}

#[test]
fn a_say_names_only_files_in_its_own_rooms_folder_and_at_most_ten() {
    let f = fixture_owned("say-files", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let own = attachment(&f, ROOM, "own.txt");
    let other_room = attachment(&f, OTHER, "other.txt");
    let elsewhere = f.dir.join("elsewhere.txt");
    fs::write(&elsewhere, b"secret").unwrap();
    let room_folder = f.dir.join(ATTACHMENTS_DIR).join(ROOM);
    std::os::unix::fs::symlink(&elsewhere, room_folder.join("link.txt")).unwrap();
    let dotdot = room_folder.join("..").join(OTHER).join("other.txt").display().to_string();
    let relative = "../".repeat(std::env::current_dir().unwrap().components().count()) + own.path.trim_start_matches('/');
    assert!(fs::metadata(&relative).is_ok(), "premise: the relative path names a file");
    let refused = [
        (1, other_room.clone()),
        (2, file_ref(&dotdot, "dotdot.txt")),
        // Relative, though from this process's folder it names the room's own file.
        (3, file_ref(&relative, "relative.txt")),
        (4, file_ref(&elsewhere.display().to_string(), "elsewhere.txt")),
        (5, file_ref(&room_folder.join("link.txt").display().to_string(), "link.txt")),
        (6, file_ref(&room_folder.display().to_string(), "folder")),
        (7, file_ref(&room_folder.join("missing.txt").display().to_string(), "missing.txt")),
    ];
    for (n, file) in &refused {
        on_core_event(&f.state.core, say_files(&msg_id(*n), "a file", vec![own.clone(), file.clone()]));
    }
    on_core_event(&f.state.core, say_files(&msg_id(8), "eleven", vec![own.clone(); 11]));
    // Premise: the room's own files go, ten of them too.
    on_core_event(&f.state.core, say_files(&msg_id(9), "one", vec![own.clone()]));
    on_core_event(&f.state.core, say_files(&msg_id(10), "ten", vec![own.clone(); 10]));
    wait_until("ten answers", || of_kind(&buffer.lines(), "said").len() == 10);
    let lines = buffer.lines();
    for (n, file) in &refused {
        let answer = said(&lines, &msg_id(*n)).unwrap();
        assert_eq!(answer["ok"], false, "{n}: {answer}");
        assert_eq!(answer["error"], format!("{} is not a file this room was given, so nothing was sent", file.name), "{n}");
    }
    assert_eq!(said(&lines, &msg_id(8)).unwrap()["error"], "At most 10 files go in one message, so nothing was sent");
    let posts = f.acts.posts.lock().unwrap().clone();
    assert_eq!(posts.iter().map(|(_, post, _)| (post.text.as_str(), post.files.len())).collect::<Vec<_>>(), vec![("one", 1), ("ten", 10)], "only the room's own files reached the bridge");
    assert_eq!(posts[0].1.files, vec![own]);
}

#[test]
fn a_room_folder_that_is_a_link_lends_its_files_no_trust() {
    let f = fixture_owned("say-files-link", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let elsewhere = f.dir.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("id_ed25519"), b"secret").unwrap();
    fs::create_dir_all(f.dir.join(ATTACHMENTS_DIR)).unwrap();
    let room_folder = f.dir.join(ATTACHMENTS_DIR).join(ROOM);
    std::os::unix::fs::symlink(&elsewhere, &room_folder).unwrap();
    let through = file_ref(&room_folder.join("id_ed25519").display().to_string(), "id_ed25519");
    on_core_event(&f.state.core, say_files(&msg_id(1), "a key", vec![through]));
    // Premise: the same folder made real, a file in it goes.
    fs::remove_file(&room_folder).unwrap();
    let own = attachment(&f, ROOM, "own.txt");
    on_core_event(&f.state.core, say_files(&msg_id(2), "real", vec![own]));
    wait_until("two answers", || of_kind(&buffer.lines(), "said").len() == 2);
    assert_eq!(said(&buffer.lines(), &msg_id(1)).unwrap()["error"], "id_ed25519 is not a file this room was given, so nothing was sent");
    assert_eq!(posted_texts(&f), vec!["real".to_string()]);
}

#[test]
fn an_owner_posts_body_carries_files_only_when_it_has_some_and_only_their_paths() {
    let post = OwnerPost {
        discord_message_id: msg_id(1),
        to: "peer-a".into(),
        kind: "ask".into(),
        text: "look".into(),
        in_reply_to: Some(4),
        approved: None,
        files: Vec::new(),
    };
    // The body as it was before files existed, key for key.
    assert_eq!(
        owner_post_body(&post),
        serde_json::json!({ "from": OWNER_SENDER, "to": "peer-a", "kind": "ask", "text": "look", "discordMessageId": msg_id(1), "inReplyTo": 4 })
    );
    let with = OwnerPost { files: vec![file_ref("/a/b.png", "b.png"), file_ref("/a/c.txt", "c.txt")], ..post };
    assert_eq!(
        owner_post_body(&with),
        serde_json::json!({ "from": OWNER_SENDER, "to": "peer-a", "kind": "ask", "text": "look", "discordMessageId": msg_id(1), "inReplyTo": 4, "files": [{ "path": "/a/b.png" }, { "path": "/a/c.txt" }] }),
        "the bridge reads name, type and size itself"
    );
}

#[test]
fn a_lines_files_reach_the_child_and_the_journal_and_a_path_outside_the_room_never_does() {
    let f = fixture("files-wire", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let own = attachment(&f, ROOM, "own.txt");
    let other_room = attachment(&f, OTHER, "other.txt");
    let mut with_files = mail(1, "peer-a", "everyone", "tell", "see this");
    with_files["files"] = serde_json::to_value(vec![own.clone()]).unwrap();
    let mut outside = mail(2, "peer-a", "everyone", "tell", "and this");
    outside["files"] = serde_json::to_value(vec![own.clone(), other_room]).unwrap();
    f.stream(ROOM, &[with_files, outside, mail(3, "peer-a", "everyone", "tell", "no files")]);
    wait_until("three lines", || of_kind(&buffer.lines(), "message").len() == 3);
    let all = buffer.lines();
    let lines = of_kind(&all, "message");
    let own_json = serde_json::to_value(vec![own.clone()]).unwrap();
    assert_eq!(lines[0]["files"], own_json);
    assert_eq!(lines[0]["files"][0]["type"], "text/plain", "the kind goes out as `type`");
    assert_eq!(lines[1]["files"], own_json, "the other room's file is left out");
    assert_eq!(lines[1]["text"], "and this\n(file not relayed: other.txt)");
    assert!(lines[2].get("files").is_none(), "a line with none carries no `files`: {}", lines[2]);

    let path = journal_path(&f);
    let (_next, handed) = launch_wire(&path, Moment::Launch).unwrap();
    let replayed: Vec<&serde_json::Value> = handed.iter().filter(|line| line["t"] == "message").collect();
    assert_eq!(replayed.len(), 3, "premise: all three are replayed");
    assert_eq!(replayed[0]["files"], own_json, "the files came back from the journal");
    assert!(replayed[2].get("files").is_none());
    let old: journal::Record = serde_json::from_str(r#"{"t":"line","seq":9,"sender":"Codex","to":"everyone","kind":"tell","text":"x","ts":""}"#)
        .expect("a line written before files still parses");
    assert!(matches!(&old, journal::Record::Line { files, .. } if files.is_empty()));
    assert!(!serde_json::to_string(&old).unwrap().contains("files"), "and is written back without them");
}

#[test]
fn a_token_macos_will_not_hand_over_is_said_so_never_shown_as_not_set_up() {
    let f = fixture("keychain-refused", Some(TOKEN));
    f.tokens.refuse_read.store(true, Ordering::SeqCst);
    f.state.start(node(), PathBuf::from("/nonexistent/connector.mjs")).unwrap();
    let status = f.state.status();
    assert!(!status.configured);
    let refused = status.keychain_refused.get("token").expect("the refusal is reported");
    assert!(refused.contains("-25293"), "{refused}");
    f.tokens.refuse_read.store(false, Ordering::SeqCst);
    // The connector path is fake here, so the restart after the save fails; the save did not.
    let _ = f.state.set_token(TOKEN, None);
    assert!(f.state.status().keychain_refused.is_empty(), "a saved token puts it right");
}

// Codex's #288 finding: a refused Keychain read must stay said until it is put right, not be
// wiped by the child coming up (which clears its own errors).
#[test]
fn a_refused_owner_read_stays_shown_after_the_child_is_ready_and_clears_once_paired_again() {
    let f = fixture_built("owner-refused-ready", Some(TOKEN), &[], None, true);
    let _buffer = f.attach_buffer();
    let shown = |f: &Fixture| serde_json::to_string(&f.state.status()).unwrap();
    assert!(shown(&f).contains("could not read its saved Discord owner"), "premise: said at launch: {}", shown(&f));
    on_child_event(
        &f.state.hub,
        f.owners.as_ref(),
        FromChild::Ready { bot: Bot { id: "42".into(), username: "Gyre Bot".into() }, application_id: "123456789012345678".into(), forums: vec![] },
    );
    assert!(shown(&f).contains("could not read its saved Discord owner"), "the child's Ready does not wipe a Keychain refusal: {}", shown(&f));
    f.owners.refuse_read.store(false, Ordering::SeqCst);
    f.state.start_pairing().unwrap();
    let round = current_round(&f);
    paired_in(&f, Some(&round));
    assert!(!shown(&f).contains("could not read its saved Discord owner"), "a new pairing that saved puts it right: {}", shown(&f));
}

// Codex's #288 finding: an owner item that is there but unreadable as a record is not "nobody
// paired". The read says so, and the item is left as it is.
#[test]
fn an_owner_record_that_cannot_be_read_is_an_error_never_no_owner() {
    let good = br#"{"id":"323456789012345678","username":"jkp","pairedAt":"2026-11-03T00:00:00Z"}"#;
    assert_eq!(owner_record(Some(good.to_vec())).unwrap().map(|o| o.id), Some("323456789012345678".to_string()));
    assert_eq!(owner_record(None).unwrap(), None, "no item: nobody paired");
    for bad in [&b"not json"[..], br#"{"id":42,"username":"jkp"}"#, br#"{"id":"not-a-snowflake","username":"jkp"}"#, br#"{"username":"jkp"}"#] {
        assert!(owner_record(Some(bad.to_vec())).is_err(), "{}", String::from_utf8_lossy(bad));
    }
}

// ── #282: a loss both disk writes refused is kept in the Keychain and said after relaunch ──

fn quit_with_both_loss_writes_refused(name: &str) -> Fixture {
    journal::tests::set_fail_loss_write(true);
    let f = quit_with_failing_loss_write(name, None);
    journal::tests::set_fail_loss_write(false);
    f
}

fn marks_of(f: &Fixture) -> Option<LossMarks> {
    f.losses.bytes.lock().unwrap().as_ref().map(|bytes| serde_json::from_slice(bytes).unwrap())
}

fn loss_mark(room: &str, n: u64) -> LossMark {
    LossMark { room: room.to_string(), at: CREATED, record: journal::Record::Loss { seq: 2, n, label: UNREAD_AT_QUIT.into(), through: Some(1 + n) } }
}

fn keep(f: &Fixture, marks: &LossMarks) {
    *f.losses.bytes.lock().unwrap() = Some(serde_json::to_vec(marks).unwrap());
}

#[test]
fn c1_a_loss_both_disk_writes_refused_is_said_after_relaunch_with_its_count() {
    let f = quit_with_both_loss_writes_refused("282-c1");
    assert!(!journal_path(&f).join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: the fallback file was refused too");
    let marks = marks_of(&f).expect("kept in the Keychain");
    assert_eq!(marks.marks.iter().map(|mark| (mark.room.as_str(), mark.at, lost_lines(&mark.record))).collect::<Vec<_>>(), vec![(ROOM, CREATED, 3)]);
    let next = relaunch(&f);
    let held = held_seqs_texts(&lock(&next.hub));
    assert_eq!(held.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(), vec![1, 2], "the loss is the next line, before the close");
    assert!(held[1].1.contains('3'), "with its count: {}", held[1].1);
}

#[test]
fn c2_once_journalled_the_keychain_lets_it_go_and_a_second_relaunch_does_not_say_it_again() {
    let f = quit_with_both_loss_writes_refused("282-c2");
    let next = relaunch(&f);
    wait_until("the loss in the journal, the mark gone", || marks_of(&f).is_none());
    assert!(next.status().journal_errors.keys().all(|key| !key.starts_with("loss:")));
    drop(next);
    let again = relaunch(&f);
    assert_eq!(held_seqs(&lock(&again.hub), ROOM), vec![1, 2], "said once: the journal's copy, nothing added");
}

#[test]
fn c3_a_relaunch_that_cannot_journal_it_leaves_it_for_the_next() {
    let f = quit_with_both_loss_writes_refused("282-c3");
    journal::tests::fail_appends(u32::MAX);
    let next = relaunch(&f);
    journal::tests::fail_appends(0);
    assert!(marks_of(&f).is_some(), "not journalled, so still kept");
    drop(next);
    let again = relaunch(&f);
    assert_eq!(held_seqs(&lock(&again.hub), ROOM), vec![1, 2]);
    wait_until("landed this time", || marks_of(&f).is_none());
}

#[test]
fn c4_a_fallback_file_and_a_mark_for_the_same_quit_say_it_once() {
    let f = quit_with_failing_loss_write("282-c4", None);
    assert!(journal_path(&f).join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: the fallback file holds it");
    keep(&f, &LossMarks { marks: vec![loss_mark(ROOM, 3)], ..LossMarks::default() });
    let next = relaunch(&f);
    assert_eq!(held_seqs(&lock(&next.hub), ROOM), vec![1, 2]);
    wait_until("both let go once journalled", || marks_of(&f).is_none());
}

#[test]
fn c5_a_mark_no_journal_takes_up_is_shown_until_remove() {
    let f = fixture("282-c5", Some(TOKEN));
    keep(&f, &LossMarks { marks: vec![loss_mark("sync-zz99", 4)], overflow_instances: 2, overflow_lines: 9 });
    let next = relaunch(&f);
    let errors = next.status().journal_errors;
    let shown = |key: &str| errors.get(key).map(|error| (error.code.clone(), error.message.clone()));
    let (code, message) = shown(&format!("loss:sync-zz99@{CREATED}")).expect("shown");
    assert_eq!(code, LOSS_UNRECORDED);
    assert!(message.contains("4 lines of sync-zz99"), "{message}");
    assert!(shown("loss:more").is_some_and(|(_, message)| message.contains("9 more lines in 2 more rooms")), "{errors:?}");
    next.remove(Some(APP_WORD)).unwrap();
    assert!(marks_of(&f).is_none(), "Remove lets it go");
    assert!(next.status().journal_errors.keys().all(|key| !key.starts_with("loss:")));
}

#[test]
fn c5_a_keychain_record_that_cannot_be_read_is_shown_and_never_written_over() {
    for (name, refuse, bytes) in [("282-c5-refused", true, None), ("282-c5-malformed", false, Some(b"not json".to_vec()))] {
        let f = fixture(name, Some(TOKEN));
        f.losses.refuse_read.store(refuse, Ordering::SeqCst);
        *f.losses.bytes.lock().unwrap() = bytes.clone();
        let next = relaunch(&f);
        assert!(next.status().journal_errors.get("loss:keychain").is_some_and(|error| error.code == LOSS_UNRECORDED), "{name}: shown");
        // A quit's loss now has nowhere to go: said in memory, the unreadable record kept as it is.
        let record = journal::Record::Loss { seq: 2, n: 3, label: UNREAD_AT_QUIT.into(), through: None };
        lock(&next.hub).mark_loss(ROOM, CREATED, &record);
        assert!(lock(&next.hub).journal_errors.get(ROOM).is_some_and(|error| error.message.contains("could not be read")), "{name}");
        assert_eq!(f.losses.writes.load(Ordering::SeqCst), 0, "{name}: nothing written over it");
        assert_eq!(*f.losses.bytes.lock().unwrap(), bytes, "{name}");
    }
}

/// #211: keep-awake hears every room followed and let go, straight from the hub.
#[test]
fn the_followed_rooms_are_told_on_connect_and_on_disconnect() {
    let f = fixture("on-rooms", Some(TOKEN));
    let _buffer = f.attach_buffer();
    let told = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let sink = Arc::clone(&told);
    f.state.on_rooms(Arc::new(move |rooms| sink.lock().unwrap().push(rooms)));
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.disconnect(ROOM, Some(APP_WORD)).unwrap();
    assert_eq!(*told.lock().unwrap(), vec![vec![], vec![ROOM.to_string()], vec![]]);
}

// ---- #206 /status: asked by the child, answered by the app from what it holds ----

fn status_ask(f: &Fixture, buffer: &SharedBuf, json: String) -> Vec<serde_json::Value> {
    let before = of_kind(&buffer.lines(), "status").len();
    on_core_event(&f.state.core, serde_json::from_str::<FromChild>(&json).expect("a status request parses"));
    wait_until("the status answer", || of_kind(&buffer.lines(), "status").len() > before);
    of_kind(&buffer.lines(), "status").into_iter().skip(before).cloned().collect()
}

#[test]
fn status_in_a_post_answers_that_room_instance_with_its_agents_and_what_they_last_did() {
    let f = fixture_owned("status-room", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("founder-1", "Claude Code / Gyre Assistant"), ("peer-a", "Codex / Gyre Audit"), (relay_member(ROOM).as_str(), "Discord")]);
    // Heard before this Connect: not known to hold now, so "not heard from since connect".
    lock(&f.state.hub).note_presence("founder-1", "turn_complete", Instant::now());
    thread::sleep(Duration::from_millis(5));
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let created = lock(&f.state.hub).rooms[ROOM].created_at.unwrap();
    lock(&f.state.hub).note_presence("peer-a", "tool_start", Instant::now());
    let answers = status_ask(&f, &buffer, format!(r#"{{"t":"status_request","requestId":"r1","ownerId":"{OWNER_ID}","channelId":"{THREAD}","threadId":"{THREAD}","room":"{ROOM}","createdAt":{created}}}"#));
    let room = &answers[0]["room"];
    assert_eq!(answers[0]["requestId"], "r1");
    assert_eq!(room["room"], ROOM);
    let members: Vec<(String, String)> = room["members"].as_array().unwrap().iter().map(|m| (m["name"].as_str().unwrap().to_string(), m["state"].as_str().unwrap().to_string())).collect();
    assert_eq!(members, vec![("Claude Code / Gyre Assistant".to_string(), "unknown".to_string()), ("Codex / Gyre Audit".to_string(), "working".to_string())], "the agents only, never the relay");
    assert!(room["usage"].is_array());
}

#[test]
fn status_is_refused_to_anyone_but_the_keychain_owner_and_for_a_post_or_instance_that_is_not_current() {
    let f = fixture_owned("status-refused", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let created = lock(&f.state.hub).rooms[ROOM].created_at.unwrap();
    for (json, why) in [
        (format!(r#"{{"t":"status_request","requestId":"a","ownerId":"999999999999999999","channelId":"{THREAD}","threadId":"{THREAD}","room":"{ROOM}","createdAt":{created}}}"#), "another person"),
        (format!(r#"{{"t":"status_request","requestId":"b","ownerId":"{OWNER_ID}","channelId":"{OTHER_THREAD}","threadId":"{OTHER_THREAD}","room":"{ROOM}","createdAt":{created}}}"#), "another post"),
        (format!(r#"{{"t":"status_request","requestId":"c","ownerId":"{OWNER_ID}","channelId":"{THREAD}","threadId":"{THREAD}","room":"{ROOM}","createdAt":{}}}"#, created + 1), "another instance"),
        (format!(r#"{{"t":"status_request","requestId":"d","ownerId":"999999999999999999","channelId":"C1"}}"#), "another person, every room"),
    ] {
        let answers = status_ask(&f, &buffer, json);
        let last = answers.last().unwrap();
        assert!(last["error"].is_string(), "{why}: {last}");
        assert!(last.get("room").is_none_or(serde_json::Value::is_null) && last.get("rooms").is_none_or(serde_json::Value::is_null), "{why}: nothing about any room");
    }
}

#[test]
fn c5_past_the_cap_the_oldest_are_counted_together_never_dropped() {
    let (hub, _path) = journal_hub("282-cap");
    let store = Arc::new(MemLoss::default());
    let mut hub = lock(&hub);
    hub.losses = Some(Arc::clone(&store) as Arc<dyn LossStore>);
    for i in 0..LOSS_MARKS_MAX + 2 {
        let record = journal::Record::Loss { seq: 2, n: i as u64 + 1, label: UNREAD_AT_QUIT.into(), through: None };
        hub.mark_loss(&format!("sync-{i:04}"), CREATED, &record);
    }
    let marks: LossMarks = serde_json::from_slice(store.bytes.lock().unwrap().as_ref().unwrap()).unwrap();
    assert_eq!(marks.marks.len(), LOSS_MARKS_MAX);
    assert_eq!((marks.overflow_instances, marks.overflow_lines), (2, 1 + 2), "the two oldest, counted");
}

#[test]
fn c3_a_mark_whose_delete_failed_is_let_go_by_the_next_launch_without_saying_it_twice() {
    let f = quit_with_both_loss_writes_refused("282-c3-delete");
    f.losses.refuse_delete.store(true, Ordering::SeqCst);
    let next = relaunch(&f);
    wait_until("journalled", || lock(&next.hub).pending.is_empty());
    assert!(marks_of(&f).is_some(), "premise: the delete was refused, so the Keychain still holds it");
    drop(next);
    f.losses.refuse_delete.store(false, Ordering::SeqCst);
    let again = relaunch(&f);
    assert_eq!(held_seqs(&lock(&again.hub), ROOM), vec![1, 2], "the journal's copy only");
    assert!(marks_of(&f).is_none(), "found in the journal, so let go");
}

#[test]
fn c5_a_keychain_record_holding_anything_but_a_loss_is_unreadable_never_skipped() {
    let f = quit_with_both_loss_writes_refused("282-c5-not-loss");
    assert!(!journal_path(&f).join(format!("{ROOM}@{CREATED}.loss")).exists(), "premise: both disk writes refused");
    let not_a_loss = serde_json::json!({ "marks": [{ "room": ROOM, "at": CREATED, "record": { "t": "close", "id": "x", "reason": "ended", "at": 1 } }] });
    let bytes = serde_json::to_vec(&not_a_loss).unwrap();
    *f.losses.bytes.lock().unwrap() = Some(bytes.clone());
    let next = relaunch(&f);
    assert!(next.status().journal_errors.get("loss:keychain").is_some_and(|error| error.code == LOSS_UNRECORDED), "{:?}", next.status().journal_errors);
    assert_eq!(*f.losses.bytes.lock().unwrap(), Some(bytes), "kept as it is");
}

#[test]
fn status_outside_a_post_lists_every_connected_room_with_its_agents_counted() {
    let f = fixture_owned("status-all", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.members(ROOM, &[("founder-1", "Claude Code"), ("peer-a", "Codex"), (relay_member(ROOM).as_str(), "Discord")]);
    f.acts.founded.lock().unwrap().push(OTHER.to_string());
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.state.connect(OTHER, "b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6").unwrap();
    let answers = status_ask(&f, &buffer, format!(r#"{{"t":"status_request","requestId":"all","ownerId":"{OWNER_ID}","channelId":"C1"}}"#));
    for r in answers[0]["rooms"].as_array().unwrap() {
        assert!(r["createdAt"].is_u64(), "each room names its instance: {r}");
    }
    let mut rooms: Vec<(String, u64)> = answers[0]["rooms"].as_array().unwrap().iter().map(|r| (r["room"].as_str().unwrap().to_string(), r["members"].as_u64().unwrap())).collect();
    rooms.sort();
    let mut expected = vec![(ROOM.to_string(), 2), (OTHER.to_string(), 0)];
    expected.sort();
    assert_eq!(rooms, expected);
    assert_eq!(answers[0]["hiddenRooms"], 0);
}

#[test]
fn status_with_the_owner_record_unreadable_answers_nothing_about_any_room() {
    let f = fixture_built("status-keychain", Some(TOKEN), &[], the_owner(), true);
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    let answers = status_ask(&f, &buffer, format!(r#"{{"t":"status_request","requestId":"k","ownerId":"{OWNER_ID}","channelId":"C1"}}"#));
    assert!(answers[0]["error"].as_str().unwrap().contains("Keychain"), "{}", answers[0]);
    assert!(answers[0].get("rooms").is_none_or(serde_json::Value::is_null));
}


/// Every read time the bridge can pass on, and the age /status may show for it (#206 audit).
#[test]
fn status_usage_age_table() {
    let now = time::OffsetDateTime::now_utc();
    let at = |secs: i64| (now + time::Duration::seconds(secs)).format(&time::format_description::well_known::Rfc3339).unwrap();
    let cases: Vec<(&str, serde_json::Value, Option<i64>)> = vec![
        ("absent", serde_json::Value::Null, None),
        ("not a string", serde_json::json!(12), None),
        ("not a date", serde_json::json!("bad-date"), None),
        ("an hour ahead", serde_json::json!(at(3600)), None),
        ("just past the skew", serde_json::json!(at(READ_CLOCK_SKEW + 30)), None),
        ("ahead within the skew", serde_json::json!(at(60)), Some(0)),
        ("ten minutes ago", serde_json::json!(at(-600)), Some(600)),
    ];
    for (name, fetched, want) in cases {
        let status = serde_json::json!({ "usage": { "codex": { "displayName": "Codex", "lines": [], "fetchedAt": fetched } } });
        let got = status_usage(&status)[0]["secondsOld"].as_i64();
        match want {
            None => assert_eq!(got, None, "{name}"),
            Some(want) => assert!(got.is_some_and(|got| (got - want).abs() <= 2), "{name}: {got:?}"),
        }
    }
}

#[test]
fn a_slow_status_never_holds_up_a_say_read_after_it_and_a_second_waits_its_turn() {
    let f = fixture_owned("status-slow", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let created = lock(&f.state.hub).rooms[ROOM].created_at.unwrap();
    *f.source.status_delay.lock().unwrap() = Duration::from_millis(1500);
    let ask = |id: &str| format!(r#"{{"t":"status_request","requestId":"{id}","ownerId":"{OWNER_ID}","channelId":"{THREAD}","threadId":"{THREAD}","room":"{ROOM}","createdAt":{created}}}"#);
    let say = format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"after the status"}}"#, msg_id(1));
    let lines = [ask("s1"), ask("s2"), ask("s3"), say];
    let epoch = lock(&f.state.hub).epoch;
    let started = Instant::now();
    read_child(Cursor::new(lines.join("\n") + "\n"), &f.state.core, epoch);
    assert!(started.elapsed() < Duration::from_millis(1000), "the reader waited {:?}", started.elapsed());
    assert_eq!(posted_texts(&f), vec!["after the status".to_string()]);
    // Sent through the outbox, which a writer thread drains: s3's answer could still be
    // queued when the reader returned (#314, on a CI runner).
    let busy = || -> Vec<String> {
        of_kind(&buffer.lines(), "status").iter().filter(|a| a["error"] == STATUS_BUSY).map(|a| a["requestId"].as_str().unwrap().to_string()).collect()
    };
    wait_until("both refused as busy", || busy().len() >= 2);
    assert_eq!(busy(), vec!["s2", "s3"]);
    wait_until("the first status answered", || of_kind(&buffer.lines(), "status").iter().any(|a| a["requestId"] == "s1" && a["error"].is_null()));
    // Answered, the next one is taken.
    let again = status_ask(&f, &buffer, ask("s4"));
    assert!(again[0]["error"].is_null(), "{again:?}");
}

// ── #325: a Mac whose screen is locked refuses the Keychain; the owner's messages still land ──

fn say_line(n: u64, text: &str) -> String {
    format!(r#"{{"t":"say","room":"{ROOM}","discordMessageId":"{}","threadId":"{THREAD}","ownerId":"{OWNER_ID}","text":"{text}"}}"#, msg_id(n))
}

#[test]
fn c325_the_owner_read_once_is_held_so_a_locked_keychain_never_stops_their_message() {
    let f = fixture_owned("325-held", Some(TOKEN), &[], the_owner());
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    // The Mac locks: the Keychain answers -25308 from now on.
    f.owners.locked.store(true, Ordering::SeqCst);
    let epoch = lock(&f.state.hub).epoch;
    read_child(Cursor::new(say_line(1, "sent while locked") + "\n"), &f.state.core, epoch);
    assert_eq!(posted_texts(&f), vec!["sent while locked".to_string()], "posted, not refused for the Keychain");
}

#[test]
fn c325_a_keychain_locked_at_launch_refuses_until_it_opens_then_holds() {
    // Launched with the Mac locked: the Keychain refuses from the first read.
    let f = fixture_built("325-launch", Some(TOKEN), &[], the_owner(), true);
    f.owners.refuse_read.store(false, Ordering::SeqCst);
    f.owners.locked.store(true, Ordering::SeqCst);
    let _buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let next = &f.state;
    let epoch = lock(&next.hub).epoch;
    read_child(Cursor::new(say_line(1, "before the unlock") + "\n"), &next.core, epoch);
    assert!(posted_texts(&f).is_empty(), "nobody known yet: refused, as before");
    // Unlocked once: read, and held from then on even if the Mac locks again.
    f.owners.locked.store(false, Ordering::SeqCst);
    read_child(Cursor::new(say_line(2, "after the unlock") + "\n"), &next.core, epoch);
    f.owners.locked.store(true, Ordering::SeqCst);
    read_child(Cursor::new(say_line(3, "locked again") + "\n"), &next.core, epoch);
    assert_eq!(posted_texts(&f), vec!["after the unlock".to_string(), "locked again".to_string()]);
}

#[test]
fn c325_what_is_held_follows_a_re_pair_and_a_remove() {
    let store = Arc::new(MemOwner::default());
    let held = HeldOwner::new(Arc::clone(&store) as Arc<dyn OwnerStore>);
    assert_eq!(held.read().unwrap(), None);
    let a = Owner { id: "323456789012345678".into(), username: Some("a".into()) };
    held.write(&a, "2026-11-03T00:00:00Z").unwrap();
    store.locked.store(true, Ordering::SeqCst);
    assert_eq!(held.read().unwrap(), Some(a.clone()), "held after the write, the store unread");
    store.fail.store(true, Ordering::SeqCst);
    let b = Owner { id: "423456789012345678".into(), username: Some("b".into()) };
    assert!(held.write(&b, "2026-11-03T00:00:00Z").is_err());
    assert!(held.read().is_err(), "a failed write holds nothing old: the store is asked, and it is locked");
    store.fail.store(false, Ordering::SeqCst);
    store.locked.store(false, Ordering::SeqCst);
    held.delete().unwrap();
    store.locked.store(true, Ordering::SeqCst);
    assert_eq!(held.read().unwrap(), None, "Remove holds nobody");
}

#[test]
fn c325_only_the_lock_lets_the_held_owner_stand_in() {
    let store = Arc::new(MemOwner::default());
    let held = HeldOwner::new(Arc::clone(&store) as Arc<dyn OwnerStore>);
    let a = Owner { id: "323456789012345678".into(), username: Some("a".into()) };
    held.write(&a, "2026-11-03T00:00:00Z").unwrap();
    assert_eq!(held.read().unwrap(), Some(a.clone()), "premise: held");
    store.locked.store(true, Ordering::SeqCst);
    assert_eq!(held.read().unwrap(), Some(a.clone()), "locked: the held owner stands in");
    store.locked.store(false, Ordering::SeqCst);
    store.refuse_read.store(true, Ordering::SeqCst);
    assert!(!held.read().unwrap_err().locked, "any other refusal is said, never covered");
    store.refuse_read.store(false, Ordering::SeqCst);
    store.corrupt.store(true, Ordering::SeqCst);
    assert!(held.read().unwrap_err().why.contains("not a valid owner record"), "a record that is not an owner's is said");
}

/// An owner store whose next read is held mid-way: it has read the store, and has not answered.
struct GatedOwner {
    inner: Arc<MemOwner>,
    gate: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl OwnerStore for GatedOwner {
    fn read(&self) -> Result<Option<Owner>, Refusal> {
        let read = self.inner.read();
        let gate = self.gate.lock().unwrap().take();
        if let Some((started, release)) = gate {
            started.send(()).unwrap();
            release.recv().unwrap();
        }
        read
    }
    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String> {
        self.inner.write(owner, paired_at)
    }
    fn delete(&self) -> Result<(), String> {
        self.inner.delete()
    }
}

#[test]
fn c325_a_read_that_began_before_a_re_pair_never_holds_the_old_owner() {
    let store = Arc::new(MemOwner::default());
    let a = Owner { id: "323456789012345678".into(), username: Some("a".into()) };
    let b = Owner { id: "423456789012345678".into(), username: Some("b".into()) };
    store.write(&a, "2026-11-03T00:00:00Z").unwrap();
    let (started_tx, started) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let gated = Arc::new(GatedOwner { inner: Arc::clone(&store), gate: Mutex::new(Some((started_tx, release_rx))) });
    let held = Arc::new(HeldOwner::new(gated as Arc<dyn OwnerStore>));
    // A's read has read the store and not answered; B is paired meanwhile; then A's read ends.
    let reading = { let held = Arc::clone(&held); std::thread::spawn(move || held.read()) };
    started.recv().unwrap();
    held.write(&b, "2026-11-03T00:00:01Z").unwrap();
    release.send(()).unwrap();
    assert_eq!(reading.join().unwrap().unwrap(), Some(b.clone()), "the read A began answers B, so A's message is refused");
    assert_ne!(Some(a), Some(b.clone()), "premise: two owners");
    store.locked.store(true, Ordering::SeqCst);
    assert_eq!(held.read().unwrap(), Some(b), "locked: B is held, never the A read before the re-pair");
}

#[cfg(target_os = "macos")]
#[test]
fn c325_a_refused_move_is_said_and_tried_again_until_it_is_made() {
    let account = "c325-settle-test";
    assert_eq!(team_keychain::settle_with(account, || -25293), Err(-25293), "a refused move is said");
    let mut asked = false;
    assert_eq!(team_keychain::settle_with(account, || { asked = true; 0 }), Ok(()));
    assert!(asked, "and tried again at the next read, not marked done");
    assert_eq!(team_keychain::settle_with(account, || panic!("a move made is not made twice")), Ok(()));
    let account = "c325-settle-test-missing";
    assert_eq!(team_keychain::settle_with(account, || -25300), Err(-25300), "an item read and then not found to move is said");
    assert_eq!(team_keychain::settle_with(account, || 0), Ok(()), "and tried again");
}

/// An owner store that is re-paired under every read it answers.
struct ChurnOwner {
    inner: Arc<MemOwner>,
    held: std::sync::OnceLock<std::sync::Weak<HeldOwner>>,
}

impl OwnerStore for ChurnOwner {
    fn read(&self) -> Result<Option<Owner>, Refusal> {
        let read = self.inner.read();
        if let Some(held) = self.held.get().and_then(std::sync::Weak::upgrade) {
            held.forget();
        }
        read
    }
    fn write(&self, owner: &Owner, paired_at: &str) -> Result<(), String> {
        self.inner.write(owner, paired_at)
    }
    fn delete(&self) -> Result<(), String> {
        self.inner.delete()
    }
}

#[test]
fn c325_a_read_overlapped_every_time_is_refused_never_answered_stale() {
    let store = Arc::new(MemOwner::default());
    store.write(&Owner { id: "323456789012345678".into(), username: Some("a".into()) }, "2026-11-03T00:00:00Z").unwrap();
    let churn = Arc::new(ChurnOwner { inner: store, held: std::sync::OnceLock::new() });
    let held = Arc::new(HeldOwner::new(Arc::clone(&churn) as Arc<dyn OwnerStore>));
    churn.held.set(Arc::downgrade(&held)).unwrap();
    let refusal = held.read().unwrap_err();
    assert!(!refusal.locked && refusal.why.contains("changed while it was read"), "{refusal:?}");
}

// ── approval codes (#207) ──

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const APPROVAL_SECRET: &[u8] = b"12345678901234567890";

fn approval_frame(seq: u64, kind: &str, to: &str, approval: serde_json::Value) -> serde_json::Value {
    let mut frame = mail(seq, "peer-a", to, kind, &format!("may I? {seq}"));
    frame["approval"] = approval;
    frame
}

fn merge(pr: u64, sha: &str) -> serde_json::Value {
    serde_json::json!({ "action": "merge", "pr": pr, "sha": sha })
}

/// A Discord id sent `ago_ms` before now, so its age is what the check reads.
fn sent_id(ago_ms: u64, n: u64) -> String {
    ((unix_ms() - ago_ms - 1_420_070_400_000) << 22 | n).to_string()
}

fn code_now(offset_steps: i64) -> String {
    let step = (unix_ms() / 1000 / totp::STEP_SECS).checked_add_signed(offset_steps).unwrap();
    format!("{:06}", totp::code_at(APPROVAL_SECRET, step))
}

fn saved_record(f: &Fixture) -> Option<totp::Record> {
    f.approvals.bytes.lock().unwrap().as_ref().map(|bytes| serde_json::from_slice(bytes).unwrap())
}

fn set_up_codes(f: &Fixture) {
    let hex: String = APPROVAL_SECRET.iter().map(|byte| format!("{byte:02x}")).collect();
    *f.approvals.bytes.lock().unwrap() = Some(serde_json::to_vec(&totp::Record::new(hex)).unwrap());
}

fn approve_with(id: &str, reply_to_seq: u64, code: &str, approval: serde_json::Value) -> Approve {
    Approve {
        room: ROOM.into(),
        thread_id: THREAD.into(),
        discord_message_id: id.into(),
        owner_id: OWNER_ID.into(),
        reply_to_seq,
        code: Code(code.into()),
        approval,
    }
}

/// A room with approvals set up, followed on Discord, and the two requests seq 1 (PR 370 at A)
/// and seq 2 (PR 371 at B) relayed to the child.
fn approvals_room(name: &str) -> (Fixture, SharedBuf) {
    let f = fixture_owned(name, Some(TOKEN), &[], the_owner());
    set_up_codes(&f);
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    f.stream(ROOM, &[approval_frame(1, "ask", OWNER_SENDER, merge(370, SHA_A)), approval_frame(2, "ask", OWNER_SENDER, merge(371, SHA_B))]);
    wait_until("both requests", || of_kind(&buffer.lines(), "message").len() == 2);
    (f, buffer)
}

fn answer(f: &Fixture, buffer: &SharedBuf, approve: Approve) -> serde_json::Value {
    let id = approve.discord_message_id.clone();
    on_core_event(&f.state.core, FromChild::Approve(approve));
    wait_until("the answer", || said(&buffer.lines(), &id).is_some());
    said(&buffer.lines(), &id).unwrap().clone()
}

#[test]
fn only_an_ask_to_the_owner_with_a_well_formed_approval_reaches_the_child_as_a_request() {
    let f = fixture("approval-wire", Some(TOKEN));
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    f.stream(ROOM, &[
        approval_frame(1, "ask", OWNER_SENDER, merge(370, SHA_A)),
        approval_frame(2, "tell", OWNER_SENDER, merge(370, SHA_A)),
        approval_frame(3, "ask", "everyone", merge(370, SHA_A)),
        approval_frame(4, "ask", OWNER_SENDER, merge(370, &SHA_A[..39])),
        approval_frame(5, "ask", OWNER_SENDER, serde_json::json!({ "action": "push", "sha": SHA_A })),
    ]);
    wait_until("five lines", || of_kind(&buffer.lines(), "message").len() == 5);
    let lines = buffer.lines();
    let carried = |seq: u64| of_kind(&lines, "message").iter().find(|line| line["seq"] == seq).unwrap().get("approval").cloned();
    assert_eq!(carried(1), Some(merge(370, SHA_A)));
    for seq in 2..=5 {
        assert_eq!(carried(seq), None, "seq {seq}");
    }
    let hub = lock(&f.state.hub);
    let keys: Vec<u64> = hub.rooms[ROOM].approvals.keys().copied().collect();
    assert_eq!(keys, vec![1], "only the request the child was asked about takes a code");
}

#[test]
fn a_request_past_the_open_cap_is_said_unapprovable_and_still_keeps_a_code_off_the_room() {
    let f = fixture_owned("approval-full", Some(TOKEN), &[], the_owner());
    set_up_codes(&f);
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    let last = approvals::REQUESTS_MAX as u64 + 1;
    let frames: Vec<serde_json::Value> = (1..=last).map(|seq| approval_frame(seq, "ask", OWNER_SENDER, merge(seq, SHA_A))).collect();
    f.stream(ROOM, &frames);
    wait_until("every line", || of_kind(&buffer.lines(), "message").len() == last as usize);
    let lines = buffer.lines();
    let line = |seq: u64| of_kind(&lines, "message").into_iter().find(|line| line["seq"] == seq).unwrap().clone();
    assert_eq!(line(last - 1).get("approval").cloned(), Some(merge(last - 1, SHA_A)));
    assert_eq!(line(last - 1).get("withheld"), None);
    assert_eq!(line(last).get("approval").cloned(), Some(merge(last, SHA_A)), "still a request, so the child routes a code to the app");
    assert_eq!(line(last)["withheld"], true, "said to be one Discord cannot approve");
    assert_eq!(
        line(last)["text"],
        format!("Asked to merge PR #{last} at aaaaaaaaaaaa. Too many approval requests are open in this room, so this cannot be approved from Discord. Do not reply with a code."),
        "the asker's words, which ask for the code, are not shown"
    );
    assert_eq!(line(last - 1)["text"], format!("may I? {}", last - 1));
    // The right code, in time, typed under it: refused unchecked, nothing posted.
    let code = code_now(0);
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), last, &code, merge(last, SHA_A)));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(f.acts.posts.lock().unwrap().is_empty());
    let record = saved_record(&f).unwrap();
    assert_eq!((record.last_step, record.failures), (0, 0), "the code was never checked");
    // Typed as text, it is refused before the room.
    on_core_event(&f.state.core, say(ROOM, &msg_id(2), Some("peer-a"), None, &code, Some(last)));
    wait_until("the say answered", || said(&buffer.lines(), &msg_id(2)).is_some());
    assert_eq!(said(&buffer.lines(), &msg_id(2)).unwrap()["ok"], false);
    assert!(f.acts.posts.lock().unwrap().is_empty(), "the code never reached the room");
}

#[test]
fn a_request_is_journalled_as_its_act_so_relayed_again_it_asks_for_no_code() {
    let line = |approval: Option<Approval>| ToChild::Message { room: ROOM.into(), seq: 1, sender: "Gyre".into(), to: OWNER_SENDER.into(), kind: "ask".into(), text: "Reply with the 6-digit code".into(), ts: String::new(), sender_id: None, to_owner: true, yes_no: false, approval, withheld: false, files: Vec::new() };
    let text = |record: Option<journal::Record>| match record {
        Some(journal::Record::Line { text, .. }) => text,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        text(line_record(&line(Some(Approval::Merge { pr: 370, sha: SHA_A.into() })))),
        "Asked to merge PR #370 at aaaaaaaaaaaa. It was relayed again after Gyredeck restarted, so this cannot be approved from Discord. Do not reply with a code."
    );
    assert_eq!(text(line_record(&line(None))), "Reply with the 6-digit code", "a plain line keeps its words");
}

#[test]
fn c5_c7_c8_a_right_code_on_its_request_posts_the_stamp_to_the_requester_and_never_the_code() {
    let (f, buffer) = approvals_room("approve-right");
    // The step the code is minted for, not the clock at the assertion: a step boundary
    // crossed in between failed CI once (59822628 saved, 59822629 read).
    let step = unix_ms() / 1000 / totp::STEP_SECS;
    let code = format!("{:06}", totp::code_at(APPROVAL_SECRET, step));
    let id = sent_id(1_000, 1);
    let reply = answer(&f, &buffer, approve_with(&id, 1, &code, merge(370, SHA_A)));
    assert_eq!(reply["ok"], true, "{reply}");
    let posts = f.acts.posts.lock().unwrap().clone();
    assert_eq!(
        posts,
        vec![(
            ROOM.to_string(),
            OwnerPost {
                discord_message_id: id,
                to: "peer-a".into(),
                kind: "tell".into(),
                text: "Approved with the code: merge PR #370 at aaaaaaaaaaaa".into(),
                in_reply_to: Some(1),
                approved: Some(Approval::Merge { pr: 370, sha: SHA_A.into() }),
                files: Vec::new(),
            },
            APP_WORD.to_string(),
        )]
    );
    assert!(!format!("{posts:?}").contains(&code), "C8: the code is in nothing posted");
    assert!(!buffer.text().lines().any(|line| line.contains(&code)), "C8: nor in anything said to the child");
    let record = saved_record(&f).unwrap();
    assert_eq!(record.last_step, step, "the step is saved as used");
}

#[test]
fn c5_c6_c7_a_code_not_answering_a_live_request_of_this_post_by_the_owner_is_never_checked() {
    let (f, buffer) = approvals_room("approve-unchecked");
    let wrong = format!("{:06}", (code_now(0).parse::<u32>().unwrap() + 1) % 1_000_000);
    let mut cases: Vec<(&str, Approve)> = vec![
        ("no such request", approve_with(&sent_id(1_000, 1), 9, &wrong, merge(370, SHA_A))),
        ("another room", Approve { room: OTHER.into(), ..approve_with(&sent_id(1_000, 2), 1, &wrong, merge(370, SHA_A)) }),
        ("another post", Approve { thread_id: OTHER_THREAD.into(), ..approve_with(&sent_id(1_000, 3), 1, &wrong, merge(370, SHA_A)) }),
        ("not the owner", Approve { owner_id: "999999999999999999".into(), ..approve_with(&sent_id(1_000, 4), 1, &wrong, merge(370, SHA_A)) }),
        ("typed too long ago", approve_with(&sent_id(approvals::CODE_FRESH_MS + 5_000, 5), 1, &wrong, merge(370, SHA_A))),
        ("mapped to B with A's approval", approve_with(&sent_id(1_000, 6), 2, &wrong, merge(370, SHA_A))),
        ("an approval that is no approval", approve_with(&sent_id(1_000, 7), 1, &wrong, serde_json::json!({ "action": "merge" }))),
    ];
    for (what, approve) in cases.drain(..) {
        let reply = answer(&f, &buffer, approve);
        assert_eq!(reply["ok"], false, "{what}: {reply}");
    }
    assert_eq!(saved_record(&f).unwrap().failures, 0, "nothing was checked, so nothing counted");
    assert!(f.acts.posts.lock().unwrap().is_empty());
    // The same wrong code on the live request is checked, and counts: the refusals above were
    // not the code's.
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 8), 1, &wrong, merge(370, SHA_A)));
    assert!(reply["error"].as_str().unwrap().contains("not right"), "{reply}");
    assert_eq!(saved_record(&f).unwrap().failures, 1);
}

#[test]
fn c5_a_request_takes_one_code_and_expires_after_thirty_minutes() {
    let (f, buffer) = approvals_room("approve-once");
    assert_eq!(answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), merge(370, SHA_A)))["ok"], true);
    let again = answer(&f, &buffer, approve_with(&sent_id(1_000, 2), 1, &code_now(1), merge(370, SHA_A)));
    assert!(again["error"].as_str().unwrap().contains("already answered"), "{again}");
    lock(&f.state.hub).rooms.get_mut(ROOM).unwrap().approvals.get_mut(&2).unwrap().read_at -= approvals::REQUEST_LIVES;
    let late = answer(&f, &buffer, approve_with(&sent_id(1_000, 3), 2, &code_now(1), merge(371, SHA_B)));
    assert!(late["error"].as_str().unwrap().contains("expired"), "{late}");
    assert_eq!(f.acts.posts.lock().unwrap().len(), 1);
    assert_eq!(saved_record(&f).unwrap().failures, 0);
}

// ── one exact command (#374) ──

fn command(text: &str) -> serde_json::Value {
    serde_json::json!({ "action": "command", "command": text })
}

/// A room with approvals set up and one command request, seq 1, relayed to the child.
fn command_room(name: &str, text: &str) -> (Fixture, SharedBuf) {
    let f = fixture_owned(name, Some(TOKEN), &[], the_owner());
    set_up_codes(&f);
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    f.stream(ROOM, &[approval_frame(1, "ask", OWNER_SENDER, command(text))]);
    wait_until("the request", || of_kind(&buffer.lines(), "message").len() == 1);
    (f, buffer)
}

#[test]
fn c374_a_command_is_relayed_as_asked_and_a_right_code_stamps_exactly_that_command() {
    let text = format!("gh api -X PATCH repos/j-kizt/gyredeck-macos/milestones/12 -f state=closed {}", "x".repeat(900));
    let (f, buffer) = command_room("approve-command", &text);
    let line = of_kind(&buffer.lines(), "message")[0].clone();
    assert_eq!(line.get("approval").cloned(), Some(command(&text)), "the child is handed the whole command to show");
    assert_eq!(line.get("withheld"), None);
    let other = answer(&f, &buffer, approve_with(&sent_id(1_000, 2), 1, &code_now(0), command(&format!("{text} ; echo $?"))));
    assert!(other["error"].as_str().unwrap().contains("expired or was already answered"), "another command is not the one asked for: {other}");
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), command(&text)));
    assert_eq!(reply["ok"], true, "{reply}");
    let posts = f.acts.posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1.text, format!("Approved with the code: run this exact command once: {text}"), "said whole, never shortened");
    assert_eq!(posts[0].1.approved, Some(Approval::Command { command: text.clone() }));
}

#[test]
fn c374_a_terminal_only_command_is_relayed_unapprovable_and_a_code_under_it_is_never_checked() {
    let text = "SECURITY find-generic-password -a gyre -w";
    let (f, buffer) = command_room("approve-terminal", text);
    let line = of_kind(&buffer.lines(), "message")[0].clone();
    assert_eq!(line["withheld"], true, "said to be one Discord cannot approve");
    assert_eq!(
        line["text"],
        format!("Asked to run this exact command once: {text}. It touches credentials, the Discord pairing, the approval secret, installing on this Mac or an agent's hooks or settings, so this cannot be approved from Discord. Do not reply with a code."),
    );
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), command(text)));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(f.acts.posts.lock().unwrap().is_empty());
    let record = saved_record(&f).unwrap();
    assert_eq!((record.last_step, record.failures), (0, 0), "the code was never checked");
}

#[test]
fn c374_the_code_check_refuses_a_terminal_only_command_even_on_a_live_request() {
    // The relay never leaves such a request live; this holds the check itself to it.
    let text = "cat ~/.claude/settings.json";
    let (f, buffer) = command_room("approve-terminal-check", "gh issue close 160");
    lock(&f.state.hub).rooms.get_mut(ROOM).unwrap().approvals.insert(
        7,
        Requested { approval: Approval::Command { command: text.into() }, requester: "peer-a".into(), read_at: Instant::now(), used: false },
    );
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 7, &code_now(0), command(text)));
    assert!(reply["error"].as_str().unwrap().contains("only at the terminal"), "{reply}");
    assert!(f.acts.posts.lock().unwrap().is_empty());
    assert_eq!(saved_record(&f).unwrap().last_step, 0, "the code was never checked");
}

#[test]
fn c3_one_code_approves_one_of_two_requests() {
    let (f, buffer) = approvals_room("approve-two");
    let code = code_now(0);
    assert_eq!(answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code, merge(370, SHA_A)))["ok"], true);
    let second = answer(&f, &buffer, approve_with(&sent_id(1_000, 2), 2, &code, merge(371, SHA_B)));
    assert!(second["error"].as_str().unwrap().contains("already used"), "{second}");
    assert_eq!(f.acts.posts.lock().unwrap().len(), 1);
}

#[test]
fn c4_wrong_codes_lock_and_only_the_mac_unlocks() {
    let (f, buffer) = approvals_room("approve-lock");
    let wrong = format!("{:06}", (code_now(0).parse::<u32>().unwrap() + 1) % 1_000_000);
    for n in 1..=3 {
        answer(&f, &buffer, approve_with(&sent_id(1_000, n), 1, &wrong, merge(370, SHA_A)));
    }
    let locked = answer(&f, &buffer, approve_with(&sent_id(1_000, 4), 1, &code_now(0), merge(370, SHA_A)));
    assert!(locked["error"].as_str().unwrap().contains("locked"), "{locked}");
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::Locked));
    f.state.unlock_approvals().unwrap();
    assert_eq!(answer(&f, &buffer, approve_with(&sent_id(1_000, 5), 1, &code_now(0), merge(370, SHA_A)))["ok"], true);
}

/// What Discord is told when an approval cannot be checked names the setting by the name and the
/// place Settings shows it (#376): multi-factor authentication, under Settings → Connection.
#[test]
fn an_unchecked_approval_points_at_multi_factor_authentication_under_connection() {
    let (f, buffer) = approvals_room("approve-where");
    let mut errors = Vec::new();
    *f.approvals.bytes.lock().unwrap() = Some(b"garbage".to_vec());
    errors.push(answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), merge(370, SHA_A))));
    *f.approvals.bytes.lock().unwrap() = None;
    errors.push(answer(&f, &buffer, approve_with(&sent_id(1_000, 2), 1, &code_now(0), merge(370, SHA_A))));
    set_up_codes(&f);
    let wrong = format!("{:06}", (code_now(0).parse::<u32>().unwrap() + 1) % 1_000_000);
    for n in 3..=5 {
        answer(&f, &buffer, approve_with(&sent_id(1_000, n), 1, &wrong, merge(370, SHA_A)));
    }
    let locked = answer(&f, &buffer, approve_with(&sent_id(1_000, 6), 1, &code_now(0), merge(370, SHA_A)));
    assert!(locked["error"].as_str().unwrap().contains("locked"), "{locked}");
    errors.push(locked);
    for reply in &errors {
        let error = reply["error"].as_str().unwrap();
        assert!(error.contains("Settings → Connection"), "{reply}");
        assert!(error.to_lowercase().contains("multi-factor authentication"), "{reply}");
        assert!(!error.contains("Settings → Permission"), "{reply}");
    }
}

#[test]
fn a_use_the_keychain_will_not_save_approves_nothing() {
    let (f, buffer) = approvals_room("approve-unsaved");
    f.approvals.refuse_write.store(true, Ordering::SeqCst);
    let reply = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), merge(370, SHA_A)));
    assert!(reply["error"].as_str().unwrap().contains("could not save"), "{reply}");
    assert!(f.acts.posts.lock().unwrap().is_empty());
}

#[test]
fn c8_six_digits_typed_as_a_reply_to_a_request_never_reach_the_room_as_text() {
    let (f, buffer) = approvals_room("approve-say");
    on_core_event(&f.state.core, say(ROOM, &msg_id(1), Some("peer-a"), None, " 123456 ", Some(1)));
    on_core_event(&f.state.core, say(ROOM, &msg_id(2), Some("peer-a"), None, "123456", Some(7)));
    // With words around it, spaced or dashed, it is still a code (Gyre Audit r1).
    for (n, text) in [(3, "284913 please"), (4, "ok 284 913 go"), (5, "use 28-49-13 now"), (7, "284.913 please"), (8, "284/913"), (9, "284_913 ok"), (10, "２８４９１３")] {
        on_core_event(&f.state.core, say(ROOM, &msg_id(n), Some("peer-a"), None, text, Some(1)));
    }
    on_core_event(&f.state.core, say(ROOM, &msg_id(6), Some("peer-a"), None, "wait, not yet for v1.33.0", Some(1)));
    wait_until("ten answers", || of_kind(&buffer.lines(), "said").len() == 10);
    for n in [1, 3, 4, 5, 7, 8, 9, 10] {
        assert_eq!(said(&buffer.lines(), &msg_id(n)).unwrap()["ok"], false, "say {n}");
    }
    assert_eq!(posted_texts(&f), vec!["123456".to_string(), "wait, not yet for v1.33.0".to_string()], "premise: six digits not answering a request, and words with no code, are text");
}

#[test]
fn holds_code_counts_six_digits_whatever_separates_them() {
    for text in ["123456", "284913 please", "ok 284 913", "28-49-13", "284.913", "284/913", "284_913", "1a2b3c4d5e6", "２８４９１３"] {
        assert!(super::holds_code(text), "{text}");
    }
    for text in ["12345", "v1.33.0", "PR #370", "1.2.3 then 4.5", "wait"] {
        assert!(!super::holds_code(text), "{text}");
    }
}

#[test]
fn c11_setup_shows_a_secret_once_and_turns_approvals_on_only_with_a_code_from_it() {
    let f = fixture_owned("approve-setup", Some(TOKEN), &[], the_owner());
    set_up_codes(&f);
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::On));
    // Reset deletes the old record before anything new is shown.
    f.approvals.refuse_delete.store(true, Ordering::SeqCst);
    assert!(f.state.setup_approvals().is_err());
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::On), "the old record stays; nothing new was shown");
    f.approvals.refuse_delete.store(false, Ordering::SeqCst);
    let setup = f.state.setup_approvals().unwrap();
    assert!(setup.svg.starts_with("<?xml") && setup.svg.contains("<svg"), "{}", &setup.svg[..60]);
    assert_eq!(setup.secret.len(), 32);
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::SettingUp));
    assert!(saved_record(&f).is_none(), "the old secret is gone at once");
    // A relaunch before a code verifies: approvals are off, not back on the old secret.
    let relaunched = relaunch(&f);
    assert_eq!(relaunched.approvals_state(), Ok(ApprovalState::Off));
    // The new secret, from what was shown: a wrong code keeps it off, the right one turns it on.
    let secret = base32_decode(&setup.secret);
    assert!(f.state.confirm_approvals(&code_now(0)).is_err(), "the old secret's code");
    assert!(saved_record(&f).is_none());
    let step = unix_ms() / 1000 / totp::STEP_SECS;
    f.state.confirm_approvals(&format!("{:06}", totp::code_at(&secret, step))).unwrap();
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::On));
    assert_eq!(saved_record(&f).unwrap().last_step, step, "the setup's code is used too");
    // Removing Discord leaves it set up (#442): it is a setting of its own.
    let kept = saved_record(&f).unwrap();
    f.state.remove(Some(APP_WORD)).unwrap();
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::On));
    assert_eq!(saved_record(&f).unwrap().last_step, kept.last_step);
}

#[test]
fn c442_its_own_remove_takes_the_record_and_a_setup_in_progress_and_then_nothing_is_approved() {
    let (f, buffer) = approvals_room("approve-remove");
    f.approvals.refuse_delete.store(true, Ordering::SeqCst);
    assert!(f.state.remove_approvals().is_err());
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::On), "a Keychain that refuses leaves it on and says so");
    f.approvals.refuse_delete.store(false, Ordering::SeqCst);
    f.state.remove_approvals().unwrap();
    assert!(saved_record(&f).is_none());
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::Off));
    let refused = answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), merge(370, SHA_A)));
    assert!(refused["error"].as_str().unwrap().contains("not set up, so nothing was approved"), "{refused}");
    assert!(f.acts.posts.lock().unwrap().is_empty());
    // A setup in progress goes with it: no gate is left waiting for a code.
    f.state.setup_approvals().unwrap();
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::SettingUp));
    f.state.remove_approvals().unwrap();
    assert_eq!(f.state.approvals_state(), Ok(ApprovalState::Off));
}

fn base32_decode(text: &str) -> Vec<u8> {
    let (mut buffer, mut bits, mut out) = (0_u32, 0_u32, Vec::new());
    for char in text.bytes() {
        let value = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".iter().position(|&c| c == char).unwrap() as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

#[test]
fn a_request_heard_again_keeps_its_use() {
    let (f, buffer) = approvals_room("approve-replay");
    assert_eq!(answer(&f, &buffer, approve_with(&sent_id(1_000, 1), 1, &code_now(0), merge(370, SHA_A)))["ok"], true);
    // The stream opens again from an older point and hears seq 1, and a new seq 3 after it.
    f.stream(ROOM, &[approval_frame(1, "ask", OWNER_SENDER, merge(370, SHA_A)), approval_frame(3, "ask", OWNER_SENDER, merge(372, SHA_A))]);
    wait_until("seq 3", || lock(&f.state.hub).rooms[ROOM].approvals.contains_key(&3));
    let again = answer(&f, &buffer, approve_with(&sent_id(1_000, 2), 1, &code_now(1), merge(370, SHA_A)));
    assert!(again["error"].as_str().unwrap().contains("already answered"), "{again}");
}

#[test]
fn a_member_is_shown_as_the_bridge_shows_it_and_as_before_only_for_an_older_bridge() {
    // #383: the bridge's `shown` is the one source; `provider` stays the routing label.
    let shown = |value: serde_json::Value| parse_members(&value).into_iter().map(|member| member.shown).collect::<Vec<_>>();
    assert_eq!(
        shown(serde_json::json!({"members": [
            {"conversationId": "a", "provider": "Claude Code · Worker #eb5183", "name": "Gyre Assistant", "shown": "Claude Code / Gyre Assistant"},
            {"conversationId": "b", "provider": "Codex", "name": null, "shown": "Codex / #a89722"},
        ]})),
        ["Claude Code / Gyre Assistant", "Codex / #a89722"],
    );
    assert_eq!(
        shown(serde_json::json!({"members": [
            {"conversationId": "a", "provider": "Claude Code · Worker", "name": "Audit"},
            {"conversationId": "b", "provider": "Codex", "name": null},
        ]})),
        ["Claude Code · Worker / Audit", "Codex"],
    );
}

// ── #318: sleep and wake notices ──

const THIRD: &str = "sync-ef67";

fn powers_to<'a>(lines: &'a [serde_json::Value], room: &str) -> Vec<&'a serde_json::Value> {
    lines.iter().filter(|line| line["t"] == "power" && line["room"] == room).collect()
}

fn power_records(path: &Path, room: &str) -> Vec<serde_json::Value> {
    let text = fs::read_to_string(path.join(journal::file_name(room, CREATED))).unwrap_or_default();
    text.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).filter(|record| record["t"] == "power").collect()
}

/// What one room is handed, its lines and notices in order: `m1`, `sleep`, `sleep(delayed)`, `wake 60000`.
fn shape(lines: &[serde_json::Value], room: &str) -> Vec<String> {
    lines.iter().filter(|line| line["room"] == room).filter_map(|line| match line["t"].as_str() {
        Some("message") => Some(format!("m{}", line["seq"])),
        Some("power") => Some(format!(
            "{}{}{}",
            line["kind"].as_str().unwrap(),
            if line["delayed"] == true { "(delayed)" } else { "" },
            line["asleep"].as_u64().map(|ms| format!(" {ms}")).unwrap_or_default()
        )),
        _ => None,
    }).collect()
}

fn ids_of(lines: &[serde_json::Value], room: &str, kind: &str) -> std::collections::BTreeSet<String> {
    powers_to(lines, room).into_iter().filter(|line| line["kind"] == kind).map(|line| line["id"].as_str().unwrap().to_string()).collect()
}

/// I1: one 💤 and one ☀️ per sleep for each room followed when the Mac went to sleep; a wake
/// with no sleep, a repeated sleep or wake, a room let go during the sleep and one followed only
/// after it say nothing more.
#[test]
fn r318_one_sleep_and_one_wake_notice_per_cycle_for_each_followed_room_and_none_for_another() {
    const LATE: &str = "sync-gh89";
    let (hub, path) = journal_hub("r318-once");
    let mut hub = lock(&hub);
    quiet_attach(&mut hub);
    for room in [ROOM, OTHER, THIRD] {
        hub.connect(room, vec![], Some(CREATED)).unwrap();
    }
    hub.has_powered_on(CREATED + 500);
    hub.will_sleep(CREATED + 1_000, 0);
    hub.disconnect(THIRD, DisconnectReason::Disconnected);
    hub.connect(LATE, vec![], Some(CREATED)).unwrap();
    hub.will_sleep(CREATED + 2_000, 0);
    hub.has_powered_on(CREATED + 721_000);
    hub.has_powered_on(CREATED + 800_000);
    let lines = wire(&mut hub);
    for room in [ROOM, OTHER] {
        assert_eq!((ids_of(&lines, room, "sleep").len(), ids_of(&lines, room, "wake").len()), (1, 1), "{room}: {:?}", shape(&lines, room));
        let wakes: Vec<u64> = powers_to(&lines, room).iter().filter(|line| line["kind"] == "wake").map(|line| line["asleep"].as_u64().unwrap()).collect();
        assert_eq!(wakes, [720_000], "{room}: how long since the one sleep");
        assert_eq!(power_records(&path, room).len(), 2, "{room}: each journalled once");
    }
    assert_eq!((ids_of(&lines, THIRD, "sleep").len(), ids_of(&lines, THIRD, "wake").len()), (1, 0), "let go while asleep: {:?}", shape(&lines, THIRD));
    assert!(powers_to(&lines, LATE).is_empty(), "followed only after the sleep: {:?}", shape(&lines, LATE));
}

/// I2: a 💤 Discord had not taken when the Mac slept goes again after the wake, the same notice
/// marked delayed, and ahead of the ☀️.
#[test]
fn r318_a_sleep_notice_discord_did_not_take_goes_after_the_wake_marked_delayed_before_the_wake() {
    let (hub, _path) = journal_hub("r318-late");
    let mut hub = lock(&hub);
    quiet_attach(&mut hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.forward(line_in(ROOM, 1));
    hub.will_sleep(CREATED + 1_000, 0);
    let before = wire(&mut hub);
    assert_eq!(shape(&before, ROOM), ["m1", "sleep"]);
    hub.has_powered_on(CREATED + 301_000);
    hub.forward(line_in(ROOM, 2));
    let after = wire(&mut hub);
    assert_eq!(shape(&after, ROOM), ["sleep(delayed)", "wake 300000", "m2"]);
    assert_eq!(powers_to(&before, ROOM)[0]["id"], powers_to(&after, ROOM)[0]["id"], "the same notice, so the child says it once");
}

/// I3 and I4 across a relaunch: the notices are on disk when the sleep is allowed; a relaunch
/// hands again only what Discord did not take, a 💤 marked delayed, each line once and in order.
#[test]
fn r318_notices_are_journalled_before_the_sleep_is_allowed_and_a_relaunch_repeats_only_what_discord_did_not_take() {
    let (hub, path) = journal_hub("r318-relaunch");
    {
        let mut hub = lock(&hub);
        quiet_attach(&mut hub);
        for room in [ROOM, OTHER] {
            hub.connect(room, vec![], Some(CREATED)).unwrap();
            hub.forward(line_in(room, 1));
        }
        hub.will_sleep(CREATED + 1_000, 0);
        for room in [ROOM, OTHER] {
            assert_eq!(power_records(&path, room).len(), 1, "{room}: on disk when the sleep is allowed");
        }
        let handed = wire(&mut hub);
        let id = powers_to(&handed, ROOM)[0]["id"].as_str().unwrap().to_string();
        let taken: FromChild = serde_json::from_value(serde_json::json!({ "t": "powered", "room": ROOM, "createdAt": CREATED, "id": id })).unwrap();
        let FromChild::Powered { room, created_at, id } = taken else { panic!("not read as powered") };
        hub.powered(&room, created_at, &id);
        hub.has_powered_on(CREATED + 61_000);
        for room in [ROOM, OTHER] {
            hub.forward(line_in(room, 2));
        }
    }
    drop(hub);

    let next = recovered_hub(&path, 10);
    let mut next = lock(&next);
    quiet_attach(&mut next);
    let replay = wire(&mut next);
    assert_eq!(shape(&replay, ROOM), ["m1", "wake 60000", "m2"], "the 💤 Discord took is not said again");
    assert_eq!(shape(&replay, OTHER), ["m1", "sleep(delayed)", "wake 60000", "m2"]);
    for room in [ROOM, OTHER] {
        next.ack(room, 2, Some(CREATED), None);
        for id in ids_of(&replay, room, "sleep").into_iter().chain(ids_of(&replay, room, "wake")) {
            next.powered(room, Some(CREATED), &id);
        }
    }
    drop(next);

    let last = recovered_hub(&path, 10);
    let mut last = lock(&last);
    quiet_attach(&mut last);
    let replay = wire(&mut last);
    for room in [ROOM, OTHER] {
        assert!(shape(&replay, room).is_empty(), "{room}: all taken, nothing said again: {:?}", shape(&replay, room));
    }
}

/// I4: a notice takes no room seq and none of the room's budget: every line arrives once and in
/// order, with no line said to have gone by unfollowed or been dropped.
#[test]
fn r318_notices_move_no_room_seq_and_take_none_of_the_budget() {
    let (hub, _path) = journal_hub("r318-seqs");
    let mut hub = lock(&hub);
    hub.cap = 2;
    quiet_attach(&mut hub);
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    assert_eq!(hub.forward(line_in(ROOM, 1)), Forwarded::Taken);
    hub.will_sleep(CREATED + 1_000, 0);
    assert_eq!(hub.forward(line_in(ROOM, 2)), Forwarded::Taken, "a notice takes none of the budget");
    let mut lines = wire(&mut hub);
    hub.ack(ROOM, 2, Some(CREATED), None);
    hub.has_powered_on(CREATED + 61_000);
    assert_eq!(hub.forward(line_in(ROOM, 3)), Forwarded::Taken);
    assert_eq!(hub.forward(line_in(ROOM, 3)), Forwarded::Ignored, "once");
    assert_eq!(hub.forward(line_in(ROOM, 4)), Forwarded::Taken);
    lines.extend(wire(&mut hub));
    assert_eq!(shape(&lines, ROOM), ["m1", "sleep", "m2", "sleep(delayed)", "wake 60000", "m3", "m4"]);
    let notices: Vec<&str> = of_kind(&lines, "message").iter().filter(|line| line["kind"] == "notice").filter_map(|line| line["text"].as_str()).collect();
    assert!(notices.is_empty(), "no gap or drop is said: {notices:?}");
}

/// I3 and I5 through the app's own entry points: a sleep waits a bounded moment for Discord and
/// no longer once Discord has the notice, and nothing is posted into the room.
#[test]
fn r318_a_sleep_waits_a_bounded_moment_for_discord_and_nothing_is_posted_into_the_room() {
    let f = fixture("r318-grace", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));

    let started = Instant::now();
    f.state.will_sleep();
    let waited = started.elapsed();
    assert!(waited >= SLEEP_GRACE && waited < SLEEP_GRACE + Duration::from_millis(600), "Discord silent: waited {waited:?}");
    wait_until("the sleep notice handed", || !ids_of(&buffer.lines(), ROOM, "sleep").is_empty());
    f.state.woke();
    wait_until("the wake notice handed", || !ids_of(&buffer.lines(), ROOM, "wake").is_empty());

    // Discord takes every notice as soon as it is handed: the next sleep is let go at once.
    let first = ids_of(&buffer.lines(), ROOM, "sleep");
    let waited = thread::scope(|scope| {
        scope.spawn(|| {
            wait_until("the second sleep notice handed", || ids_of(&buffer.lines(), ROOM, "sleep").len() > first.len());
            for id in ids_of(&buffer.lines(), ROOM, "sleep") {
                on_child_event(&f.state.hub, f.owners.as_ref(), FromChild::Powered { room: ROOM.into(), created_at: Some(CREATED), id });
            }
        });
        let started = Instant::now();
        f.state.will_sleep();
        started.elapsed()
    });
    assert!(waited < SLEEP_GRACE, "Discord took it: waited {waited:?}");
    f.state.woke();
    wait_until("the second wake notice handed", || ids_of(&buffer.lines(), ROOM, "wake").len() == 2);
    assert!(f.acts.posts.lock().unwrap().is_empty(), "nothing is posted into the room: {:?}", f.acts.posts.lock().unwrap());
}

/// P1 (audit r1): a journal that refuses the 💤 does not keep it from Discord. It is handed, the
/// room shows the block, the record follows once the journal takes it again, and a relaunch
/// before Discord took it says it again, delayed.
#[test]
fn r318_a_journal_that_refuses_the_sleep_notice_still_hands_it_and_shows_the_block() {
    let (hub, path) = journal_hub("r318-refused");
    {
        let mut hub = lock(&hub);
        quiet_attach(&mut hub);
        hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
        hub.forward(line_in(ROOM, 1));
        let file = hub.rooms[ROOM].journal.clone().unwrap();
        file.fail_writes(true);
        hub.will_sleep(CREATED + 1_000, 0);
        assert_eq!(shape(&wire(&mut hub), ROOM), ["m1", "sleep"], "handed although the journal refused it");
        assert!(power_records(&path, ROOM).is_empty(), "the journal refused it");
        assert_eq!(hub.journal_errors[ROOM].code, JOURNAL_BLOCKED, "the block is shown");
        file.fail_writes(false);
        hub.flush_pending();
        assert_eq!(power_records(&path, ROOM).len(), 1, "written once the journal takes it");
    }
    drop(hub);
    let next = recovered_hub(&path, 10);
    let mut next = lock(&next);
    quiet_attach(&mut next);
    assert_eq!(shape(&wire(&mut next), ROOM), ["m1", "sleep(delayed)"]);
}

/// P2 (audit r1): the sleep is let go within the grace of the call, even while the hub's lock
/// (and so the journal behind it) is held; the notice goes once the hub is free.
#[test]
fn r318_a_sleep_is_let_go_within_the_grace_even_while_the_hub_is_held() {
    let f = fixture("r318-held", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    let (held, holding) = mpsc::channel();
    let waited = thread::scope(|scope| {
        scope.spawn(|| {
            let _hub = lock(&f.state.hub);
            held.send(()).unwrap();
            thread::sleep(SLEEP_GRACE * 4);
        });
        holding.recv().unwrap();
        let started = Instant::now();
        f.state.will_sleep();
        started.elapsed()
    });
    assert!(waited < SLEEP_GRACE + Duration::from_millis(150), "held hub: waited {waited:?}");
    wait_until("the sleep notice handed once the hub is free", || !ids_of(&buffer.lines(), ROOM, "sleep").is_empty());
}

/// P2 (audit r2): a sleep the hub takes only after the sleep was let go is handed delayed from the
/// first time. The order is held: the hub is busy past the grace, the 💤 is handed once it is free,
/// and only then does the wake come, so no wake can mark it late on the sleep's behalf.
#[test]
fn r318_a_sleep_the_hub_takes_after_it_was_let_go_is_delayed_from_the_first_hand() {
    let f = fixture("r318-late", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    let (held, holding) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _hub = lock(&f.state.hub);
            held.send(()).unwrap();
            thread::sleep(SLEEP_GRACE * 2);
        });
        holding.recv().unwrap();
        f.state.will_sleep();
    });
    wait_until("the sleep notice handed once the hub is free", || !ids_of(&buffer.lines(), ROOM, "sleep").is_empty());
    f.state.woke();
    wait_until("the wake notice handed", || !ids_of(&buffer.lines(), ROOM, "wake").is_empty());
    let sleeps: Vec<String> = shape(&buffer.lines(), ROOM).into_iter().filter(|line| line.starts_with("sleep")).collect();
    assert_eq!(sleeps, ["sleep(delayed)"]);
}

/// P2 (audit r3): the hub took the sleep in time, but the journal write under its lock ran past
/// the grace. The 💤 is handed after the sleep was let go and before the wake: it goes delayed.
#[test]
fn r318_a_sleep_whose_journal_write_outlasts_the_grace_is_handed_delayed() {
    let f = fixture("r318-stall", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    lock(&f.state.hub).rooms[ROOM].journal.as_ref().unwrap().stall_writes(SLEEP_GRACE * 6);
    let started = Instant::now();
    f.state.will_sleep();
    assert!(started.elapsed() < SLEEP_GRACE * 3, "a stalled journal held the sleep: waited {:?}", started.elapsed());
    wait_until("the sleep notice handed once the write is done", || !ids_of(&buffer.lines(), ROOM, "sleep").is_empty());
    lock(&f.state.hub).rooms[ROOM].journal.as_ref().unwrap().stall_writes(Duration::ZERO);
    f.state.woke();
    wait_until("the wake notice handed", || !ids_of(&buffer.lines(), ROOM, "wake").is_empty());
    let sleeps: Vec<String> = shape(&buffer.lines(), ROOM).into_iter().filter(|line| line.starts_with("sleep")).collect();
    assert_eq!(sleeps, ["sleep(delayed)"]);
}

/// A sleep let go makes only its own cycle late: the next sleep, handed before it is let go, is not delayed.
#[test]
fn r318_the_next_sleep_after_a_wake_is_not_marked_late() {
    let f = fixture("r318-next", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    f.state.will_sleep();
    f.state.woke();
    wait_until("the first wake handed", || !ids_of(&buffer.lines(), ROOM, "wake").is_empty());
    lock(&f.state.hub).will_sleep(unix_ms(), 2);
    wait_until("the second sleep handed", || ids_of(&buffer.lines(), ROOM, "sleep").len() == 2);
    let sleeps: Vec<String> = shape(&buffer.lines(), ROOM).into_iter().filter(|line| line.starts_with("sleep")).collect();
    assert_eq!(sleeps.last().map(String::as_str), Some("sleep"), "{sleeps:?}");
}

/// P2 (audit r4): two sleeps both let go while the hub is held, a wake between them. Once the hub
/// is free the worker takes sleep 1, wake 1, sleep 2: wake 1 must not make sleep 2 look on time.
#[test]
fn r318_a_wake_between_two_sleeps_let_go_does_not_make_the_second_on_time() {
    let f = fixture("r318-two", Some(TOKEN));
    let buffer = f.attach_buffer();
    log_of(&f, ROOM, 1..=1);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("line 1 forwarded", || lock(&f.state.hub).rooms.get(ROOM).is_some_and(|feed| feed.last_seq == 1));
    let (held, holding) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    let hub = &f.state.hub;
    thread::scope(|scope| {
        scope.spawn(move || {
            let _hub = lock(hub);
            held.send(()).unwrap();
            let _ = release.recv_timeout(SLEEP_GRACE * 10);
        });
        holding.recv().unwrap();
        f.state.will_sleep();
        f.state.woke();
        f.state.will_sleep();
        go.send(()).unwrap();
    });
    wait_until("both sleeps handed", || ids_of(&buffer.lines(), ROOM, "sleep").len() == 2);
    f.state.woke();
    wait_until("the second wake handed", || ids_of(&buffer.lines(), ROOM, "wake").len() == 2);
    let sleeps: Vec<String> = shape(&buffer.lines(), ROOM).into_iter().filter(|line| line.starts_with("sleep")).collect();
    assert!(sleeps.iter().all(|line| line == "sleep(delayed)"), "{sleeps:?}");
}


// ---- #396 /usage: the app refreshes every provider and answers the paired owner only ----

fn usage_ask(f: &Fixture, buffer: &SharedBuf, owner_id: &str) -> serde_json::Value {
    let before = of_kind(&buffer.lines(), "usage").len();
    let json = format!(r#"{{"t":"usage_request","requestId":"u1","ownerId":"{owner_id}"}}"#);
    on_core_event(&f.state.core, serde_json::from_str::<FromChild>(&json).expect("a usage request parses"));
    wait_until("the usage answer", || of_kind(&buffer.lines(), "usage").len() > before);
    of_kind(&buffer.lines(), "usage")[before].clone()
}

fn usage_snapshot(source: crate::UsageSource, used: f64, fetched_at: &str) -> crate::CodexUsageSnapshot {
    crate::CodexUsageSnapshot {
        provider_id: "codex".to_string(),
        display_name: "Codex".to_string(),
        plan: Some("Plus".to_string()),
        lines: vec![
            crate::progress_metric("Weekly", used, Some("2026-12-01T00:00:00Z".to_string()), None),
            crate::CodexMetricLine::Text { label: "Status".to_string(), value: "kept".to_string() },
        ],
        fetched_at: fetched_at.to_string(),
        source,
    }
}

fn usage_refresh(refreshed: Result<(crate::CodexUsageSnapshot, bool), String>, last: Option<crate::CodexUsageSnapshot>) -> UsageRefresh {
    UsageRefresh { display: "Codex".to_string(), refreshed, last }
}

#[test]
fn usage_is_refused_to_anyone_but_the_keychain_owner_and_nothing_is_refreshed_or_shown() {
    let f = fixture_owned("usage-refused", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    *f.acts.usage.lock().unwrap() = vec![usage_refresh(Ok((usage_snapshot(crate::UsageSource::Api, 30.0, "2026-11-28T05:41:00Z"), true)), None)];
    let answer = usage_ask(&f, &buffer, "999999999999999999");
    assert_eq!(answer["requestId"], "u1");
    assert!(answer["error"].as_str().is_some_and(|e| e.contains("Only the paired owner")), "{answer}");
    assert!(answer.get("providers").is_none(), "no numbers for anyone else: {answer}");
    assert_eq!(f.acts.usage_refreshes.load(Ordering::SeqCst), 0, "nothing refreshed for anyone else");
}

#[test]
fn usage_refreshes_before_answering_and_nothing_reaches_a_room() {
    let f = fixture_owned("usage-owner", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    f.state.connect(ROOM, APP_WORD).unwrap();
    connected(&f, ROOM, THREAD);
    *f.acts.usage.lock().unwrap() = vec![usage_refresh(Ok((usage_snapshot(crate::UsageSource::Api, 30.0, "2026-11-28T05:41:00Z"), true)), None)];
    // The writer thread drains hello and connect on its own time: count only once both are out.
    wait_until("hello and connect written", || {
        let lines = buffer.lines();
        !of_kind(&lines, "hello").is_empty() && !of_kind(&lines, "connect").is_empty()
    });
    let lines_before = buffer.lines().len();
    let answer = usage_ask(&f, &buffer, OWNER_ID);
    assert_eq!(f.acts.usage_refreshes.load(Ordering::SeqCst), 1, "the app refreshed before it answered");
    assert!(answer.get("error").is_none(), "{answer}");
    assert_eq!(answer["providers"][0]["display"], "Codex");
    assert_eq!(answer["providers"][0]["current"], true);
    // The keys the connector reads (#396 audit S1): a renamed one would leave the answer blank.
    for key in ["display", "plan", "source", "fetchedAt", "current", "lines"] {
        assert!(answer["providers"][0].get(key).is_some(), "provider key {key}: {answer}");
    }
    for key in ["label", "pct", "resetsAt"] {
        assert!(answer["providers"][0]["lines"][0].get(key).is_some(), "line key {key}: {answer}");
    }
    assert!(f.acts.posts.lock().unwrap().is_empty(), "nothing published to the room, so no agent reads it");
    let after: Vec<String> = buffer.lines().into_iter().skip(lines_before).filter_map(|m| m["t"].as_str().map(str::to_string)).collect();
    assert_eq!(after, ["usage"], "the only line to the child is the answer itself");
}

#[test]
fn usage_a_failed_or_kept_refresh_is_never_current_and_keeps_its_reading_time() {
    use crate::local_usage::UsageMode::Left;
    let fresh = usage_entry(usage_refresh(Ok((usage_snapshot(crate::UsageSource::Api, 30.0, "2026-11-28T05:41:00Z"), true)), None), Left);
    assert_eq!(fresh["current"], true, "premise: a reading taken just now is current");
    let kept = usage_entry(usage_refresh(Ok((usage_snapshot(crate::UsageSource::Api, 30.0, "2026-11-28T04:58:00Z"), false)), None), Left);
    assert_eq!((kept["current"].clone(), kept["fetchedAt"].clone()), (serde_json::json!(false), serde_json::json!("2026-11-28T04:58:00Z")), "a kept reading");
    let failed = usage_entry(usage_refresh(Err("Codex usage is rate limited.".into()), Some(usage_snapshot(crate::UsageSource::Api, 55.0, "2026-11-28T04:58:00Z"))), Left);
    assert_eq!(failed["current"], false, "a failed refresh shows the last reading, not as current");
    assert_eq!(failed["fetchedAt"], "2026-11-28T04:58:00Z", "with the time it was read");
    assert_eq!(failed["lines"][0]["pct"], 45);
    let never = usage_entry(usage_refresh(Err("no login".into()), None), Left);
    assert_eq!((never["current"].clone(), never["lines"].clone(), never.get("fetchedAt").is_none()), (serde_json::json!(false), serde_json::json!([]), true), "nothing made up");
}

#[test]
fn usage_names_where_each_reading_came_from() {
    use crate::local_usage::UsageMode::Left;
    let source = |s| usage_entry(usage_refresh(Ok((usage_snapshot(s, 30.0, "2026-11-28T05:41:00Z"), true)), None), Left)["source"].clone();
    assert_eq!(
        [source(crate::UsageSource::Api), source(crate::UsageSource::StatusLine), source(crate::UsageSource::Log)],
        [serde_json::json!("api"), serde_json::json!("statusline"), serde_json::json!("log")]
    );
}

#[test]
fn usage_percent_follows_the_apps_usage_mode() {
    let f = fixture_owned("usage-mode", Some(TOKEN), &[], the_owner());
    let buffer = f.attach_buffer();
    *f.acts.usage.lock().unwrap() = vec![usage_refresh(Ok((usage_snapshot(crate::UsageSource::Api, 30.0, "2026-11-28T05:41:00Z"), true)), None)];
    let set = |mode: &str| crate::local_usage::set_settings(crate::local_usage::settings_from(&serde_json::json!(300_000), &serde_json::json!(mode)));
    set("used");
    let used = usage_ask(&f, &buffer, OWNER_ID);
    set("left");
    let left = usage_ask(&f, &buffer, OWNER_ID);
    assert_eq!((used["mode"].clone(), used["providers"][0]["lines"][0]["pct"].clone()), (serde_json::json!("used"), serde_json::json!(30)));
    assert_eq!((left["mode"].clone(), left["providers"][0]["lines"][0]["pct"].clone()), (serde_json::json!("left"), serde_json::json!(70)));
    assert_eq!(used["providers"][0]["lines"].as_array().map(Vec::len), Some(1), "windows only, never the Status line");
}

// ── #500: the roster the child checks a /mention against ──

/// A hub with a child that is only a sink, drained by hand so every line is seen in order.
fn roster_hub() -> Hub {
    let mut hub = Hub::default();
    hub.channel = Some(ChildChannel::new(Box::new(std::io::sink())));
    hub
}

fn drained(hub: &mut Hub) -> Vec<serde_json::Value> {
    std::iter::from_fn(|| hub.next_line()).map(|line| serde_json::from_str(&line).unwrap()).collect()
}

fn roster_with(members: &[(&str, &str)]) -> Roster {
    Roster { members: members.iter().map(|(id, shown)| RoomMember { id: id.to_string(), shown: shown.to_string() }).collect(), created_at: Some(CREATED), seq: None }
}

const ROSTER_LINE: &str = include_str!("../../../../../tests/discord/roster-line.json");

#[test]
fn roster_line_is_camel_case_as_the_child_reads_it() {
    let mut hub = roster_hub();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.set_agents(ROOM, &roster_with(&[("agent-b2", "Codex / Gyre Audit"), ("agent-a1", "Claude Code / Gyre")]));
    let lines = drained(&mut hub);
    let expected: serde_json::Value = serde_json::from_str(ROSTER_LINE).unwrap();
    assert_eq!(of_kind(&lines, "roster"), vec![&expected], "the same line the connector test feeds the child");
}

#[test]
fn roster_goes_after_connect_and_holds_only_agents() {
    let mut hub = roster_hub();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    let relay = relay_member(ROOM);
    hub.set_agents(ROOM, &roster_with(&[
        ("agent-a1", "Claude Code / Gyre"),
        (relay.as_str(), "Discord"),
        (OWNER_SENDER, "You"),
        (ROOM_SENDER, "Room"),
        (APP_SENDER, "You (via Gyredeck)"),
    ]));
    let lines = drained(&mut hub);
    let kinds: Vec<&str> = lines.iter().map(|line| line["t"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["connect", "roster"], "the roster follows its room's connect");
    assert_eq!(lines[1]["members"], serde_json::json!([{ "id": "agent-a1", "name": "Claude Code / Gyre" }]), "never the relay or a reserved sender");
    assert_eq!(lines[1]["createdAt"], CREATED);
}

#[test]
fn roster_is_sent_again_only_when_the_agents_change() {
    let mut hub = roster_hub();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    hub.set_agents(ROOM, &roster_with(&[("a", "A"), ("b", "B")]));
    drained(&mut hub);
    hub.set_agents(ROOM, &roster_with(&[("b", "B"), ("a", "A")]));
    assert!(of_kind(&drained(&mut hub), "roster").is_empty(), "the same members in another order are no change");
    hub.set_agents(ROOM, &roster_with(&[("a", "A renamed"), ("b", "B")]));
    let renamed = drained(&mut hub);
    assert_eq!(of_kind(&renamed, "roster")[0]["members"], serde_json::json!([{ "id": "a", "name": "A renamed" }, { "id": "b", "name": "B" }]));
    hub.set_agents(ROOM, &roster_with(&[("a", "A renamed")]));
    let left = drained(&mut hub);
    assert_eq!(of_kind(&left, "roster")[0]["members"], serde_json::json!([{ "id": "a", "name": "A renamed" }]), "one who left is gone from it");
}

#[test]
fn many_roster_changes_hold_one_entry_and_send_the_latest() {
    let mut hub = roster_hub();
    hub.connect(ROOM, vec![], Some(CREATED)).unwrap();
    for n in 0..100 {
        hub.set_agents(ROOM, &roster_with(&[("a", &format!("A{n}"))]));
    }
    assert_eq!(hub.outbox.iter().filter(|out| matches!(out, Out::Roster { .. })).count(), 1, "one roster entry per room, however often it changed");
    let rosters: Vec<serde_json::Value> = of_kind(&drained(&mut hub), "roster").into_iter().cloned().collect();
    assert_eq!(rosters.len(), 1);
    assert_eq!(rosters[0]["members"], serde_json::json!([{ "id": "a", "name": "A99" }]), "read when written: the latest");
}

#[test]
fn roster_is_sent_after_connect_and_to_a_new_child_without_the_relay() {
    let f = fixture("roster", Some(TOKEN));
    let buffer = f.attach_buffer();
    let relay = relay_member(ROOM);
    f.members(ROOM, &[("founder-1", "Claude Code / Lead"), (relay.as_str(), "Discord")]);
    f.state.connect(ROOM, APP_WORD).unwrap();
    wait_until("the roster line", || !of_kind(&buffer.lines(), "roster").is_empty());
    let lines = buffer.lines();
    let at = |t: &str| lines.iter().position(|line| line["t"] == t).unwrap();
    assert!(at("connect") < at("roster"), "the child knows the room before its roster");
    assert_eq!(of_kind(&lines, "roster")[0]["members"], serde_json::json!([{ "id": "founder-1", "name": "Claude Code / Lead" }]));

    wait_until("a first open", || !f.source.opens.lock().unwrap().is_empty());
    f.members(ROOM, &[("founder-1", "Claude Code / Lead"), ("peer-b", "Antigravity"), (relay.as_str(), "Discord")]);
    f.stream(ROOM, &[mail(1, "gyredeck-room", "everyone", "notice", "Antigravity joined this room."), mail(2, "peer-b", "everyone", "tell", "hello")]);
    wait_until("a second roster", || of_kind(&buffer.lines(), "roster").len() == 2);
    wait_until("both messages", || of_kind(&buffer.lines(), "message").len() == 2);
    assert_eq!(of_kind(&buffer.lines(), "roster").len(), 2, "a line from an unchanged roster sends no roster");
    assert_eq!(
        of_kind(&buffer.lines(), "roster")[1]["members"],
        serde_json::json!([{ "id": "founder-1", "name": "Claude Code / Lead" }, { "id": "peer-b", "name": "Antigravity" }])
    );

    let again = SharedBuf::default();
    lock(&f.state.hub).attach(ChildChannel::new(Box::new(again.clone())), BotToken::parse(TOKEN).unwrap(), f.dir.join("discord-state.json").display().to_string());
    wait_until("the new child's roster", || !of_kind(&again.lines(), "roster").is_empty());
    let fresh = again.lines();
    let at = |t: &str| fresh.iter().position(|line| line["t"] == t).unwrap();
    assert!(at("connect") < at("roster"), "a new child is told the roster after the room's connect");
    assert_eq!(of_kind(&fresh, "roster")[0]["members"].as_array().unwrap().len(), 2, "the roster held, with no change needed");
}

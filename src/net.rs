//! Rooms over iroh: every member keeps one direct QUIC connection to every other member, redials
//! members that drop, and holds messages for the ones that are offline.
// ponytail: full mesh is O(n²) connections; switch to iroh-gossip if rooms grow past ~10 sessions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use iroh::endpoint::{Connection, ConnectionError, presets};
use iroh::{Endpoint, EndpointAddr};
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use crate::envelope::{Envelope, Hello, Member, Ticket, Welcome};
use crate::store::{self, Identity, Queued, RoomRecord, Rooms};

const ALPN: &[u8] = b"claudeconnect/1";
/// Envelopes carry files inline, so allow the 25 MB file cap plus base64 overhead.
const MAX_FRAME: usize = 40 << 20;
/// Bigger messages are not held for offline sessions.
const MAX_QUEUED: usize = 1 << 20;
const MAX_OUTBOX: usize = 200;
const OUTBOX_DAYS: u64 = 7;
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(8);
/// Close reason of someone who left the room on purpose, as opposed to a dropped connection.
const LEFT: &[u8] = b"left";
/// Redials before giving up on a member (about an hour). They can still dial us.
const MAX_TRIES: u32 = 16;

pub struct Peer {
    pub member: Member,
    pub addr: EndpointAddr,
    pub conn: Connection,
    pub status: String,
}

/// A member of the room we have no connection to right now.
pub struct Away {
    pub member: Member,
    addr: EndpointAddr,
    tries: u32,
    next: Instant,
}

impl Away {
    fn new(member: Member, addr: EndpointAddr) -> Self {
        Self { member, addr, tries: 0, next: Instant::now() }
    }
}

pub struct Room {
    pub name: String,
    pub secret: String,
    pub peers: HashMap<String, Peer>,
    pub away: HashMap<String, Away>,
}

pub enum Event {
    Message(Envelope),
    /// `new` is false for a known member who is back.
    Joined { room: String, member: Member, new: bool },
    /// `on_purpose` is false when the connection dropped and we keep redialing.
    Left { room: String, member: Member, on_purpose: bool },
}

/// What happened to a message, as session names.
#[derive(Default, Debug)]
pub struct Delivery {
    pub delivered: Vec<String>,
    pub queued: Vec<String>,
    pub failed: Vec<String>,
}

#[derive(Clone)]
pub struct Net {
    pub ep: Endpoint,
    pub me: Member,
    pub rooms: Arc<Mutex<HashMap<String, Room>>>,
    stem: PathBuf,
    outbox: Arc<Mutex<Vec<Queued>>>,
    /// Last status shared, repeated to whoever connects later.
    status: Arc<Mutex<String>>,
    events: mpsc::UnboundedSender<Event>,
}

/// Wait before redial number `tries`: 5 s, doubling up to 5 min.
fn backoff(tries: u32) -> Duration {
    Duration::from_secs((5u64 << tries.min(6)).min(300))
}

impl Net {
    pub async fn start(id: &Identity) -> anyhow::Result<(Net, mpsc::UnboundedReceiver<Event>)> {
        let ep = Endpoint::builder(presets::N0).secret_key(id.key.clone()).alpns(vec![ALPN.to_vec()]).bind().await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut outbox = store::load_outbox(&id.stem);
        let oldest = store::now().saturating_sub(OUTBOX_DAYS * 86_400);
        outbox.retain(|q| q.env.ts >= oldest);
        let net = Net {
            ep,
            me: id.me.clone(),
            rooms: Default::default(),
            stem: id.stem.clone(),
            outbox: Arc::new(Mutex::new(outbox)),
            status: Default::default(),
            events: tx,
        };
        let acc = net.clone();
        tokio::spawn(async move {
            while let Some(incoming) = acc.ep.accept().await {
                let acc = acc.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        let _ = acc.on_incoming(conn).await;
                    }
                });
            }
        });
        let keeper = net.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                keeper.tend().await;
            }
        });
        Ok((net, rx))
    }

    /// Close connections so the others notice at once instead of waiting for a timeout.
    pub async fn close(&self) {
        let _ = timeout(Duration::from_secs(1), self.ep.close()).await;
    }

    pub fn link(conn: &Connection) -> &'static str {
        if conn.paths().iter().any(|p| p.is_ip()) { "direct" } else { "relay" }
    }

    /// Wait for a relay so our address works from other networks, but don't hang without internet.
    async fn online(&self) {
        let _ = timeout(ONLINE_TIMEOUT, self.ep.online()).await;
    }

    pub async fn create(&self, name: &str) -> anyhow::Result<Ticket> {
        self.online().await;
        let id = store::random_hex(8);
        let secret = store::random_hex(16);
        self.enter(&id, name, &secret, vec![]).await;
        Ok(Ticket { room: id, name: name.into(), secret, host: self.ep.addr() })
    }

    pub async fn ticket(&self, room: &str) -> anyhow::Result<Ticket> {
        self.online().await;
        let rooms = self.rooms.lock().await;
        let r = rooms.get(room).ok_or_else(|| anyhow!("not in room {room}"))?;
        Ok(Ticket { room: room.into(), name: r.name.clone(), secret: r.secret.clone(), host: self.ep.addr() })
    }

    /// Join through the ticket's host, then connect to everyone it reports.
    pub async fn join(&self, t: &Ticket) -> anyhow::Result<String> {
        self.online().await;
        let already_in = self.rooms.lock().await.contains_key(&t.room);
        self.enter(&t.room, &t.name, &t.secret, vec![]).await;
        if let Err(e) = self.dial(&t.room, &t.secret, t.host.clone()).await {
            if !already_in {
                self.rooms.lock().await.remove(&t.room);
                self.update_history(|h| {
                    h.remove(&t.room);
                });
            }
            return Err(e.context("couldn't join: the session that shared the ticket must be open"));
        }
        self.dial_away(Some(&t.room), true).await;
        let n = self.linked(&t.room).await;
        Ok(format!("joined room {} ({}) with {n} other session(s)", t.name, t.room))
    }

    /// Be in a room. `members` start as away and get dialed by `tend`.
    async fn enter(&self, room: &str, name: &str, secret: &str, members: Vec<(Member, EndpointAddr)>) {
        {
            let mut rooms = self.rooms.lock().await;
            let r = rooms.entry(room.into()).or_insert_with(|| Room { name: name.into(), secret: secret.into(), peers: HashMap::new(), away: HashMap::new() });
            for (m, addr) in members {
                if m.session_id != self.me.session_id && !r.peers.contains_key(&m.session_id) {
                    r.away.insert(m.session_id.clone(), Away::new(m, addr));
                }
            }
        }
        self.remember(room).await;
    }

    /// Go back to a room from this session's history. Returns how many members answered.
    pub async fn rejoin(&self, room: &str, rec: &RoomRecord) -> usize {
        self.online().await;
        self.enter(room, &rec.name, &rec.secret, rec.members.clone()).await;
        self.dial_away(Some(room), true).await;
        self.linked(room).await
    }

    /// Go back to every room this session never left.
    pub async fn resume(&self) {
        for (id, r) in self.history() {
            if r.active {
                self.enter(&id, &r.name, &r.secret, r.members).await;
            }
        }
    }

    async fn linked(&self, room: &str) -> usize {
        self.rooms.lock().await.get(room).map_or(0, |r| r.peers.len())
    }

    pub async fn leave(&self, room: &str) -> anyhow::Result<()> {
        let r = self.rooms.lock().await.remove(room).ok_or_else(|| anyhow!("not in room {room}"))?;
        for p in r.peers.values() {
            p.conn.close(0u32.into(), LEFT);
        }
        self.update_history(|h| {
            if let Some(rec) = h.get_mut(room) {
                rec.active = false;
                rec.last_seen = store::now();
            }
        });
        let mut outbox = self.outbox.lock().await;
        outbox.retain(|q| q.env.room != room);
        store::save_outbox(&self.stem, &outbox)
    }

    /// Send to one session (`to`) or the whole room, in parallel. Whoever is offline or doesn't
    /// confirm gets it later, except for statuses and warnings, which would be stale by then.
    pub async fn send(&self, env: &Envelope) -> anyhow::Result<Delivery> {
        if env.kind == "status" {
            *self.status.lock().await = env.text.clone();
        }
        let wanted = |id: &String| env.to.as_ref().is_none_or(|t| t == id);
        let (live, away) = {
            let rooms = self.rooms.lock().await;
            let r = rooms.get(&env.room).ok_or_else(|| anyhow!("not in room {}", env.room))?;
            let live: Vec<_> = r.peers.iter().filter(|(id, _)| wanted(id)).map(|(_, p)| (p.member.clone(), p.conn.clone())).collect();
            let away: Vec<_> = r.away.iter().filter(|(id, _)| wanted(id)).map(|(_, a)| a.member.clone()).collect();
            (live, away)
        };
        let bytes: Arc<[u8]> = serde_json::to_vec(env)?.into();
        if bytes.len() > MAX_FRAME {
            anyhow::bail!("message too big");
        }
        let mut out = Delivery::default();
        let mut sends = JoinSet::new();
        for (member, conn) in live {
            let bytes = bytes.clone();
            sends.spawn(async move { (push(&conn, &bytes).await, member) });
        }
        let mut missed = away;
        while let Some(Ok((ok, member))) = sends.join_next().await {
            if ok { out.delivered.push(member.name) } else { missed.push(member) }
        }
        if missed.is_empty() {
            return Ok(out);
        }
        let holdable = !matches!(env.kind.as_str(), "status" | "warning") && bytes.len() <= MAX_QUEUED;
        let mut outbox = self.outbox.lock().await;
        for m in missed {
            if holdable && outbox.len() < MAX_OUTBOX {
                outbox.push(Queued { to: m.session_id, env: env.clone() });
                out.queued.push(m.name);
            } else {
                out.failed.push(m.name);
            }
        }
        if !out.queued.is_empty() {
            store::save_outbox(&self.stem, &outbox)?;
        }
        Ok(out)
    }

    /// Deliver what was waiting for a session, oldest first, stopping at the first failure.
    async fn flush(&self, session: &str) {
        // Taken out while sending, so two flushes can't send the same message.
        let waiting: Vec<Queued> = {
            let mut outbox = self.outbox.lock().await;
            let (mine, rest) = std::mem::take(&mut *outbox).into_iter().partition(|q| q.to == session);
            *outbox = rest;
            mine
        };
        let total = waiting.len();
        let mut keep = vec![];
        let mut failed = false;
        for q in waiting {
            // They may be linked in one room and not in another.
            let conn = self.rooms.lock().await.get(&q.env.room).and_then(|r| r.peers.get(session)).map(|p| p.conn.clone());
            let sent = match (failed, conn, serde_json::to_vec(&q.env)) {
                (false, Some(conn), Ok(bytes)) => {
                    let ok = push(&conn, &bytes).await;
                    failed = !ok;
                    ok
                }
                _ => false,
            };
            if !sent {
                keep.push(q);
            }
        }
        let progress = keep.len() < total;
        let mut outbox = self.outbox.lock().await;
        keep.append(&mut outbox);
        *outbox = keep;
        if progress {
            let _ = store::save_outbox(&self.stem, &outbox);
        }
    }

    /// Periodic upkeep: redial members that are due and retry messages that weren't confirmed.
    async fn tend(&self) {
        self.dial_away(None, false).await;
        let waiting: Vec<String> = self.outbox.lock().await.iter().map(|q| q.to.clone()).collect();
        if waiting.is_empty() {
            return;
        }
        let ready: std::collections::HashSet<String> = {
            let rooms = self.rooms.lock().await;
            waiting.into_iter().filter(|id| rooms.values().any(|r| r.peers.contains_key(id))).collect()
        };
        for id in ready {
            self.flush(&id).await;
        }
    }

    /// Dial away members in parallel: the ones whose wait is over, or all of them with `now`.
    async fn dial_away(&self, room: Option<&str>, now: bool) {
        let mut due = vec![];
        for (id, r) in self.rooms.lock().await.iter_mut().filter(|(id, _)| room.is_none_or(|x| x == id.as_str())) {
            for a in r.away.values_mut().filter(|a| now || (a.next <= Instant::now() && a.tries < MAX_TRIES)) {
                // Past the dial timeout, so one member never has two dials in flight.
                a.next = Instant::now() + DIAL_TIMEOUT + backoff(a.tries);
                a.tries += 1;
                due.push((id.clone(), r.secret.clone(), a.addr.clone()));
            }
        }
        let mut dials = JoinSet::new();
        for (id, secret, addr) in due {
            let net = self.clone();
            dials.spawn(async move { net.dial(&id, &secret, addr).await.is_ok() });
        }
        while dials.join_next().await.is_some() {}
    }

    async fn dial(&self, room: &str, secret: &str, addr: EndpointAddr) -> anyhow::Result<()> {
        timeout(DIAL_TIMEOUT, self.dial_inner(room, secret, addr)).await.context("no answer")?
    }

    async fn dial_inner(&self, room: &str, secret: &str, addr: EndpointAddr) -> anyhow::Result<()> {
        let conn = self.ep.connect(addr.clone(), ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        let hello = Hello { room: room.into(), secret: secret.into(), me: self.me.clone(), addr: self.ep.addr() };
        send.write_all(&serde_json::to_vec(&hello)?).await?;
        send.finish()?;
        let welcome: Welcome = serde_json::from_slice(&recv.read_to_end(1 << 20).await?)?;
        if !welcome.ok {
            anyhow::bail!(welcome.error.unwrap_or_else(|| "rejected".into()));
        }
        let host = conn.remote_id().to_string();
        let member = welcome.members.iter().find(|(m, _)| m.session_id == host).map(|(m, _)| m.clone()).context("host did not introduce itself")?;
        // People who joined while we were gone.
        let others = welcome.members.into_iter().filter(|(m, _)| m.session_id != host).collect::<Vec<_>>();
        if let Some(r) = self.rooms.lock().await.get_mut(room) {
            for (m, a) in others {
                if m.session_id != self.me.session_id && !r.peers.contains_key(&m.session_id) && !r.away.contains_key(&m.session_id) {
                    r.away.insert(m.session_id.clone(), Away::new(m, a));
                }
            }
        }
        self.add_peer(room, member, addr, conn).await;
        Ok(())
    }

    async fn on_incoming(&self, conn: Connection) -> anyhow::Result<()> {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let hello: Hello = serde_json::from_slice(&recv.read_to_end(1 << 20).await?)?;
        let mut welcome = Welcome::default();
        {
            let rooms = self.rooms.lock().await;
            match rooms.get(&hello.room) {
                Some(r) if r.secret == hello.secret && hello.me.session_id == conn.remote_id().to_string() => {
                    welcome.ok = true;
                    welcome.room_name = r.name.clone();
                    welcome.members.push((self.me.clone(), self.ep.addr()));
                    welcome.members.extend(r.peers.values().map(|p| (p.member.clone(), p.addr.clone())));
                }
                _ => welcome.error = Some("unknown room or wrong secret".into()),
            }
        }
        send.write_all(&serde_json::to_vec(&welcome)?).await?;
        send.finish()?;
        if welcome.ok {
            self.add_peer(&hello.room, hello.me, hello.addr, conn).await;
        } else {
            // Give the answer time to arrive before dropping the connection.
            let _ = timeout(Duration::from_secs(5), conn.closed()).await;
        }
        Ok(())
    }

    async fn add_peer(&self, room: &str, member: Member, addr: EndpointAddr, conn: Connection) {
        let id = member.session_id.clone();
        let (replaced, known) = {
            let mut rooms = self.rooms.lock().await;
            let Some(r) = rooms.get_mut(room) else { return };
            let known = r.away.remove(&id).is_some();
            let status = r.peers.get(&id).map(|p| p.status.clone()).unwrap_or_default();
            (r.peers.insert(id.clone(), Peer { member: member.clone(), addr, conn: conn.clone(), status }).is_some(), known)
        };
        self.remember(room).await;
        if !replaced {
            let _ = self.events.send(Event::Joined { room: room.into(), member: member.clone(), new: !known });
        }

        let net = self.clone();
        let greet = conn.clone();
        let room_id = room.to_string();
        tokio::spawn(async move {
            let text = net.status.lock().await.clone();
            if !text.is_empty() {
                let env = Envelope::new(&room_id, net.me.clone(), "status", text);
                push(&greet, &serde_json::to_vec(&env).unwrap_or_default()).await;
            }
            net.flush(&id).await;
        });

        let net = self.clone();
        let room = room.to_string();
        tokio::spawn(async move {
            let why = loop {
                let mut recv = match conn.accept_uni().await {
                    Ok(r) => r,
                    Err(e) => break e,
                };
                let Ok(bytes) = recv.read_to_end(MAX_FRAME).await else { continue };
                let Ok(env) = serde_json::from_slice::<Envelope>(&bytes) else { continue };
                // Never trust the claimed sender or room: the connection says who it is.
                if env.from.session_id != member.session_id || env.room != room {
                    continue;
                }
                if env.kind == "status"
                    && let Some(p) = net.rooms.lock().await.get_mut(&room).and_then(|r| r.peers.get_mut(&member.session_id)) {
                        p.status = env.text.clone();
                    }
                let _ = net.events.send(Event::Message(env));
            };
            let on_purpose = matches!(&why, ConnectionError::ApplicationClosed(c) if c.reason.as_ref() == LEFT);
            {
                let mut rooms = net.rooms.lock().await;
                let Some(r) = rooms.get_mut(&room) else { return };
                // Only report a departure if this is still the live connection for that member.
                if r.peers.get(&member.session_id).is_none_or(|p| p.conn.stable_id() != conn.stable_id()) {
                    return;
                }
                let p = r.peers.remove(&member.session_id).expect("checked above");
                if !on_purpose {
                    let mut away = Away::new(p.member, p.addr);
                    // One side redials first, so both don't connect to each other at once.
                    away.next += Duration::from_secs(if net.me.session_id < member.session_id { 1 } else { 8 });
                    r.away.insert(member.session_id.clone(), away);
                }
            }
            if on_purpose {
                net.update_history(|h| {
                    if let Some(rec) = h.get_mut(&room) {
                        rec.members.retain(|(m, _)| m.session_id != member.session_id);
                    }
                });
                let mut outbox = net.outbox.lock().await;
                outbox.retain(|q| q.to != member.session_id || q.env.room != room);
                let _ = store::save_outbox(&net.stem, &outbox);
            }
            let _ = net.events.send(Event::Left { room, member, on_purpose });
        });
    }

    pub fn history(&self) -> Rooms {
        store::load_rooms(&self.stem, &self.me.name)
    }

    fn update_history(&self, change: impl FnOnce(&mut Rooms)) {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one_at_a_time = LOCK.lock();
        let mut h = self.history();
        change(&mut h);
        if let Err(e) = store::save_rooms(&self.stem, &h) {
            eprintln!("claudeconnect: {e:#}");
        }
    }

    /// Save a room and its members, connected or away, to this session's history.
    async fn remember(&self, room: &str) {
        let rooms = self.rooms.lock().await;
        let Some(r) = rooms.get(room) else { return };
        let mut members: Vec<_> = r.peers.values().map(|p| (p.member.clone(), p.addr.clone())).collect();
        members.extend(r.away.values().map(|a| (a.member.clone(), a.addr.clone())));
        let rec = RoomRecord { name: r.name.clone(), secret: r.secret.clone(), members, last_seen: store::now(), session: self.me.name.clone(), active: true };
        self.update_history(|h| {
            h.insert(room.into(), rec);
        });
    }
}

/// Send one message and wait until the other machine confirms it has all of it.
async fn push(conn: &Connection, bytes: &[u8]) -> bool {
    let limit = Duration::from_secs(10 + bytes.len() as u64 / 100_000);
    let send = async {
        let mut s = conn.open_uni().await?;
        s.write_all(bytes).await?;
        s.finish()?;
        anyhow::Ok(s.stopped().await?.is_none())
    };
    matches!(timeout(limit, send).await, Ok(Ok(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_five_minutes() {
        assert_eq!(backoff(0).as_secs(), 5);
        assert_eq!(backoff(3).as_secs(), 40);
        assert_eq!(backoff(6).as_secs(), 300);
        assert_eq!(backoff(500).as_secs(), 300);
    }
}

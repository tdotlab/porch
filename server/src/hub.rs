//! Live connections and fan-out.
//!
//! Every connection owns a bounded outbound queue. Fan-out never waits on a
//! socket: it does a `try_send`, and a connection whose queue is full is told
//! to close. One stalled client can no longer freeze everyone else.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
};

use axum::extract::ws::Utf8Bytes;
use tokio::sync::{mpsc, Notify};

use crate::{protocol::VoiceMember, validate::dm_members};

pub type ConnId = u64;

#[derive(Clone)]
pub struct Outbox {
    pub tx: mpsc::Sender<Utf8Bytes>,
    pub kill: Arc<Notify>,
}

impl Outbox {
    /// Queue a frame, or cut the connection loose if it has fallen behind.
    pub fn push(&self, frame: Utf8Bytes) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(frame) {
            self.kill.notify_one();
        }
    }
}

struct Conn {
    user: String,
    token_hash: String,
    out: Outbox,
}

/// A user's place in a voice room. One per user: joining from a second
/// device moves the seat there.
#[derive(Debug, Clone)]
pub struct Seat {
    pub conn: ConnId,
    pub room: String,
    /// The Realtime session behind this connection's PeerConnection.
    pub session: String,
    pub live: bool,
    pub muted: bool,
    /// Every transceiver `mid` published or pulled on `session`, so the server
    /// can force-close them on Cloudflare when this seat ends.
    pub mids: Vec<String>,
}

impl Seat {
    pub fn member(&self, user: &str) -> VoiceMember {
        VoiceMember {
            user: user.to_owned(),
            room: self.room.clone(),
            live: self.live,
            muted: self.muted,
        }
    }
}

#[derive(Default)]
struct Inner {
    next_id: ConnId,
    conns: HashMap<ConnId, Conn>,
    by_user: HashMap<String, Vec<ConnId>>,
    seats: BTreeMap<String, Seat>,
}

#[derive(Default)]
pub struct Hub {
    inner: Mutex<Inner>,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a signed-in connection atomically with its `Welcome` snapshot
    /// and initial presence broadcast, so no presence or voice event can slip
    /// between reading the roster and attaching the socket.
    pub fn attach_with(
        &self,
        user: &str,
        token_hash: String,
        out: Outbox,
        make_welcome: impl FnOnce(Vec<String>, Vec<VoiceMember>) -> Utf8Bytes,
        presence: &Utf8Bytes,
    ) -> ConnId {
        let mut inner = self.lock();
        let mut online: BTreeSet<String> = inner.by_user.keys().cloned().collect();
        online.insert(user.to_owned());
        let online: Vec<String> = online.into_iter().collect();
        let voice: Vec<VoiceMember> = inner.seats.iter().map(|(u, seat)| seat.member(u)).collect();
        let welcome = make_welcome(online, voice);

        inner.next_id += 1;
        let id = inner.next_id;
        out.push(welcome);
        inner.conns.insert(
            id,
            Conn {
                user: user.to_owned(),
                token_hash,
                out,
            },
        );
        let ids = inner.by_user.entry(user.to_owned()).or_default();
        ids.push(id);
        let first = ids.len() == 1;
        if first {
            for conn in inner.conns.values() {
                if conn.user != user {
                    conn.out.push(presence.clone());
                }
            }
        }
        id
    }

    /// Remove a connection. Returns its user and whether they are now offline.
    pub fn detach(&self, id: ConnId) -> Option<(String, bool)> {
        let mut inner = self.lock();
        let conn = inner.conns.remove(&id)?;
        let ids = inner.by_user.get_mut(&conn.user)?;
        ids.retain(|&c| c != id);
        let offline = ids.is_empty();
        if offline {
            inner.by_user.remove(&conn.user);
        }
        Some((conn.user, offline))
    }

    /// Unique session token hashes held by currently signed-in connections.
    pub fn active_token_hashes(&self) -> Vec<String> {
        let inner = self.lock();
        let mut set = HashSet::with_capacity(inner.conns.len());
        for conn in inner.conns.values() {
            set.insert(conn.token_hash.clone());
        }
        set.into_iter().collect()
    }

    /// Close every live connection authenticated with `token_hash`.
    pub fn kick_token(&self, token_hash: &str) {
        let inner = self.lock();
        for conn in inner.conns.values() {
            if conn.token_hash == token_hash {
                conn.out.kill.notify_one();
            }
        }
    }

    /// Close every live connection whose token hash was confirmed revoked/expired.
    pub fn kick_revoked_tokens(&self, revoked: &HashSet<String>) {
        if revoked.is_empty() {
            return;
        }
        let inner = self.lock();
        for conn in inner.conns.values() {
            if revoked.contains(&conn.token_hash) {
                conn.out.kill.notify_one();
            }
        }
    }

    // ---- voice seats ----------------------------------------------------

    /// Seat a connection, replacing the user's previous seat. Returns the old
    /// seat (so its Realtime tracks can be closed) and the previous connection
    /// if it was a different one.
    pub fn sit(&self, user: &str, seat: Seat) -> Option<(Seat, Option<Outbox>)> {
        let mut inner = self.lock();
        let conn = seat.conn;
        let old = inner.seats.insert(user.to_owned(), seat)?;
        let displaced = (old.conn != conn)
            .then(|| inner.conns.get(&old.conn).map(|c| c.out.clone()))
            .flatten();
        Some((old, displaced))
    }

    /// This connection's seat, if it holds one.
    pub fn seat(&self, user: &str, conn: ConnId) -> Option<Seat> {
        self.lock()
            .seats
            .get(user)
            .filter(|s| s.conn == conn)
            .cloned()
    }

    /// Any user's seat.
    pub fn seat_of(&self, user: &str) -> Option<Seat> {
        self.lock().seats.get(user).cloned()
    }

    /// Record transceiver `mid`s associated with this connection's seat.
    pub fn record_seat_mids(
        &self,
        user: &str,
        conn: ConnId,
        mids: impl IntoIterator<Item = String>,
    ) {
        let mut inner = self.lock();
        if let Some(seat) = inner.seats.get_mut(user).filter(|s| s.conn == conn) {
            for mid in mids {
                if !seat.mids.contains(&mid) {
                    seat.mids.push(mid);
                }
            }
        }
    }

    /// Change this connection's seat in place; returns the new member state
    /// only if `f` returns true (indicating a visible state change).
    pub fn update_seat_if(
        &self,
        user: &str,
        conn: ConnId,
        f: impl FnOnce(&mut Seat) -> bool,
    ) -> Option<VoiceMember> {
        let mut inner = self.lock();
        let seat = inner.seats.get_mut(user).filter(|s| s.conn == conn)?;
        if !f(seat) {
            return None;
        }
        Some(seat.member(user))
    }

    /// Give up this connection's seat, returning it if this connection held it.
    pub fn stand(&self, user: &str, conn: ConnId) -> Option<Seat> {
        let mut inner = self.lock();
        if inner.seats.get(user).is_some_and(|s| s.conn == conn) {
            inner.seats.remove(user)
        } else {
            None
        }
    }

    pub fn voice_roster(&self) -> Vec<VoiceMember> {
        self.lock()
            .seats
            .iter()
            .map(|(user, seat)| seat.member(user))
            .collect()
    }

    pub fn online(&self) -> Vec<String> {
        self.lock()
            .by_user
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn is_online(&self, user: &str) -> bool {
        self.lock().by_user.contains_key(user)
    }

    /// Every connection, optionally skipping one user's.
    pub fn to_all(&self, frame: &Utf8Bytes, except_user: Option<&str>) {
        let inner = self.lock();
        for conn in inner.conns.values() {
            if Some(conn.user.as_str()) != except_user {
                conn.out.push(frame.clone());
            }
        }
    }

    /// Every connection of the given users, optionally skipping one connection.
    pub fn to_users(&self, users: &[&str], frame: &Utf8Bytes, except_conn: Option<ConnId>) {
        let inner = self.lock();
        for user in users {
            for id in inner.by_user.get(*user).into_iter().flatten() {
                if Some(*id) != except_conn {
                    if let Some(conn) = inner.conns.get(id) {
                        conn.out.push(frame.clone());
                    }
                }
            }
        }
    }

    /// Everyone who can see a conversation: all users for a channel, the two
    /// members for a DM.
    pub fn to_conv(&self, conv: &str, frame: &Utf8Bytes) {
        self.to_conv_except(conv, frame, None);
    }

    /// Everyone who can see a conversation, optionally skipping one connection.
    pub fn to_conv_except(&self, conv: &str, frame: &Utf8Bytes, except_conn: Option<ConnId>) {
        match dm_members(conv) {
            Some((a, b)) if a == b => self.to_users(&[a], frame, except_conn),
            Some((a, b)) => self.to_users(&[a, b], frame, except_conn),
            None => {
                let inner = self.lock();
                for (&id, conn) in &inner.conns {
                    if Some(id) != except_conn {
                        conn.out.push(frame.clone());
                    }
                }
            }
        }
    }

    /// Ask every connection to close, for shutdown.
    pub fn close_all(&self) {
        for conn in self.lock().conns.values() {
            conn.out.kill.notify_one();
        }
    }
}

//! HTTP routes and the per-connection WebSocket session.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{
        ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
        ConnectInfo, FromRequestParts, Request, State,
    },
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore},
    time::{interval, timeout, MissedTickBehavior},
};
use tower_http::services::{ServeDir, ServeFile};

use crate::{
    auth::{self, Bucket, Throttle},
    error::{Error, Result},
    hub::{ConnId, Hub, Outbox, Seat},
    protocol::{
        ClientMessage, ErrorCode, ServerMessage, VoiceTrack, MAX_FRAME_BYTES, MAX_SDP_BYTES,
        PROTOCOL_VERSION,
    },
    store::{self, Store},
    validate::{self, Target},
    voice::{Realtime, RealtimeConfig},
};

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self' ws: wss:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
const SESSION_TOUCH_EVERY: Duration = Duration::from_secs(5 * 60);
const SESSION_PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);

/// Tunables. Defaults suit a small group on a small VPS; tests shrink them.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Outbound frames a connection may have queued before it is dropped.
    pub queue: usize,
    /// Messages, edits and deletes: burst size and sustained rate.
    pub send_burst: f64,
    pub send_per_sec: f64,
    /// History, mark_read and ping requests: burst size and sustained rate.
    pub read_burst: f64,
    pub read_per_sec: f64,
    /// Per-user voice_join calls (each creates a Cloudflare Realtime session).
    pub voice_join_burst: f64,
    pub voice_join_per_sec: f64,
    /// Close a connection that sends nothing (not even a ping) for this long.
    pub idle_timeout: Duration,
    /// Close an unauthenticated connection that doesn't sign in within this long.
    pub auth_timeout: Duration,
    /// Close a connection whose socket won't take a frame for this long.
    pub write_timeout: Duration,
    /// How often to check active connections against revoked/expired DB sessions.
    pub session_check_interval: Duration,
    pub login_failures: u32,
    pub login_window: Duration,
    /// New accounts per address in one `login_window`.
    pub registrations: u32,
    /// Failed sign-ins on one connection before it is closed.
    pub conn_auth_failures: u32,
    /// Concurrent Argon2 hashes (about 19 MiB each).
    pub hash_concurrency: usize,
    /// Maximum concurrent WebSocket connections.
    pub max_connections: usize,
    /// Maximum total channels allowed on the server.
    pub max_channels: usize,
    /// Extra allowed `Origin` values for `/ws` beyond same-host, loopback and Tauri.
    pub allowed_origins: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            queue: 512,
            send_burst: 10.0,
            send_per_sec: 3.0,
            read_burst: 30.0,
            read_per_sec: 10.0,
            voice_join_burst: 4.0,
            voice_join_per_sec: 0.5,
            idle_timeout: Duration::from_secs(75),
            auth_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
            session_check_interval: Duration::from_secs(2),
            login_failures: 5,
            login_window: Duration::from_secs(15 * 60),
            registrations: 20,
            conn_auth_failures: 5,
            hash_concurrency: 2,
            max_connections: 256,
            max_channels: 100,
            allowed_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub db_path: String,
    pub invite: Option<String>,
    /// Serve the built web client from here, if set.
    pub web_dir: Option<PathBuf>,
    /// Cloudflare Realtime credentials. Without them voice is switched off.
    pub realtime: Option<RealtimeConfig>,
    pub limits: Limits,
}

pub struct App {
    store: Store,
    hub: Hub,
    invite_hash: Option<[u8; 32]>,
    throttle: Throttle,
    ip_throttle: Throttle,
    invite_throttle: Throttle,
    register_throttle: Throttle,
    hashing: Semaphore,
    hash_waiters: Semaphore,
    db_permits: Semaphore,
    conns: Arc<Semaphore>,
    user_voice_joins: Mutex<HashMap<String, Bucket>>,
    realtime: Option<Arc<Realtime>>,
    limits: Limits,
}

impl App {
    pub fn new(cfg: &Config) -> anyhow::Result<Arc<Self>> {
        let hash_concurrency = cfg.limits.hash_concurrency.max(1);
        Ok(Arc::new(Self {
            store: Store::open(&cfg.db_path)?,
            hub: Hub::default(),
            invite_hash: cfg
                .invite
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Sha256::digest(s.as_bytes()).into()),
            throttle: Throttle::new(cfg.limits.login_failures, cfg.limits.login_window),
            ip_throttle: Throttle::new(
                cfg.limits.login_failures.saturating_mul(3),
                cfg.limits.login_window,
            ),
            invite_throttle: Throttle::new(
                cfg.limits.login_failures.saturating_mul(2),
                cfg.limits.login_window,
            ),
            register_throttle: Throttle::new(cfg.limits.registrations, cfg.limits.login_window),
            hashing: Semaphore::new(hash_concurrency),
            hash_waiters: Semaphore::new((hash_concurrency * 4).max(4)),
            db_permits: Semaphore::new(16),
            conns: Arc::new(Semaphore::new(cfg.limits.max_connections.max(1))),
            user_voice_joins: Mutex::new(HashMap::new()),
            realtime: cfg
                .realtime
                .as_ref()
                .map(Realtime::new)
                .transpose()?
                .map(Arc::new),
            limits: cfg.limits.clone(),
        }))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Run a blocking database call off the async threads, bounding concurrent waiters.
    async fn db<T, F>(self: &Arc<Self>, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> Result<T> + Send + 'static,
    {
        let _permit = self
            .db_permits
            .acquire()
            .await
            .map_err(anyhow::Error::from)?;
        let app = self.clone();
        tokio::task::spawn_blocking(move || f(&app.store)).await?
    }

    async fn hash(&self, password: String) -> Result<String> {
        let _wait = self.hash_waiters.try_acquire().map_err(|_| {
            Error::user(
                ErrorCode::RateLimited,
                "Server is busy signing people in. Try again in a moment.",
            )
        })?;
        let _permit = self.hashing.acquire().await.map_err(anyhow::Error::from)?;
        Ok(tokio::task::spawn_blocking(move || auth::hash_password(&password)).await??)
    }

    async fn verify(&self, stored: Option<String>, password: String) -> Result<bool> {
        let _wait = self.hash_waiters.try_acquire().map_err(|_| {
            Error::user(
                ErrorCode::RateLimited,
                "Server is busy signing people in. Try again in a moment.",
            )
        })?;
        let _permit = self.hashing.acquire().await.map_err(anyhow::Error::from)?;
        Ok(
            tokio::task::spawn_blocking(move || {
                auth::verify_password(stored.as_deref(), &password)
            })
            .await?,
        )
    }

    fn take_voice_join(&self, user: &str) -> Result<()> {
        let mut map = self
            .user_voice_joins
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(user) && map.len() >= 1024 {
            map.clear();
        }
        let bucket = map.entry(user.to_owned()).or_insert_with(|| {
            Bucket::new(self.limits.voice_join_burst, self.limits.voice_join_per_sec)
        });
        if bucket.take() {
            Ok(())
        } else {
            Err(Error::user(ErrorCode::RateLimited, "Slow down a little."))
        }
    }

    fn close_seat_tracks(&self, seat: Seat) {
        let Some(realtime) = self.realtime.clone() else {
            return;
        };
        if seat.mids.is_empty() {
            return;
        }
        tokio::spawn(async move {
            if let Err(err) = realtime.close_tracks(&seat.session, &seat.mids).await {
                tracing::debug!(
                    session = seat.session,
                    "closing departed voice tracks failed: {err}"
                );
            }
        });
    }
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.entry(header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| HeaderValue::from_static(CSP));
    h.entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    h.entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    h.entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    resp
}

pub fn router(app: Arc<App>, web_dir: Option<PathBuf>) -> Router {
    let router = Router::new()
        .route("/ws", get(ws_upgrade))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(app);
    let router = match web_dir {
        Some(dir) => {
            let index = dir.join("index.html");
            router.fallback_service(ServeDir::new(dir).fallback(ServeFile::new(index)))
        }
        None => router,
    };
    router.layer(middleware::from_fn(security_headers))
}

/// Serve until ctrl-c (or the future resolves), then close every socket.
pub async fn serve(
    listener: TcpListener,
    cfg: Config,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let app = App::new(&cfg)?;
    let sweeper_app = app.clone();
    let sweeper = tokio::spawn(async move {
        let mut tick = interval(sweeper_app.limits.session_check_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tick.tick().await;
        let mut last_prune = Instant::now();
        loop {
            tick.tick().await;
            let active = sweeper_app.hub.active_token_hashes();
            if !active.is_empty() {
                let checked = active.clone();
                if let Ok(valid) = sweeper_app
                    .db(move |st| st.live_token_hashes(&active))
                    .await
                {
                    let revoked: std::collections::HashSet<String> =
                        checked.into_iter().filter(|h| !valid.contains(h)).collect();
                    sweeper_app.hub.kick_revoked_tokens(&revoked);
                }
            }
            if last_prune.elapsed() >= SESSION_PRUNE_EVERY {
                last_prune = Instant::now();
                let _ = sweeper_app.db(|st| st.prune_expired_sessions()).await;
            }
        }
    });

    let closer = app.clone();
    let router = router(app, cfg.web_dir.clone());
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        sweeper.abort();
        closer.hub.close_all();
    })
    .await?;
    Ok(())
}

struct PeerIp(IpAddr);

/// The key failed attempts are counted under. One IPv6 customer usually holds
/// a whole /64, so a single address would be free to rotate.
fn throttle_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{a:x}:{b:x}:{c:x}:{d:x}::/64")
        }
    }
}

fn forwarded_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let raw = headers.get("x-forwarded-for")?.to_str().ok()?;
    raw.rsplit(',')
        .find_map(|part| part.trim().parse::<IpAddr>().ok())
}

impl<S: Send + Sync> FromRequestParts<S> for PeerIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        // A dual-stack listener reports IPv4 peers as `::ffff:a.b.c.d`.
        let ip = match peer.map(|ip| ip.to_canonical()) {
            Some(ip) if ip.is_loopback() => forwarded_ip(&parts.headers).unwrap_or(ip),
            Some(ip) => ip,
            None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        Ok(Self(ip))
    }
}

fn origin_authority(origin: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = origin.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http")
        && !scheme.eq_ignore_ascii_case("https")
        && !scheme.eq_ignore_ascii_case("tauri")
    {
        return None;
    }
    let authority = rest.split('/').next()?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.bytes().any(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    Some((scheme, authority))
}

fn strip_port(host: &str) -> &str {
    if let Some(end) = host.strip_prefix('[').and_then(|s| s.find(']')) {
        &host[..=end + 1]
    } else {
        host.split(':').next().unwrap_or(host)
    }
}

fn is_loopback_host(host: &str) -> bool {
    let h = strip_port(host);
    h.eq_ignore_ascii_case("localhost")
        || h.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn origin_allowed(headers: &HeaderMap, extra: &[String]) -> bool {
    let Some(raw) = headers.get(header::ORIGIN) else {
        return true; // Non-browser WebSocket clients omit Origin.
    };
    let Ok(origin) = raw.to_str() else {
        return false;
    };
    if origin.eq_ignore_ascii_case("tauri://localhost")
        || origin.eq_ignore_ascii_case("http://tauri.localhost")
        || origin.eq_ignore_ascii_case("https://tauri.localhost")
    {
        return true;
    }
    if extra
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(origin))
    {
        return true;
    }
    let Some((_, authority)) = origin_authority(origin) else {
        return false;
    };
    let Some(req_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if authority.eq_ignore_ascii_case(req_host) {
        return true;
    }
    is_loopback_host(authority) && is_loopback_host(req_host)
}

async fn ws_upgrade(
    State(app): State<Arc<App>>,
    PeerIp(peer_ip): PeerIp,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !origin_allowed(&headers, &app.limits.allowed_origins) {
        return (StatusCode::FORBIDDEN, "Origin not allowed.").into_response();
    }
    let Ok(permit) = app.conns.clone().try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Server is busy.").into_response();
    };
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| session(app, socket, peer_ip, permit))
}

fn frame(msg: &ServerMessage) -> Utf8Bytes {
    serde_json::to_string(msg)
        .expect("server messages always serialize")
        .into()
}

fn error_frame(code: ErrorCode, message: impl Into<String>) -> Utf8Bytes {
    frame(&ServerMessage::Error {
        code,
        message: message.into(),
    })
}

/// What the read loop should do after handling a frame.
enum Flow {
    Continue,
    Close,
}

struct Signed {
    id: ConnId,
    user: String,
    token: String,
    token_hash: String,
    last_touched: Instant,
}

struct Session {
    app: Arc<App>,
    peer_ip: IpAddr,
    out: Outbox,
    signed: Option<Signed>,
    auth_failures: u32,
    sends: Bucket,
    reads: Bucket,
    typing: Bucket,
    voice: Bucket,
}

async fn session(
    app: Arc<App>,
    socket: WebSocket,
    peer_ip: IpAddr,
    _conn_permit: OwnedSemaphorePermit,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Utf8Bytes>(app.limits.queue);
    let kill = Arc::new(Notify::new());
    let write_timeout = app.limits.write_timeout;

    let writer_kill = kill.clone();
    let mut writer = tokio::spawn(async move {
        // The kill signal races the whole loop, not just the wait for the next
        // frame: a client that has fallen behind is usually stuck mid-send.
        tokio::select! {
            biased;
            _ = writer_kill.notified() => {}
            _ = async {
                while let Some(text) = rx.recv().await {
                    match timeout(write_timeout, sink.send(Message::Text(text))).await {
                        Ok(Ok(())) => {}
                        _ => break,
                    }
                }
            } => {}
        }
        let _ = timeout(Duration::from_secs(2), sink.close()).await;
    });

    let mut s = Session {
        peer_ip,
        out: Outbox { tx, kill },
        signed: None,
        auth_failures: 0,
        sends: Bucket::new(app.limits.send_burst, app.limits.send_per_sec),
        reads: Bucket::new(app.limits.read_burst, app.limits.read_per_sec),
        typing: Bucket::new(4.0, 1.0),
        voice: Bucket::new(30.0, 3.0),
        app,
    };
    let idle = s.app.limits.idle_timeout;
    let auth_deadline = tokio::time::Instant::now() + s.app.limits.auth_timeout;
    let mut writer_done = false;

    loop {
        let wait = if s.signed.is_some() {
            idle
        } else {
            let rem = auth_deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            rem.min(idle)
        };
        let next = tokio::select! {
            _ = &mut writer => { writer_done = true; break; }
            next = timeout(wait, stream.next()) => next,
        };
        let msg = match next {
            Ok(Some(Ok(msg))) => msg,
            _ => break, // idle/auth timeout, closed, or protocol error
        };
        let flow = match msg {
            Message::Text(text) => s.handle_text(text.as_str()).await,
            Message::Binary(_) => {
                s.out.push(error_frame(
                    ErrorCode::BadRequest,
                    "Porch speaks JSON text frames.",
                ));
                Flow::Continue
            }
            Message::Close(_) => Flow::Close,
            Message::Ping(_) | Message::Pong(_) => Flow::Continue,
        };
        if let Flow::Close = flow {
            break;
        }
    }

    s.sign_out_locally();
    // Dropping the last sender lets the writer flush what's queued and close.
    drop(s);
    if !writer_done {
        let _ = timeout(Duration::from_secs(3), writer).await;
    }
}

impl Session {
    fn reply(&self, msg: &ServerMessage) {
        self.out.push(frame(msg));
    }

    async fn handle_text(&mut self, text: &str) -> Flow {
        let msg: ClientMessage = match serde_json::from_str(text) {
            Ok(m) => m,
            Err(err) => {
                self.out.push(error_frame(
                    ErrorCode::BadRequest,
                    format!("Couldn't read that request: {err}"),
                ));
                return Flow::Continue;
            }
        };
        match self.handle(msg).await {
            Ok(flow) => flow,
            Err(err) => {
                if let Error::Internal(e) = &err {
                    tracing::error!(user = self.user().unwrap_or("-"), "request failed: {e:#}");
                }
                let (code, message) = err.public();
                self.out.push(error_frame(code, message));
                if matches!(code, ErrorCode::AuthFailed | ErrorCode::TokenInvalid) {
                    self.auth_failures += 1;
                    if self.auth_failures >= self.app.limits.conn_auth_failures {
                        return Flow::Close;
                    }
                }
                Flow::Continue
            }
        }
    }

    fn user(&self) -> Option<&str> {
        self.signed.as_ref().map(|s| s.user.as_str())
    }

    fn require_user(&self) -> Result<&Signed> {
        self.signed
            .as_ref()
            .ok_or_else(|| Error::user(ErrorCode::NotSignedIn, "Sign in first."))
    }

    fn rate_limit(&mut self) -> Result<()> {
        if self.sends.take() {
            Ok(())
        } else {
            Err(Error::user(ErrorCode::RateLimited, "Slow down a little."))
        }
    }

    fn read_limit(&mut self) -> Result<()> {
        if self.reads.take() {
            Ok(())
        } else {
            Err(Error::user(ErrorCode::RateLimited, "Slow down a little."))
        }
    }

    async fn maybe_touch_session(&mut self) -> Result<bool> {
        let Some(signed) = self.signed.as_ref() else {
            return Ok(true);
        };
        if signed.last_touched.elapsed() < SESSION_TOUCH_EVERY {
            return Ok(true);
        }
        let hash = signed.token_hash.clone();
        let alive = self.app.db(move |st| st.touch_session(&hash)).await?;
        if alive {
            if let Some(s) = self.signed.as_mut() {
                s.last_touched = Instant::now();
            }
        }
        Ok(alive)
    }

    async fn handle(&mut self, msg: ClientMessage) -> Result<Flow> {
        use ClientMessage as C;
        let auth_msg = matches!(msg, C::Register { .. } | C::Login { .. } | C::Resume { .. });
        if auth_msg && self.signed.is_some() {
            return Err(Error::bad("Already signed in."));
        }
        if !matches!(msg, C::Logout) && !self.maybe_touch_session().await? {
            self.out.push(error_frame(
                ErrorCode::TokenInvalid,
                "Your session ended. Sign in again.",
            ));
            return Ok(Flow::Close);
        }
        match msg {
            C::Ping => {
                self.read_limit()?;
                self.reply(&ServerMessage::Pong);
            }
            C::Register {
                username,
                password,
                invite,
            } => self.register(username, password, invite).await?,
            C::Login { username, password } => self.login(username, password).await?,
            C::Resume { token } => self.resume(token).await?,
            C::Logout => {
                if let Some(s) = &self.signed {
                    let token = s.token.clone();
                    let hash = s.token_hash.clone();
                    self.app.db(move |st| st.revoke(&token)).await?;
                    self.app.hub.kick_token(&hash);
                }
                return Ok(Flow::Close);
            }
            C::CreateChannel { name } => self.create_channel(name).await?,
            C::History { to, before } => self.history(to, before).await?,
            C::Send { to, text, nonce } => self.send(to, text, nonce).await?,
            C::Edit { id, text } => self.edit(id, text).await?,
            C::Delete { id } => self.delete(id).await?,
            C::Typing { to } => self.typing(to).await?,
            C::MarkRead { to, id } => self.mark_read(to, id).await?,
            C::VoiceJoin { rid, room } => {
                let r = self.voice_join(room).await;
                self.voice_reply(rid, r);
            }
            C::VoicePublish { rid, sdp, mid } => {
                let r = self.voice_publish(sdp, mid).await;
                self.voice_reply(rid, r);
            }
            C::VoicePull { rid, users } => {
                let r = self.voice_pull(users).await;
                self.voice_reply(rid, r);
            }
            C::VoiceAnswer { rid, sdp } => {
                let r = self.voice_answer(sdp).await;
                self.voice_reply(rid, r);
            }
            C::VoiceMute { muted } => self.voice_mute(muted)?,
            C::VoiceLeave => self.voice_leave()?,
        }
        Ok(Flow::Continue)
    }

    // ---- signing in -----------------------------------------------------

    async fn register(
        &mut self,
        username: String,
        password: String,
        invite: Option<String>,
    ) -> Result<()> {
        let ip_key = throttle_key(self.peer_ip);
        self.app.ip_throttle.check(&ip_key, "this address")?;
        if let Some(expected) = self.app.invite_hash {
            self.app.invite_throttle.check(&ip_key, "invite codes")?;
            let given: [u8; 32] =
                Sha256::digest(invite.unwrap_or_default().trim().as_bytes()).into();
            if !auth::ct_eq_32(&given, &expected) {
                self.app.invite_throttle.fail(&ip_key);
                self.app.ip_throttle.fail(&ip_key);
                return Err(Error::user(
                    ErrorCode::AuthFailed,
                    "That invite code isn't right.",
                ));
            }
        }
        let user = validate::username(&username)?;
        validate::password(&password)?;
        self.app
            .register_throttle
            .check(&ip_key, "this address")
            .map_err(|_| {
                Error::user(
                    ErrorCode::RateLimited,
                    "Too many new accounts from this address. Try again later.",
                )
            })?;
        if self
            .app
            .db({
                let u = user.clone();
                move |st| st.user_exists(&u)
            })
            .await?
        {
            return Err(Error::user(ErrorCode::Taken, "That username is taken."));
        }
        let hash = self.app.hash(password).await?;
        let token = self
            .app
            .db({
                let u = user.clone();
                move |st| {
                    st.create_user(&u, &hash)?;
                    st.create_session(&u)
                }
            })
            .await?;
        self.app.register_throttle.fail(&ip_key);
        tracing::info!(user, "registered");
        self.app.hub.to_all(
            &frame(&ServerMessage::UserJoined { user: user.clone() }),
            None,
        );
        self.welcome(user, token).await
    }

    async fn login(&mut self, username: String, password: String) -> Result<()> {
        let wrong = || Error::user(ErrorCode::AuthFailed, "Wrong username or password.");
        let ip_key = throttle_key(self.peer_ip);
        self.app.ip_throttle.check(&ip_key, "this address")?;
        let user = validate::username(&username).map_err(|_| wrong())?;
        let user_key = format!("{ip_key}:{user}");
        self.app.throttle.check(&user_key, &user)?;
        if password.is_empty() || password.len() > 512 || password.chars().count() > 128 {
            self.app.throttle.fail(&user_key);
            self.app.ip_throttle.fail(&ip_key);
            tracing::info!(user, "failed login");
            return Err(wrong());
        }
        let stored = self
            .app
            .db({
                let u = user.clone();
                move |st| st.password_hash(&u)
            })
            .await?;
        if !self.app.verify(stored.clone(), password).await? {
            self.app.throttle.fail(&user_key);
            self.app.ip_throttle.fail(&ip_key);
            tracing::info!(user, "failed login");
            return Err(wrong());
        }
        self.app.throttle.clear(&user_key);
        let token = self
            .app
            .db({
                let u = user.clone();
                move |st| st.create_session_with(&u, &stored.unwrap_or_default())
            })
            .await?
            .ok_or_else(wrong)?;
        self.welcome(user, token).await
    }

    async fn resume(&mut self, token: String) -> Result<()> {
        let ip_key = throttle_key(self.peer_ip);
        self.app.ip_throttle.check(&ip_key, "this address")?;
        let user = self
            .app
            .db({
                let t = token.clone();
                move |st| st.resume(&t)
            })
            .await?
            .ok_or_else(|| {
                self.app.ip_throttle.fail(&ip_key);
                Error::user(
                    ErrorCode::TokenInvalid,
                    "Your session ended. Sign in again.",
                )
            })?;
        self.welcome(user, token).await
    }

    async fn welcome(&mut self, user: String, token: String) -> Result<()> {
        let (channels, users, convs) = self
            .app
            .db({
                let u = user.clone();
                move |st| Ok((st.channels()?, st.users()?, st.conv_states(&u)?))
            })
            .await?;
        let token_hash = store::token_hash(&token);
        let presence = frame(&ServerMessage::Presence {
            user: user.clone(),
            online: true,
        });
        let voice_enabled = self.app.realtime.is_some();
        let id = self.app.hub.attach_with(
            &user,
            token_hash.clone(),
            self.out.clone(),
            |online, voice| {
                frame(&ServerMessage::Welcome {
                    protocol: PROTOCOL_VERSION,
                    user: user.clone(),
                    token: token.clone(),
                    channels,
                    users,
                    online,
                    convs,
                    voice_enabled,
                    voice,
                })
            },
            &presence,
        );
        tracing::info!(user, conn = id, "signed in");
        self.signed = Some(Signed {
            id,
            user,
            token,
            token_hash,
            last_touched: Instant::now(),
        });
        Ok(())
    }

    /// Leave the hub and announce going offline if this was the last device.
    fn sign_out_locally(&mut self) {
        let Some(signed) = self.signed.take() else {
            return;
        };
        if let Some(seat) = self.app.hub.stand(&signed.user, signed.id) {
            self.app.hub.to_all(
                &frame(&ServerMessage::VoiceLeft {
                    user: signed.user.clone(),
                }),
                None,
            );
            self.app.close_seat_tracks(seat);
        }
        if let Some((user, offline)) = self.app.hub.detach(signed.id) {
            if offline {
                let presence = frame(&ServerMessage::Presence {
                    user: user.clone(),
                    online: false,
                });
                self.app.hub.to_all(&presence, Some(&user));
            }
        }
    }

    // ---- conversations --------------------------------------------------

    /// Parse a target and check it exists. Returns it with its storage key.
    async fn conv(&self, to: &str) -> Result<(Target, String)> {
        let me = self.require_user()?.user.clone();
        let target = Target::parse(to)?;
        let key = target.key(&me);
        let check = target.clone();
        let exists = self
            .app
            .db(move |st| match &check {
                Target::Channel(name) => st.channel_exists(name),
                Target::Dm(peer) if *peer == me => Ok(false),
                Target::Dm(peer) => st.user_exists(peer),
            })
            .await?;
        if !exists {
            return Err(Error::user(
                ErrorCode::NotFound,
                match target {
                    Target::Channel(name) => format!("There's no #{name}."),
                    Target::Dm(peer) => format!("There's nobody called {peer} here."),
                },
            ));
        }
        Ok((target, key))
    }

    async fn create_channel(&mut self, name: String) -> Result<()> {
        let me = self.require_user()?.user.clone();
        self.rate_limit()?;
        let name = validate::channel(&name)?;
        let max_channels = self.app.limits.max_channels;
        self.app
            .db({
                let n = name.clone();
                move |st| st.create_channel(&n, &me, max_channels)
            })
            .await?;
        self.app
            .hub
            .to_all(&frame(&ServerMessage::ChannelCreated { name }), None);
        Ok(())
    }

    async fn history(&mut self, to: String, before: Option<i64>) -> Result<()> {
        self.require_user()?;
        self.read_limit()?;
        let (target, key) = self.conv(&to).await?;
        let (messages, has_more) = self.app.db(move |st| st.history(&key, before)).await?;
        self.reply(&ServerMessage::History {
            to: target.canonical(),
            messages,
            has_more,
        });
        Ok(())
    }

    async fn send(&mut self, to: String, text: String, nonce: Option<String>) -> Result<()> {
        let signed = self.require_user()?;
        let conn_id = signed.id;
        let me = signed.user.clone();
        self.rate_limit()?;
        let text = validate::text(&text)?;
        let nonce = nonce.filter(|n| n.len() <= 64);
        let (_, key) = self.conv(&to).await?;
        let (conv, message, new) = self
            .app
            .db({
                let nonce = nonce.clone();
                move |st| {
                    let (m, new) = st.send_message(&key, &me, &text, nonce.as_deref())?;
                    st.mark_read(&me, &key, m.id)?;
                    Ok((key, m, new))
                }
            })
            .await?;
        // Echo the client-local nonce only to the sending connection.
        self.reply(&ServerMessage::Message {
            message: message.clone(),
            nonce,
        });
        if !new {
            return Ok(()); // a retry: everyone else already has it
        }
        self.app.hub.to_conv_except(
            &conv,
            &frame(&ServerMessage::Message {
                message,
                nonce: None,
            }),
            Some(conn_id),
        );
        Ok(())
    }

    async fn edit(&mut self, id: i64, text: String) -> Result<()> {
        let me = self.require_user()?.user.clone();
        self.rate_limit()?;
        let text = validate::text(&text)?;
        let (conv, message) = self
            .app
            .db(move |st| st.edit_message(id, &me, &text))
            .await?;
        self.app
            .hub
            .to_conv(&conv, &frame(&ServerMessage::Edited { message }));
        Ok(())
    }

    async fn delete(&mut self, id: i64) -> Result<()> {
        let me = self.require_user()?.user.clone();
        self.rate_limit()?;
        let author = me.clone();
        let conv = self.app.db(move |st| st.delete_message(id, &me)).await?;
        let to = validate::view_of(&conv, &author);
        self.app
            .hub
            .to_conv(&conv, &frame(&ServerMessage::Deleted { id, to, author }));
        Ok(())
    }

    async fn typing(&mut self, to: String) -> Result<()> {
        let me = self.require_user()?.user.clone();
        if !self.typing.take() {
            return Ok(()); // excess typing pings are dropped quietly
        }
        let Ok((target, _)) = self.conv(&to).await else {
            return Ok(());
        };
        match target {
            Target::Channel(name) => {
                let f = frame(&ServerMessage::Typing {
                    user: me.clone(),
                    to: format!("#{name}"),
                });
                self.app.hub.to_all(&f, Some(&me));
            }
            Target::Dm(peer) if peer != me => {
                let f = frame(&ServerMessage::Typing {
                    user: me.clone(),
                    to: format!("@{me}"),
                });
                self.app.hub.to_users(&[&peer], &f, None);
            }
            Target::Dm(_) => {}
        }
        Ok(())
    }

    async fn mark_read(&mut self, to: String, id: i64) -> Result<()> {
        let signed = self.require_user()?;
        let (me, conn) = (signed.user.clone(), signed.id);
        self.read_limit()?;
        let (target, key) = self.conv(&to).await?;
        let user = me.clone();
        if let Some(clamped) = self.app.db(move |st| st.mark_read(&user, &key, id)).await? {
            self.app.hub.to_users(
                &[&me],
                &frame(&ServerMessage::Read {
                    to: target.canonical(),
                    id: clamped,
                }),
                Some(conn),
            );
        }
        Ok(())
    }

    // ---- voice ----------------------------------------------------------

    fn voice_reply(&self, rid: u32, result: Result<(Option<String>, Vec<VoiceTrack>)>) {
        let msg = match result {
            Ok((sdp, tracks)) => ServerMessage::VoiceReply {
                rid,
                sdp,
                tracks,
                error: None,
            },
            Err(err) => {
                if let Error::Internal(e) = &err {
                    tracing::error!(user = self.user().unwrap_or("-"), "voice failed: {e:#}");
                }
                ServerMessage::VoiceReply {
                    rid,
                    sdp: None,
                    tracks: Vec::new(),
                    error: Some(err.public().1),
                }
            }
        };
        self.reply(&msg);
    }

    /// The signed-in user and this connection, once voice is known to be on
    /// and the request is within the rate limit.
    fn voice_ready(&mut self) -> Result<(String, ConnId)> {
        let signed = self.require_user()?;
        let who = (signed.user.clone(), signed.id);
        if self.app.realtime.is_none() {
            return Err(Error::user(
                ErrorCode::NotFound,
                "Voice isn't set up on this server.",
            ));
        }
        if !self.voice.take() {
            return Err(Error::user(ErrorCode::RateLimited, "Slow down a little."));
        }
        Ok(who)
    }

    fn realtime(&self) -> &Realtime {
        self.app
            .realtime
            .as_deref()
            .expect("voice_ready checked realtime")
    }

    fn my_seat(&self, me: &str, conn: ConnId) -> Result<Seat> {
        self.app
            .hub
            .seat(me, conn)
            .ok_or_else(|| Error::bad("Join a voice room first."))
    }

    fn check_sdp(sdp: &str) -> Result<()> {
        if sdp.is_empty() || sdp.len() > MAX_SDP_BYTES {
            return Err(Error::bad("That session description doesn't look right."));
        }
        Ok(())
    }

    async fn voice_join(&mut self, room: String) -> Result<(Option<String>, Vec<VoiceTrack>)> {
        let (me, conn) = self.voice_ready()?;
        self.app.take_voice_join(&me)?;
        let room = match self.conv(&room).await?.0 {
            Target::Channel(name) => format!("#{name}"),
            Target::Dm(_) => return Err(Error::bad("Voice rooms belong to channels.")),
        };
        let session = self.realtime().new_session().await?;
        if self.out.tx.is_closed() {
            return Err(Error::bad("Connection closed while joining voice."));
        }
        let seat = Seat {
            conn,
            room,
            session,
            live: false,
            muted: false,
            mids: Vec::new(),
        };
        let member = seat.member(&me);
        if let Some((old_seat, old_out)) = self.app.hub.sit(&me, seat) {
            if let Some(old) = old_out {
                old.push(frame(&ServerMessage::VoiceEnded {
                    reason: "You joined voice on another device.".into(),
                }));
            }
            self.app.close_seat_tracks(old_seat);
        }
        tracing::info!(user = me, room = member.room, "joined voice");
        self.app
            .hub
            .to_all(&frame(&ServerMessage::VoiceState { member }), None);
        Ok((None, Vec::new()))
    }

    async fn voice_publish(
        &mut self,
        sdp: String,
        mid: String,
    ) -> Result<(Option<String>, Vec<VoiceTrack>)> {
        let (me, conn) = self.voice_ready()?;
        Self::check_sdp(&sdp)?;
        if mid.is_empty() || mid.len() > 32 {
            return Err(Error::bad("That track id doesn't look right."));
        }
        let seat = self.my_seat(&me, conn)?;
        let answer = self.realtime().publish(&seat.session, &sdp, &mid).await?;
        self.app.hub.record_seat_mids(&me, conn, [mid]);
        if let Some(member) = self.app.hub.update_seat_if(&me, conn, |s| {
            let changed = !s.live;
            s.live = true;
            changed
        }) {
            self.app
                .hub
                .to_all(&frame(&ServerMessage::VoiceState { member }), None);
        }
        Ok((Some(answer), Vec::new()))
    }

    async fn voice_pull(
        &mut self,
        users: Vec<String>,
    ) -> Result<(Option<String>, Vec<VoiceTrack>)> {
        let (me, conn) = self.voice_ready()?;
        let seat = self.my_seat(&me, conn)?;
        let mut wanted: Vec<(String, String)> = Vec::new();
        for raw_user in users.into_iter().take(32) {
            let Ok(user) = validate::username(&raw_user) else {
                continue;
            };
            if user == me || wanted.iter().any(|(u, _)| *u == user) {
                continue;
            }
            if let Some(theirs) = self.app.hub.seat_of(&user) {
                if theirs.room == seat.room && theirs.live {
                    wanted.push((user, theirs.session));
                }
            }
        }
        if wanted.is_empty() {
            return Ok((None, Vec::new()));
        }
        let sessions: Vec<String> = wanted.iter().map(|(_, s)| s.clone()).collect();
        let pulled = self.realtime().pull(&seat.session, &sessions).await?;
        let tracks: Vec<VoiceTrack> = pulled
            .tracks
            .into_iter()
            .filter_map(|t| {
                let user = wanted.iter().find(|(_, s)| *s == t.session)?.0.clone();
                Some(VoiceTrack { user, mid: t.mid })
            })
            .collect();
        self.app
            .hub
            .record_seat_mids(&me, conn, tracks.iter().map(|t| t.mid.clone()));
        Ok((pulled.offer, tracks))
    }

    async fn voice_answer(&mut self, sdp: String) -> Result<(Option<String>, Vec<VoiceTrack>)> {
        let (me, conn) = self.voice_ready()?;
        Self::check_sdp(&sdp)?;
        let seat = self.my_seat(&me, conn)?;
        self.realtime().renegotiate(&seat.session, &sdp).await?;
        Ok((None, Vec::new()))
    }

    fn voice_mute(&mut self, muted: bool) -> Result<()> {
        let (me, conn) = self.voice_ready()?;
        if let Some(member) = self.app.hub.update_seat_if(&me, conn, |s| {
            if s.muted == muted {
                return false;
            }
            s.muted = muted;
            true
        }) {
            self.app
                .hub
                .to_all(&frame(&ServerMessage::VoiceState { member }), None);
        }
        Ok(())
    }

    fn voice_leave(&mut self) -> Result<()> {
        let signed = self.require_user()?;
        if let Some(seat) = self.app.hub.stand(&signed.user, signed.id) {
            let user = signed.user.clone();
            tracing::info!(user, "left voice");
            self.app
                .hub
                .to_all(&frame(&ServerMessage::VoiceLeft { user }), None);
            self.app.close_seat_tracks(seat);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_addresses_share_their_64_and_mapped_ipv4_is_ipv4() {
        let key = |ip: &str| throttle_key(ip.parse().unwrap());
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:203.0.113.7"), key("203.0.113.7"));
        assert_ne!(key("203.0.113.7"), key("203.0.113.8"));
    }

    #[test]
    fn only_real_loopback_hosts_count_as_loopback() {
        for host in ["localhost:1420", "LOCALHOST", "127.0.0.1:7878", "[::1]:80"] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in ["127.evil.example", "localhost.evil.example", "10.0.0.1"] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }
}

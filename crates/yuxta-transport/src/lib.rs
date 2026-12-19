//! The web server the device connects to: HTTPS with a self-signed
//! certificate (browsers only allow WebCodecs and app installs on secure
//! pages), the web client, and one WebSocket that carries video to the
//! device and touch back.
//!
//! A single encoded stream fans out to independently bounded queues.
//! By default a new device takes over immediately on reconnect.

pub mod cert;
pub mod h264;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read as _, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tungstenite::protocol::frame::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};
pub use yuxta_core::protocol::parse_input;
use yuxta_core::protocol::{self, DeviceEvent, DeviceInput, Frame, Quality};
use yuxta_core::{MediaSink, Packet, Transport};

/// Multi-device mode has no free slots.
pub const CLOSE_FULL: u16 = 4003;
/// Unsupported or missing protocol hello.
pub const CLOSE_PROTOCOL: u16 = 4004;
/// Close code: the token is wrong or expired.
pub const CLOSE_BAD_TOKEN: u16 = 4001;
/// Close code: another device took over.
pub const CLOSE_REPLACED: u16 = 4002;
/// Messages queued for the device before packets are dropped and the
/// stream waits for the next keyframe.
const CLIENT_QUEUE: usize = 8;
/// How long a request head may take to arrive.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// Largest request head accepted.
const MAX_HEAD: usize = 8 * 1024;
/// How often the server pings the device.
const PING_EVERY: Duration = Duration::from_secs(2);
/// A device that sends nothing (not even a pong) for this long is gone.
const DEAD_AFTER: Duration = Duration::from_secs(10);
/// Connections still sending their request head, at once; more are closed
/// straight away. A connected device no longer counts.
const MAX_CONNECTIONS: usize = 16;
/// Of those, how many one address may hold.
const MAX_PER_ADDRESS: usize = 4;
/// A bounded input backlog. An overflowing sender is disconnected so a
/// dropped release cannot leave its buttons held.
const INPUT_QUEUE: usize = 256;
/// How long the connection loop waits for video before checking for input.
const POLL: Duration = Duration::from_millis(2);

const INDEX_HTML: &[u8] = include_bytes!("../../../web/index.html");
const APP_JS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/app.js"));
const MANIFEST: &[u8] = include_bytes!("../../../web/manifest.webmanifest");
const ICON: &[u8] = include_bytes!("../../../web/icon.svg");

/// A device's connection, as the encoder loop sees it.
struct Client {
    name: String,
    v1: bool,
    tx: SyncSender<Message>,
    resync: bool,
    config: Option<String>,
    latency: Option<String>,
}

impl Client {
    /// Configuration is ordered with the first matching keyframe, including
    /// after a queue overflow. Other devices continue at their own pace.
    fn video(&mut self, config: &str, msg: &Message, keyframe: bool) -> bool {
        if self.resync && !keyframe {
            return true;
        }
        if self.config.as_deref() != Some(config) {
            if !keyframe || self.tx.try_send(control(self.v1, config)).is_err() {
                self.resync = true;
                return false;
            }
            self.config = Some(config.to_owned());
        }
        self.resync = self.tx.try_send(msg.clone()).is_err();
        !self.resync
    }
}

struct Channels {
    input: SyncSender<DeviceInput>,
    devices: Sender<DeviceEvent>,
}

struct Viewers {
    channels: Option<Channels>,
    clients: BTreeMap<u64, Client>,
    size: (u32, u32),
    config: Option<String>,
    latency_changed: bool,
    quality: Option<Quality>,
}

struct Shared {
    token: String,
    max_devices: usize,
    viewers: Mutex<Viewers>,
    keyframe_wanted: AtomicBool,
    next_id: AtomicU64,
}

impl Shared {
    fn viewers(&self) -> std::sync::MutexGuard<'_, Viewers> {
        self.viewers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn register(&self, id: u64, client: Client) -> bool {
        let mut viewers = self.viewers();
        let Viewers { channels: Some(channels), clients, latency_changed, .. } = &mut *viewers else { return false };
        let mut replaced = None;
        if clients.len() >= self.max_devices {
            if self.max_devices != 1 {
                return false;
            }
            if let Some((old_id, old)) = clients.pop_first() {
                let _ = old.tx.try_send(Message::Close(Some(CloseFrame { code: CloseCode::from(CLOSE_REPLACED), reason: "replaced".into() })));
                let _ = channels.devices.send(DeviceEvent::Disconnected { id: old_id, name: old.name });
                *latency_changed = true;
                replaced = Some((channels.input.clone(), old_id));
            }
        }
        let name = client.name.clone();
        clients.insert(id, client);
        let _ = channels.devices.send(DeviceEvent::Connected { id, name });
        self.keyframe_wanted.store(true, Ordering::Relaxed);
        drop(viewers);
        if let Some((input, old_id)) = replaced {
            let _ = input.send((old_id, None));
        }
        true
    }

    fn unregister(&self, id: u64) {
        let mut viewers = self.viewers();
        if let Some(client) = viewers.clients.remove(&id) {
            viewers.latency_changed = true;
            let Some(channels) = &viewers.channels else { return };
            let _ = channels.devices.send(DeviceEvent::Disconnected { id, name: client.name });
            let input = channels.input.clone();
            drop(viewers);
            let _ = input.send((id, None));
        }
    }

    fn shutdown(&self) {
        let mut viewers = self.viewers();
        let Some(channels) = viewers.channels.take() else {
            return;
        };
        for (id, client) in std::mem::take(&mut viewers.clients) {
            let _ = channels.devices.send(DeviceEvent::Disconnected { id, name: client.name });
            // Once the channel closes the input worker also releases any
            // held keys, including when the queue had no room for this.
            let _ = channels.input.try_send((id, None));
            let _ = client.tx.try_send(Message::Close(None));
        }
    }
}

#[derive(Clone)]
pub struct Server {
    shared: Arc<Shared>,
    pub addr: SocketAddr,
    stop: Sender<()>,
}

/// A random URL-safe token: 128 bits.
pub fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness for the token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compares in time independent of where the strings differ.
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Server {
    /// The input channel carries connection IDs and a release on disconnect.
    /// Lifecycle notifications are separate so a busy pointer never delays
    /// the session's first-device provisioning decision.
    pub fn start(
        addr: SocketAddr,
        token: String,
        tls: Arc<rustls::ServerConfig>,
        size: (u32, u32),
        max_devices: usize,
    ) -> anyhow::Result<(Self, Receiver<DeviceInput>, Receiver<DeviceEvent>)> {
        anyhow::ensure!(max_devices > 0, "max_devices must be positive");
        let listener = TcpListener::bind(addr).with_context(|| format!("listening on {addr}"))?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (stop, stopped) = channel();
        let (input, events) = sync_channel(INPUT_QUEUE);
        let (devices, lifecycle) = channel();
        let shared = Arc::new(Shared {
            token,
            max_devices,
            viewers: Mutex::new(Viewers {
                channels: Some(Channels { input, devices }),
                clients: BTreeMap::new(),
                size,
                config: None,
                latency_changed: false,
                quality: None,
            }),
            keyframe_wanted: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
        });
        let accept = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("yuxta-accept".into())
            .spawn(move || {
                let pending = Arc::new(Mutex::new(Pending::default()));
                while matches!(stopped.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                    let Ok((stream, _)) = listener.accept() else {
                        if matches!(stopped.recv_timeout(Duration::from_millis(20)), Err(std::sync::mpsc::RecvTimeoutError::Timeout)) {
                            continue;
                        }
                        break;
                    };
                    let Some(slot) = Slot::take(&pending, &stream) else { continue };
                    let (shared, tls) = (Arc::clone(&accept), Arc::clone(&tls));
                    let _ = std::thread::Builder::new().name("yuxta-conn".into()).spawn(move || {
                        let _ = serve(stream, slot, &shared, tls);
                    });
                }
                accept.shutdown();
            })
            .context("starting the web server")?;
        Ok((Self { shared, addr, stop }, events, lifecycle))
    }

    /// Stop admission, release connected viewers and close the input stream
    /// so the caller can join its input worker before removing the monitor.
    pub fn shutdown(&self) {
        self.shared.shutdown();
        let _ = self.stop.send(());
    }
}

impl Transport for Server {
    fn take_latency(&self) -> Option<String> {
        let mut viewers = self.shared.viewers();
        if !std::mem::take(&mut viewers.latency_changed) {
            return None;
        }
        Some(viewers.clients.iter().filter_map(|(id, c)| c.latency.as_ref().map(|report| format!("device {id} {report}"))).collect::<Vec<_>>().join(" | "))
    }

    fn has_client(&self) -> bool {
        !self.shared.viewers().clients.is_empty()
    }

    fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe_wanted.swap(false, Ordering::Relaxed)
    }

    fn take_quality(&self) -> Option<Quality> {
        self.shared.viewers().quality.take()
    }
}

impl MediaSink for Server {
    fn set_size(&self, width: u32, height: u32) {
        let mut viewers = self.shared.viewers();
        if viewers.size != (width, height) {
            viewers.size = (width, height);
            viewers.config = None;
            self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
        }
    }

    fn send_video(&self, packet: &Packet) {
        let data = &packet.data;
        let message = Message::binary(Frame::Video { keyframe: packet.keyframe, refine: packet.refine, presented_us: packet.presented_us, data }.encode());
        let mut viewers = self.shared.viewers();
        if packet.keyframe
            && let Some(codec) = h264::codec_string(data)
        {
            let (w, h) = viewers.size;
            viewers.config = Some(format!(r#"{{"type":"config","codec":"{codec}","width":{w},"height":{h}}}"#));
        }
        let Viewers { clients, config, .. } = &mut *viewers;
        let Some(config) = config else {
            self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
            return;
        };
        for client in clients.values_mut() {
            if !client.video(config, &message, packet.keyframe) {
                self.shared.keyframe_wanted.store(true, Ordering::Relaxed);
            }
        }
    }

    fn send_audio(&self, presented_us: u64, pcm: &[u8]) {
        if pcm.len() != protocol::PCM_BYTES {
            return;
        }
        let message = Message::binary(Frame::Audio { presented_us, pcm }.encode());
        for client in self.shared.viewers().clients.values().filter(|c| c.v1) {
            let _ = client.tx.try_send(message.clone());
        }
    }
}

fn control(v1: bool, text: &str) -> Message {
    if v1 { Message::binary(Frame::Control(text).encode()) } else { Message::text(text.to_owned()) }
}

/// Connections still sending their request head: in total and per address.
#[derive(Default)]
struct Pending {
    total: usize,
    by_address: std::collections::HashMap<std::net::IpAddr, usize>,
}

/// A place among the [`Pending`] connections, given back when dropped.
struct Slot {
    pending: Arc<Mutex<Pending>>,
    address: std::net::IpAddr,
}

impl Slot {
    fn take(pending: &Arc<Mutex<Pending>>, stream: &TcpStream) -> Option<Self> {
        let address = stream.peer_addr().ok()?.ip();
        let mut p = pending.lock().ok()?;
        let mine = p.by_address.get(&address).copied().unwrap_or(0);
        if p.total >= MAX_CONNECTIONS || mine >= MAX_PER_ADDRESS {
            return None;
        }
        p.total += 1;
        p.by_address.insert(address, mine + 1);
        Some(Self { pending: Arc::clone(pending), address })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut p) = self.pending.lock() {
            p.total = p.total.saturating_sub(1);
            if let Some(n) = p.by_address.get_mut(&self.address) {
                *n -= 1;
                if *n == 0 {
                    p.by_address.remove(&self.address);
                }
            }
        }
    }
}

/// The request head, read in chunks against one deadline so a slow or
/// endless sender can neither grow memory nor hold the connection.
fn read_head(stream: &mut Tls) -> anyhow::Result<Option<String>> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut head = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || head.len() > MAX_HEAD {
            return Ok(None);
        }
        stream.sock.set_read_timeout(Some(left))?;
        let n = match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        head.extend_from_slice(&chunk[..n]);
        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            head.truncate(end + 4);
            return Ok(String::from_utf8(head).ok());
        }
    }
}

struct Request {
    path: String,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    if first.next()? != "GET" {
        return None;
    }
    let target = first.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Some(Request { path: path.to_string(), query, headers })
}

type Tls = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

fn respond(stream: &mut Tls, status: &str, kind: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn serve(tcp: TcpStream, slot: Slot, shared: &Shared, tls: Arc<rustls::ServerConfig>) -> anyhow::Result<()> {
    tcp.set_nodelay(true)?;
    let conn = rustls::ServerConnection::new(tls)?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    let head = read_head(&mut stream);
    let Some(head) = head? else { return Ok(()) };
    let Some(req) = parse_request(&head) else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"bad request")?);
    };
    match req.path.as_str() {
        "/" | "/index.html" => respond(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML)?,
        "/app.js" => respond(&mut stream, "200 OK", "text/javascript; charset=utf-8", APP_JS)?,
        "/manifest.webmanifest" => respond(&mut stream, "200 OK", "application/manifest+json", MANIFEST)?,
        "/icon.svg" => respond(&mut stream, "200 OK", "image/svg+xml", ICON)?,
        "/ws" => websocket(stream, &req, shared, slot)?,
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found")?,
    }
    Ok(())
}

fn close(ws: &mut WebSocket<Tls>, code: u16, reason: &str) {
    let _ = ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.into() }));
    let _ = ws.flush();
}

fn websocket(mut stream: Tls, req: &Request, shared: &Shared, slot: Slot) -> anyhow::Result<()> {
    let Some(key) = req.header("Sec-WebSocket-Key") else {
        return Ok(respond(&mut stream, "400 Bad Request", "text/plain", b"websocket only")?);
    };
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    stream.sock.set_read_timeout(None)?;
    stream.sock.set_nonblocking(true)?;
    let limit = Some(protocol::CONTROL_LIMIT + 1);
    let config = tungstenite::protocol::WebSocketConfig::default().max_frame_size(limit).max_message_size(limit);
    let mut ws = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, Some(config));
    if !req.param("t").is_some_and(|t| same_token(t, &shared.token)) {
        close(&mut ws, CLOSE_BAD_TOKEN, "bad token");
        return Ok(());
    }
    let (v1, name) = match req.param("v") {
        None => (false, "Browser".to_owned()),
        Some("1") => {
            let Some(name) = read_hello(&mut ws)? else {
                close(&mut ws, CLOSE_PROTOCOL, "expected hello 1");
                return Ok(());
            };
            (true, name)
        }
        _ => {
            close(&mut ws, CLOSE_PROTOCOL, "unsupported version");
            return Ok(());
        }
    };
    let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = sync_channel(CLIENT_QUEUE);
    if !shared.register(id, Client { name, v1, tx, resync: true, config: None, latency: None }) {
        close(&mut ws, CLOSE_FULL, "device limit reached");
        return Ok(());
    }
    drop(slot);
    let result = pump(&mut ws, &rx, shared, id, v1);
    shared.unregister(id);
    result
}

/// Keep the pre-authentication connection limits in force through hello.
/// A stalled hello cannot evict the current viewer.
fn read_hello(ws: &mut WebSocket<Tls>) -> anyhow::Result<Option<String>> {
    let start = Instant::now();
    while start.elapsed() < REQUEST_TIMEOUT {
        match ws.read() {
            Ok(Message::Binary(data)) => {
                let Some(Frame::Control(text)) = Frame::decode(&data) else { return Ok(None) };
                return Ok(protocol::hello(text).map(str::to_owned));
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(_) => return Ok(None),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

fn incoming(message: &Message, v1: bool) -> Option<&str> {
    match message {
        Message::Binary(data) if v1 => match Frame::decode(data)? {
            Frame::Control(text) => Some(text),
            _ => None,
        },
        Message::Text(text) if !v1 => Some(text),
        _ => None,
    }
}

/// No input may reach the desktop after the corresponding release event,
/// even when the old socket is still draining its queue on takeover.
fn receive(shared: &Shared, id: u64, text: &str) -> anyhow::Result<Option<String>> {
    let mut viewers = shared.viewers();
    // During takeover let the writer deliver the terminal close code before
    // exiting. Otherwise the old browser could reconnect and evict the new one.
    let Some(client) = viewers.clients.get_mut(&id) else { return Ok(None) };
    if let Some(event) = parse_input(text) {
        if let Err(std::sync::mpsc::TrySendError::Full(_)) = viewers.channels.as_ref().context("server stopped")?.input.try_send((id, Some(event))) {
            anyhow::bail!("input queue full");
        }
    } else if text == "keyframe" {
        shared.keyframe_wanted.store(true, Ordering::Relaxed);
    } else if let Some(client_ms) = text.strip_prefix("t ").and_then(|t| t.parse::<f64>().ok()).filter(|v| v.is_finite() && (0.0..1e15).contains(v)) {
        return Ok(Some(format!(r#"{{"type":"time","client":{client_ms},"server_us":{}}}"#, yuxta_core::now_us())));
    } else if let Some(report) = parse_latency(text) {
        client.latency = Some(report);
        viewers.latency_changed = true;
    } else if let Some(q) = protocol::quality(text) {
        viewers.quality = Some(q);
    }
    Ok(None)
}

/// Moves video to the device and input from it until either side closes
/// or the device stops answering.
fn pump(ws: &mut WebSocket<Tls>, rx: &Receiver<Message>, shared: &Shared, id: u64, v1: bool) -> anyhow::Result<()> {
    let (mut heard, mut pinged) = (Instant::now(), Instant::now());
    loop {
        if heard.elapsed() > DEAD_AFTER {
            anyhow::bail!("the device stopped answering");
        }
        if pinged.elapsed() > PING_EVERY {
            write_blocking(ws, Message::Ping(Vec::new().into()))?;
            pinged = Instant::now();
        }
        match rx.recv_timeout(POLL) {
            Ok(msg) => {
                for queued in std::iter::once(msg).chain(rx.try_iter()).take(CLIENT_QUEUE) {
                    let closing = matches!(queued, Message::Close(_));
                    write_blocking(ws, queued)?;
                    if closing {
                        return Ok(());
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The replacement close message may not have fit in a full queue.
                if shared.viewers().channels.is_some() {
                    close(ws, CLOSE_REPLACED, "replaced");
                }
                return Ok(());
            }
        }
        for _ in 0..INPUT_QUEUE {
            match ws.read() {
                Ok(Message::Close(_)) => return Ok(()),
                Ok(msg) => {
                    heard = Instant::now();
                    if let Some(text) = incoming(&msg, v1)
                        && let Some(reply) = receive(shared, id, text)?
                    {
                        write_blocking(ws, control(v1, &reply))?;
                    }
                }
                Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => break,
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Writes `msg` on the non-blocking socket, waiting out a full send buffer
/// for at most [`DEAD_AFTER`].
fn write_blocking(ws: &mut WebSocket<Tls>, msg: Message) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut pending = Some(msg);
    loop {
        let r = match pending.take() {
            Some(m) => ws.write(m).and_then(|()| ws.flush()),
            None => ws.flush(),
        };
        match r {
            Ok(()) => return Ok(()),
            Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
            Err(tungstenite::Error::WriteBufferFull(m)) => pending = Some(*m),
            Err(e) => return Err(e.into()),
        }
        if start.elapsed() > DEAD_AFTER {
            anyhow::bail!("the device stopped reading");
        }
        std::thread::sleep(POLL);
    }
}

/// A latency report from the device, `l p50 p95 rtt frames arrived50` in
/// milliseconds (`arrived50`: the median up to the moment a frame reached
/// the device, before decoding), rewritten from the parsed numbers so nothing the device
/// sends reaches a file or a terminal as it came.
fn parse_latency(text: &str) -> Option<String> {
    let mut n = text.strip_prefix("l ")?.split(' ').map(|v| v.parse::<f64>().ok().filter(|v| v.is_finite() && (0.0..1e6).contains(v)));
    let (p50, p95, rtt, frames, arrived) = (n.next()??, n.next()??, n.next()??, n.next()??, n.next()??);
    n.next().is_none().then(|| {
        format!("latency p50 {p50:.1} ms, p95 {p95:.1} ms over {frames:.0} frames (p50 {arrived:.1} ms to arrive, the rest decoding); network round trip {rtt:.1} ms")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use yuxta_core::{InputEvent, protocol::MAX_SCROLL};

    #[test]
    fn full_queue_retries_config_before_resuming_on_a_keyframe() {
        let (tx, rx) = sync_channel(2);
        let mut viewer = Client { name: "phone".into(), v1: true, tx, resync: true, config: None, latency: None };
        let key = Message::binary(vec![0, 1]);
        let delta = Message::binary(vec![0, 0]);
        assert!(viewer.video("initial", &key, true));
        assert!(!viewer.video("resized", &key, true));
        assert_eq!(rx.try_recv().unwrap(), control(true, "initial"));
        assert_eq!(rx.try_recv().unwrap(), key);
        assert!(viewer.video("resized", &delta, false));
        assert!(rx.try_recv().is_err());
        assert!(viewer.video("resized", &key, true));
        assert_eq!(rx.try_recv().unwrap(), control(true, "resized"));
        assert_eq!(rx.try_recv().unwrap(), key);
        assert!(viewer.video("resized", &delta, false));
        assert_eq!(rx.try_recv().unwrap(), delta);
    }

    #[test]
    fn tokens_are_random_and_compared_whole() {
        let (a, b) = (new_token().unwrap(), new_token().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(same_token(&a, &a.clone()));
        assert!(!same_token(&a, &b));
        assert!(!same_token(&a, &a[..31]));
    }

    #[test]
    fn pending_connections_are_capped_in_total_and_per_address() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        let streams: Vec<TcpStream> = (0..MAX_PER_ADDRESS + 1).map(|_| TcpStream::connect(addr).unwrap()).collect();
        let mut slots: Vec<Slot> = streams[..MAX_PER_ADDRESS].iter().map(|s| Slot::take(&pending, s).unwrap()).collect();
        assert!(Slot::take(&pending, &streams[MAX_PER_ADDRESS]).is_none(), "one address may not hold more");
        slots.pop();
        assert!(Slot::take(&pending, &streams[MAX_PER_ADDRESS]).is_some(), "a slot given back is free again");
        drop(slots);
        assert_eq!(pending.lock().unwrap().total, 0);
        assert!(pending.lock().unwrap().by_address.is_empty());
    }

    #[test]
    fn latency_reports_are_rewritten_from_numbers_only() {
        assert_eq!(
            parse_latency("l 21.04 30 4.5 290 12").unwrap(),
            "latency p50 21.0 ms, p95 30.0 ms over 290 frames (p50 12.0 ms to arrive, the rest decoding); network round trip 4.5 ms"
        );
        for bad in ["l 1 2 3 4", "l 1 2 3 4 5 6", "l 1 2 x 4 5", "l 1 2 NaN 4 5", "l -1 2 3 4 5", "l 1 2 3 4 5\n\x1b[2J"] {
            assert!(parse_latency(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn requests_are_parsed() {
        let r = parse_request("GET /ws?t=abc&x=1 HTTP/1.1\r\nHost: x\r\nSec-WebSocket-Key: k==\r\n\r\n").unwrap();
        assert_eq!((r.path.as_str(), r.param("t"), r.header("sec-websocket-key")), ("/ws", Some("abc"), Some("k==")));
        assert!(parse_request("POST / HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn input_messages_are_parsed_and_bounded() {
        assert_eq!(parse_input("m 0.5 1.7"), Some(InputEvent::Move { x: 0.5, y: 1.0 }));
        assert_eq!(parse_input("d l"), Some(InputEvent::Button { button: yuxta_core::Button::Left, pressed: true }));
        assert_eq!(parse_input("u r"), Some(InputEvent::Button { button: yuxta_core::Button::Right, pressed: false }));
        assert_eq!(parse_input("s 0 -12.5"), Some(InputEvent::Scroll { dx: 0.0, dy: -12.5 }));
        assert_eq!(parse_input("s 1e300 -1e300"), Some(InputEvent::Scroll { dx: MAX_SCROLL, dy: -MAX_SCROLL }));
        assert_eq!(parse_input("m NaN 1"), None);
        assert_eq!(parse_input("d x"), None);
        assert_eq!(parse_input("rm -rf"), None);
    }
}

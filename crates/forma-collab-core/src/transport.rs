//! TLS transport for an explicitly selected inbound session. It does not open
//! listeners, reach a relay, persist invitations, run code or read project files.
use crate::{Applied, Authority, Client, Edit, Error, Role};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const MAX_TEXT: usize = 256 * 1024;
const MAX_INBOUND: usize = 1 << 20;
const MAX_OUTBOUND: usize = 2 << 20;
const MAX_INVITES: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(8);
const MAX_REQUESTS: usize = 8192;

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InvitationId(u64);

pub struct Invitation {
    id: InvitationId,
    secret: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("Invitation(<redacted>)")
    }
}

impl Invitation {
    /// Display only to the organizer for deliberate, out-of-band delivery.
    pub fn id(&self) -> InvitationId {
        self.id
    }

    pub fn reveal_for_delivery(&self) -> String {
        hex::encode(self.secret.as_slice())
    }
}

struct Pending {
    id: InvitationId,
    sha: [u8; 32],
    role: Role,
    until: Instant,
}

struct State {
    doc: Authority,
    pending: Vec<Pending>,
    next_id: u64,
    active: BTreeMap<InvitationId, Client>,
}

pub struct Session {
    state: Mutex<State>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Request {
    Join { invitation: String },
    Snapshot,
    Edit { change: Edit },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Response {
    Joined { role: Role },
    Snapshot { revision: u64, text: String },
    Applied { receipt: Applied },
    Rejected { code: String },
}

fn unavailable() -> io::Error {
    io::Error::other("collaboration session is unavailable")
}

fn invalid_frame() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid collaboration frame")
}

fn digest(secret: &[u8; 32]) -> [u8; 32] {
    Sha256::digest(secret).into()
}

impl Session {
    pub fn new(text: String) -> Result<Self, Error> {
        Ok(Self {
            state: Mutex::new(State {
                doc: Authority::with_limit(text, MAX_TEXT)?,
                pending: Vec::new(),
                next_id: 0,
                active: BTreeMap::new(),
            }),
        })
    }

    fn state(&self) -> io::Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| unavailable())
    }

    pub fn issue(&self, role: Role, ttl: Duration) -> io::Result<Invitation> {
        if ttl.is_zero() || ttl > Duration::from_secs(3600) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid invitation lifetime",
            ));
        }
        let mut state = self.state()?;
        let now = Instant::now();
        state.pending.retain(|p| p.until > now);
        if state.pending.len() >= MAX_INVITES {
            return Err(unavailable());
        }
        let mut secret = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *secret).map_err(|_| unavailable())?;
        state.next_id = state.next_id.checked_add(1).ok_or_else(unavailable)?;
        let id = InvitationId(state.next_id);
        state.pending.push(Pending {
            id,
            sha: digest(&secret),
            role,
            until: now + ttl,
        });
        Ok(Invitation { id, secret })
    }

    /// The local organizer may revoke either an unused invite or its active
    /// TLS participant. Pending data already delivered cannot be recalled.
    pub fn revoke(&self, invitation: InvitationId) -> io::Result<bool> {
        let mut state = self.state()?;
        let missing = state.pending.len();
        state.pending.retain(|p| p.id != invitation);
        if let Some(client) = state.active.remove(&invitation) {
            state.doc.revoke(client);
            return Ok(true);
        }
        Ok(state.pending.len() != missing)
    }

    fn claim(&self, transmitted: &str) -> io::Result<Option<(InvitationId, Client, Role)>> {
        let mut secret = Zeroizing::new([0; 32]);
        if transmitted.len() != 64 || hex::decode_to_slice(transmitted, &mut *secret).is_err() {
            return Ok(None);
        }
        let hash = digest(&secret);
        let mut state = self.state()?;
        let now = Instant::now();
        state.pending.retain(|p| p.until > now);
        let mut match_index = None;
        for (i, pending) in state.pending.iter().enumerate() {
            if bool::from(pending.sha.ct_eq(&hash)) {
                match_index = Some(i);
            }
        }
        let Some(i) = match_index else {
            return Ok(None);
        };
        let role = state.pending[i].role;
        let id = state.pending[i].id;
        let client = state.doc.accept(role).map_err(|_| unavailable())?;
        state.pending.swap_remove(i);
        state.active.insert(id, client);
        Ok(Some((id, client, role)))
    }

    /// The caller explicitly accepts the socket and supplies verified TLS
    /// configuration (e.g. a pinned self-hosted certificate at the client).
    /// The caller also owns global limits on simultaneous accepted sockets.
    pub fn serve(self: &Arc<Self>, socket: TcpStream, config: Arc<ServerConfig>) -> io::Result<()> {
        let tls = ServerConnection::new(config).map_err(|_| unavailable())?;
        let mut stream = StreamOwned::new(tls, DeadlineSocket::new(socket));
        let Some(Request::Join { invitation }) = read_frame(&mut stream, MAX_INBOUND)? else {
            write_frame(&mut stream, &rejected("invitation-required"), MAX_OUTBOUND)?;
            return Ok(());
        };
        let invitation = Zeroizing::new(invitation);
        stream.sock.reset();
        let Some((id, client, role)) = self.claim(&invitation)? else {
            write_frame(&mut stream, &rejected("invitation-refused"), MAX_OUTBOUND)?;
            return Ok(());
        };
        let _participant = Connected {
            session: self,
            id,
            client,
        };
        write_frame(&mut stream, &Response::Joined { role }, MAX_OUTBOUND)?;
        for _ in 0..MAX_REQUESTS {
            stream.sock.reset();
            let Some(request) = read_frame(&mut stream, MAX_INBOUND)? else {
                return Ok(());
            };
            let response = match request {
                Request::Join { .. } => rejected("already-joined"),
                Request::Snapshot => {
                    let state = self.state()?;
                    match state.doc.snapshot(client) {
                        Ok((revision, text)) => Response::Snapshot {
                            revision,
                            text: text.to_owned(),
                        },
                        Err(e) => rejected(code(&e)),
                    }
                }
                Request::Edit { change } => {
                    let mut state = self.state()?;
                    match state.doc.apply(client, change) {
                        Ok(receipt) => Response::Applied { receipt },
                        Err(e) => rejected(code(&e)),
                    }
                }
            };
            stream.sock.reset();
            write_frame(&mut stream, &response, MAX_OUTBOUND)?;
        }
        Ok(())
    }
}

struct Connected<'a> {
    session: &'a Session,
    id: InvitationId,
    client: Client,
}
impl Drop for Connected<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.session.state() {
            state.active.remove(&self.id);
            state.doc.revoke(self.client);
        }
    }
}

// A deadline is absolute for the entire frame (including TLS I/O); sending
// a few bytes periodically cannot reset the lifetime of a single frame.
struct DeadlineSocket {
    stream: TcpStream,
    expires: Instant,
}
impl DeadlineSocket {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            expires: Instant::now() + TIMEOUT,
        }
    }
    fn reset(&mut self) {
        self.expires = Instant::now() + TIMEOUT;
    }
    fn remaining(&self) -> io::Result<Duration> {
        let time = self.expires.saturating_duration_since(Instant::now());
        if time.is_zero() {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "collaboration frame deadline",
            ))
        } else {
            Ok(time)
        }
    }
}
impl Read for DeadlineSocket {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}
impl Write for DeadlineSocket {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn rejected(code: &str) -> Response {
    Response::Rejected {
        code: code.to_owned(),
    }
}

fn code(e: &Error) -> &'static str {
    match e {
        Error::Revoked => "revoked",
        Error::ReadOnly => "read-only",
        Error::Limit => "limit",
        Error::Conflict => "conflict",
        Error::Outdated => "outdated",
        Error::InvalidRange => "invalid-range",
        Error::BadSequence => "bad-sequence",
        Error::RevisionAhead => "revision-ahead",
    }
}

fn read_frame<T: DeserializeOwned>(input: &mut impl Read, max: usize) -> io::Result<Option<T>> {
    let mut prefix = [0; 4];
    loop {
        match input.read(&mut prefix[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    input.read_exact(&mut prefix[1..])?;
    let len = u32::from_be_bytes(prefix) as usize;
    if !(1..=max).contains(&len) {
        return Err(invalid_frame());
    }
    let mut payload = vec![0; len];
    input.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|_| invalid_frame())
}

fn write_frame<T: Serialize>(out: &mut impl Write, value: &T, max: usize) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(|_| invalid_frame())?;
    if payload.is_empty() || payload.len() > max {
        return Err(invalid_frame());
    }
    let len = u32::try_from(payload.len()).map_err(|_| invalid_frame())?;
    out.write_all(&len.to_be_bytes())?;
    out.write_all(&payload)?;
    out.flush()
}

/// Optional listener lifecycle. The default unprivileged mode only opens a
/// loopback address. An exposed address requires a distinct explicit choice;
/// callers must ask before making a session reachable by other machines.
pub enum Endpoint {
    Loopback(std::net::SocketAddr),
    ExplicitNetwork(std::net::SocketAddr),
}

pub struct Host {
    address: std::net::SocketAddr,
    halt: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Host {
    pub fn bind(
        endpoint: Endpoint,
        config: Arc<ServerConfig>,
        session: Arc<Session>,
    ) -> io::Result<Self> {
        use std::net::TcpListener;
        let address = match endpoint {
            Endpoint::Loopback(addr) if addr.ip().is_loopback() => addr,
            Endpoint::Loopback(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "loopback address required",
                ));
            }
            Endpoint::ExplicitNetwork(addr) => addr,
        };
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let halt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let running = Arc::clone(&halt);
        let worker = std::thread::Builder::new()
            .name("forma-collaboration-host".into())
            .spawn(move || listener_loop(listener, &running, &session, &config))?;
        Ok(Self {
            address,
            halt,
            worker: Some(worker),
        })
    }

    pub const fn address(&self) -> std::net::SocketAddr {
        self.address
    }

    /// May block joining worker threads; call from a worker, not a UI callback.
    pub fn stop(mut self) -> io::Result<()> {
        self.request_stop();
        match self.worker.take() {
            Some(join) => join.join().map_err(|_| unavailable())?,
            None => Ok(()),
        }
    }

    /// Nonblocking. All accepted sockets are closed by the host worker.
    pub fn request_stop(&self) {
        use std::sync::atomic::Ordering;
        self.halt.store(true, Ordering::Release);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.request_stop();
    }
}

fn listener_loop(
    listener: std::net::TcpListener,
    halt: &std::sync::atomic::AtomicBool,
    session: &Arc<Session>,
    config: &Arc<ServerConfig>,
) -> io::Result<()> {
    use std::{net::Shutdown, sync::atomic::Ordering, thread};
    const MAX_CONNECTIONS: usize = 8;
    let mut connections: Vec<(TcpStream, thread::JoinHandle<()>)> = Vec::new();
    let result = loop {
        if halt.load(Ordering::Acquire) {
            break Ok(());
        }
        let mut i = 0;
        while i < connections.len() {
            if connections[i].1.is_finished() {
                let (_, done) = connections.swap_remove(i);
                let _ = done.join();
            } else {
                i += 1;
            }
        }
        match listener.accept() {
            Ok((socket, _)) if connections.len() == MAX_CONNECTIONS => {
                let _ = socket.shutdown(Shutdown::Both);
                thread::sleep(Duration::from_millis(5));
            }
            Ok((socket, _)) => {
                if socket.set_nonblocking(false).is_err() {
                    let _ = socket.shutdown(Shutdown::Both);
                    continue;
                }
                let Ok(control) = socket.try_clone() else {
                    continue;
                };
                let auth = Arc::clone(session);
                let tls = Arc::clone(config);
                if let Ok(worker) = thread::Builder::new()
                    .name("forma-collaboration-peer".into())
                    .spawn(move || {
                        // Never log arbitrary peer errors or invite contents.
                        let _ = auth.serve(socket, tls);
                    })
                {
                    connections.push((control, worker));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(error),
        }
    };
    for (socket, _) in &connections {
        let _ = socket.shutdown(Shutdown::Both);
    }
    for (_, worker) in connections {
        let _ = worker.join();
    }
    result
}

/// A peer connected to an explicitly chosen address with caller-installed
/// certificate trust. Neither network discovery nor plaintext fallback occurs.
pub struct ClientLink {
    stream: StreamOwned<ClientConnection, DeadlineSocket>,
    role: Role,
}

impl ClientLink {
    pub fn connect(
        address: std::net::SocketAddr,
        identity: ServerName<'static>,
        trust: Arc<ClientConfig>,
        invitation: Zeroizing<String>,
    ) -> io::Result<Self> {
        if invitation.len() != 64 || !invitation.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "malformed collaboration invitation",
            ));
        }
        let socket = TcpStream::connect_timeout(&address, TIMEOUT)?;
        let tls = ClientConnection::new(trust, identity).map_err(|_| unavailable())?;
        let mut stream = StreamOwned::new(tls, DeadlineSocket::new(socket));
        // Borrow instead of copying the secret into another long-lived string.
        #[derive(Serialize)]
        struct Join<'a> {
            op: &'static str,
            invitation: &'a str,
        }
        write_frame(
            &mut stream,
            &Join {
                op: "join",
                invitation: &invitation,
            },
            MAX_INBOUND,
        )?;
        stream.sock.reset();
        match read_frame::<Response>(&mut stream, MAX_OUTBOUND)? {
            Some(Response::Joined { role }) => Ok(Self { stream, role }),
            Some(Response::Rejected { .. }) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "collaboration invitation was refused",
            )),
            _ => Err(invalid_frame()),
        }
    }

    pub const fn role(&self) -> Role {
        self.role
    }

    /// The caller can display the model's revision or payload in its own UI.
    /// No response is persisted or printed by this library.
    pub fn snapshot(&mut self) -> io::Result<Response> {
        self.request(Request::Snapshot)
    }

    pub fn apply(&mut self, change: Edit) -> io::Result<Response> {
        self.request(Request::Edit { change })
    }

    fn request(&mut self, request: Request) -> io::Result<Response> {
        self.stream.sock.reset();
        write_frame(&mut self.stream, &request, MAX_INBOUND)?;
        self.stream.sock.reset();
        read_frame(&mut self.stream, MAX_OUTBOUND)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "collaboration host disconnected",
            )
        })
    }
}

impl Drop for ClientLink {
    fn drop(&mut self) {
        use std::net::Shutdown;
        // Best effort only; close immediately even if the host stopped.
        self.stream.conn.send_close_notify();
        let _ = self.stream.sock.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{generate_simple_self_signed, CertifiedKey};
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use rustls::RootCertStore;
    use std::net::{SocketAddr, TcpListener};
    use std::thread;

    struct Peer(StreamOwned<ClientConnection, TcpStream>);
    impl Peer {
        fn connect(addr: SocketAddr, config: Arc<ClientConfig>) -> Self {
            let socket = TcpStream::connect_timeout(&addr, TIMEOUT).unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TIMEOUT)).unwrap();
            let tls =
                ClientConnection::new(config, ServerName::try_from("localhost").unwrap()).unwrap();
            Self(StreamOwned::new(tls, socket))
        }
        fn send(&mut self, request: &Request) -> Response {
            write_frame(&mut self.0, request, MAX_INBOUND).unwrap();
            read_frame(&mut self.0, MAX_OUTBOUND).unwrap().unwrap()
        }
        fn join(&mut self, token: &Invitation) -> Response {
            self.send(&Request::Join {
                invitation: token.reveal_for_delivery(),
            })
        }
    }
    impl Drop for Peer {
        fn drop(&mut self) {
            self.0.conn.send_close_notify();
            let _ = self.0.flush();
        }
    }

    #[test]
    #[allow(
        deprecated,
        reason = "This loopback test uses classical TLS with rustls ring; no post-quantum claim."
    )]
    fn two_tls_editors_converge_replay_and_revocation_are_rejected() {
        let CertifiedKey { cert, key_pair } =
            generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let server = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
                )
                .unwrap(),
        );
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let client = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = local.local_addr().unwrap();
        let authority = Arc::new(Session::new("one two".into()).unwrap());
        let edit_a = authority.issue(Role::Editor, TIMEOUT).unwrap();
        let edit_b = authority.issue(Role::Editor, TIMEOUT).unwrap();
        let view = authority.issue(Role::Viewer, TIMEOUT).unwrap();
        let server_auth = Arc::clone(&authority);
        let host = thread::spawn(move || {
            let mut workers = Vec::new();
            for socket in local.incoming().take(4) {
                let state = Arc::clone(&server_auth);
                let config = Arc::clone(&server);
                workers.push(thread::spawn(move || {
                    state.serve(socket.unwrap(), config).unwrap()
                }));
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        let mut a = Peer::connect(addr, Arc::clone(&client));
        let mut b = Peer::connect(addr, Arc::clone(&client));
        assert!(matches!(
            a.join(&edit_a),
            Response::Joined { role: Role::Editor }
        ));
        assert!(matches!(
            b.join(&edit_b),
            Response::Joined { role: Role::Editor }
        ));
        let mut viewer = Peer::connect(addr, Arc::clone(&client));
        assert!(matches!(
            viewer.join(&view),
            Response::Joined { role: Role::Viewer }
        ));
        let mut replay = Peer::connect(addr, client);
        assert!(
            matches!(replay.join(&edit_a), Response::Rejected { code } if code == "invitation-refused")
        );
        let first = Request::Edit {
            change: Edit {
                revision: 0,
                sequence: 1,
                range: 0..3,
                insert: "один".into(),
            },
        };
        let second = Request::Edit {
            change: Edit {
                revision: 0,
                sequence: 1,
                range: 4..7,
                insert: "二".into(),
            },
        };
        assert!(matches!(viewer.send(&first), Response::Rejected { code } if code == "read-only"));
        assert!(matches!(a.send(&first), Response::Applied { receipt } if receipt.revision == 1));
        assert!(matches!(b.send(&second), Response::Applied { receipt } if receipt.revision == 2));
        for peer in [&mut a, &mut b, &mut viewer] {
            assert!(
                matches!(peer.send(&Request::Snapshot), Response::Snapshot { revision: 2, text } if text == "один 二")
            );
        }
        assert!(authority.revoke(view.id()).unwrap());
        assert!(
            matches!(viewer.send(&Request::Snapshot), Response::Rejected { code } if code == "revoked")
        );
        drop((a, b, viewer, replay));
        host.join().unwrap();
    }

    #[test]
    #[allow(
        deprecated,
        reason = "Local transport fixture verifies standard classical TLS only."
    )]
    fn host_stops_with_active_peer_and_requires_explicit_non_loopback_choice() {
        let CertifiedKey { cert, key_pair } =
            generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let server = Arc::new(
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into(),
                )
                .unwrap(),
        );
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let client = Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let session = Arc::new(Session::new("safe".into()).unwrap());
        assert_eq!(
            Host::bind(
                Endpoint::Loopback("0.0.0.0:0".parse().unwrap()),
                Arc::clone(&server),
                Arc::clone(&session)
            )
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidInput
        );
        let invitation = session.issue(Role::Viewer, TIMEOUT).unwrap();
        let host = Host::bind(
            Endpoint::Loopback("127.0.0.1:0".parse().unwrap()),
            server,
            session,
        )
        .unwrap();
        let mut peer = ClientLink::connect(
            host.address(),
            ServerName::try_from("localhost").unwrap(),
            client,
            Zeroizing::new(invitation.reveal_for_delivery()),
        )
        .unwrap();
        assert_eq!(peer.role(), Role::Viewer);
        assert!(
            matches!(peer.snapshot().unwrap(), Response::Snapshot { revision: 0, text } if text == "safe")
        );
        assert!(matches!(peer.apply(Edit {
            revision: 0, sequence: 1, range: 0..4, insert: "bad".into()
        }).unwrap(), Response::Rejected { code } if code == "read-only"));
        host.stop().unwrap();
        assert!(peer.snapshot().is_err());
    }
}

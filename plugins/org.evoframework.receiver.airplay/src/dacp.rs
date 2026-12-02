// Copyright (c) 2026 Just a Nerd
// SPDX-License-Identifier: Apache-2.0
//! The sender's own remote control (DACP).
//!
//! An Apple sender that streams to the receiver also runs a small HTTP
//! service of its own, advertised on the local network as
//! `iTunes_Ctrl_<DACP-ID>._dacp._tcp`, and puts the `DACP-ID` and an
//! `Active-Remote` value on its requests. Playing, pausing, skipping and
//! seeking the sender's player is an HTTP request to that service with the
//! `Active-Remote` value as a header. This module makes those requests.
//!
//! The service is found by asking the host's mDNS daemon for the one name the
//! sender's `DACP-ID` gives, over the system message bus the receiver already
//! uses to advertise itself: nothing is browsed and no program is run. The
//! address that answers must be the address the sender's stream came from,
//! or nothing is sent: a sender cannot point the receiver at another host.
//! Only the five fixed commands and the absolute seek below are ever sent; no
//! part of a path comes from the network.

use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How long the connection to the sender's service may take.
pub const CONNECT_BUDGET: Duration = Duration::from_secs(3);
/// How long a whole request, answer included, may take.
pub const REQUEST_BUDGET: Duration = Duration::from_secs(5);
/// How long the mDNS daemon is given to find the service.
pub const RESOLVE_BUDGET: Duration = Duration::from_secs(6);
/// The longest answer head read; the body is of no interest.
const HEAD_MAX: usize = 8 * 1024;

/// A sender's remote control, as it said where to find it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The sender's `DACP-ID` (1 to 32 hexadecimal digits).
    pub dacp_id: String,
    /// The sender's `Active-Remote` (1 to 20 decimal digits).
    pub active_remote: String,
}

/// A command for the sender's player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Start or resume.
    Play,
    /// Pause.
    Pause,
    /// Stop.
    Stop,
    /// The next item.
    Next,
    /// The previous item.
    Previous,
}

impl Command {
    /// The command a caller named, in the words of the verb.
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "play" => Some(Command::Play),
            "pause" => Some(Command::Pause),
            "stop" => Some(Command::Stop),
            "next" => Some(Command::Next),
            "previous" => Some(Command::Previous),
            _ => None,
        }
    }

    /// The request the command is.
    fn target(self) -> &'static str {
        match self {
            Command::Play => "/ctrl-int/1/playresume",
            Command::Pause => "/ctrl-int/1/pause",
            Command::Stop => "/ctrl-int/1/stop",
            Command::Next => "/ctrl-int/1/nextitem",
            Command::Previous => "/ctrl-int/1/previtem",
        }
    }
}

/// Why a command did not reach the sender, or was not taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DacpError {
    /// The sender's service is not on the network, or the mDNS daemon could
    /// not be asked.
    #[error("the sender's remote control was not found on the network")]
    NotFound,
    /// The service answered from an address other than the sender's.
    #[error("the sender's remote control is not on the sender's own address")]
    WrongHost,
    /// The service could not be reached or did not answer in time.
    #[error("the sender's remote control did not answer: {0}")]
    Unreachable(String),
    /// The service answered with a failure status.
    #[error("the sender's remote control refused ({0})")]
    Refused(u16),
}

/// Finds a sender's service.
#[async_trait]
pub trait Resolver: Send + Sync {
    /// The address and port of the DACP service of the sender with this
    /// `DACP-ID`.
    async fn resolve(&self, dacp_id: &str) -> Result<SocketAddr, DacpError>;
}

/// The sender's remote control, as the receiver uses it.
#[async_trait]
pub trait Dacp: Send + Sync {
    /// Send a command to the player of the sender at `peer`.
    async fn command(
        &self,
        peer: IpAddr,
        identity: &Identity,
        command: Command,
    ) -> Result<(), DacpError>;
    /// Move the sender's playback to `position_ms` into the track.
    async fn seek(
        &self,
        peer: IpAddr,
        identity: &Identity,
        position_ms: u64,
    ) -> Result<(), DacpError>;
}

/// The remote control when none is wired: no sender can be reached.
pub struct NoDacp;

#[async_trait]
impl Dacp for NoDacp {
    async fn command(
        &self,
        _: IpAddr,
        _: &Identity,
        _: Command,
    ) -> Result<(), DacpError> {
        Err(DacpError::NotFound)
    }
    async fn seek(
        &self,
        _: IpAddr,
        _: &Identity,
        _: u64,
    ) -> Result<(), DacpError> {
        Err(DacpError::NotFound)
    }
}

/// DACP over HTTP to the service the resolver finds.
pub struct HttpDacp {
    resolver: Box<dyn Resolver>,
    /// The service found last, so a second command does not ask again.
    found: Mutex<Option<(String, SocketAddr)>>,
    /// How long a whole request may take.
    budget: Duration,
}

impl HttpDacp {
    /// DACP that finds services with `resolver`.
    pub fn new(resolver: Box<dyn Resolver>) -> Self {
        Self::with_budget(resolver, REQUEST_BUDGET)
    }

    /// The same, with its own limit on how long a request may take.
    pub fn with_budget(resolver: Box<dyn Resolver>, budget: Duration) -> Self {
        Self {
            resolver,
            found: Mutex::new(None),
            budget,
        }
    }

    async fn address(
        &self,
        peer: IpAddr,
        identity: &Identity,
    ) -> Result<SocketAddr, DacpError> {
        let cached = self
            .found
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|(id, _)| *id == identity.dacp_id)
            .map(|(_, a)| a);
        let addr = match cached {
            Some(a) => a,
            None => {
                let a = self.resolver.resolve(&identity.dacp_id).await?;
                *self.found.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((identity.dacp_id.clone(), a));
                a
            }
        };
        if addr.ip().to_canonical() != peer.to_canonical() {
            self.forget();
            return Err(DacpError::WrongHost);
        }
        Ok(addr)
    }

    fn forget(&self) {
        *self.found.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn get(
        &self,
        peer: IpAddr,
        identity: &Identity,
        target: &str,
    ) -> Result<(), DacpError> {
        let addr = self.address(peer, identity).await?;
        let sent = tokio::time::timeout(
            self.budget,
            request(addr, &identity.active_remote, target),
        )
        .await
        .unwrap_or_else(|_| Err(DacpError::Unreachable("timed out".into())));
        if matches!(sent, Err(DacpError::Unreachable(_))) {
            // the service may have moved: ask again next time
            self.forget();
        }
        sent
    }
}

#[async_trait]
impl Dacp for HttpDacp {
    async fn command(
        &self,
        peer: IpAddr,
        identity: &Identity,
        command: Command,
    ) -> Result<(), DacpError> {
        self.get(peer, identity, command.target()).await
    }

    async fn seek(
        &self,
        peer: IpAddr,
        identity: &Identity,
        position_ms: u64,
    ) -> Result<(), DacpError> {
        let target =
            format!("/ctrl-int/1/setproperty?dacp.playingtime={position_ms}");
        self.get(peer, identity, &target).await
    }
}

/// One `GET` to the service and the status it answers with.
async fn request(
    addr: SocketAddr,
    active_remote: &str,
    target: &str,
) -> Result<(), DacpError> {
    let unreachable = |e: std::io::Error| DacpError::Unreachable(e.to_string());
    let mut stream =
        tokio::time::timeout(CONNECT_BUDGET, TcpStream::connect(addr))
            .await
            .map_err(|_| DacpError::Unreachable("connect timed out".into()))?
            .map_err(unreachable)?;
    let head = format!(
        "GET {target} HTTP/1.1\r\nHost: {addr}\r\nActive-Remote: {active_remote}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(unreachable)?;
    let mut answer = Vec::new();
    let mut chunk = [0u8; 1024];
    while !answer.windows(2).any(|w| w == b"\r\n") && answer.len() < HEAD_MAX {
        let n = stream.read(&mut chunk).await.map_err(unreachable)?;
        if n == 0 {
            break;
        }
        answer.extend_from_slice(&chunk[..n]);
    }
    let line = String::from_utf8_lossy(&answer);
    let line = line.lines().next().unwrap_or_default();
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            DacpError::Unreachable("no HTTP status in the answer".into())
        })?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(DacpError::Refused(status))
    }
}

/// What the mDNS daemon answers a resolution with: interface, protocol,
/// name, type, domain, host, address protocol, address, port, text records
/// and flags.
type Resolved = (
    i32,
    i32,
    String,
    String,
    String,
    String,
    i32,
    String,
    u16,
    Vec<Vec<u8>>,
    u32,
);

/// The mDNS daemon, asked over the system message bus.
pub struct AvahiResolver {
    conn: tokio::sync::OnceCell<zbus::Connection>,
}

impl AvahiResolver {
    /// A resolver that connects to the bus when first asked.
    pub fn new() -> Self {
        Self {
            conn: tokio::sync::OnceCell::new(),
        }
    }

    async fn resolve_name(&self, name: &str) -> Result<SocketAddr, DacpError> {
        let conn = self
            .conn
            .get_or_try_init(|| async { zbus::Connection::system().await })
            .await
            .map_err(|_| DacpError::NotFound)?;
        // interface and protocol unspecified (-1), `local`, any address
        // protocol, no flags
        let reply = conn
            .call_method(
                Some("org.freedesktop.Avahi"),
                "/",
                Some("org.freedesktop.Avahi.Server"),
                "ResolveService",
                &(-1i32, -1i32, name, "_dacp._tcp", "local", -1i32, 0u32),
            )
            .await
            .map_err(|_| DacpError::NotFound)?;
        let resolved: Resolved = reply
            .body()
            .deserialize()
            .map_err(|_| DacpError::NotFound)?;
        let (address, port) = (resolved.7, resolved.8);
        let ip: IpAddr = address.parse().map_err(|_| DacpError::NotFound)?;
        Ok(SocketAddr::new(ip, port))
    }
}

impl Default for AvahiResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Resolver for AvahiResolver {
    async fn resolve(&self, dacp_id: &str) -> Result<SocketAddr, DacpError> {
        let mut names = vec![format!("iTunes_Ctrl_{dacp_id}")];
        // the sender's own spelling first, then the usual capitals
        let upper = format!("iTunes_Ctrl_{}", dacp_id.to_ascii_uppercase());
        if upper != names[0] {
            names.push(upper);
        }
        let mut last = DacpError::NotFound;
        for name in names {
            match tokio::time::timeout(RESOLVE_BUDGET, self.resolve_name(&name))
                .await
            {
                Ok(Ok(a)) => return Ok(a),
                Ok(Err(e)) => last = e,
                Err(_) => last = DacpError::NotFound,
            }
        }
        Err(last)
    }
}

/// Test stand-ins.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// A resolver that answers one address, and counts the questions.
    pub struct FixedResolver {
        pub answer: StdMutex<Result<SocketAddr, DacpError>>,
        pub asked: StdMutex<Vec<String>>,
    }

    impl FixedResolver {
        pub fn new(answer: Result<SocketAddr, DacpError>) -> Self {
            Self {
                answer: StdMutex::new(answer),
                asked: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Resolver for std::sync::Arc<FixedResolver> {
        async fn resolve(
            &self,
            dacp_id: &str,
        ) -> Result<SocketAddr, DacpError> {
            self.asked.lock().unwrap().push(dacp_id.to_string());
            self.answer.lock().unwrap().clone()
        }
    }

    /// One thing the sender's service was asked.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Asked {
        pub target: String,
        pub active_remote: Option<String>,
        pub host: Option<String>,
    }

    /// A DACP service on the loopback address that records what it is asked
    /// and answers `status` to every request. Dropped, it stops.
    pub struct Service {
        pub addr: SocketAddr,
        pub asked: std::sync::Arc<StdMutex<Vec<Asked>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Service {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Service {
        pub async fn start(status: u16) -> Self {
            Self::start_with(status, false).await
        }

        /// A service that takes the request and never answers.
        pub async fn silent() -> Self {
            Self::start_with(204, true).await
        }

        async fn start_with(status: u16, silent: bool) -> Self {
            let listener =
                tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let asked = std::sync::Arc::new(StdMutex::new(Vec::new()));
            let log = asked.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else {
                        return;
                    };
                    let log = log.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            match s.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let text = String::from_utf8_lossy(&buf).to_string();
                        let mut lines = text.lines();
                        let first = lines.next().unwrap_or_default();
                        let target = first
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let header = |name: &str| {
                            text.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case(name)
                                    .then(|| v.trim().to_string())
                            })
                        };
                        log.lock().unwrap().push(Asked {
                            target,
                            active_remote: header("Active-Remote"),
                            host: header("Host"),
                        });
                        if silent {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            return;
                        }
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = s.write_all(answer.as_bytes()).await;
                    });
                }
            });
            Self { addr, asked, task }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;
    use std::sync::Arc;

    fn id() -> Identity {
        Identity {
            dacp_id: "1E2A4F0C8B97CC33".into(),
            active_remote: "1986535575".into(),
        }
    }

    fn peer() -> IpAddr {
        "127.0.0.1".parse().unwrap()
    }

    fn dacp_for(service: &Service) -> (HttpDacp, Arc<FixedResolver>) {
        let resolver = Arc::new(FixedResolver::new(Ok(service.addr)));
        (HttpDacp::new(Box::new(resolver.clone())), resolver)
    }

    #[test]
    fn the_commands_are_five_words_and_nothing_else() {
        for (w, c) in [
            ("play", Command::Play),
            ("pause", Command::Pause),
            ("stop", Command::Stop),
            ("next", Command::Next),
            ("previous", Command::Previous),
        ] {
            assert_eq!(Command::parse(w), Some(c));
        }
        for bad in ["", "Play", "seek", "fast_forward", "playpause", "/stop"] {
            assert_eq!(Command::parse(bad), None, "{bad:?}");
        }
    }

    #[tokio::test]
    async fn each_command_is_one_fixed_request_with_the_active_remote_header() {
        let service = Service::start(204).await;
        let (dacp, _) = dacp_for(&service);
        for (c, target) in [
            (Command::Play, "/ctrl-int/1/playresume"),
            (Command::Pause, "/ctrl-int/1/pause"),
            (Command::Stop, "/ctrl-int/1/stop"),
            (Command::Next, "/ctrl-int/1/nextitem"),
            (Command::Previous, "/ctrl-int/1/previtem"),
        ] {
            dacp.command(peer(), &id(), c).await.unwrap();
            let last = service.asked.lock().unwrap().last().cloned().unwrap();
            assert_eq!(last.target, target);
            assert_eq!(last.active_remote.as_deref(), Some("1986535575"));
            assert_eq!(
                last.host.as_deref(),
                Some(service.addr.to_string().as_str())
            );
        }
        assert_eq!(service.asked.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_seek_is_the_absolute_playing_time() {
        let service = Service::start(204).await;
        let (dacp, _) = dacp_for(&service);
        dacp.seek(peer(), &id(), 61_500).await.unwrap();
        let last = service.asked.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            last.target,
            "/ctrl-int/1/setproperty?dacp.playingtime=61500"
        );
        dacp.seek(peer(), &id(), 0).await.unwrap();
        assert_eq!(
            service.asked.lock().unwrap().last().unwrap().target,
            "/ctrl-int/1/setproperty?dacp.playingtime=0"
        );
    }

    #[tokio::test]
    async fn the_service_is_asked_for_once_and_remembered() {
        let service = Service::start(200).await;
        let (dacp, resolver) = dacp_for(&service);
        dacp.command(peer(), &id(), Command::Pause).await.unwrap();
        dacp.command(peer(), &id(), Command::Play).await.unwrap();
        assert_eq!(*resolver.asked.lock().unwrap(), ["1E2A4F0C8B97CC33"]);
        // another sender is another question
        let other = Identity {
            dacp_id: "AA".into(),
            active_remote: "7".into(),
        };
        dacp.command(peer(), &other, Command::Pause).await.unwrap();
        assert_eq!(resolver.asked.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_service_on_any_other_address_than_the_senders_is_not_called() {
        let service = Service::start(204).await;
        let (dacp, resolver) = dacp_for(&service);
        let stranger: IpAddr = "192.0.2.77".parse().unwrap();
        let err = dacp
            .command(stranger, &id(), Command::Pause)
            .await
            .unwrap_err();
        assert_eq!(err, DacpError::WrongHost);
        assert!(service.asked.lock().unwrap().is_empty(), "nothing was sent");
        // and a wrong answer is not remembered
        dacp.command(peer(), &id(), Command::Pause).await.unwrap();
        assert_eq!(resolver.asked.lock().unwrap().len(), 2);
        // a v4-mapped sender address is the same address
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        dacp.command(mapped, &id(), Command::Pause).await.unwrap();
    }

    #[tokio::test]
    async fn a_sender_that_is_not_on_the_network_is_not_found() {
        let resolver = Arc::new(FixedResolver::new(Err(DacpError::NotFound)));
        let dacp = HttpDacp::new(Box::new(resolver));
        assert_eq!(
            dacp.command(peer(), &id(), Command::Pause).await,
            Err(DacpError::NotFound)
        );
    }

    #[tokio::test]
    async fn a_failure_status_is_a_refusal_and_a_success_status_is_not() {
        for (status, ok) in [
            (200u16, true),
            (204, true),
            (400, false),
            (403, false),
            (404, false),
            (500, false),
        ] {
            let service = Service::start(status).await;
            let (dacp, _) = dacp_for(&service);
            let r = dacp.command(peer(), &id(), Command::Pause).await;
            if ok {
                assert_eq!(r, Ok(()), "{status}");
            } else {
                assert_eq!(r, Err(DacpError::Refused(status)), "{status}");
            }
        }
    }

    #[tokio::test]
    async fn a_service_that_never_answers_is_unreachable_and_asked_for_again_next_time(
    ) {
        let service = Service::silent().await;
        let resolver = Arc::new(FixedResolver::new(Ok(service.addr)));
        let dacp = HttpDacp::with_budget(
            Box::new(resolver.clone()),
            Duration::from_millis(200),
        );
        let r = dacp.command(peer(), &id(), Command::Pause).await;
        assert!(matches!(r, Err(DacpError::Unreachable(_))), "{r:?}");
        let _ = dacp.command(peer(), &id(), Command::Pause).await;
        assert_eq!(resolver.asked.lock().unwrap().len(), 2, "forgotten");
    }

    #[tokio::test]
    async fn a_closed_port_is_unreachable() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let resolver = Arc::new(FixedResolver::new(Ok(addr)));
        let dacp = HttpDacp::new(Box::new(resolver));
        assert!(matches!(
            dacp.command(peer(), &id(), Command::Pause).await,
            Err(DacpError::Unreachable(_))
        ));
    }
}

//! One worker's way out through its network: a SOCKS5 server on the loopback address that dials
//! with a socket pinned to the network's interface.
//!
//! reqwest can't create its sockets itself on every system, so the worker's client is pointed
//! here with `socks5h://`. Each worker has a bridge of its own, so that a failed request can be
//! traced to what happened while dialing for it ([`Bridge::take_failure`]).

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::NetworkInterface;
use super::bind::pin;
use super::is_local;
use super::pool::Network;
use crate::request::ProxyConfig;

/// A client that hasn't finished the SOCKS handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// A network that doesn't get through to the server in this time isn't used for now. Long enough
/// for a phone with a weak signal to answer the third try of a lost packet.
const DIAL_TIMEOUT: Duration = Duration::from_secs(8);
/// The same for a network that hasn't delivered anything yet while there is another one: a
/// download shouldn't wait long for its start because Wi-Fi has no internet. It gets the longer
/// time when it is tried again.
const FIRST_DIAL_TIMEOUT: Duration = Duration::from_secs(3);
/// The next address of a server is tried this long after the one before (RFC 8305), so one that
/// never answers doesn't cost the whole timeout.
const NEXT_ADDRESS: Duration = Duration::from_millis(250);
/// Pause after a failed `accept`, which fails at once and again when file handles run out.
const ACCEPT_PAUSE: Duration = Duration::from_millis(200);
const USER: &str = "prism";

/// Why a connection to the server couldn't be made.
#[derive(Debug)]
pub(crate) enum DialError {
    /// The server's name has no address. The system looks names up, whatever the network.
    Resolve(io::Error),
    /// The server can't be reached through this network.
    Connect(io::Error),
}

impl std::fmt::Display for DialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialError::Resolve(e) => write!(f, "cannot find the server's address: {e}"),
            DialError::Connect(e) => e.fmt(f),
        }
    }
}

/// How the latest attempt to dial went.
#[derive(Debug, Default)]
enum Dial {
    /// Nothing to report: not tried, or connected.
    #[default]
    Fine,
    Running,
    Failed(DialError),
}

#[derive(Debug)]
struct Shared {
    network: Arc<Network>,
    pass: String,
    connect_timeout: Duration,
    /// Another network could take over when the lease was made.
    has_other: bool,
    /// The latest attempt, and its number: a slower, older one has no say any more.
    dial: Mutex<(u64, Dial)>,
}

/// See the module documentation. Dropping it closes its connections.
#[derive(Debug)]
pub(crate) struct Bridge {
    shared: Arc<Shared>,
    port: u16,
    _stop: DropGuard,
}

impl Bridge {
    /// Starts a bridge on a loopback port of its own. Must be called inside a Tokio runtime.
    /// `has_other`: there is another network the download can go through.
    pub(crate) fn start(
        network: Arc<Network>,
        connect_timeout: Duration,
        has_other: bool,
    ) -> io::Result<Bridge> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        let shared = Arc::new(Shared {
            network,
            pass: uuid::Uuid::new_v4().simple().to_string(),
            connect_timeout,
            has_other,
            dial: Mutex::default(),
        });
        let stop = CancellationToken::new();
        tokio::spawn(accept(listener, shared.clone(), stop.clone()));
        Ok(Bridge {
            shared,
            port,
            _stop: stop.drop_guard(),
        })
    }

    /// The proxy that sends a client through this network.
    pub(crate) fn proxy(&self) -> ProxyConfig {
        ProxyConfig::Socks5 {
            url: format!("socks5h://127.0.0.1:{}", self.port),
            username: Some(USER.into()),
            password: Some(self.shared.pass.clone()),
        }
    }

    /// Whether the latest connection to the server failed on the way there.
    pub(crate) fn failed(&self) -> bool {
        !matches!(self.shared.dial().1, Dial::Fine)
    }

    /// Why the latest connection to the server failed on the way there, if it did. Reported once.
    pub(crate) fn take_failure(&self) -> Option<DialError> {
        let mut dial = self.shared.dial();
        dial.0 += 1;
        match std::mem::take(&mut dial.1) {
            Dial::Fine => None,
            Dial::Failed(e) => Some(e),
            // The client's own connect timeout ran out first.
            Dial::Running => Some(DialError::Connect(io::ErrorKind::TimedOut.into())),
        }
    }
}

async fn accept(listener: TcpListener, shared: Arc<Shared>, stop: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => return,
            a = listener.accept() => a,
        };
        match accepted {
            Ok((client, _)) => {
                let shared = shared.clone();
                let stop = stop.clone();
                tokio::spawn(async move {
                    let ended = tokio::select! {
                        _ = stop.cancelled() => return,
                        r = shared.serve(client) => r,
                    };
                    if let Err(e) = ended {
                        tracing::debug!(network = shared.network.name(), error = %e, "network bridge connection ended");
                    }
                });
            }
            Err(e) => {
                tracing::debug!(error = %e, "network bridge cannot accept a connection");
                tokio::time::sleep(ACCEPT_PAUSE).await;
            }
        }
    }
}

impl Shared {
    fn dial(&self) -> std::sync::MutexGuard<'_, (u64, Dial)> {
        self.dial.lock().expect("bridge dial lock")
    }

    fn dialed(&self, attempt: u64, outcome: Dial) {
        let mut dial = self.dial();
        if dial.0 == attempt {
            dial.1 = outcome;
        }
    }

    fn dial_timeout(&self) -> Duration {
        let most = if self.has_other && self.network.untried() {
            FIRST_DIAL_TIMEOUT
        } else {
            DIAL_TIMEOUT
        };
        self.connect_timeout.min(most)
    }

    async fn serve(&self, mut client: TcpStream) -> io::Result<()> {
        let _ = client.set_nodelay(true);
        let target = tokio::time::timeout(HANDSHAKE_TIMEOUT, self.handshake(&mut client))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;

        let attempt = {
            let mut dial = self.dial();
            *dial = (dial.0 + 1, Dial::Running);
            dial.0
        };
        // Cut when the network goes away or isn't chosen any more.
        let (iface, cut) = self.network.link();
        let dialed = tokio::select! {
            r = connect_to(&target, iface.as_ref(), self.dial_timeout()) => r,
            _ = cut.cancelled() => Err(DialError::Connect(not_connected())),
        };
        let (server, pinned) = match dialed {
            Ok(s) => {
                self.dialed(attempt, Dial::Fine);
                s
            }
            Err(e) => {
                let message = e.to_string();
                self.dialed(attempt, Dial::Failed(e));
                let _ = reply(&mut client, 0x04).await; // host unreachable
                return Err(io::Error::other(message));
            }
        };
        let _ = server.set_nodelay(true);
        reply(&mut client, 0x00).await?;

        // What is read from the server is the download; a server on the local network was reached
        // by the system's route, so it doesn't count for this network.
        let mut server = Counting {
            inner: server,
            network: pinned.then_some(&*self.network),
        };
        tokio::select! {
            r = tokio::io::copy_bidirectional_with_sizes(&mut client, &mut server, 16 << 10, 256 << 10) => {
                r.map(|_| ())
            }
            _ = cut.cancelled() => Err(not_connected()),
        }
    }

    /// Greeting, authentication and CONNECT request; returns where to connect.
    async fn handshake(&self, client: &mut TcpStream) -> io::Result<Target> {
        let mut head = [0u8; 2];
        client.read_exact(&mut head).await?;
        if head[0] != 5 {
            return Err(invalid("not SOCKS5"));
        }
        let mut methods = vec![0u8; head[1] as usize];
        client.read_exact(&mut methods).await?;
        if !methods.contains(&2) {
            client.write_all(&[5, 0xFF]).await?;
            return Err(invalid("no username/password method"));
        }
        client.write_all(&[5, 2]).await?;

        let mut version = [0u8; 1];
        client.read_exact(&mut version).await?;
        if version[0] != 1 {
            return Err(invalid("bad authentication version"));
        }
        let user = read_field(client).await?;
        let pass = read_field(client).await?;
        let ok = same(&user, USER.as_bytes()) & same(&pass, self.pass.as_bytes());
        client.write_all(&[1, u8::from(!ok)]).await?;
        if !ok {
            return Err(invalid("wrong bridge credentials"));
        }

        let mut req = [0u8; 4];
        client.read_exact(&mut req).await?;
        if req[0] != 5 {
            return Err(invalid("bad request version"));
        }
        if req[1] != 1 {
            let _ = reply(client, 0x07).await; // command not supported
            return Err(invalid("only CONNECT is supported"));
        }
        match req[3] {
            1 => {
                let mut raw = [0u8; 4];
                client.read_exact(&mut raw).await?;
                Ok(Target::Ip((raw, client.read_u16().await?).into()))
            }
            4 => {
                let mut raw = [0u8; 16];
                client.read_exact(&mut raw).await?;
                Ok(Target::Ip((raw, client.read_u16().await?).into()))
            }
            3 => {
                let name = read_field(client).await?;
                let port = client.read_u16().await?;
                let name = String::from_utf8(name).map_err(|_| invalid("bad host name"))?;
                Ok(Target::Domain(name, port))
            }
            _ => {
                let _ = reply(client, 0x08).await; // address type not supported
                Err(invalid("unsupported address type"))
            }
        }
    }
}

enum Target {
    Ip(SocketAddr),
    Domain(String, u16),
}

/// Connects to `target` through `iface`; also says whether the socket was pinned to it.
async fn connect_to(
    target: &Target,
    iface: Option<&NetworkInterface>,
    timeout: Duration,
) -> Result<(TcpStream, bool), DialError> {
    let iface = iface.ok_or_else(|| DialError::Connect(not_connected()))?;
    let addrs: Vec<SocketAddr> = match target {
        Target::Ip(addr) => vec![*addr],
        Target::Domain(host, port) => {
            tokio::time::timeout(timeout, tokio::net::lookup_host((host.as_str(), *port)))
                .await
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
                .map_err(DialError::Resolve)?
                .collect()
        }
    };
    let mut addrs = in_turn(addrs, iface).into_iter();
    let Some(first) = addrs.next() else {
        return Err(DialError::Connect(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "the server has no address of a kind this network has",
        )));
    };
    let race = async {
        let mut tries = FuturesUnordered::new();
        tries.push(connect(first, iface));
        loop {
            tokio::select! {
                Some(done) = tries.next() => match (done, addrs.next()) {
                    (Ok(s), _) => return Ok(s),
                    (Err(_), Some(next)) => tries.push(connect(next, iface)),
                    (Err(e), None) if tries.is_empty() => return Err(e),
                    (Err(_), None) => {}
                },
                _ = tokio::time::sleep(NEXT_ADDRESS), if addrs.len() > 0 => {
                    if let Some(next) = addrs.next() {
                        tries.push(connect(next, iface));
                    }
                }
            }
        }
    };
    tokio::time::timeout(timeout, race)
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .map_err(DialError::Connect)
}

/// The addresses the network can reach, the two families taking turns, starting with the
/// system's first choice.
fn in_turn(addrs: Vec<SocketAddr>, iface: &NetworkInterface) -> Vec<SocketAddr> {
    let first_is_v4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (a, b): (Vec<_>, Vec<_>) = addrs
        .into_iter()
        .filter(|a| is_local(a) || iface.address_for(a.is_ipv4()).is_some())
        .partition(|a| a.is_ipv4() == first_is_v4);
    let mut b = b.into_iter();
    let mut out = Vec::new();
    for x in a {
        out.push(x);
        out.extend(b.next());
    }
    out.extend(b);
    out
}

async fn connect(addr: SocketAddr, iface: &NetworkInterface) -> io::Result<(TcpStream, bool)> {
    let ipv4 = addr.is_ipv4();
    let socket = if ipv4 {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    let source = iface.address_for(ipv4);
    // The local network and this computer are reached by the system's route.
    let pinned = !is_local(&addr);
    if pinned {
        pin(&SockRef::from(&socket), iface, ipv4)?;
    }
    // The option decides the way out; the matching source address helps the systems that would
    // pick another one. It can be gone since the interfaces were last listed.
    if let Some(ip) = source.filter(|ip| pinned || ip.is_loopback())
        && let Err(e) = socket.bind(SocketAddr::new(ip, 0))
    {
        tracing::debug!(network = iface.name, error = %e, "cannot bind the network's address");
    }
    // Tests stand in loopback addresses for networks.
    let counts = pinned || source.is_some_and(|ip| ip.is_loopback());
    Ok((socket.connect(addr).await?, counts))
}

fn not_connected() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the network is not connected")
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// Compares without telling by the time it takes where the difference is.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// A length byte and that many bytes.
async fn read_field(client: &mut TcpStream) -> io::Result<Vec<u8>> {
    let len = client.read_u8().await?;
    let mut out = vec![0u8; len as usize];
    client.read_exact(&mut out).await?;
    Ok(out)
}

/// The address in the answer isn't used by clients; 0.0.0.0:0 is the usual placeholder.
async fn reply(client: &mut TcpStream, code: u8) -> io::Result<()> {
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// Counts what is read from the server for its network.
struct Counting<'a> {
    inner: TcpStream,
    network: Option<&'a Network>,
}

impl AsyncRead for Counting<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let (Poll::Ready(Ok(())), Some(network)) = (&result, self.network) {
            let n = buf.filled().len().saturating_sub(before);
            network.down.fetch_add(n as u64, Ordering::Relaxed);
        }
        result
    }
}

impl AsyncWrite for Counting<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::super::pool::tests::{loopback, pool_of};
    use super::super::pool::{Assign, Lease};
    use super::*;
    use prism_testserver::{ServerConfig, TestServer};

    fn lease(iface: NetworkInterface) -> (Arc<super::super::NetworkPool>, Lease) {
        let pool = pool_of(vec![iface]);
        let Assign::Move(Some(lease)) = pool.assign(None).unwrap() else {
            panic!("no lease");
        };
        (pool, lease)
    }

    fn client(proxy: ProxyConfig, password: Option<&str>) -> reqwest::Client {
        let ProxyConfig::Socks5 {
            url,
            username,
            password: own,
        } = proxy
        else {
            unreachable!()
        };
        let proxy = reqwest::Proxy::all(url)
            .unwrap()
            .basic_auth(&username.unwrap(), password.unwrap_or(&own.unwrap()));
        reqwest::Client::builder().proxy(proxy).build().unwrap()
    }

    #[tokio::test]
    async fn a_bridge_carries_and_counts_a_download() {
        let server = TestServer::start(ServerConfig::default()).await.unwrap();
        let (pool, lease) = lease(loopback("a", "127.0.0.1"));
        let body = client(lease.proxy(), None)
            .get(format!("{}/file/two.bin?size=64K", server.base_url()))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body.len(), 64 * 1024);
        assert!(pool.snapshot()[0].downloaded >= 64 * 1024);
        assert!(lease.take_failure().is_none());
    }

    #[tokio::test]
    async fn wrong_credentials_are_refused() {
        let (pool, lease) = lease(loopback("a", "127.0.0.1"));
        let result = client(lease.proxy(), Some("wrong"))
            .get("http://127.0.0.1:9/x")
            .send()
            .await;
        assert!(result.is_err());
        assert_eq!(pool.snapshot()[0].downloaded, 0);
        assert!(lease.take_failure().is_none(), "nothing was dialed");
    }

    #[tokio::test]
    async fn a_failed_dial_is_reported_once() {
        // A port nothing listens on.
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (_pool, lease) = lease(loopback("a", "127.0.0.1"));
        let get = client(lease.proxy(), None).get(format!("http://127.0.0.1:{port}/x"));
        assert!(get.send().await.is_err());
        assert!(lease.failed());
        assert!(
            matches!(lease.take_failure(), Some(DialError::Connect(e)) if e.kind() == io::ErrorKind::ConnectionRefused)
        );
        assert!(!lease.failed() && lease.take_failure().is_none());
    }

    #[tokio::test]
    async fn an_untried_network_gets_less_time_while_there_is_another() {
        let timeout = |lease: &Lease| lease.bridge().shared.dial_timeout().as_secs();
        let (_pool, only) = lease(loopback("a", "127.0.0.1"));
        assert_eq!(timeout(&only), 5, "the engine's own connect timeout");

        let pool = pool_of(vec![loopback("a", "127.0.0.1"), loopback("b", "127.0.0.1")]);
        let Assign::Move(Some(a)) = pool.assign(None).unwrap() else {
            panic!("no lease");
        };
        assert_eq!(timeout(&a), 3);
        pool.bench(&a, super::super::Bench::Unreachable);
        assert_eq!(timeout(&a), 5, "more patience the next time");
        a.worked();
        assert_eq!(timeout(&a), 5, "it is known to work");
    }

    /// An interface that sockets can't be pinned to is an error, never the system's route.
    #[tokio::test]
    async fn a_network_that_cannot_be_pinned_to_is_not_used() {
        let mut iface = loopback("gone0", "192.0.2.1");
        iface.name = "gone0".into();
        iface.index = 0;
        let target = Target::Ip("203.0.113.1:80".parse().unwrap());
        let got = connect_to(&target, Some(&iface), Duration::from_secs(2)).await;
        assert!(matches!(got, Err(DialError::Connect(_))), "{got:?}");
    }

    #[test]
    fn address_families_take_turns() {
        let addrs = |list: &[&str]| -> Vec<SocketAddr> {
            list.iter().map(|a| a.parse().unwrap()).collect()
        };
        let all = addrs(&[
            "[2a00::1]:1",
            "[2a00::2]:1",
            "203.0.113.1:1",
            "203.0.113.2:1",
        ]);
        let mut iface = loopback("a", "198.51.100.1");
        assert_eq!(
            in_turn(all.clone(), &iface),
            addrs(&["203.0.113.1:1", "203.0.113.2:1"]),
            "no IPv6 on this network"
        );
        iface.addresses.extend(loopback("a", "2a00::9").addresses);
        assert_eq!(
            in_turn(all, &iface),
            addrs(&[
                "[2a00::1]:1",
                "203.0.113.1:1",
                "[2a00::2]:1",
                "203.0.113.2:1"
            ])
        );
    }
}

//! The limits of a TCP connection that has not logged in yet.

use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    extract::connect_info::Connected,
    http::HeaderMap,
    serve::{IncomingStream, Listener},
};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::{Instant, Sleep},
};

/// The server drops a connection that has not logged in by this time after it opened.
pub(super) const LOGIN_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};

/// The most connections that wait to log in at a time. The server refuses more.
pub(super) const MAX_WAITING_LOGINS: usize = if cfg!(test) { 8 } else { 64 };

/// Accepts a TCP connection only while it has a place among the connections that wait to log in.
pub(super) struct LoginListener {
    listener: TcpListener,
    places: Arc<Places>,
    trusted_proxies: Vec<IpAddr>,
}

impl LoginListener {
    /// A connection from one of `trusted_proxies` counts for the client that its
    /// `X-Forwarded-For` header names, see [`PendingLogin::admit_forwarded`].
    pub fn new(listener: TcpListener, trusted_proxies: Vec<IpAddr>, max_per_client: usize) -> Self {
        Self {
            listener,
            places: Arc::new(Places {
                counts: Mutex::default(),
                max_per_client,
            }),
            trusted_proxies: trusted_proxies
                .into_iter()
                .map(|proxy| proxy.to_canonical())
                .collect(),
        }
    }
}

impl Listener for LoginListener {
    type Io = LoginStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.listener).await;
            let peer = Peer::of(&self.trusted_proxies, address.ip());
            let client = match peer {
                Peer::Proxy => None,
                Peer::Direct(client) => client,
            };
            let Some(place) = self.places.take(client) else {
                tracing::debug!("Refused a connection from {address}: too many wait to log in");
                continue;
            };
            let login = PendingLogin {
                place: Arc::new(Mutex::new(Some(place))),
                deadline: Instant::now() + LOGIN_TIMEOUT,
                proxied: peer == Peer::Proxy,
            };
            let stream = LoginStream {
                stream,
                timer: Some(Box::pin(tokio::time::sleep_until(login.deadline))),
                login,
            };
            return (stream, address);
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

/// How a connection counts when the server accepts it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Peer {
    /// A trusted proxy: the connection counts for its client once its headers name the client.
    Proxy,
    /// The connection counts for this client, or only toward the total for `None`.
    Direct(Option<Client>),
}

impl Peer {
    fn of(trusted_proxies: &[IpAddr], address: IpAddr) -> Self {
        if trusted_proxies.contains(&address.to_canonical()) {
            Self::Proxy
        } else {
            Self::Direct(Client::of(address))
        }
    }
}

/// The address that the limit for each client counts.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Client(IpAddr);

impl Client {
    /// Returns `None` for a loopback address, which counts only toward the total: all `ssh://`
    /// connections come from there. An IPv6 address counts by its /64 prefix, because one host
    /// usually has all of it.
    fn of(address: IpAddr) -> Option<Self> {
        let address = match address.to_canonical() {
            address if address.is_loopback() => return None,
            IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX))),
            v4 => v4,
        };
        Some(Self(address))
    }
}

/// The places of the connections that wait to log in.
struct Places {
    counts: Mutex<Counts>,
    max_per_client: usize,
}

#[derive(Default)]
struct Counts {
    total: usize,
    per_client: HashMap<Client, usize>,
}

impl Counts {
    /// Counts a connection of `client`, unless it already has `max`.
    fn add_client(&mut self, client: Client, max: usize) -> bool {
        let count = self.per_client.get(&client).copied().unwrap_or(0);
        if count >= max {
            return false;
        }
        self.per_client.insert(client, count + 1);
        true
    }
}

impl Places {
    fn take(self: &Arc<Self>, client: Option<Client>) -> Option<Place> {
        let mut counts = self.counts.lock();
        if counts.total >= MAX_WAITING_LOGINS {
            return None;
        }
        if let Some(client) = client
            && !counts.add_client(client, self.max_per_client)
        {
            return None;
        }
        counts.total += 1;
        Some(Place {
            places: self.clone(),
            client,
        })
    }
}

/// A place among the connections that wait to log in, freed on drop.
struct Place {
    places: Arc<Places>,
    client: Option<Client>,
}

impl Place {
    /// Counts the place for `client` too. Returns `false` if `client` has no room.
    fn add_client(&mut self, client: Client) -> bool {
        let added = (self.places.counts.lock()).add_client(client, self.places.max_per_client);
        if added {
            self.client = Some(client);
        }
        added
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut counts = self.places.counts.lock();
        counts.total -= 1;
        if let Some(client) = self.client
            && let Entry::Occupied(mut count) = counts.per_client.entry(client)
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
    }
}

/// The login of a connection.
#[derive(Clone)]
pub(super) struct PendingLogin {
    /// The place of the connection among those that wait to log in, until it logs in.
    place: Arc<Mutex<Option<Place>>>,
    /// The connection ends if it has not logged in by then.
    pub deadline: Instant,
    /// The connection comes from a trusted proxy.
    proxied: bool,
}

impl PendingLogin {
    /// Frees the place of the connection, and lifts its deadline.
    pub fn logged_in(&self) {
        self.place.lock().take();
    }

    fn is_waiting(&self) -> bool {
        self.place.lock().is_some()
    }

    /// Counts a connection from a trusted proxy for the client in its `X-Forwarded-For` header.
    /// Returns `false` if that client has no room.
    ///
    /// The last address in the header is the one that the proxy added; a client can forge the
    /// others. A connection without the header counts only toward the total.
    pub fn admit_forwarded(&self, headers: &HeaderMap) -> bool {
        if !self.proxied {
            return true;
        }
        let Some(client) = forwarded_for(headers).and_then(Client::of) else {
            return true;
        };
        let mut place = self.place.lock();
        place.as_mut().is_none_or(|place| place.add_client(client))
    }
}

fn forwarded_for(headers: &HeaderMap) -> Option<IpAddr> {
    let header = headers.get_all("x-forwarded-for").iter().next_back()?;
    let header = header.to_str().ok()?;
    let last = header.rsplit(',').next()?.trim();
    // Some proxies add the port of the client.
    let address = last
        .parse()
        .or_else(|_| last.parse::<SocketAddr>().map(|address| address.ip()));
    address.ok()
}

impl Connected<IncomingStream<'_, LoginListener>> for PendingLogin {
    fn connect_info(stream: IncomingStream<'_, LoginListener>) -> Self {
        stream.io().login.clone()
    }
}

/// A TCP stream that fails to read or write after the deadline of its login.
pub(super) struct LoginStream {
    stream: TcpStream,
    login: PendingLogin,
    /// `None` after the connection logged in.
    timer: Option<Pin<Box<Sleep>>>,
}

impl LoginStream {
    /// Fails after the deadline if the connection has not logged in.
    ///
    /// Both directions check it: hyper does not read while a client leaves its answers unread.
    fn check_deadline(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if let Some(timer) = &mut self.timer {
            if !self.login.is_waiting() {
                self.timer = None;
            } else if timer.as_mut().poll(cx).is_ready() {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(())
    }
}

impl AsyncRead for LoginStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check_deadline(cx)?;
        Pin::new(&mut this.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LoginStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check_deadline(cx)?;
        Pin::new(&mut this.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check_deadline(cx)?;
        Pin::new(&mut this.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check_deadline(cx)?;
        Pin::new(&mut this.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_client_and_all_together_have_a_limited_number_of_places() {
        let places = Arc::new(Places {
            counts: Mutex::default(),
            max_per_client: 2,
        });
        let client = |address: &str| Client::of(address.parse().unwrap());

        let first = places.take(client("10.0.0.1")).unwrap();
        let second = places.take(client("10.0.0.1")).unwrap();
        assert!(places.take(client("10.0.0.1")).is_none());
        drop(first);
        let third = places.take(client("10.0.0.1")).unwrap();

        let mut other = vec![];
        while let Some(place) = places.take(None) {
            other.push(place);
        }
        assert_eq!(other.len(), MAX_WAITING_LOGINS - 2);
        assert!(places.take(client("10.0.0.2")).is_none());

        drop((second, third, other));
        assert!(places.counts.lock().per_client.is_empty());
        assert_eq!(places.counts.lock().total, 0);
    }

    /// A refused client leaves nothing behind, also when no client may wait.
    #[test]
    fn a_refused_client_is_not_remembered() {
        let places = Arc::new(Places {
            counts: Mutex::default(),
            max_per_client: 0,
        });

        assert!(places.take(Client::of([10, 0, 0, 1].into())).is_none());
        assert!(places.counts.lock().per_client.is_empty());
    }

    #[test]
    fn trusted_proxies_count_for_their_clients_and_others_for_themselves() {
        let proxies = ["10.0.0.5".parse().unwrap()];
        let peer = |address: &str| Peer::of(&proxies, address.parse().unwrap());

        assert_eq!(peer("10.0.0.5"), Peer::Proxy);
        // A dual-stack listener accepts IPv4 connections as IPv4-mapped IPv6 addresses.
        assert_eq!(peer("::ffff:10.0.0.5"), Peer::Proxy);
        assert_eq!(
            peer("10.0.0.6"),
            Peer::Direct(Client::of("10.0.0.6".parse().unwrap()))
        );
        assert_ne!(peer("10.0.0.6"), Peer::Direct(None));
        assert_eq!(peer("127.0.0.1"), Peer::Direct(None));
    }

    #[test]
    fn clients_are_counted_by_address_and_ipv6_prefix() {
        let client = |address: &str| Client::of(address.parse().unwrap());

        assert_eq!(client("127.0.0.1"), None);
        assert_eq!(client("::1"), None);
        assert_eq!(client("::ffff:127.0.0.1"), None);
        assert_eq!(client("::ffff:10.0.0.1"), client("10.0.0.1"));
        assert_ne!(client("10.0.0.1"), client("10.0.0.2"));
        assert_eq!(client("2001:db8::1"), client("2001:db8::ffff:2"));
        assert_ne!(client("2001:db8::1"), client("2001:db8:0:1::1"));
    }
}

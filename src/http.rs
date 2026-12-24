//! Shared request policy. Keep error bodies for provider retries and diagnostics.
use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant, SystemTime};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, RustlsConnector, Transport};
use ureq::{Body, ResponseExt, Timeout, http};

#[derive(Clone)]
pub struct Client(ureq::Agent);
impl Client {
    pub fn new(config: ureq::config::Config) -> Self {
        // ureq's own chain (proxy, TCP, TLS) with our TCP in the middle.
        let connector = ().chain(ConnectProxyConnector::default()).chain(Tcp).chain(Tls::default());
        Self(ureq::Agent::with_parts(config, connector, Later))
    }
    pub fn request(&self, method: &str, url: &str) -> Request {
        let url = url.split('#').next().unwrap_or(url);
        Request {
            client: self.clone(),
            builder: http::Request::builder().method(method).uri(url),
            timeout: None,
            headers_within: None,
        }
    }
    pub fn get(&self, url: &str) -> Request {
        self.request("GET", url)
    }
    pub fn post(&self, url: &str) -> Request {
        self.request("POST", url)
    }
    pub fn head(&self, url: &str) -> Request {
        self.request("HEAD", url)
    }
}
pub struct Request {
    client: Client,
    builder: http::request::Builder,
    timeout: Option<Duration>,
    headers_within: Option<Duration>,
}
impl Request {
    pub fn set(mut self, key: &str, value: &str) -> Self {
        if let Some(h) = self.builder.headers_mut() {
            h.remove(key);
        }
        self.builder = self.builder.header(key, value);
        self
    }
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }
    /// Give up when no response headers arrived within `d` (the body may take longer).
    pub fn headers_within(mut self, d: Duration) -> Self {
        self.headers_within = Some(d);
        self
    }
    pub fn call(self) -> Result<Response, Error> {
        self.execute(())
    }
    pub fn send_string(self, body: &str) -> Result<Response, Error> {
        self.execute(body)
    }
    fn execute(self, body: impl ureq::AsSendBody) -> Result<Response, Error> {
        let req = self.builder.body(body).map_err(ureq::Error::Http)?;
        let agent = &self.client.0;
        // A proxy can't reach this machine's own servers (Ollama, dev servers, MCP).
        let direct = agent.config().proxy().is_some() && req.uri().host().is_some_and(is_loopback);
        let req = match (self.timeout, self.headers_within) {
            (None, None) if !direct => req,
            (global, headers) => {
                let mut c = agent.configure_request(req);
                if direct {
                    c = c.proxy(None);
                }
                if global.is_some() {
                    c = c.timeout_global(global);
                }
                if headers.is_some() {
                    c = c.timeout_recv_response(headers);
                }
                c.build()
            }
        };
        let r = Response(agent.run(req)?);
        if r.status() >= 400 {
            Err(Error::Status(r.status(), r))
        } else {
            Ok(r)
        }
    }
}

/// A request's hold on the connection it runs on, for the thread that waits for the answer:
/// it sees how long the server has been silent, and can close the connection under a blocked read.
pub struct Link {
    born: Instant,
    /// When data last arrived, in ms after `born`.
    heard: AtomicU64,
    pub gone: AtomicBool,
    stream: Mutex<Weak<TcpStream>>,
}

thread_local!(static LINK: RefCell<Option<Arc<Link>>> = const { RefCell::new(None) });

impl Link {
    /// Requests the calling thread makes from now on belong to this link.
    pub fn hold(self: &Arc<Self>) {
        LINK.set(Some(self.clone()));
    }
    /// How long the server has sent nothing.
    pub fn quiet(&self) -> Duration {
        self.born.elapsed().saturating_sub(Duration::from_millis(self.heard.load(Relaxed)))
    }
    /// We pause for `d` before asking again; that silence isn't the server's.
    pub fn rest(&self, d: Duration) {
        self.heard.store((self.born.elapsed() + d).as_millis() as u64, Relaxed);
    }
    /// Close the connection: a blocked read ends as if the server had closed it.
    pub fn close(&self) {
        if let Some(s) = self.stream.lock().unwrap().upgrade() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    /// Nobody waits for the answer any more. Closing also tells the server to stop.
    pub fn cut(&self) {
        self.gone.store(true, Relaxed);
        self.close();
    }
    /// The answer was read to its end, so the connection is free for other requests.
    pub fn release(&self) {
        *self.stream.lock().unwrap() = Weak::new();
    }
    fn attach(&self, s: &Arc<TcpStream>) -> io::Result<()> {
        *self.stream.lock().unwrap() = Arc::downgrade(s);
        if self.gone.load(Relaxed) { Err(io::Error::new(io::ErrorKind::ConnectionAborted, "request abandoned")) } else { Ok(()) }
    }
}
impl Default for Link {
    fn default() -> Self {
        Self { born: Instant::now(), heard: AtomicU64::new(0), gone: AtomicBool::new(false), stream: Mutex::default() }
    }
}

/// ureq looks a host up before it looks for an open connection to it, so every request would wait
/// for DNS. `Tcp` does the lookup instead, for the requests that need a new connection.
#[derive(Debug)]
struct Later;
impl Resolver for Later {
    fn resolve(&self, _: &http::Uri, _: &ureq::config::Config, _: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        Ok(self.empty())
    }
}

#[derive(Debug)]
struct Tcp;
impl<In: Transport> Connector<In> for Tcp {
    type Out = Either<In, Socket>;
    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        if chained.is_some() {
            return Ok(chained.map(Either::A)); // the proxy connector already opened one
        }
        let start = Instant::now();
        let addrs = DefaultResolver::default().resolve(details.uri, details.config, details.timeout)?;
        let left = details.timeout.not_zero().map(|t| t.saturating_sub(start.elapsed()));
        let stream = dial(&addrs, left).map_err(|e| match e.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ureq::Error::Timeout(details.timeout.reason),
            _ => e.into(),
        })?;
        stream.set_nodelay(details.config.no_delay())?;
        // This machine can't vanish, and a busy local server may leave a request unread for longer.
        if !stream.peer_addr()?.ip().is_loopback() {
            probe_when_silent(&stream);
        }
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        Ok(Some(Either::B(Socket { stream: Arc::new(stream), buffers, limits: (None, None), born: (Instant::now(), SystemTime::now()) })))
    }
}

/// How long an address is tried alone before the next one is tried as well.
const HEAD_START: Duration = Duration::from_millis(250);

/// Connects to the first address that answers. IPv4 and IPv6 take turns, so a network that
/// swallows one of them costs a moment, not the whole time limit.
fn dial(addrs: &[SocketAddr], limit: Option<Duration>) -> io::Result<TcpStream> {
    let start = Instant::now();
    let mut turn = [0, 1];
    let mut todo: Vec<(i32, SocketAddr)> = addrs
        .iter()
        .map(|a| {
            let n = &mut turn[usize::from(a.is_ipv4() != addrs[0].is_ipv4())];
            *n += 2;
            (*n, *a)
        })
        .collect();
    todo.sort();
    let (mut todo, mut open) = (todo.into_iter(), 0);
    let mut failed = io::Error::from(io::ErrorKind::TimedOut);
    let (tx, rx) = mpsc::channel();
    loop {
        let left = limit.map(|d| d.saturating_sub(start.elapsed()));
        if left != Some(Duration::ZERO) && let Some((_, addr)) = todo.next() {
            let tx = tx.clone();
            std::thread::spawn(move || tx.send(left.map_or_else(|| TcpStream::connect(addr), |d| TcpStream::connect_timeout(&addr, d))));
            open += 1;
        } else if open == 0 {
            return Err(failed);
        }
        match rx.recv_timeout(if todo.len() > 0 { HEAD_START } else { Duration::MAX }) {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(e)) => (failed, open) = (e, open - 1),
            Err(_) => {}
        }
    }
}

/// TLS that remembers its sessions, which makes the next handshake with a server shorter. ureq
/// starts from nothing for a request with time limits of its own, as ours have.
#[derive(Debug, Default)]
struct Tls(RustlsConnector);
impl<In: Transport> Connector<In> for Tls {
    type Out = <RustlsConnector as Connector<In>>::Out;
    fn connect(&self, d: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        // No request brings TLS settings of its own, so the client's always apply.
        let details = ConnectionDetails {
            request_level: false,
            uri: d.uri,
            addrs: d.addrs.clone(),
            config: d.config,
            resolver: d.resolver,
            now: d.now,
            timeout: d.timeout,
            current_time: d.current_time.clone(),
            run_connector: d.run_connector.clone(),
            register_shutdown: d.register_shutdown.clone(),
        };
        self.0.connect(&details, chained)
    }
}

/// Whether the kernel looks after silent connections here, see below.
pub const PROBED: bool = cfg!(any(target_os = "linux", target_os = "android", target_os = "macos"));

/// Have the kernel give up on a peer that is gone. After sleep or a Wi-Fi or VPN change nothing
/// arrives, not even a reset, so a request on such a connection looks like a model that thinks
/// forever. A live server's kernel answers the probes however long the model takes.
fn probe_when_silent(stream: &TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let set = |level, name, value: libc::c_int| {
            // SAFETY: a plain integer option on a socket we own; a refusal only means no probes.
            unsafe { libc::setsockopt(stream.as_raw_fd(), level, name, (&raw const value).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
        };
        set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
        // Probe after 15 s of silence, then every 5 s: dead after 30 s, for unanswered data too.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let opts = [(libc::TCP_KEEPIDLE, 15), (libc::TCP_KEEPINTVL, 5), (libc::TCP_KEEPCNT, 3), (libc::TCP_USER_TIMEOUT, 30_000)];
        #[cfg(target_os = "macos")]
        let opts = [(libc::TCP_KEEPALIVE, 15), (libc::TCP_KEEPINTVL, 5), (libc::TCP_KEEPCNT, 3), (0x80 /* TCP_RXT_CONNDROPTIME */, 30)];
        for (name, value) in opts {
            set(libc::IPPROTO_TCP, name, value);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    let _ = stream;
}

#[derive(Debug)]
struct Socket {
    stream: Arc<TcpStream>,
    buffers: LazyBuffers,
    /// The read and write timeouts in place, to set them only when they change.
    limits: (Option<Duration>, Option<Duration>),
    /// When it was opened, by the clock that stops while the machine sleeps and by the one that doesn't.
    born: (Instant, SystemTime),
}
impl Socket {
    fn limit(t: NextTimeout) -> Result<Option<Duration>, ureq::Error> {
        if t.after.is_zero() { Err(ureq::Error::Timeout(t.reason)) } else { Ok(t.not_zero().map(|d| *d)) }
    }
    /// A socket timeout in ureq's terms. On Unix `TimedOut` is another thing: the peer is gone.
    fn error(e: io::Error, reason: Timeout) -> ureq::Error {
        let expired = e.kind() == io::ErrorKind::WouldBlock || (cfg!(windows) && e.kind() == io::ErrorKind::TimedOut);
        if expired { ureq::Error::Timeout(reason) } else { e.into() }
    }
}
impl Transport for Socket {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = timeout.for_write();
        let limit = Self::limit(timeout)?;
        if limit != self.limits.1 {
            self.stream.set_write_timeout(limit)?;
            self.limits.1 = limit;
        }
        LINK.with_borrow(|l| l.as_ref().map_or(Ok(()), |l| l.attach(&self.stream)))?;
        (&*self.stream).write_all(&self.buffers.output()[..amount]).map_err(|e| Self::error(e, timeout.reason))
    }
    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = timeout.for_read();
        let limit = Self::limit(timeout)?;
        if limit != self.limits.0 {
            self.stream.set_read_timeout(limit)?;
            self.limits.0 = limit;
        }
        let n = loop {
            match (&*self.stream).read(self.buffers.input_append_buf()) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => break r.map_err(|e| Self::error(e, timeout.reason))?,
            }
        };
        self.buffers.input_appended(n);
        LINK.with_borrow(|l| {
            if let Some(l) = l {
                l.heard.store(l.born.elapsed().as_millis() as u64, Relaxed);
            }
        });
        Ok(n > 0)
    }
    /// Idle means no bytes waiting: data, an end or an error all rule out using it again. So does
    /// a sleep since it was opened, after which the other end is often gone without a word.
    fn is_open(&mut self) -> bool {
        let slept = self.born.1.elapsed().is_ok_and(|t| t > self.born.0.elapsed() + Duration::from_secs(5));
        !slept
            && self.stream.set_nonblocking(true).is_ok()
            && matches!((&*self.stream).read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
            && self.stream.set_nonblocking(false).is_ok()
    }
}

/// TLS roots: on Windows and macOS the OS store, so roots a company adds for TLS
/// inspection work. Elsewhere the bundled Mozilla roots: a static musl binary may run
/// where there's no system store at all (SSL_CERT_FILE isn't read either way).
pub fn tls() -> ureq::tls::TlsConfig {
    #[cfg(any(windows, target_os = "macos"))]
    let roots = ureq::tls::RootCerts::PlatformVerifier;
    #[cfg(not(any(windows, target_os = "macos")))]
    let roots = ureq::tls::RootCerts::WebPki;
    ureq::tls::TlsConfig::builder().root_certs(roots).build()
}

/// ALL_PROXY / HTTPS_PROXY / HTTP_PROXY (and lowercase) with NO_PROXY, as curl reads
/// them. SOCKS needs a ureq feature (and winapi) we don't build: such a proxy is skipped,
/// connecting directly as before.
pub fn env_proxy() -> Option<ureq::Proxy> {
    use ureq::ProxyProtocol;
    ureq::Proxy::try_from_env().filter(|p| matches!(p.protocol(), ProxyProtocol::Http | ProxyProtocol::Https))
}

fn is_loopback(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || h.to_ascii_lowercase().ends_with(".localhost") || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[derive(Debug)]
pub struct Response(http::Response<Body>);
impl Response {
    pub fn status(&self) -> u16 {
        self.0.status().as_u16()
    }
    pub fn get_url(&self) -> &http::Uri {
        self.0.get_uri()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.0.headers().get(name)?.to_str().ok()
    }
    pub fn content_type(&self) -> &str {
        self.header("content-type")
            .unwrap_or("text/plain")
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
    }
    pub fn into_reader(self) -> impl std::io::Read + Send + 'static {
        self.0.into_body().into_reader()
    }
    pub fn into_string(self) -> Result<String, ureq::Error> {
        self.0
            .into_body()
            .into_with_config()
            .limit(10 << 20)
            .read_to_string()
    }
}
#[derive(Debug)]
pub enum Error {
    Status(u16, Response),
    Transport(ureq::Error),
}
impl From<ureq::Error> for Error {
    fn from(e: ureq::Error) -> Self {
        Self::Transport(e)
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "{e}"),
            Self::Status(code, _) => write!(f, "HTTP {code}"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn loopback_skips_the_proxy() {
        assert!(super::is_loopback("localhost") && super::is_loopback("127.0.0.1") && super::is_loopback("[::1]") && super::is_loopback("app.localhost"));
        assert!(!super::is_loopback("example.com") && !super::is_loopback("10.0.0.1"));
        // A proxy that doesn't exist: loopback requests must not go through it.
        let c = super::Client::new(ureq::Agent::config_builder().proxy(ureq::Proxy::new("http://127.0.0.1:9").ok()).http_status_as_error(false).build());
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut s, _) = l.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = s.read(&mut b);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok");
        });
        assert_eq!(c.get(&url).call().unwrap().into_string().unwrap(), "ok");
    }

    #[test]
    #[ignore = "hits the network"]
    fn tls_with_the_platform_roots() {
        let r = crate::api::shared_http().get("https://www.google.com/generate_204").call().unwrap();
        assert_eq!(r.status(), 204);
    }

    #[test]
    fn cutting_a_link_ends_a_blocked_read() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 1024]);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhalf");
            // Silent from here on, until the client leaves.
            s.read(&mut [0; 1]).unwrap_or(0)
        });
        let link = std::sync::Arc::new(super::Link::default());
        let (hold, t) = (link.clone(), std::time::Instant::now());
        let client = std::thread::spawn(move || {
            hold.hold();
            let mut r = crate::api::shared_http().get(&url).call().unwrap().into_reader();
            std::io::copy(&mut r, &mut std::io::sink()).is_err()
        });
        while link.quiet() < std::time::Duration::from_millis(200) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        link.cut();
        assert!(client.join().unwrap(), "half an answer is an error");
        assert_eq!(server.join().unwrap(), 0, "the server sees the connection close");
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn requests_share_a_connection() {
        use std::io::{BufRead, Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // By name: where that means ::1 first, nobody listens there and the next address is tried.
        let url = format!("http://localhost:{}/", l.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            let mut s = std::io::BufReader::new(l.accept().unwrap().0);
            drop(l); // a second connection is refused
            for _ in 0..3 {
                let mut body = 0;
                loop {
                    let mut line = String::new();
                    s.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        body = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                s.read_exact(&mut vec![0; body]).unwrap();
                s.get_mut().write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n").unwrap();
            }
        });
        // As `Api` does it: warm up, then requests with a time limit of their own.
        let c = crate::api::shared_http();
        let limit = std::time::Duration::from_secs(5);
        for r in [c.head(&url).timeout(limit).call(), c.post(&url).headers_within(limit).send_string("{}"), c.post(&url).headers_within(limit).send_string("{}")] {
            let Err(super::Error::Status(404, r)) = r else { panic!("{r:?}") };
            assert_eq!(r.into_string().unwrap(), "");
        }
        server.join().unwrap();
    }

    #[test]
    fn a_connection_is_not_reused_after_a_sleep_or_an_end() {
        use std::time::{Duration, Instant, SystemTime};
        use ureq::unversioned::transport::{LazyBuffers, Transport};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = std::sync::Arc::new(std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap());
        let mut s = super::Socket { stream, buffers: LazyBuffers::new(64, 64), limits: (None, None), born: (Instant::now(), SystemTime::now()) };
        assert!(s.is_open());
        s.born.1 -= Duration::from_secs(60); // a minute that `Instant` didn't see
        assert!(!s.is_open());
        s.born.1 += Duration::from_secs(60);
        assert!(s.is_open());
        drop(l.accept().unwrap());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!s.is_open(), "the server closed it");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_dead_address_hardly_delays_the_next() {
        use std::net::{TcpListener, TcpStream};
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};
        let (dead, live) = (TcpListener::bind("127.0.0.1:0").unwrap(), TcpListener::bind("127.0.0.1:0").unwrap());
        let (a, b) = (dead.local_addr().unwrap(), live.local_addr().unwrap());
        // With its queue full the kernel answers nobody, like a network that swallows packets.
        assert_eq!(unsafe { libc::listen(dead.as_raw_fd(), 0) }, 0);
        let queue: Vec<_> = (0..4).map_while(|_| TcpStream::connect_timeout(&a, Duration::from_millis(100)).ok()).collect();
        assert!(queue.len() < 4);
        let t = Instant::now();
        assert_eq!(super::dial(&[a, b], None).unwrap().peer_addr().unwrap(), b);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert_eq!(super::dial(&[a], Some(Duration::from_millis(100))).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn silent_connections_are_probed() {
        use std::os::fd::AsRawFd;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        super::probe_when_silent(&s);
        let get = |level, name| {
            let (mut v, mut len) = (0 as libc::c_int, size_of::<libc::c_int>() as libc::socklen_t);
            assert_eq!(unsafe { libc::getsockopt(s.as_raw_fd(), level, name, (&raw mut v).cast(), &mut len) }, 0);
            v
        };
        assert_eq!(get(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 1);
        assert_eq!((get(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE), get(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT)), (15, 30_000));
    }

    #[test]
    fn silent_server_times_out_waiting_for_headers() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        // Accepts and reads, never answers: a dead pooled connection looks like this.
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(10));
            drop(s);
        });
        let t = std::time::Instant::now();
        let r = crate::api::shared_http().post(&url).headers_within(std::time::Duration::from_millis(300)).send_string("{}");
        assert!(matches!(r, Err(super::Error::Transport(ureq::Error::Timeout(_)))), "{r:?}");
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }
}

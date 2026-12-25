//! qrtx-relay: the iroh relay behind qrtx.
//!
//! It runs iroh's stock relay service, plus:
//! - a shared token (iroh's `Authorization: Bearer` / `?token=`), so that it
//!   carries qrtx traffic rather than anybody's iroh app;
//! - byte limits per session (one iroh endpoint, and qrtx makes a new one per
//!   run) and per client IP per UTC day.
//!
//! To count bytes, every client connection is spliced through to a loopback
//! listener where the relay service runs. The splice sends the connection's id
//! first, which the relay side turns into a request header for the access
//! check: that's where the iroh endpoint id becomes known, so session limits
//! hold across reconnects.
mod ledger;

use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::Full;
use hyper::{
    body::{Bytes, Incoming},
    service::Service,
};
use hyper_util::rt::TokioIo;
use iroh_relay::{
    KeyCache,
    server::{
        Access, AccessControl, ClientRequest, Metrics, QuicConfig, Server, ServerConfig,
        http_server::{
            BytesBody, Handlers, HyperError, HyperResult, RelayService, RelayServiceWithNotify,
        },
        streams::MaybeTlsStream,
    },
};
use n0_future::StreamExt;
use rustls::server::ResolvesServerCert;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Notify,
    time::timeout,
};
use tracing::{debug, info, warn};

use crate::ledger::{Charge, ConnInfo, Ledger, Limits, ip_key};

/// Set by us on every request the relay service sees; whatever a client sends
/// under this name is overwritten.
const CONN_HEADER: &str = "x-qrtx-relay-conn";
/// How long a connection gets to become a relay connection (TLS, HTTP upgrade).
const ESTABLISH_TIMEOUT: Duration = Duration::from_secs(30);
const ACME_TLS_ALPN: &[u8] = b"acme-tls/1";
const SPLICE_BUF: usize = 32 * 1024;

const INDEX: &str = "<!doctype html><title>qrtx relay</title>\
<p>An <a href=\"https://iroh.computer\">iroh</a> relay for <a href=\"https://qrtx.lol\">qrtx</a>.</p>\n";

/// iroh relay for qrtx: iroh's relay service with a shared token, plus byte
/// limits per session and per client IP.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Tokens clients must present; several can be given (comma-separated in
    /// the environment).
    #[arg(
        long = "token",
        env = "QRTX_RELAY_TOKENS",
        value_delimiter = ',',
        required = true
    )]
    tokens: Vec<String>,

    /// Bytes one session (iroh endpoint) may relay, both directions together.
    #[arg(long, env = "QRTX_RELAY_SESSION_LIMIT", default_value = "1GB", value_parser = ledger::parse_bytes)]
    session_limit: u64,

    /// Bytes one client IP (for IPv6, its /64) may relay per UTC day, both
    /// directions together.
    #[arg(long, env = "QRTX_RELAY_DAILY_LIMIT", default_value = "10GB", value_parser = ledger::parse_bytes)]
    daily_limit: u64,

    /// `acme`: a Let's Encrypt certificate for --hostname; `files`: --cert and
    /// --key; `none`: plain HTTP on --http only, for testing.
    #[arg(long, env = "QRTX_RELAY_TLS", value_enum, default_value_t = TlsMode::Acme)]
    tls: TlsMode,

    /// Hostname clients use; the certificate is for this name.
    #[arg(long, env = "QRTX_RELAY_HOSTNAME")]
    hostname: Option<String>,

    /// With --tls acme: only ask for a certificate once --hostname resolves
    /// to one of these addresses (avoids failed attempts while DNS is unset).
    #[arg(long, env = "QRTX_RELAY_PUBLIC_IP", value_delimiter = ',')]
    public_ip: Vec<IpAddr>,

    /// With --tls acme: use Let's Encrypt's staging environment.
    #[arg(long)]
    staging: bool,

    /// With --tls files: PEM certificate chain.
    #[arg(long, env = "QRTX_RELAY_CERT")]
    cert: Option<PathBuf>,

    /// With --tls files: PEM private key.
    #[arg(long, env = "QRTX_RELAY_KEY")]
    key: Option<PathBuf>,

    /// Where to keep the certificate and the usage counters.
    #[arg(
        long,
        env = "QRTX_RELAY_STATE_DIR",
        default_value = "/var/lib/qrtx-relay"
    )]
    state_dir: PathBuf,

    /// HTTPS (relay) address.
    #[arg(long, env = "QRTX_RELAY_HTTPS", default_value = "[::]:443")]
    https: SocketAddr,

    /// HTTP address: the captive portal check with TLS, everything with --tls none.
    #[arg(long, env = "QRTX_RELAY_HTTP", default_value = "[::]:80")]
    http: SocketAddr,

    /// UDP address for QUIC address discovery, or `off`.
    #[arg(long, env = "QRTX_RELAY_QUIC", default_value = "0.0.0.0:7842", value_parser = parse_optional_addr)]
    quic: OptionalAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TlsMode {
    Acme,
    Files,
    None,
}

/// An address, or `off`.
#[derive(Debug, Clone, Copy)]
struct OptionalAddr(Option<SocketAddr>);

fn parse_optional_addr(s: &str) -> Result<OptionalAddr, String> {
    match s {
        "off" | "" => Ok(OptionalAddr(None)),
        s => s
            .parse()
            .map(|a| OptionalAddr(Some(a)))
            .map_err(|e| format!("{e}")),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,iroh_relay=warn,tokio_rustls_acme=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    tokio::runtime::Runtime::new()?.block_on(run(args))
}

async fn run(args: Args) -> Result<()> {
    if args.tokens.iter().any(|t| t.is_empty()) {
        bail!("tokens must not be empty");
    }
    std::fs::create_dir_all(&args.state_dir)
        .with_context(|| format!("can't create {}", args.state_dir.display()))?;
    let usage_file = args.state_dir.join("usage.json");
    let limits = Limits {
        session: args.session_limit,
        daily: args.daily_limit,
    };
    let gate = Arc::new(Gate {
        tokens: args.tokens.clone(),
        ledger: Ledger::load(&usage_file, limits),
    });
    info!(
        "limits: {} per session, {} per IP per day",
        ledger::human(limits.session),
        ledger::human(limits.daily)
    );

    let tls = match args.tls {
        TlsMode::None => None,
        TlsMode::Files => {
            let (cert, key) = args
                .cert
                .as_deref()
                .zip(args.key.as_deref())
                .context("--tls files needs --cert and --key")?;
            Some(files_tls(cert, key)?)
        }
        TlsMode::Acme => {
            let hostname = args
                .hostname
                .clone()
                .context("--tls acme needs --hostname")?;
            Some(acme_tls(
                hostname,
                args.public_ip.clone(),
                args.state_dir.join("acme"),
                args.staging,
            ))
        }
    };

    let mut headers = HeaderMap::new();
    if tls.is_some() {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=63072000"),
        );
    }
    let service = RelayService::new(
        Handlers::default(),
        headers,
        None,
        KeyCache::new(4096),
        gate.clone(),
        Arc::new(Metrics::default()),
    );

    // the relay itself, reachable only through the splice
    let inner = TcpListener::bind("127.0.0.1:0").await?;
    let inner_addr = inner.local_addr()?;
    let acceptor = tls
        .as_ref()
        .map(|config| tokio_rustls::TlsAcceptor::from(config.clone()));
    tokio::spawn(serve_relay(inner, acceptor, service));

    let (public_addr, scheme) = match tls {
        Some(_) => (args.https, "https"),
        None => (args.http, "http"),
    };
    let public = TcpListener::bind(public_addr)
        .await
        .with_context(|| format!("can't listen on {public_addr}"))?;
    info!("relay on {scheme}://{}", public.local_addr()?);
    tokio::spawn(accept_clients(public, inner_addr, gate.clone()));

    let mut _quic = None;
    if let Some(config) = &tls {
        // the captive portal check has to be plain HTTP
        let http = TcpListener::bind(args.http)
            .await
            .with_context(|| format!("can't listen on {}", args.http))?;
        tokio::spawn(serve_http(http));
        if let OptionalAddr(Some(addr)) = args.quic {
            let mut quic = QuicConfig::new(addr);
            quic.server_config = Some((**config).clone());
            let mut server_config = ServerConfig::default();
            server_config.quic = Some(quic);
            _quic = Some(
                Server::spawn(server_config)
                    .await
                    .context("can't start QUIC address discovery")?,
            );
            info!("QUIC address discovery on {addr}");
        }
    }

    // keep the counters across restarts
    let saver = gate.clone();
    let path = usage_file.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            if let Err(err) = saver.ledger.save(&path) {
                warn!("can't save usage: {err:#}");
            }
        }
    });

    terminated().await;
    info!("shutting down");
    gate.ledger.save(&usage_file)?;
    Ok(())
}

async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        },
        Err(_) => {
            tokio::signal::ctrl_c().await.ok();
        }
    }
}

// ---------- access control ----------

#[derive(Debug)]
struct Gate {
    tokens: Vec<String>,
    ledger: Ledger,
}

impl AccessControl for Gate {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let deny = |reason: String| Access::Deny {
            reason: Some(reason),
        };
        if !req.auth_token().is_some_and(|t| self.tokens.contains(&t)) {
            return deny("this relay only serves qrtx".into());
        }
        let conn = req
            .headers()
            .get(CONN_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .and_then(|id| self.ledger.conn(id));
        let Some(conn) = conn else {
            warn!("relay connection without our connection header");
            return deny("internal error".into());
        };
        match self.ledger.admit(&conn, req.endpoint_id().to_string()) {
            Ok(()) => {
                debug!(ip = %conn.ip, endpoint = %req.endpoint_id().fmt_short(), "admitted");
                Access::Allow
            }
            Err(reason) => {
                info!(ip = %conn.ip, endpoint = %req.endpoint_id().fmt_short(), "denied: {reason}");
                deny(reason)
            }
        }
    }
}

// ---------- the splice: client <-> relay, counting ----------

async fn accept_clients(listener: TcpListener, inner: SocketAddr, gate: Arc<Gate>) {
    loop {
        let (client, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                warn!("accept failed: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let gate = gate.clone();
        tokio::spawn(async move {
            if let Err(err) = splice(client, peer, inner, &gate).await {
                debug!(%peer, "connection ended: {err:#}");
            }
        });
    }
}

async fn splice(client: TcpStream, peer: SocketAddr, inner: SocketAddr, gate: &Gate) -> Result<()> {
    client.set_nodelay(true)?;
    let (id, conn) = gate.ledger.open(ip_key(peer.ip()));
    let _close = scopeguard(|| gate.ledger.close(id));
    let mut upstream = TcpStream::connect(inner).await?;
    upstream.set_nodelay(true)?;
    upstream.write_all(&id.to_be_bytes()).await?;
    let (client_r, client_w) = client.into_split();
    let (up_r, up_w) = upstream.into_split();
    let res = tokio::try_join!(
        pump(client_r, up_w, gate, &conn),
        pump(up_r, client_w, gate, &conn)
    );
    if let Err(err) = &res
        && let Some(cut) = err.downcast_ref::<Cut>()
    {
        info!(ip = %conn.ip, "cut a connection: {}", cut.0);
    }
    res.map(|_| ())
}

/// A connection stopped because it ran out of budget.
#[derive(Debug)]
struct Cut(String);

impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Cut {}

async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    gate: &Gate,
    conn: &ConnInfo,
) -> Result<()> {
    let mut buf = vec![0u8; SPLICE_BUF];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            to.shutdown().await.ok();
            return Ok(());
        }
        if let Charge::Over(reason) = gate.ledger.charge(conn, n as u64) {
            return Err(Cut(reason).into());
        }
        to.write_all(&buf[..n]).await?;
    }
}

struct Guard<F: FnMut()>(F);

impl<F: FnMut()> Drop for Guard<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}

fn scopeguard<F: FnMut()>(f: F) -> Guard<F> {
    Guard(f)
}

// ---------- the relay side ----------

async fn serve_relay(
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    service: RelayService,
) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(err) => {
                warn!("inner accept failed: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (tls, service) = (tls.clone(), service.clone());
        tokio::spawn(async move {
            if let Err(err) = serve_one(stream, tls, service).await {
                debug!("relay connection: {err:#}");
            }
        });
    }
}

async fn serve_one(
    mut stream: TcpStream,
    tls: Option<tokio_rustls::TlsAcceptor>,
    service: RelayService,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let mut id = [0u8; 8];
    stream.read_exact(&mut id).await?;
    let conn = u64::from_be_bytes(id);
    let io = match tls {
        None => MaybeTlsStream::Plain(stream),
        Some(acceptor) => {
            let tls = timeout(ESTABLISH_TIMEOUT, acceptor.accept(stream))
                .await
                .context("TLS handshake timed out")??;
            if tls.get_ref().1.alpn_protocol() == Some(ACME_TLS_ALPN) {
                debug!("certificate validation request");
                return Ok(());
            }
            MaybeTlsStream::Tls(tls)
        }
    };
    let established = Arc::new(Notify::new());
    let front = Front {
        relay: RelayServiceWithNotify::new(service, established.clone()),
        conn,
    };
    let notified = established.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    let serve = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(io), front)
        .with_upgrades();
    tokio::pin!(serve);
    tokio::select! {
        res = &mut serve => return res.context("http"),
        _ = &mut notified => {}
        _ = tokio::time::sleep(ESTABLISH_TIMEOUT) => bail!("not a relay connection within {ESTABLISH_TIMEOUT:?}"),
    }
    // returns once the upgraded connection is handed over to the relay
    serve.await.context("http")
}

/// The relay service, plus the few plain pages a relay serves, tagging
/// requests with their connection.
#[derive(Clone)]
struct Front {
    relay: RelayServiceWithNotify,
    conn: u64,
}

impl Service<Request<Incoming>> for Front {
    type Response = Response<BytesBody>;
    type Error = HyperError;
    type Future = std::future::Ready<HyperResult<Response<BytesBody>>>;

    fn call(&self, mut req: Request<Incoming>) -> Self::Future {
        if let Some(res) = page(&req) {
            return std::future::ready(res);
        }
        req.headers_mut()
            .insert(CONN_HEADER, HeaderValue::from(self.conn));
        self.relay.call(req)
    }
}

fn body(content: &'static str) -> BytesBody {
    Box::new(Full::new(Bytes::from_static(content.as_bytes())))
}

fn page<B>(req: &Request<B>) -> Option<HyperResult<Response<BytesBody>>> {
    if req.method() != Method::GET {
        return None;
    }
    let res = Response::builder();
    let res = match req.uri().path() {
        // latency probes, also from browsers
        "/ping" => res
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .body(body("")),
        "/generate_204" => no_content(req),
        "/" | "/index.html" => res
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(body(INDEX)),
        "/robots.txt" => res.body(body("User-agent: *\nDisallow: /\n")),
        "/healthz" => res.body(body("ok\n")),
        _ => return None,
    };
    Some(res.map_err(|e| Box::new(e) as HyperError))
}

/// iroh's captive portal check: a 204 that echoes the challenge.
fn no_content<B>(req: &Request<B>) -> http::Result<Response<BytesBody>> {
    let mut res = Response::builder().status(StatusCode::NO_CONTENT);
    if let Some(challenge) = req.headers().get("X-Iroh-Challenge")
        && let Ok(challenge) = challenge.to_str()
        && !challenge.is_empty()
        && challenge.len() < 64
        && challenge
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        res = res.header("X-Iroh-Response", format!("response {challenge}"));
    }
    res.body(body(""))
}

/// Plain HTTP next to HTTPS: only the captive portal check.
async fn serve_http(listener: TcpListener) {
    #[derive(Clone)]
    struct Plain;
    impl Service<Request<Incoming>> for Plain {
        type Response = Response<BytesBody>;
        type Error = HyperError;
        type Future = std::future::Ready<HyperResult<Response<BytesBody>>>;
        fn call(&self, req: Request<Incoming>) -> Self::Future {
            let res = page(&req).unwrap_or_else(|| {
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(body("not found\n"))
                    .map_err(|e| Box::new(e) as HyperError)
            });
            std::future::ready(res)
        }
    }
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        tokio::spawn(async move {
            let serve = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), Plain);
            timeout(ESTABLISH_TIMEOUT, serve).await.ok();
        });
    }
}

// ---------- TLS ----------

fn server_config(resolver: Arc<dyn ResolvesServerCert>) -> Result<rustls::ServerConfig> {
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_cert_resolver(resolver);
    config.alpn_protocols = vec![b"http/1.1".to_vec(), ACME_TLS_ALPN.to_vec()];
    Ok(config)
}

fn files_tls(cert: &Path, key: &Path) -> Result<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    let chain = CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("can't read {}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("can't read {}", key.display()))?;
    let provider = rustls::crypto::ring::default_provider();
    let signing = provider.key_provider.load_private_key(key)?;
    let certified = Arc::new(rustls::sign::CertifiedKey::new(chain, signing));
    #[derive(Debug)]
    struct Fixed(Arc<rustls::sign::CertifiedKey>);
    impl ResolvesServerCert for Fixed {
        fn resolve(
            &self,
            _hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }
    Ok(Arc::new(server_config(Arc::new(Fixed(certified)))?))
}

/// A Let's Encrypt certificate for `hostname`, via TLS-ALPN-01 on our HTTPS
/// port. Without a cached one, we only start asking once DNS points here.
fn acme_tls(
    hostname: String,
    public_ips: Vec<IpAddr>,
    dir: PathBuf,
    staging: bool,
) -> Arc<rustls::ServerConfig> {
    let cached = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
    let mut state = tokio_rustls_acme::AcmeConfig::new([hostname.clone()])
        .cache(tokio_rustls_acme::caches::DirCache::new(dir))
        .directory_lets_encrypt(!staging)
        .state();
    let config = server_config(state.resolver()).expect("ring supports the default TLS versions");
    tokio::spawn(async move {
        if !cached && !public_ips.is_empty() {
            wait_for_dns(&hostname, &public_ips).await;
        }
        info!("getting a certificate for {hostname}");
        while let Some(event) = state.next().await {
            match event {
                Ok(ok) => info!("certificate: {ok:?}"),
                Err(err) => warn!("certificate: {err:?}"),
            }
        }
    });
    Arc::new(config)
}

async fn wait_for_dns(hostname: &str, ours: &[IpAddr]) {
    let mut last = None;
    loop {
        let found: Vec<IpAddr> = tokio::net::lookup_host((hostname, 443))
            .await
            .map(|addrs| addrs.map(|a| a.ip().to_canonical()).collect())
            .unwrap_or_default();
        if found.iter().any(|ip| ours.contains(ip)) {
            return;
        }
        if last.as_ref() != Some(&found) {
            info!(
                "waiting for {hostname} to point at {} (now: {})",
                ours.iter()
                    .map(|ip| ip.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                if found.is_empty() {
                    "nothing".to_owned()
                } else {
                    found
                        .iter()
                        .map(|ip| ip.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
            last = Some(found);
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

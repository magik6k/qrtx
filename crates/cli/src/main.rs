//! qrtx: like dumbpipe, but instead of copying a ticket between machines you
//! scan a QR code on each of them with a phone, and the phone introduces them.
mod transfer;

use std::{
    io::{IsTerminal, Write as _},
    net::{SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use iroh::{
    Endpoint, EndpointId, RelayMap, RelayMode, RelayUrl, Watcher as _,
    endpoint::{Connection, ConnectionError, RecvStream, SendStream, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use n0_future::StreamExt;
use qrtx_proto::files::human_bytes;
use qrtx_proto::pairing::{Host, Peer};
use qrtx_proto::relay::{self, RelayInfo, Relays};
use qrtx_proto::{
    ALPN_PAIR, ALPN_PIPE, DEFAULT_SITE, DeviceMsg, HANDSHAKE, PhoneMsg, Role, Ticket, decode_id,
    encode_id, endpoint_addr, read_msg, write_msg,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    sync::{mpsc, watch},
    time::timeout,
};
use tracing::{debug, warn};

/// How long the phone gets to send its secret after connecting.
const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the peer gets to show up once we've been paired.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(60);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a relay picked for the tunnel gets to let us in.
const SPOT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the qrtx relay gets to let us in before we go with n0's.
const QRTX_TIMEOUT: Duration = Duration::from_secs(5);

/// Pair this machine with another one by scanning QR codes with a phone.
///
/// Run qrtx on both machines. Each shows a QR code; open the camera on your
/// phone, scan one code (or open https://qrtx.lol and scan both), and the
/// phone tells the machines about each other. They then connect directly
/// (with NAT hole punching, falling back to a relay) over an end-to-end
/// encrypted iroh connection. The phone never sees the data.
///
/// Status and the QR code go to stderr, so stdout stays clean for data.
#[derive(Parser, Debug)]
#[command(name = "qrtx", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Site that serves the scanner page; this is what the QR code points at.
    #[arg(long, env = "QRTX_SITE", default_value = DEFAULT_SITE, global = true)]
    site: String,

    /// Name shown on the phone (defaults to the hostname).
    #[arg(long, env = "QRTX_NAME", global = true)]
    name: Option<String>,

    /// Connect straight to the machine showing this code (its URL or the
    /// `Q1…` text printed under it), no phone needed.
    #[arg(
        short,
        long,
        env = "QRTX_CONNECT",
        global = true,
        value_name = "TICKET"
    )]
    connect: Option<String>,

    /// Your own iroh relay, preferred for the tunnel: a host name, IP[:PORT]
    /// (plain HTTP, port 3340 by default) or URL, with `?token=T` if it needs one.
    #[arg(long, env = "QRTX_RELAY", global = true, value_name = "RELAY")]
    relay: Option<String>,

    /// Only use relays, never direct connections (for testing relays).
    #[arg(long, env = "QRTX_RELAY_ONLY", global = true, hide = true,
          value_parser = clap::builder::FalseyValueParser::new())]
    relay_only: bool,

    /// Increase log verbosity (-v, -vv).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// Forward stdin/stdout to the peer (the default).
    ///
    /// Pairs with another `pipe` (e.g. `tar c . | qrtx` and `qrtx | tar x`),
    /// or with `listen-tcp` to talk to the remote service directly.
    Pipe {
        /// Run as ssh's ProxyCommand (used by `qrtx ssh`).
        #[arg(long, hide = true)]
        ssh_proxy: bool,
    },
    /// Expose a local TCP service to the peer.
    ///
    /// Every connection the peer makes is forwarded to HOST, e.g.
    /// `--host localhost:22`. Pairs with `connect-tcp` or `pipe`.
    ListenTcp {
        /// Address of the service to expose, e.g. localhost:22
        #[arg(long)]
        host: String,
        /// Forward a single connection, then exit.
        #[arg(long)]
        once: bool,
    },
    /// Listen on a local TCP address and forward every connection to the peer.
    ///
    /// Pairs with `listen-tcp` on the other machine, e.g.
    /// `--addr 127.0.0.1:2222` then `ssh -p 2222 user@127.0.0.1`.
    ConnectTcp {
        /// Local address to listen on, e.g. 127.0.0.1:2222
        #[arg(long)]
        addr: String,
    },
    /// Send files, directories or text to the peer, which runs `qrtx recv`.
    ///
    /// The peer can also be a phone or a browser. A single file also works
    /// towards a plain `qrtx > FILE`. Sending a directory asks for confirmation
    /// first.
    Send {
        /// Files and directories to send, e.g. `*.jpg notes.txt photos/`.
        #[arg(required_unless_present = "text", value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// Send this text, which the other side shows instead of saving;
        /// `-` reads it from stdin.
        #[arg(short, long, allow_hyphen_values = true)]
        text: Option<String>,
        /// Don't ask before sending directories.
        #[arg(short, long)]
        yes: bool,
    },
    /// Receive files or text from the peer, which runs `qrtx send` (or is a
    /// phone or browser).
    ///
    /// Files land under DEST (default: the current directory); a single
    /// incoming file can be renamed with `qrtx recv NAME`, and a trailing `/`
    /// always means a directory. Each file is written to FILE.part and renamed
    /// once complete. A plain `qrtx < FILE` on the other side needs a file name here.
    ///
    /// Text goes to stdout, unless DEST is given.
    Recv {
        /// Where to save: a directory, or a file name for a single file.
        dest: Option<PathBuf>,
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
    },
    /// Let a machine running `qrtx ssh` into this machine's SSH server.
    ///
    /// Accepts a single SSH session, then exits. Same as
    /// `listen-tcp --once --host localhost:22`.
    Sshd {
        /// Address of the SSH server.
        #[arg(long, default_value = "localhost:22")]
        host: String,
    },
    /// SSH into a machine running `qrtx sshd`.
    ///
    /// Runs your `ssh` with qrtx as its ProxyCommand, so all ssh options work
    /// and the host key is still checked. The destination host name is only a
    /// label for known_hosts, e.g. `qrtx ssh me@myserver`.
    Ssh {
        /// Arguments for ssh, e.g. `me@myserver` or `-A me@myserver uptime`.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "SSH_ARGS"
        )]
        args: Vec<String>,
    },
}

impl Command {
    fn role(&self) -> Role {
        match self {
            Command::Pipe { .. } | Command::Ssh { .. } => Role::Pipe,
            Command::Send { .. } => Role::Send,
            Command::Recv { .. } => Role::Recv,
            Command::ListenTcp { .. } | Command::Sshd { .. } => Role::ListenTcp,
            Command::ConnectTcp { .. } => Role::ConnectTcp,
        }
    }

    fn detail(&self) -> String {
        match self {
            Command::Pipe { ssh_proxy: false } => "stdin/stdout".into(),
            Command::Pipe { ssh_proxy: true } | Command::Ssh { .. } => "ssh client".into(),
            Command::Send { .. } => "sends files".into(),
            Command::Recv { dest: None, .. } => "receives files here".into(),
            Command::Recv { dest: Some(d), .. } => format!("receives into {}", d.display()),
            Command::ListenTcp { host, once: false } => format!("serves {host}"),
            Command::ListenTcp { host, once: true } => format!("serves {host}, one connection"),
            Command::ConnectTcp { addr } => format!("listens on {addr}"),
            Command::Sshd { host } => format!("ssh server at {host}, one session"),
        }
    }
}

#[derive(Debug, Clone)]
enum TunnelStatus {
    Connected { direct: bool, relay: Option<String> },
    Failed(String),
}

#[derive(Debug)]
struct Device {
    host: Host,
    endpoint: Endpoint,
    /// The relays `endpoint` uses, as everyone spells them.
    relays: Vec<RelayInfo>,
    /// One the user asked for, preferred for the tunnel.
    custom: Option<RelayInfo>,
    relay_only: bool,
    peer_tx: mpsc::Sender<Peer>,
    status: watch::Sender<Option<TunnelStatus>>,
    tunnel_tx: mpsc::Sender<Connection>,
    /// Another endpoint of ours, waiting for the tunnel on another relay.
    spot: std::sync::Mutex<Option<Router>>,
    /// The relay the tunnel goes through right now, unless it's direct.
    relayed: Arc<std::sync::Mutex<Option<String>>>,
}

impl Device {
    fn report(&self, status: TunnelStatus) {
        self.status.send_replace(Some(status));
    }

    fn home(&self) -> Option<RelayUrl> {
        self.endpoint.addr().relay_urls().next().cloned()
    }

    /// For whoever pairs us.
    fn relay_report(&self) -> Relays {
        relay::report(
            &self.endpoint,
            self.home().as_ref(),
            &self.relays,
            self.custom.as_ref(),
            true,
            true,
        )
    }

    fn info(&self, url: &RelayUrl) -> RelayInfo {
        self.relays
            .iter()
            .find(|r| relay::same_relay(&r.url, url.as_str()))
            .cloned()
            .unwrap_or_else(|| RelayInfo::new(url))
    }

    fn dial_urls(&self) -> Vec<RelayUrl> {
        self.relays
            .iter()
            .filter_map(|r| r.relay_url().ok())
            .collect()
    }

    /// Where to wait for the tunnel: on our endpoint if `via` is its home
    /// relay (or unset), else on a new endpoint on `via`. Falls back to the
    /// former if `via` doesn't let us in.
    async fn open_spot(
        self: &Arc<Self>,
        via: Option<RelayInfo>,
    ) -> (EndpointId, Option<RelayInfo>) {
        let home = self.home();
        let at_home = (self.endpoint.id(), home.as_ref().map(|h| self.info(h)));
        let Some(via) = via else { return at_home };
        if home
            .as_ref()
            .is_some_and(|h| relay::same_relay(h.as_str(), &via.url))
        {
            return at_home;
        }
        match bind_on(&via, self.relay_only, SPOT_TIMEOUT).await {
            Ok(spot) => {
                debug!(
                    "waiting for the tunnel on {} as [{}]",
                    via.host(),
                    spot.id().fmt_short()
                );
                let id = spot.id();
                let router = Router::builder(spot)
                    .accept(ALPN_PIPE, PipeProtocol(self.clone()))
                    .spawn();
                *self.spot.lock().unwrap() = Some(router);
                (id, Some(RelayInfo { ms: None, ..via }))
            }
            Err(err) => {
                status(format_args!(
                    "can't use relay {}: {err:#}; staying on {}",
                    via.host(),
                    at_home
                        .1
                        .as_ref()
                        .map_or("our home relay".into(), |r| r.host())
                ));
                at_home
            }
        }
    }

    async fn close_spot(&self) {
        let spot = self.spot.lock().unwrap().take();
        if let Some(router) = spot {
            timeout(Duration::from_secs(3), router.shutdown())
                .await
                .ok();
        }
    }

    async fn handle_pair(self: &Arc<Self>, conn: Connection) -> Result<()> {
        let phone = conn.remote_id();
        let (mut send, mut recv) = conn.accept_bi().await?;
        let result = self.pair_session(phone, &mut send, &mut recv).await;
        if let Err(err) = &result {
            let msg = DeviceMsg::Error {
                message: format!("{err:#}"),
            };
            write_msg(&mut send, &msg).await.ok();
        }
        send.finish().ok();
        // let the phone read our last message and hang up first
        timeout(Duration::from_secs(5), conn.closed()).await.ok();
        result
    }

    async fn pair_session(
        self: &Arc<Self>,
        phone: EndpointId,
        send: &mut SendStream,
        recv: &mut RecvStream,
    ) -> Result<()> {
        timeout(
            AUTH_TIMEOUT,
            self.host.welcome(send, recv, || self.relay_report()),
        )
        .await
        .context("timed out waiting for the phone")?
        .inspect_err(|err| warn!(%phone, "refused a pairing attempt: {err:#}"))?;
        status(format_args!(
            "[{}] connected, waiting to be paired…",
            phone.fmt_short()
        ));
        let Some(peer) = self.host.meet(recv).await? else {
            status(format_args!(
                "[{}] went away, still waiting to be scanned",
                phone.fmt_short()
            ));
            return Ok(());
        };
        let at = match peer.dial {
            true => None,
            false => Some(self.open_spot(peer.via.clone()).await),
        };
        Host::ready(send, at).await?;
        self.peer_tx.send(peer).await.ok();

        let mut rx = self.status.subscribe();
        let status = timeout(
            TUNNEL_TIMEOUT + Duration::from_secs(30),
            rx.wait_for(Option::is_some),
        )
        .await
        .context("timed out setting up the tunnel")??
        .clone();
        match status {
            Some(TunnelStatus::Connected { direct, relay }) => {
                write_msg(send, &DeviceMsg::Connected { direct, relay }).await
            }
            Some(TunnelStatus::Failed(message)) => bail!(message),
            None => unreachable!(),
        }
    }
}

#[derive(Debug, Clone)]
struct PairProtocol(Arc<Device>);

impl ProtocolHandler for PairProtocol {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if let Err(err) = self.0.handle_pair(conn).await {
            debug!("pairing session failed: {err:#}");
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct PipeProtocol(Arc<Device>);

impl ProtocolHandler for PipeProtocol {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote = conn.remote_id();
        if self.0.host.admits(remote) {
            self.0.tunnel_tx.send(conn).await.ok();
        } else {
            warn!(%remote, "rejecting tunnel from an endpoint we were not paired with");
            conn.close(1u32.into(), b"not paired");
        }
        Ok(())
    }
}

/// Set once ssh owns the terminal: our status lines would garble its session.
static QUIET: AtomicBool = AtomicBool::new(false);

fn status(msg: std::fmt::Arguments) {
    if !QUIET.load(Ordering::Relaxed) {
        // clear a progress line that may be on screen
        let clear = if std::io::stderr().is_terminal() {
            "\r\x1b[2K"
        } else {
            ""
        };
        eprintln!("{clear}qrtx: {msg}");
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn part_path(file: &Path) -> PathBuf {
    let mut part = file.as_os_str().to_owned();
    part.push(".part");
    part.into()
}

/// Counts the bytes read from or written to the wrapped stream.
struct Counted<T> {
    inner: T,
    count: Arc<AtomicU64>,
}

impl<T> Counted<T> {
    fn new(inner: T, count: Arc<AtomicU64>) -> Self {
        Self { inner, count }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Counted<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        res
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counted<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &res {
            self.count.fetch_add(*n as u64, Ordering::Relaxed);
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A one-line progress display on stderr (only when it's a terminal), plus a
/// summary line at the end.
struct Progress {
    count: Arc<AtomicU64>,
    done_verb: &'static str,
    name: String,
    started: std::time::Instant,
    ticker: Option<tokio::task::JoinHandle<()>>,
}

impl Progress {
    fn start(
        verb: &'static str,
        done_verb: &'static str,
        name: String,
        total: Option<u64>,
    ) -> Self {
        let count = Arc::new(AtomicU64::new(0));
        let started = std::time::Instant::now();
        let ticker = std::io::stderr().is_terminal().then(|| {
            let (count, name) = (count.clone(), name.clone());
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(250));
                loop {
                    tick.tick().await;
                    if QUIET.load(Ordering::Relaxed) {
                        continue;
                    }
                    let n = count.load(Ordering::Relaxed);
                    let rate = n as f64 / started.elapsed().as_secs_f64().max(0.001);
                    let amount = match total {
                        Some(total) if total > 0 => format!(
                            "{:>3}%  {} / {}",
                            n * 100 / total,
                            human_bytes(n),
                            human_bytes(total)
                        ),
                        _ => human_bytes(n),
                    };
                    eprint!(
                        "\r\x1b[2Kqrtx: {verb} {name}  {amount}  {}/s",
                        human_bytes(rate as u64)
                    );
                }
            })
        });
        Self {
            count,
            done_verb,
            name,
            started,
            ticker,
        }
    }

    fn counter(&self) -> Arc<AtomicU64> {
        self.count.clone()
    }

    fn finish(self) {
        if let Some(ticker) = &self.ticker {
            ticker.abort();
        }
        let n = self.count.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64();
        status(format_args!(
            "{} {} ({} in {:.1}s, {}/s)",
            self.done_verb,
            self.name,
            human_bytes(n),
            secs,
            human_bytes((n as f64 / secs.max(0.001)) as u64)
        ));
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some(ticker) = self.ticker.take() {
            ticker.abort();
        }
    }
}

fn main() -> Result<()> {
    // everything after `ssh` belongs to ssh, even flags qrtx also has (like -v)
    let argv: Vec<String> = std::env::args().collect();
    let (ours, ssh_args) = split_ssh_args(&argv);
    let cli = Cli::parse_from(ours);
    if let Some(Command::Ssh { args }) = &cli.command {
        return exec_ssh(&cli, ssh_args.unwrap_or_else(|| args.clone()));
    }
    let filter = match cli.verbose {
        // iroh's network probing warns about things users can't act on, and
        // its relay client about throttling as if they ran the relay
        0 => "warn,iroh::net_report=error,portmapper=error,iroh::socket::transports::relay=error",
        1 => "info,qrtx=debug",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| filter.into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let rt = tokio::runtime::Runtime::new()?;
    let res = rt.block_on(run(cli));
    // stdin is read on a blocking thread that can't be cancelled; don't wait for it
    match res {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            eprintln!("qrtx: error: {err:#}");
            std::process::exit(1)
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let command = cli
        .command
        .clone()
        .unwrap_or(Command::Pipe { ssh_proxy: false });
    let role = command.role();
    let mut detail = command.detail();
    let original = command.clone();
    let command = match command {
        Command::Sshd { host } => Command::ListenTcp { host, once: true },
        other => other,
    };

    // fail early on bad local addresses and files, before anybody scans anything
    let mut tcp_listener = None;
    let mut tcp_target = Vec::new();
    let mut job = None;
    let mut needs_peer = None;
    match &command {
        Command::Pipe { .. } => {}
        Command::Send { paths, text, yes } => {
            let text = text.as_deref().map(snippet).transpose()?;
            let out = transfer::Outgoing::scan(text, paths)?;
            if out.skipped > 0 {
                status(format_args!(
                    "skipping {} symlink(s) or special file(s) inside the directories",
                    out.skipped
                ));
            }
            if out.has_dirs()
                && !yes
                && !transfer::confirm(&format!("send {}?", out.manifest.summary()))?
            {
                bail!("cancelled");
            }
            detail = format!("sends {}", out.manifest.summary());
            if out.single().is_none() {
                needs_peer = Some((
                    Role::Recv,
                    "this sends several files or a directory; run `qrtx recv` on the other side"
                        .to_owned(),
                ));
            }
            job = Some(FileJob::Send(out));
        }
        Command::Recv { dest, force } => {
            let names_needed = match dest {
                // a file name: single file, from anyone
                Some(d) if !d.is_dir() && !d.to_string_lossy().ends_with('/') => {
                    anyhow::ensure!(
                        *force || !d.exists(),
                        "{} already exists (use --force to overwrite)",
                        d.display()
                    );
                    let part = part_path(d);
                    std::fs::File::create(&part)
                        .with_context(|| format!("can't write {}", part.display()))?;
                    std::fs::remove_file(&part).ok();
                    false
                }
                _ => true,
            };
            if names_needed {
                // a directory: the sender has to tell us the names
                let dir = dest.clone().unwrap_or_else(|| PathBuf::from("."));
                if dir.exists() {
                    let probe = dir.join(".qrtx-write-test.part");
                    std::fs::File::create(&probe)
                        .with_context(|| format!("can't write to {}", dir.display()))?;
                    std::fs::remove_file(&probe).ok();
                }
                needs_peer = Some((
                    Role::Send,
                    "the other side is a plain pipe; give `qrtx recv` a file name".to_owned(),
                ));
            }
            job = Some(FileJob::Recv {
                dest: dest.clone(),
                force: *force,
            });
        }
        Command::ListenTcp { host, .. } => {
            tcp_target = host
                .to_socket_addrs()
                .with_context(|| format!("invalid --host {host}"))?
                .collect();
            let probe = timeout(
                Duration::from_secs(2),
                tokio::net::TcpStream::connect(tcp_target.as_slice()),
            );
            if !matches!(probe.await, Ok(Ok(_))) {
                status(format_args!(
                    "warning: nothing seems to be listening on {host} right now"
                ));
            }
        }
        Command::ConnectTcp { addr } => {
            let addrs: Vec<SocketAddr> = addr
                .to_socket_addrs()
                .with_context(|| format!("invalid --addr {addr}"))?
                .collect();
            tcp_listener = Some(
                TcpListener::bind(addrs.as_slice())
                    .await
                    .with_context(|| format!("can't listen on {addr}"))?,
            );
        }
        Command::Sshd { .. } | Command::Ssh { .. } => unreachable!("handled above"),
    }

    let custom = cli
        .relay
        .as_deref()
        .filter(|r| !r.is_empty())
        .map(|r| RelayInfo::custom(r, None))
        .transpose()
        .context("invalid --relay")?;
    let (endpoint, relays) = bind_endpoint(cli.relay_only).await?;
    let (peer_tx, mut peer_rx) = mpsc::channel(1);
    let (tunnel_tx, mut tunnel_rx) = mpsc::channel(4);
    let name = cli
        .name
        .clone()
        .unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned());
    let device = Arc::new(Device {
        host: Host::new(endpoint.id(), role, name, detail, needs_peer),
        endpoint: endpoint.clone(),
        relays,
        custom,
        relay_only: cli.relay_only,
        peer_tx,
        status: watch::Sender::new(None),
        tunnel_tx,
        spot: Default::default(),
        relayed: Default::default(),
    });
    let router = Router::builder(endpoint.clone())
        .accept(ALPN_PAIR, PairProtocol(device.clone()))
        .accept(ALPN_PIPE, PipeProtocol(device.clone()))
        .spawn();

    if timeout(ONLINE_TIMEOUT, endpoint.online()).await.is_err() {
        status(format_args!(
            "warning: could not reach a relay server; pairing may not work"
        ));
    }
    let peer = if let Some(target) = &cli.connect {
        let target: Ticket = target.parse().context("invalid --connect ticket")?;
        match pair_directly(&device, &target).await {
            Ok(peer) => peer,
            Err(err) => {
                // iroh complains if we just drop everything
                device.close_spot().await;
                timeout(Duration::from_secs(3), router.shutdown())
                    .await
                    .ok();
                return Err(err);
            }
        }
    } else {
        let relay = endpoint.addr().relay_urls().next().cloned();
        let ticket = device.host.ticket(relay);
        let hints = connect_hints(&original, &ticket.payload(), &cli.site, &device.host.name);
        print_qr(&ticket.to_url(&cli.site), &device.host, &hints);
        tokio::select! {
            peer = peer_rx.recv() => peer.context("pairing channel closed")?,
            _ = terminated() => {
                router.shutdown().await.ok();
                return Ok(());
            }
        }
    };
    status(format_args!(
        "paired with {} ({}), connecting…",
        peer.label(),
        peer.role
    ));

    let job = job.as_ref();
    let res = if peer.dial {
        run_dialer(&device, &peer, &command, job, tcp_listener).await
    } else {
        run_acceptor(&device, &peer, &command, job, &mut tunnel_rx, tcp_target).await
    };
    if let Err(err) = &res {
        let relayed = device.relayed.lock().unwrap().clone();
        if let Some(host) = relayed {
            let limits = match relay::is_qrtx(&host) {
                true => format!(
                    " (it carries {}; --relay picks your own)",
                    relay::QRTX_RELAY_LIMITS
                ),
                false => String::new(),
            };
            status(format_args!(
                "the tunnel went through relay {host}, which may have cut it off{limits}"
            ));
        }
        device.report(TunnelStatus::Failed(format!(
            "{}: {err:#}",
            device.host.name
        )));
        // give the pair session a moment to tell the phone
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    device.close_spot().await;
    timeout(Duration::from_secs(3), router.shutdown())
        .await
        .ok();
    res
}

/// Our endpoint, on the qrtx relay alone: n0's relays are shared by everyone
/// and throttle relayed traffic after the first MB or so. With n0's (and the
/// qrtx relay, should it come round) if it won't have us. Also the relays it
/// knows, as we tell others about them.
async fn bind_endpoint(relay_only: bool) -> Result<(Endpoint, Vec<RelayInfo>)> {
    let mut with_qrtx = true;
    if let Some(qrtx) = RelayInfo::qrtx() {
        match bind_on(&qrtx, relay_only, QRTX_TIMEOUT).await {
            Ok(endpoint) => return Ok((endpoint, vec![qrtx])),
            Err(err) => {
                // refused, it won't have us later either
                with_qrtx = !err
                    .downcast_ref::<relay::NotIn>()
                    .is_some_and(|e| e.refused);
                status(format_args!(
                    "can't use the qrtx relay ({err:#}); going with n0's, which are slow for \
                     big transfers (--relay picks your own)"
                ));
            }
        }
    }
    let (map, relays) = our_relays(with_qrtx)?;
    let mut builder = Endpoint::builder(presets::N0).relay_mode(RelayMode::Custom(map));
    if relay_only {
        builder = builder.clear_ip_transports();
    }
    let endpoint = builder.bind().await?;
    watch_denials(&endpoint);
    Ok((endpoint, relays))
}

/// n0's relays, and the qrtx relay `with_qrtx`.
fn our_relays(with_qrtx: bool) -> Result<(RelayMap, Vec<RelayInfo>)> {
    let map = iroh::defaults::prod::default_relay_map();
    let mut relays: Vec<RelayInfo> = map
        .urls::<Vec<RelayUrl>>()
        .iter()
        .map(RelayInfo::new)
        .collect();
    if let Some(qrtx) = RelayInfo::qrtx().filter(|_| with_qrtx) {
        map.insert(qrtx.relay_url()?, Arc::new(qrtx.config()?));
        relays.push(qrtx);
    }
    Ok((map, relays))
}

/// An endpoint whose only relay is `via`, once that lets it in (within `wait`).
async fn bind_on(via: &RelayInfo, relay_only: bool, wait: Duration) -> Result<Endpoint> {
    let mut builder =
        Endpoint::builder(presets::N0).relay_mode(RelayMode::Custom(RelayMap::from(via.config()?)));
    if relay_only {
        builder = builder.clear_ip_transports();
    }
    let endpoint = builder.bind().await?;
    if let Err(why) = relay::admitted(&endpoint, wait).await {
        endpoint.close().await;
        return Err(why.into());
    }
    watch_denials(&endpoint);
    Ok(endpoint)
}

/// Say so when a relay turns us away, e.g. once we've used up what it allows.
fn watch_denials(endpoint: &Endpoint) {
    let mut statuses = endpoint.home_relay_status().stream();
    tokio::spawn(async move {
        let mut said = std::collections::HashSet::new();
        while let Some(list) = statuses.next().await {
            for s in &list {
                if let Some(reason) = s.auth_denied_reason()
                    && said.insert(reason.to_owned())
                {
                    let host = RelayInfo::new(s.url()).host();
                    status(format_args!("relay {host} refused us: {reason}"));
                }
            }
        }
    });
}

async fn dial(endpoint: &Endpoint, ours: &[RelayUrl], peer: &Peer) -> Result<Connection> {
    let relay = peer
        .relay
        .as_ref()
        .map(|r| relay::dial_url(r, ours))
        .transpose()?;
    let addr = endpoint_addr(peer.id, relay);
    let mut last_err = anyhow!("no attempts made");
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match timeout(
            Duration::from_secs(15),
            endpoint.connect(addr.clone(), ALPN_PIPE),
        )
        .await
        {
            Ok(Ok(conn)) => return Ok(conn),
            Ok(Err(err)) => last_err = anyhow!(err),
            Err(_) => last_err = anyhow!("timed out"),
        }
        debug!("dial attempt {attempt} failed: {last_err:#}");
    }
    Err(last_err.context(format!("could not connect to {}", peer.label())))
}

/// The relay a tunnel goes through when it's not direct.
fn tunnel_relay(conn: &Connection) -> Option<String> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected() && !p.is_ip())
        .and_then(|p| match p.remote_addr() {
            iroh::TransportAddr::Relay(url) => Some(RelayInfo::new(url).host()),
            _ => None,
        })
}

fn tunnel_up(device: &Device, peer: &Peer, conn: &Connection) {
    let direct = is_direct(conn);
    let relay = tunnel_relay(conn);
    device.report(TunnelStatus::Connected {
        direct,
        relay: relay.clone(),
    });
    status(format_args!(
        "tunnel to {} is up ({})",
        peer.label(),
        if direct {
            "direct".to_owned()
        } else {
            format!(
                "via relay {}, trying to go direct",
                relay.as_deref().unwrap_or("?")
            )
        }
    ));
    *device.relayed.lock().unwrap() = relay.filter(|_| !direct);
    let (conn, relayed) = (conn.clone(), device.relayed.clone());
    tokio::spawn(async move {
        let mut was_direct = direct;
        let mut paths = conn.paths_stream();
        while let Some(list) = paths.next().await {
            let direct = list.iter().any(|p| p.is_selected() && p.is_ip());
            if !direct && let Some(relay) = tunnel_relay(&conn) {
                *relayed.lock().unwrap() = Some(relay);
            }
            if direct {
                *relayed.lock().unwrap() = None;
            }
            if direct != was_direct {
                status(format_args!(
                    "{}",
                    if direct {
                        "now connected directly"
                    } else {
                        "fell back to relay"
                    }
                ));
                was_direct = direct;
            }
        }
    });
}

fn is_direct(conn: &Connection) -> bool {
    conn.paths().iter().any(|p| p.is_selected() && p.is_ip())
}

async fn run_dialer(
    device: &Device,
    peer: &Peer,
    command: &Command,
    job: Option<&FileJob>,
    tcp_listener: Option<TcpListener>,
) -> Result<()> {
    let endpoint = &device.endpoint;
    let ours = device.dial_urls();
    let conn = dial(endpoint, &ours, peer).await?;
    tunnel_up(device, peer, &conn);
    match command {
        Command::Pipe { .. } | Command::Send { .. } | Command::Recv { .. } => {
            if matches!(command, Command::Pipe { ssh_proxy: true }) {
                status(format_args!("starting ssh"));
                QUIET.store(true, Ordering::Relaxed);
            }
            let (mut send, recv) = conn.open_bi().await?;
            send.write_all(&HANDSHAKE).await?;
            forward_pipe(&conn, send, recv, peer.role, job).await?;
            close(&conn);
            Ok(())
        }
        Command::ConnectTcp { addr } => {
            let listener = tcp_listener.expect("bound at startup");
            status(format_args!(
                "forwarding connections to {addr} → {}",
                peer.label()
            ));
            let conn = Arc::new(tokio::sync::Mutex::new(conn));
            loop {
                let (tcp, from) = tokio::select! {
                    next = listener.accept() => next?,
                    _ = terminated() => break,
                };
                debug!(%from, "accepted tcp connection");
                let (conn, endpoint, peer) = (conn.clone(), endpoint.clone(), peer.clone());
                let ours = ours.clone();
                tokio::spawn(async move {
                    let res = async {
                        let conn = {
                            let mut conn = conn.lock().await;
                            if conn.close_reason().is_some() {
                                status(format_args!(
                                    "tunnel was closed, reconnecting to {}",
                                    peer.label()
                                ));
                                *conn = dial(&endpoint, &ours, &peer).await?;
                            }
                            conn.clone()
                        };
                        let (mut send, recv) = conn.open_bi().await?;
                        send.write_all(&HANDSHAKE).await?;
                        let (tcp_r, tcp_w) = tcp.into_split();
                        forward_bidi(tcp_r, tcp_w, recv, send).await
                    };
                    if let Err(err) = res.await {
                        warn!(%from, "forwarding failed: {err:#}");
                    }
                });
            }
            conn.lock().await.close(0u32.into(), b"bye");
            Ok(())
        }
        _ => unreachable!("{command:?} never dials"),
    }
}

async fn run_acceptor(
    device: &Device,
    peer: &Peer,
    command: &Command,
    job: Option<&FileJob>,
    tunnel_rx: &mut mpsc::Receiver<Connection>,
    tcp_target: Vec<SocketAddr>,
) -> Result<()> {
    let conn = timeout(TUNNEL_TIMEOUT, tunnel_rx.recv())
        .await
        .map_err(|_| anyhow!("{} never connected", peer.label()))?
        .context("tunnel channel closed")?;
    tunnel_up(device, peer, &conn);
    match command {
        Command::Pipe { .. } | Command::Send { .. } | Command::Recv { .. } => {
            let (send, mut recv) = conn.accept_bi().await?;
            read_handshake(&mut recv).await?;
            forward_pipe(&conn, send, recv, peer.role, job).await?;
            close(&conn);
            Ok(())
        }
        Command::ListenTcp { host, once: true } => {
            status(format_args!(
                "forwarding one connection from {} → {host}",
                peer.label()
            ));
            let (send, mut recv) = conn.accept_bi().await?;
            read_handshake(&mut recv).await?;
            let tcp = tokio::net::TcpStream::connect(tcp_target.as_slice())
                .await
                .with_context(|| format!("can't connect to {host}"))?;
            let (tcp_r, tcp_w) = tcp.into_split();
            tokio::select! {
                res = forward_bidi(tcp_r, tcp_w, recv, send) => match res {
                    Ok(()) => {}
                    // the peer hung up (e.g. ssh exited and stopped its proxy)
                    Err(_) if conn.close_reason().as_ref().is_some_and(is_clean_close) => {}
                    Err(err) => return Err(err),
                },
                _ = terminated() => {}
            }
            status(format_args!("connection closed, exiting"));
            close(&conn);
            Ok(())
        }
        Command::ListenTcp { host, once: false } => {
            status(format_args!(
                "forwarding connections from {} → {host}",
                peer.label()
            ));
            let target = Arc::new(tcp_target);
            let mut next = Some(conn);
            loop {
                if let Some(conn) = next.take() {
                    tokio::spawn(serve_tcp(conn, target.clone()));
                }
                tokio::select! {
                    conn = tunnel_rx.recv() => {
                        let Some(conn) = conn else { break };
                        debug!("peer reconnected");
                        next = Some(conn);
                    }
                    _ = terminated() => break,
                }
            }
            Ok(())
        }
        _ => unreachable!("{command:?} always dials"),
    }
}

/// Forward every stream the peer opens on `conn` to a fresh TCP connection.
async fn serve_tcp(conn: Connection, target: Arc<Vec<SocketAddr>>) {
    loop {
        let (send, mut recv) = match conn.accept_bi().await {
            Ok(streams) => streams,
            Err(err) => {
                if !is_clean_close(&err) {
                    status(format_args!("tunnel closed: {err}"));
                }
                return;
            }
        };
        let target = target.clone();
        tokio::spawn(async move {
            let res = async {
                read_handshake(&mut recv).await?;
                let tcp = tokio::net::TcpStream::connect(target.as_slice())
                    .await
                    .with_context(|| format!("can't connect to {target:?}"))?;
                let (tcp_r, tcp_w) = tcp.into_split();
                forward_bidi(tcp_r, tcp_w, recv, send).await
            };
            if let Err(err) = res.await {
                warn!("forwarding failed: {err:#}");
            }
        });
    }
}

async fn read_handshake(recv: &mut RecvStream) -> Result<()> {
    let mut buf = [0u8; HANDSHAKE.len()];
    recv.read_exact(&mut buf).await?;
    anyhow::ensure!(buf == HANDSHAKE, "invalid handshake");
    Ok(())
}

fn is_clean_close(err: &ConnectionError) -> bool {
    match err {
        ConnectionError::ApplicationClosed(close) => close.error_code == 0u32.into(),
        ConnectionError::LocallyClosed => true,
        _ => false,
    }
}

fn close(conn: &Connection) {
    conn.close(0u32.into(), b"done");
}

/// Copy both directions until both are done; on error, tear both down.
async fn forward_bidi(
    mut local_r: impl AsyncRead + Unpin,
    mut local_w: impl AsyncWrite + Unpin,
    mut recv: RecvStream,
    mut send: SendStream,
) -> Result<()> {
    let up = async {
        tokio::io::copy(&mut local_r, &mut send).await?;
        send.finish()?;
        anyhow::Ok(())
    };
    let down = async {
        tokio::io::copy(&mut recv, &mut local_w).await?;
        local_w.shutdown().await?;
        anyhow::Ok(())
    };
    let res = tokio::try_join!(up, down);
    if res.is_err() {
        send.reset(0u32.into()).ok();
        recv.stop(0u32.into()).ok();
    }
    res.map(|_| ())
}

/// The argument of `send --text`.
fn snippet(arg: &str) -> Result<Vec<u8>> {
    let text = if arg == "-" {
        if std::io::stdin().is_terminal() {
            status(format_args!("type or paste the text, then press Ctrl-D"));
        }
        let mut text = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut text)?;
        text
    } else {
        arg.as_bytes().to_vec()
    };
    anyhow::ensure!(!text.is_empty(), "the text to send is empty");
    Ok(text)
}

/// What `send`/`recv` work on, prepared before the QR code is shown.
#[derive(Debug)]
enum FileJob {
    Send(transfer::Outgoing),
    Recv { dest: Option<PathBuf>, force: bool },
}

/// Pipe-shaped modes: stdin/stdout, or files for `send`/`recv`. Between a
/// sender and a receiver (computer or phone) files go in the framed format;
/// towards a plain pipe a single file goes raw.
async fn forward_pipe(
    conn: &Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    peer_role: Role,
    job: Option<&FileJob>,
) -> Result<()> {
    if let Some(FileJob::Send(out)) = job
        && out.manifest.total_bytes() > relay::QRTX_RELAY_SESSION_BYTES
        && tunnel_relay(conn).is_some_and(|r| relay::is_qrtx(&r))
        && !is_direct(conn)
    {
        status(format_args!(
            "this is more than the qrtx relay carries ({}): it only finishes if the \
             connection goes direct; --relay picks your own",
            relay::QRTX_RELAY_LIMITS
        ));
    }
    match job {
        Some(FileJob::Send(out)) if peer_role == Role::Recv => {
            transfer::send_files(&mut send, &mut recv, out).await
        }
        Some(FileJob::Recv { dest, force }) if peer_role == Role::Send => {
            transfer::recv_files(&mut send, &mut recv, dest.as_deref(), *force).await
        }
        Some(FileJob::Send(out)) => {
            let source = out
                .single()
                .context("only a single file can go to a plain pipe")?;
            let (label, size) = (out.manifest.label(), out.manifest.total_bytes());
            let input = source.open().await?;
            let progress = Progress::start("sending", "sent", label, Some(size));
            let input = Counted::new(input, progress.counter());
            forward_io(conn, send, recv, input, &mut tokio::io::stdout(), false).await?;
            progress.finish();
            Ok(())
        }
        Some(FileJob::Recv { dest, .. }) => {
            let file = dest
                .as_deref()
                .context("a plain pipe needs `qrtx recv FILE`")?;
            let part = part_path(file);
            let f = tokio::fs::File::create(&part)
                .await
                .with_context(|| format!("can't write {}", part.display()))?;
            let progress = Progress::start("receiving", "received", file_name(file), None);
            let mut output = Counted::new(f, progress.counter());
            let res = forward_io(conn, send, recv, tokio::io::empty(), &mut output, false).await;
            let res = match res {
                Ok(()) => async {
                    output.inner.sync_all().await?;
                    tokio::fs::rename(&part, file).await?;
                    anyhow::Ok(())
                }
                .await
                .with_context(|| format!("can't save {}", file.display())),
                Err(err) => Err(err),
            };
            if res.is_err() {
                tokio::fs::remove_file(&part).await.ok();
                return res;
            }
            progress.finish();
            Ok(())
        }
        None => {
            let stdin_is_tty = std::io::stdin().is_terminal();
            forward_io(
                conn,
                send,
                recv,
                tokio::io::stdin(),
                &mut tokio::io::stdout(),
                stdin_is_tty,
            )
            .await
        }
    }
}

/// Like [`forward_bidi`], with one tweak: with `stop_after_peer` (stdin is a
/// terminal), we stop once the peer is done sending, so `qrtx > file` exits
/// by itself instead of waiting for a Ctrl-D.
async fn forward_io(
    conn: &Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    mut input: impl AsyncRead + Send + Unpin + 'static,
    output: &mut (impl AsyncWrite + Unpin),
    stop_after_peer: bool,
) -> Result<()> {
    let mut up = tokio::spawn(async move {
        tokio::io::copy(&mut input, &mut send).await?;
        send.finish()?;
        // wait until the peer has everything
        send.stopped().await.ok();
        anyhow::Ok(())
    });
    let down = async {
        let res = tokio::io::copy(&mut recv, output).await;
        output.flush().await?;
        match res {
            Ok(_) => anyhow::Ok(()),
            Err(_) if conn.close_reason().as_ref().is_some_and(is_clean_close) => Ok(()),
            Err(err) => Err(err.into()),
        }
    };
    tokio::pin!(down);
    tokio::select! {
        res = &mut down => {
            res?;
            if stop_after_peer {
                up.abort();
            } else {
                up.await??;
            }
        }
        res = &mut up => {
            match res? {
                Ok(()) => down.await?,
                Err(_) if conn.close_reason().as_ref().is_some_and(is_clean_close) => {}
                Err(err) => return Err(err),
            }
        }
        // the caller closes the connection, so the peer learns right away
        _ = terminated() => {}
    }
    Ok(())
}

/// Ctrl-C, SIGTERM, or SIGHUP (which ssh sends its ProxyCommand on exit).
async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut hup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        tokio::signal::ctrl_c().await.ok();
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        _ = hup.recv() => {}
    }
}

fn print_qr(url: &str, device: &Host, hints: &[String]) {
    let mut err = std::io::stderr().lock();
    match qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::M) {
        Ok(code) => {
            let _ = err.write_all(render_qr(&code).as_bytes());
        }
        Err(e) => warn!("could not render QR code: {e}"),
    }
    let _ = writeln!(
        err,
        "\n  qrtx on {} [{}]: {} ({})\n  Scan with your phone, or open {url}",
        device.name,
        device.id.fmt_short(),
        device.role,
        device.detail
    );
    if !hints.is_empty() {
        let _ = writeln!(err, "  or, if you can paste, run on the other machine:");
        for h in hints {
            let _ = writeln!(err, "    {h}");
        }
    }
    let _ = writeln!(err);
}

/// What to run on the other machine to connect without the phone.
fn connect_hints(command: &Command, ticket: &str, site: &str, name: &str) -> Vec<String> {
    let site = site.trim_end_matches('/');
    let port = |hostport: &str| {
        hostport
            .rsplit_once(':')
            .map_or("PORT", |(_, p)| p)
            .to_owned()
    };
    match command {
        Command::Send { .. } => vec![
            format!("qrtx recv --connect {ticket}"),
            format!("curl -fsSL {site}/recv | sh -s -- --connect {ticket}"),
        ],
        Command::Recv { .. } => vec![
            format!("qrtx send FILES... --connect {ticket}"),
            format!("curl -fsSL {site}/send | sh -s -- --connect {ticket} FILES..."),
        ],
        Command::Sshd { .. } => {
            let user = std::env::var("USER").unwrap_or_else(|_| "you".into());
            vec![
                format!("qrtx --connect {ticket} ssh {user}@{name}"),
                format!("curl -fsSL {site}/ssh | QRTX_CONNECT={ticket} sh -s -- {user}@{name}"),
            ]
        }
        Command::Pipe { ssh_proxy: true } | Command::Ssh { .. } => vec![
            format!("qrtx sshd --connect {ticket}"),
            format!("curl -fsSL {site}/sshd | sh -s -- --connect {ticket}"),
        ],
        Command::Pipe { ssh_proxy: false } => vec![format!("qrtx --connect {ticket}")],
        Command::ListenTcp { host, .. } => vec![format!(
            "qrtx --connect {ticket} connect-tcp --addr 127.0.0.1:{}",
            port(host)
        )],
        Command::ConnectTcp { addr } => vec![format!(
            "qrtx --connect {ticket} listen-tcp --host localhost:{}",
            port(addr)
        )],
    }
}

/// `--connect`: do what the phone would, with ourselves as the peer.
async fn pair_directly(device: &Arc<Device>, target: &Ticket) -> Result<Peer> {
    status(format_args!(
        "connecting to [{}] directly…",
        target.id.fmt_short()
    ));
    let conn = timeout(
        Duration::from_secs(30),
        device.endpoint.connect(target.addr(), ALPN_PAIR),
    )
    .await
    .context("timed out reaching the other machine; is qrtx still running there?")?
    .context("could not reach the other machine")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    write_msg(
        &mut send,
        &PhoneMsg::Auth {
            secret: target.secret_b32(),
        },
    )
    .await?;
    let (role, name, theirs) = match read_msg::<DeviceMsg>(&mut recv).await? {
        Some(DeviceMsg::Welcome {
            role, name, relays, ..
        }) => (role, name, relays),
        Some(DeviceMsg::Error { message }) => bail!(message),
        other => bail!("unexpected reply {other:?}"),
    };
    anyhow::ensure!(
        role == target.role,
        "the other machine reports role {role} but its code says {}",
        target.role
    );
    // whoever the role rules say; either way when it doesn't matter
    let we_dial = device
        .host
        .role
        .dials(role)
        .map_err(|e| anyhow!(e))?
        .unwrap_or(true);
    let ours = device.relay_report();
    let mut peer = Peer {
        id: target.id,
        relay: target.relay.as_ref().map(|r| device.info(r)),
        name,
        role,
        dial: we_dial,
        via: None,
    };
    // claims our one pairing, and lets them in on our tunnel ALPN if they dial
    device.host.settle(peer.clone())?;
    let pair = if we_dial {
        // they wait for us on the relay that suits us both
        PhoneMsg::Pair {
            id: encode_id(&device.host.id),
            relay: device.home().map(|r| device.info(&r)),
            role: device.host.role,
            name: device.host.name.clone(),
            dial: false,
            via: relay::choose(device.custom.as_ref(), &theirs, &ours),
        }
    } else {
        let via = relay::choose(device.custom.as_ref(), &ours, &theirs);
        let (id, relay) = device.open_spot(via).await;
        PhoneMsg::Pair {
            id: encode_id(&id),
            relay,
            role: device.host.role,
            name: device.host.name.clone(),
            dial: true,
            via: None,
        }
    };
    write_msg(&mut send, &pair).await?;
    match read_msg::<DeviceMsg>(&mut recv).await? {
        Some(DeviceMsg::Ready { id, relay }) => {
            if we_dial {
                if let Some(id) = id {
                    peer.id = decode_id(&id).context("invalid id in the reply")?;
                }
                if relay.is_some() {
                    peer.relay = relay;
                }
            }
        }
        Some(DeviceMsg::Error { message }) => bail!(message),
        other => bail!("unexpected reply {other:?}"),
    }
    // the other side reports on this session once the tunnel is up; drain it
    tokio::spawn(async move {
        if let Ok(Some(DeviceMsg::Error { message })) = read_msg::<DeviceMsg>(&mut recv).await {
            warn!("the other machine reported: {message}");
        }
        send.finish().ok();
        conn.close(0u32.into(), b"done");
    });
    Ok(peer)
}

/// Splits `qrtx [OPTS] ssh SSH_ARGS...` into our part and ssh's part.
fn split_ssh_args(argv: &[String]) -> (&[String], Option<Vec<String>>) {
    let mut i = 1;
    while let Some(arg) = argv.get(i) {
        match arg.as_str() {
            "--site" | "--name" | "--connect" | "-c" | "--relay" => i += 2,
            a if a.starts_with('-') => i += 1,
            _ => break,
        }
    }
    let rest = argv.get(i + 1..).unwrap_or_default();
    let wants_help = matches!(rest, [h] if h == "-h" || h == "--help");
    if argv.get(i).map(String::as_str) == Some("ssh") && !wants_help {
        (&argv[..=i], Some(rest.to_vec()))
    } else {
        (argv, None)
    }
}

/// `qrtx ssh ARGS` = `ssh -o ProxyCommand='qrtx pipe' ARGS`: the QR code shows
/// up in ssh's terminal, and once paired ssh talks to the remote sshd through us.
fn exec_ssh(cli: &Cli, mut args: Vec<String>) -> Result<()> {
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe().context("can't find the qrtx binary")?;
    let exe = exe.to_str().context("qrtx path is not valid UTF-8")?;
    anyhow::ensure!(
        !exe.contains('%'),
        "qrtx path contains '%', which ssh would expand"
    );
    let quoted = format!("'{}'", exe.replace('\'', r"'\''"));
    let proxy = format!("ProxyCommand={quoted} pipe --ssh-proxy");
    if args.is_empty() {
        // ssh needs a destination; it only names the host key here
        args.push("qrtx".into());
    }
    let mut ssh = std::process::Command::new("ssh");
    ssh.arg("-o")
        .arg(proxy)
        .args(&args)
        .env("QRTX_SITE", &cli.site);
    if let Some(name) = &cli.name {
        ssh.env("QRTX_NAME", name);
    }
    if let Some(ticket) = &cli.connect {
        ssh.env("QRTX_CONNECT", ticket);
    }
    if let Some(relay) = &cli.relay {
        ssh.env("QRTX_RELAY", relay);
    }
    let err = ssh.exec();
    Err(err).context("could not run ssh; is the OpenSSH client installed?")
}

/// Two modules per character cell using half blocks, drawn black-on-white so
/// it scans the same on dark and light terminals.
fn render_qr(code: &qrcode::QrCode) -> String {
    const QUIET: isize = 2;
    let width = code.width() as isize;
    let colors = code.to_colors();
    let dark = |x: isize, y: isize| {
        (0..width).contains(&x)
            && (0..width).contains(&y)
            && colors[(y * width + x) as usize] == qrcode::Color::Dark
    };
    let mut out = String::new();
    let mut y = -QUIET;
    while y < width + QUIET {
        out.push_str("  \x1b[38;5;16;48;5;231m");
        for x in -QUIET..width + QUIET {
            out.push(match (dark(x, y), dark(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("\x1b[0m\n");
        y += 2;
    }
    out
}

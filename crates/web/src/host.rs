//! The page as a device: it shows a code like the CLI does, and once someone
//! who scanned it introduces a peer, sends or receives. As the browser has no
//! direct paths, this all goes through the relays (still end-to-end encrypted).
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use iroh::{
    Endpoint, RelayUrl,
    endpoint::{Connection, RecvStream, SendStream},
};
use js_sys::{Function, Promise};
use n0_future::time::{sleep, timeout};
use qrtx_proto::{
    ALPN_PAIR, ALPN_PIPE, DeviceMsg, HANDSHAKE, Role, Ticket, endpoint_addr,
    pairing::{Host, Peer},
    relay::{self, RelayInfo},
    write_msg,
};
use serde::Serialize;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{info, warn};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{future_to_promise, spawn_local};

use crate::{CONNECT_TIMEOUT, emit, home_info, js_err, page_relays, public_relay, to_js, transfer};

/// Our relays as others spell them, and as we dial them.
type OurRelays = Rc<(Vec<RelayInfo>, Vec<RelayUrl>)>;

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the peer gets to show up once we've been paired.
const PEER_TIMEOUT: Duration = Duration::from_secs(60);

/// Hands incoming connections to the session that's currently showing a code.
/// Without one they're turned away.
#[derive(Clone, Default)]
pub struct Reception {
    open: Rc<Cell<bool>>,
    current: Rc<RefCell<Option<Rc<Session>>>>,
}

impl Reception {
    fn receive_for(&self, endpoint: &Endpoint, session: Rc<Session>) {
        if let Some(previous) = self.current.replace(Some(session)) {
            previous.cancelled.notify_one();
        }
        if self.open.replace(true) {
            return;
        }
        endpoint.set_alpns(vec![ALPN_PAIR.to_vec(), ALPN_PIPE.to_vec()]);
        let (this, endpoint) = (self.clone(), endpoint.clone());
        spawn_local(async move {
            while let Some(incoming) = endpoint.accept().await {
                let this = this.clone();
                spawn_local(async move {
                    let conn = match incoming.accept() {
                        Ok(accepting) => match accepting.await {
                            Ok(conn) => conn,
                            Err(err) => return info!("incoming connection failed: {err:#}"),
                        },
                        Err(err) => return info!("incoming connection failed: {err:#}"),
                    };
                    let session = this.current.borrow().clone();
                    match session {
                        Some(session) => session.handle(conn).await,
                        None => conn.close(1u32.into(), b"no code shown"),
                    }
                });
            }
        });
    }

    fn leave(&self, session: &Rc<Session>) {
        self.current
            .borrow_mut()
            .take_if(|current| Rc::ptr_eq(current, session));
    }
}

struct Session {
    host: Host,
    endpoint: Endpoint,
    relays: OurRelays,
    on_event: Function,
    peer_tx: mpsc::Sender<Peer>,
    tunnel_tx: mpsc::Sender<Connection>,
    /// How opening the tunnel went, for whoever introduced the peer.
    tunnel: watch::Sender<Option<Result<(), String>>>,
    /// The relay it goes through.
    tunnel_relay: RefCell<Option<String>>,
    cancelled: Notify,
}

#[derive(Serialize)]
struct Event<'a> {
    t: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
}

impl Session {
    fn emit(&self, t: &'static str, name: Option<&str>) {
        emit(&self.on_event, &to_js(&Event { t, name }));
    }

    async fn handle(&self, conn: Connection) {
        let remote = conn.remote_id();
        match conn.alpn() {
            ALPN_PAIR => {
                if let Err(err) = self.pair(&conn).await {
                    warn!("pairing with [{}] failed: {err:#}", remote.fmt_short());
                }
            }
            ALPN_PIPE if self.host.admits(remote) => {
                self.tunnel_tx.send(conn).await.ok();
            }
            _ => {
                warn!("turning away [{}], not our peer", remote.fmt_short());
                conn.close(1u32.into(), b"not paired");
            }
        }
    }

    /// A pairing session with whoever scanned our code.
    async fn pair(&self, conn: &Connection) -> Result<()> {
        let (mut send, mut recv) = conn.accept_bi().await?;
        let res = self.introduce(&mut send, &mut recv).await;
        if let Err(err) = &res {
            let message = format!("{err:#}");
            write_msg(&mut send, &DeviceMsg::Error { message })
                .await
                .ok();
        }
        send.finish().ok();
        // let them read our last message and hang up first
        timeout(Duration::from_secs(5), conn.closed()).await.ok();
        res
    }

    async fn introduce(&self, send: &mut SendStream, recv: &mut RecvStream) -> Result<()> {
        timeout(
            AUTH_TIMEOUT,
            self.host
                .welcome(send, recv, || page_relays(&self.endpoint, &self.relays.0)),
        )
        .await
        .context("timed out")??;
        self.emit("scanned", None);
        let Some(peer) = self.host.meet(recv).await? else {
            self.emit("left", None);
            return Ok(());
        };
        // a page can't move to another relay: it waits on its home relay
        let home = home_info(&self.endpoint, &self.relays.0);
        let at = (!peer.dial).then(|| (self.endpoint.id(), home.clone()));
        Host::ready(send, at).await?;
        self.peer_tx.send(peer).await.ok();
        let mut tunnel = self.tunnel.subscribe();
        let res = timeout(
            PEER_TIMEOUT + Duration::from_secs(30),
            tunnel.wait_for(Option::is_some),
        )
        .await
        .context("timed out setting up the tunnel")??
        .clone();
        match res {
            Some(Err(message)) => bail!(message),
            _ => {
                let relay = self.tunnel_relay.borrow().clone();
                write_msg(
                    send,
                    &DeviceMsg::Connected {
                        direct: false,
                        relay,
                    },
                )
                .await
            }
        }
    }
}

/// This page showing a code, waiting to be paired.
#[wasm_bindgen]
pub struct Hosting {
    endpoint: Endpoint,
    relays: OurRelays,
    reception: Reception,
    session: Rc<Session>,
    ticket: Ticket,
    receivers: RefCell<Option<(mpsc::Receiver<Peer>, mpsc::Receiver<Connection>)>>,
    out: Rc<Option<transfer::Outgoing>>,
}

impl Hosting {
    /// `out` is what to send; without it we receive.
    pub async fn start(
        endpoint: Endpoint,
        relays: OurRelays,
        reception: Reception,
        name: String,
        out: Option<transfer::Outgoing>,
        on_event: Function,
    ) -> Result<Self> {
        timeout(CONNECT_TIMEOUT, endpoint.online())
            .await
            .context("this browser can't reach any iroh relay")?;
        let relay = public_relay(&endpoint);
        let (role, detail, needs_peer) = match &out {
            Some(out) => (
                Role::Send,
                format!("sends {}", out.manifest.summary()),
                (
                    Role::Recv,
                    "this is a browser sending files; run `qrtx recv` on the other side",
                ),
            ),
            None => (
                Role::Recv,
                "receives here".to_owned(),
                (
                    Role::Send,
                    "this is a browser receiving files; run `qrtx send` on the other side",
                ),
            ),
        };
        let needs_peer = Some((needs_peer.0, needs_peer.1.to_owned()));
        let (peer_tx, peer_rx) = mpsc::channel(1);
        let (tunnel_tx, tunnel_rx) = mpsc::channel(1);
        let session = Rc::new(Session {
            host: Host::new(endpoint.id(), role, name, detail, needs_peer),
            endpoint: endpoint.clone(),
            relays: relays.clone(),
            on_event,
            peer_tx,
            tunnel_tx,
            tunnel: watch::Sender::new(None),
            tunnel_relay: RefCell::new(None),
            cancelled: Notify::new(),
        });
        reception.receive_for(&endpoint, session.clone());
        info!("showing a code as {role}");
        Ok(Self {
            ticket: session.host.ticket(relay),
            endpoint,
            relays,
            reception,
            session,
            receivers: RefCell::new(Some((peer_rx, tunnel_rx))),
            out: Rc::new(out),
        })
    }
}

#[derive(Serialize)]
struct Code {
    url: String,
    /// What `--connect` takes.
    ticket: String,
    /// One string of `0`/`1` (dark) per row, without a quiet zone.
    rows: Vec<String>,
}

#[wasm_bindgen]
impl Hosting {
    /// `{url, ticket, rows}`: the code to show, pointing at `site`.
    pub fn code(&self, site: &str) -> Result<JsValue, JsValue> {
        let url = self.ticket.to_url(site);
        let qr = qrcode::QrCode::with_error_correction_level(&url, qrcode::EcLevel::M)
            .map_err(|e| js_err(anyhow!("can't draw the code: {e}")))?;
        let rows = qr
            .to_colors()
            .chunks(qr.width())
            .map(|row| row.iter().map(|c| c.select('1', '0')).collect())
            .collect();
        Ok(to_js(&Code {
            url,
            ticket: self.ticket.payload(),
            rows,
        }))
    }

    /// Wait to be paired, then transfer. Resolves once everything has arrived.
    ///
    /// Events: `{t: "scanned"}`, `{t: "left"}` (scanned, but gone before pairing
    /// us), `{t: "paired", name}`, then those of the transfer.
    pub fn run(&self) -> Promise {
        let receivers = self.receivers.borrow_mut().take();
        let (endpoint, relays) = (self.endpoint.clone(), self.relays.clone());
        let (session, reception, out) = (
            self.session.clone(),
            self.reception.clone(),
            self.out.clone(),
        );
        future_to_promise(async move {
            let (peers, tunnels) = receivers.ok_or_else(|| js_err(anyhow!("already running")))?;
            let res = tokio::select! {
                res = transfer(&session, &endpoint, &relays.1, out.as_ref().as_ref(), peers, tunnels) => res,
                _ = session.cancelled.notified() => Err(anyhow!("cancelled")),
            };
            if let Err(err) = &res {
                warn!("transfer failed: {err:#}");
                // tell whoever paired us, if they're still waiting for the tunnel
                let failed = Err(format!("{}: {err:#}", session.host.name));
                session.tunnel.send_if_modified(|t| match t {
                    Some(_) => false,
                    None => {
                        *t = Some(failed);
                        true
                    }
                });
            }
            reception.leave(&session);
            res.map(|bytes| JsValue::from_f64(bytes as f64))
                .map_err(js_err)
        })
    }

    /// Stop accepting this code (or abort the transfer).
    pub fn cancel(&self) {
        self.session.cancelled.notify_one();
        self.reception.leave(&self.session);
    }
}

async fn transfer(
    session: &Session,
    endpoint: &Endpoint,
    ours: &[RelayUrl],
    out: Option<&transfer::Outgoing>,
    mut peers: mpsc::Receiver<Peer>,
    mut tunnels: mpsc::Receiver<Connection>,
) -> Result<u64> {
    let peer = peers.recv().await.context("pairing stopped")?;
    info!("paired with {} ({})", peer.label(), peer.role);
    session.emit("paired", Some(&peer.name));
    let tunnel_relay = match peer.dial {
        true => peer.relay.as_ref().map(|r| r.host()),
        false => home_info(endpoint, &session.relays.0).map(|r| r.host()),
    };
    *session.tunnel_relay.borrow_mut() = tunnel_relay;
    let (conn, mut send, mut recv) = if peer.dial {
        let conn = dial(endpoint, &peer, ours).await?;
        let (mut send, recv) = conn.open_bi().await?;
        send.write_all(&HANDSHAKE).await?;
        (conn, send, recv)
    } else {
        let conn = timeout(PEER_TIMEOUT, tunnels.recv())
            .await
            .map_err(|_| anyhow!("{} never connected", peer.label()))?
            .context("pairing stopped")?;
        let (send, mut recv) = conn.accept_bi().await?;
        let mut hello = [0u8; HANDSHAKE.len()];
        recv.read_exact(&mut hello).await?;
        ensure!(hello == HANDSHAKE, "invalid handshake");
        (conn, send, recv)
    };
    session.tunnel.send_replace(Some(Ok(())));
    // closes the connection however this ends, including when cancelled
    let _guard = CloseOnDrop(conn);
    match out {
        Some(out) => transfer::send(&mut send, &mut recv, out, &session.on_event).await,
        None => transfer::receive(&mut send, &mut recv, &session.on_event).await,
    }
}

async fn dial(endpoint: &Endpoint, peer: &Peer, ours: &[RelayUrl]) -> Result<Connection> {
    let relay = peer
        .relay
        .as_ref()
        .map(|r| relay::dial_url(r, ours))
        .transpose()?;
    let addr = endpoint_addr(peer.id, relay);
    let mut last_err = anyhow!("no attempts made");
    for attempt in 0..4 {
        if attempt > 0 {
            sleep(Duration::from_secs(1)).await;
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
    }
    Err(last_err.context(format!("could not connect to {}", peer.label())))
}

struct CloseOnDrop(Connection);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"done");
    }
}

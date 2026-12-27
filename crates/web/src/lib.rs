//! The browser side of qrtx, compiled to wasm.
//!
//! Mostly that's the phone: it scans two devices and introduces them. Browsers
//! can only reach iroh endpoints through relays, which is plenty for the few
//! small messages that takes. The devices then connect to each other directly.
//!
//! The page can also be one of the two ends, either by taking the second
//! device's place after scanning one ([`Device::pair_with_us`]) or by showing a
//! code of its own ([`host`]).
mod host;
mod transfer;

use std::{cell::RefCell, rc::Rc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use iroh::{
    Endpoint, EndpointId, RelayMap, RelayMode, RelayUrl,
    endpoint::{Connection, RecvStream, SendStream, presets},
};
use n0_future::time::{Instant, timeout};
use qrtx_proto::{
    ALPN_PAIR, ALPN_PIPE, DeviceMsg, HANDSHAKE, PhoneMsg, Role, Ticket, decode_id, encode_id,
    endpoint_addr, read_msg,
    relay::{self, RelayInfo, Relays},
    write_msg,
};
use serde::Serialize;
use tracing::{info, warn};
use tracing_subscriber::{
    Layer, filter::Targets, fmt::MakeWriter, layer::SubscriberExt, util::SubscriberInitExt,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::future_to_promise;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const REPLY_TIMEOUT: Duration = Duration::from_secs(20);
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(120);

#[wasm_bindgen(start)]
fn start() {
    console_error_panic_hook::set_once();
}

thread_local! {
    static LOG_SINK: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
}

/// One formatted log event, handed to JS when dropped.
struct JsLine(Vec<u8>);

impl std::io::Write for JsLine {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for JsLine {
    fn drop(&mut self) {
        let line = String::from_utf8_lossy(&self.0);
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        LOG_SINK.with(|sink| {
            if let Some(f) = &*sink.borrow() {
                f.call1(&JsValue::NULL, &JsValue::from_str(line)).ok();
            }
        });
    }
}

struct JsMakeWriter;

impl<'a> MakeWriter<'a> for JsMakeWriter {
    type Writer = JsLine;

    fn make_writer(&'a self) -> JsLine {
        JsLine(Vec::new())
    }
}

/// Forward Rust logs (iroh's included) to `sink(line)`. `filter` is a
/// tracing `Targets` string like `warn,iroh=debug`.
#[wasm_bindgen(js_name = setLogger)]
pub fn set_logger(sink: js_sys::Function, filter: &str) -> Result<(), JsValue> {
    LOG_SINK.with(|s| *s.borrow_mut() = Some(sink));
    let targets: Targets = filter.parse().map_err(|e| js_err(anyhow!("{e}")))?;
    let layer = tracing_subscriber::fmt::layer()
        .with_writer(JsMakeWriter)
        .without_time()
        .with_ansi(false)
        .with_filter(targets);
    tracing_subscriber::registry().with(layer).try_init().ok();
    Ok(())
}

/// iroh's relay hostnames are fully qualified (`relay.example.`). Native code
/// doesn't care, but browsers (WebKit in particular) can trip over the
/// trailing dot in TLS/WebSocket URLs, so we drop it in the browser.
fn browser_relay(url: RelayUrl, keep_dots: bool) -> RelayUrl {
    if keep_dots {
        return url;
    }
    let mut u: url::Url = url.into();
    if let Some(host) = u
        .host_str()
        .and_then(|h| h.strip_suffix('.'))
        .map(str::to_owned)
    {
        u.set_host(Some(&host)).ok();
    }
    u.into()
}

/// Our relay the way everyone else spells it. Otherwise it looks like another
/// relay to them, and the server drops whichever of an endpoint's two
/// connections is older.
fn public_relay(endpoint: &Endpoint) -> Option<RelayUrl> {
    let ours = endpoint.addr().relay_urls().next()?.clone();
    let known = iroh::defaults::prod::default_relay_map().urls::<Vec<RelayUrl>>();
    let canonical = known
        .into_iter()
        .find(|url| browser_relay(url.clone(), false) == ours);
    Some(canonical.unwrap_or(ours))
}

/// The relays a page uses: n0's and the qrtx relay. Returns the map (spelled
/// for the browser), how others spell them, and the browser spellings again.
fn our_relays(
    keep_dots: bool,
    with_qrtx: bool,
) -> Result<(RelayMap, Vec<RelayInfo>, Vec<RelayUrl>)> {
    let n0 = iroh::defaults::prod::default_relay_map().urls::<Vec<RelayUrl>>();
    let mut public: Vec<RelayInfo> = n0.iter().map(RelayInfo::new).collect();
    let mut local: Vec<RelayUrl> = n0
        .into_iter()
        .map(|u| browser_relay(u, keep_dots))
        .collect();
    let map = RelayMap::from_iter(local.iter().cloned());
    if let Some(qrtx) = RelayInfo::qrtx().filter(|_| with_qrtx) {
        let url = qrtx.relay_url()?;
        map.insert(url.clone(), std::sync::Arc::new(qrtx.config()?));
        local.push(url);
        public.push(qrtx);
    }
    Ok((map, public, local))
}

/// How long the qrtx relay gets to let us in before we go with n0's.
const QRTX_TIMEOUT: Duration = Duration::from_secs(6);

async fn bind(map: RelayMap) -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::N0)
        .relay_mode(RelayMode::Custom(map))
        .bind()
        .await?)
}

/// An endpoint on the qrtx relay alone, once that lets it in: n0's relays
/// are shared by everyone and throttle relayed traffic after the first MB or so.
async fn bind_qrtx(qrtx: &RelayInfo) -> Result<Endpoint> {
    let endpoint = bind(RelayMap::from(qrtx.config()?)).await?;
    if let Err(why) = relay::admitted(&endpoint, QRTX_TIMEOUT).await {
        endpoint.close().await;
        return Err(why.into());
    }
    Ok(endpoint)
}

/// What a page tells about its relays: it can only be reached on its home
/// relay, and only over TLS.
fn page_relays(endpoint: &Endpoint, public: &[RelayInfo]) -> Relays {
    let home = public_relay(endpoint);
    relay::report(endpoint, home.as_ref(), public, None, false, false)
}

fn home_info(endpoint: &Endpoint, public: &[RelayInfo]) -> Option<RelayInfo> {
    let home = public_relay(endpoint)?;
    Some(
        public
            .iter()
            .find(|r| relay::same_relay(&r.url, home.as_str()))
            .cloned()
            .unwrap_or_else(|| RelayInfo::new(&home)),
    )
}

fn custom_relay(input: Option<String>) -> Result<Option<RelayInfo>> {
    input
        .filter(|s| !s.trim().is_empty())
        .map(|s| RelayInfo::custom(&s, None))
        .transpose()
}

#[derive(Serialize)]
struct RelaySetting {
    url: String,
    host: String,
    token: bool,
    tls: bool,
}

/// Check a relay someone typed in: `{url, host, token, tls}`, or throws.
#[wasm_bindgen(js_name = parseRelay)]
pub fn parse_relay(input: &str) -> Result<JsValue, JsValue> {
    let r = RelayInfo::custom(input, None).map_err(js_err)?;
    Ok(to_js(&RelaySetting {
        tls: r.url.starts_with("https://"),
        host: r.host(),
        token: r.token.is_some(),
        url: r.url,
    }))
}

fn js_err(err: anyhow::Error) -> JsValue {
    JsError::new(&format!("{err:#}")).into()
}

fn to_js<T: Serialize>(value: &T) -> JsValue {
    value
        .serialize(&serde_wasm_bindgen::Serializer::json_compatible())
        .unwrap_or(JsValue::NULL)
}

#[derive(Serialize)]
struct TicketInfo {
    id: String,
    short: String,
    role: Role,
    relay: Option<String>,
}

/// Parse a scanned code (the full URL or just the fragment).
#[wasm_bindgen(js_name = parseTicket)]
pub fn parse_ticket(s: &str) -> Result<JsValue, JsValue> {
    let t: Ticket = s.parse().map_err(js_err)?;
    Ok(to_js(&TicketInfo {
        id: encode_id(&t.id),
        short: t.id.fmt_short().to_string(),
        role: t.role,
        relay: t.relay.map(|r| r.to_string()),
    }))
}

/// Whether device `a` should dial device `b`; throws if the roles don't fit.
#[wasm_bindgen(js_name = aDials)]
pub fn a_dials(role_a: JsValue, role_b: JsValue) -> Result<bool, JsValue> {
    let role =
        |v: JsValue| serde_wasm_bindgen::from_value::<Role>(v).map_err(|e| js_err(anyhow!("{e}")));
    qrtx_proto::a_dials(role(role_a)?, role(role_b)?).map_err(|e| js_err(anyhow!(e)))
}

/// Find a QR code in a greyscale frame, for browsers without `BarcodeDetector`.
#[wasm_bindgen(js_name = decodeQr)]
pub fn decode_qr(luma: &[u8], width: usize, height: usize) -> Option<String> {
    if luma.len() < width * height {
        return None;
    }
    let mut img =
        rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| luma[y * width + x]);
    img.detect_grids()
        .into_iter()
        .find_map(|grid| grid.decode().ok().map(|(_, content)| content))
}

/// Our own (throwaway) iroh endpoint.
#[wasm_bindgen]
pub struct Node {
    endpoint: Endpoint,
    keep_dots: bool,
    reception: host::Reception,
    /// Our relays as others spell them, and as we dial them.
    relays: Rc<(Vec<RelayInfo>, Vec<RelayUrl>)>,
}

#[wasm_bindgen]
impl Node {
    /// `keep_dots` keeps relay hostnames as iroh has them (for diagnosis).
    pub async fn create(keep_dots: bool) -> Result<Node, JsValue> {
        let started = Instant::now();
        let (mut on_qrtx, mut with_qrtx) = (None, true);
        if let Some(qrtx) = RelayInfo::qrtx() {
            info!("binding endpoint on the qrtx relay");
            match bind_qrtx(&qrtx).await {
                Ok(endpoint) => on_qrtx = Some((endpoint, qrtx)),
                Err(e) => {
                    // refused, it won't have us later either
                    with_qrtx = !e.downcast_ref::<relay::NotIn>().is_some_and(|e| e.refused);
                    warn!(
                        "can't use the qrtx relay ({e:#}); going with n0's, which are slow for big transfers"
                    );
                }
            }
        }
        let (endpoint, public, local) = match on_qrtx {
            Some((endpoint, qrtx)) => {
                let url = qrtx.relay_url().map_err(js_err)?;
                (endpoint, vec![qrtx], vec![url])
            }
            None => {
                let (map, public, local) = our_relays(keep_dots, with_qrtx).map_err(js_err)?;
                info!(
                    "binding endpoint, relays: {}",
                    local
                        .iter()
                        .map(|r| r.to_string())
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                let endpoint = bind(map).await.map_err(|e| {
                    warn!("binding the endpoint failed: {e:#}");
                    js_err(e)
                })?;
                (endpoint, public, local)
            }
        };
        info!(
            "endpoint {} bound in {:?}",
            endpoint.id().fmt_short(),
            started.elapsed()
        );
        // report whether we can reach any relay at all; without one nothing works
        let ep = endpoint.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let started = Instant::now();
            match timeout(Duration::from_secs(15), ep.online()).await {
                Ok(()) => info!(
                    "home relay {} connected after {:?}",
                    ep.addr()
                        .relay_urls()
                        .next()
                        .map(|r| r.to_string())
                        .unwrap_or_default(),
                    started.elapsed()
                ),
                Err(_) => warn!(
                    "no relay connection after 15s: this browser can't open a WebSocket to any iroh relay, so it can't reach your computers"
                ),
            }
        });
        Ok(Node {
            endpoint,
            keep_dots,
            reception: Default::default(),
            relays: Rc::new((public, local)),
        })
    }

    /// Show a code ourselves, as the device `name`. With `items`
    /// (`[{text} | {path, file}]`) we send those, with `undefined` we receive.
    /// Resolves to a [`host::Hosting`] once we can be reached. Only one code
    /// is valid at a time; this cancels an earlier one.
    pub fn host(
        &self,
        name: String,
        items: Option<js_sys::Array>,
        on_event: js_sys::Function,
    ) -> js_sys::Promise {
        let (endpoint, relays) = (self.endpoint.clone(), self.relays.clone());
        let reception = self.reception.clone();
        future_to_promise(async move {
            let out = items
                .map(|items| transfer::Outgoing::from_js(&items))
                .transpose()
                .map_err(js_err)?;
            host::Hosting::start(endpoint, relays, reception, name, out, on_event)
                .await
                .map(JsValue::from)
                .map_err(js_err)
        })
    }

    /// The relay this browser is connected through, if any.
    #[wasm_bindgen(js_name = homeRelay)]
    pub fn home_relay(&self) -> Option<String> {
        self.endpoint
            .addr()
            .relay_urls()
            .next()
            .map(|r| r.to_string())
    }

    pub fn id(&self) -> String {
        self.endpoint.id().fmt_short().to_string()
    }

    /// Resolves once we have a home relay (not required for dialing, but a
    /// good sign that networking works).
    pub fn online(&self) -> js_sys::Promise {
        let endpoint = self.endpoint.clone();
        future_to_promise(async move {
            endpoint.online().await;
            Ok(JsValue::TRUE)
        })
    }

    /// Dial the device from a scanned code and authenticate with its secret.
    /// Resolves to a [`Device`].
    pub fn connect(&self, ticket: String) -> js_sys::Promise {
        let endpoint = self.endpoint.clone();
        let keep_dots = self.keep_dots;
        future_to_promise(async move {
            let ticket: Ticket = ticket.parse().map_err(js_err)?;
            let short = ticket.id.fmt_short();
            match Device::connect(endpoint, ticket, keep_dots).await {
                Ok(device) => Ok(device.into()),
                Err(err) => {
                    warn!("device {short}: {err:#}");
                    Err(js_err(err))
                }
            }
        })
    }
}

struct Inner {
    ticket: Ticket,
    conn: Connection,
    send: RefCell<Option<SendStream>>,
    recv: RefCell<Option<RecvStream>>,
    role: Role,
    name: String,
    detail: String,
    version: String,
    relays: Relays,
    /// Where it waits for the tunnel, once paired as the acceptor.
    spot: RefCell<Option<(EndpointId, Option<RelayInfo>)>>,
}

/// An authenticated pairing session with one device.
#[wasm_bindgen]
#[derive(Clone)]
pub struct Device {
    inner: Rc<Inner>,
}

#[derive(Serialize)]
struct DeviceInfo<'a> {
    id: String,
    short: String,
    role: Role,
    name: &'a str,
    detail: &'a str,
    version: &'a str,
}

impl Device {
    async fn connect(endpoint: Endpoint, ticket: Ticket, keep_dots: bool) -> Result<Device> {
        let short = ticket.id.fmt_short();
        let relay = ticket.relay.clone().map(|r| browser_relay(r, keep_dots));
        info!(
            "device {short}: dialing via relay {}",
            relay
                .as_ref()
                .map(|r| r.to_string())
                .unwrap_or_else(|| "(none, using discovery)".into())
        );
        let started = Instant::now();
        let addr = endpoint_addr(ticket.id, relay);
        let conn = timeout(CONNECT_TIMEOUT, endpoint.connect(addr, ALPN_PAIR))
            .await
            .context("timed out reaching the device; is qrtx still running there?")?
            .context("could not reach the device")?;
        info!("device {short}: connected after {:?}", started.elapsed());
        let (mut send, mut recv) = conn.open_bi().await?;
        write_msg(
            &mut send,
            &PhoneMsg::Auth {
                secret: ticket.secret_b32(),
            },
        )
        .await?;
        let reply = timeout(REPLY_TIMEOUT, read_msg::<DeviceMsg>(&mut recv))
            .await
            .context("the device did not answer")??;
        let (role, name, detail, version, relays) = match reply {
            Some(DeviceMsg::Welcome {
                role,
                name,
                detail,
                version,
                relays,
            }) => (role, name, detail, version, relays),
            Some(DeviceMsg::Error { message }) => bail!(message),
            Some(other) => bail!("unexpected reply {other:?}"),
            None => bail!("the device hung up"),
        };
        info!(
            "device {short}: authenticated as {name:?} ({role}) after {:?}",
            started.elapsed()
        );
        if role != ticket.role {
            bail!(
                "device reports role {role} but its code says {}",
                ticket.role
            );
        }
        Ok(Device {
            inner: Rc::new(Inner {
                ticket,
                conn,
                send: RefCell::new(Some(send)),
                recv: RefCell::new(Some(recv)),
                role,
                name,
                detail,
                version,
                relays,
                spot: RefCell::new(None),
            }),
        })
    }

    /// Run `f` with the session streams taken out, then put them back.
    async fn with_streams<T>(
        &self,
        f: impl AsyncFnOnce(&mut SendStream, &mut RecvStream) -> Result<T>,
    ) -> Result<T> {
        let send = self.inner.send.borrow_mut().take();
        let recv = self.inner.recv.borrow_mut().take();
        let (Some(mut send), Some(mut recv)) = (send, recv) else {
            bail!("device session is busy or closed");
        };
        let res = f(&mut send, &mut recv).await;
        *self.inner.send.borrow_mut() = Some(send);
        *self.inner.recv.borrow_mut() = Some(recv);
        res
    }

    async fn reply(recv: &mut RecvStream, wait: Duration) -> Result<DeviceMsg> {
        match timeout(wait, read_msg::<DeviceMsg>(recv))
            .await
            .context("the device did not answer")??
        {
            Some(DeviceMsg::Error { message }) => bail!(message),
            Some(msg) => Ok(msg),
            None => bail!("the device hung up"),
        }
    }

    /// Introduce `msg`'s peer; for an acceptor, remember where it waits.
    async fn introduce(&self, msg: PhoneMsg) -> Result<()> {
        let accepting = matches!(msg, PhoneMsg::Pair { dial: false, .. });
        let reply = self
            .with_streams(async |send, recv| {
                write_msg(send, &msg).await?;
                Self::reply(recv, REPLY_TIMEOUT).await
            })
            .await?;
        let DeviceMsg::Ready { id, relay } = reply else {
            bail!("unexpected reply {reply:?}");
        };
        if accepting {
            let t = &self.inner.ticket;
            let id = id.map(|id| decode_id(&id)).transpose()?.unwrap_or(t.id);
            let relay = relay.or_else(|| t.relay.as_ref().map(RelayInfo::new));
            info!(
                "device {}: waits for the tunnel on {} as [{}]",
                t.id.fmt_short(),
                relay.as_ref().map_or("?".into(), |r| r.host()),
                id.fmt_short()
            );
            *self.inner.spot.borrow_mut() = Some((id, relay));
        }
        Ok(())
    }

    /// Where the tunnel to this device goes: where it said it waits, or the
    /// address in its code.
    fn tunnel_addr(&self) -> (EndpointId, Option<RelayInfo>) {
        let t = &self.inner.ticket;
        self.inner
            .spot
            .borrow()
            .clone()
            .unwrap_or_else(|| (t.id, t.relay.as_ref().map(RelayInfo::new)))
    }
}

#[wasm_bindgen]
impl Device {
    /// `{id, short, role, name, detail, version}` as reported by the device.
    pub fn info(&self) -> JsValue {
        let i = &self.inner;
        to_js(&DeviceInfo {
            id: encode_id(&i.ticket.id),
            short: i.ticket.id.fmt_short().to_string(),
            role: i.role,
            name: &i.name,
            detail: &i.detail,
            version: &i.version,
        })
    }

    /// Tell this device about `peer`. Introduce the acceptor (`dial` false)
    /// first: it waits on the relay that suits both, `relay` (a relay the
    /// user picked, see [`parse_relay`]) if possible; the dialer is then told
    /// to go there. Resolves once the device has accepted.
    pub fn pair(&self, peer: &Device, dial: bool, relay: Option<String>) -> js_sys::Promise {
        let this = self.clone();
        let peer = peer.clone();
        future_to_promise(async move {
            let res = async {
                let p = &peer.inner;
                let msg = if dial {
                    let (id, relay) = peer.tunnel_addr();
                    PhoneMsg::Pair {
                        id: encode_id(&id),
                        relay,
                        role: p.role,
                        name: p.name.clone(),
                        dial,
                        via: None,
                    }
                } else {
                    let custom = custom_relay(relay)?;
                    let via = relay::choose(custom.as_ref(), &this.inner.relays, &p.relays);
                    if let Some(via) = &via {
                        info!("tunnel relay: {}", via.host());
                    }
                    PhoneMsg::Pair {
                        id: encode_id(&p.ticket.id),
                        relay: p.ticket.relay.as_ref().map(RelayInfo::new),
                        role: p.role,
                        name: p.name.clone(),
                        dial,
                        via,
                    }
                };
                this.introduce(msg).await
            }
            .await;
            res.map_err(js_err)?;
            Ok(JsValue::TRUE)
        })
    }

    /// Resolves to `{direct, relay}` once the device reports the tunnel is
    /// up; `relay` is the host it goes through, unless it's direct.
    #[wasm_bindgen(js_name = waitConnected)]
    pub fn wait_connected(&self) -> js_sys::Promise {
        let this = self.clone();
        future_to_promise(async move {
            let (direct, relay) = this
                .with_streams(
                    async |_send, recv| match Self::reply(recv, TUNNEL_TIMEOUT).await? {
                        DeviceMsg::Connected { direct, relay } => Ok((direct, relay)),
                        other => bail!("unexpected reply {other:?}"),
                    },
                )
                .await
                .map_err(js_err)?;
            #[derive(Serialize)]
            struct Connected {
                direct: bool,
                relay: Option<String>,
            }
            Ok(to_js(&Connected { direct, relay }))
        })
    }

    pub fn close(&self) {
        if let Some(mut send) = self.inner.send.borrow_mut().take() {
            send.finish().ok();
        }
        self.inner.conn.close(0u32.into(), b"bye");
    }

    /// Make this page the device's peer, calling itself `name`. `role` is what
    /// we do: `"recv"` (the device sends to us) or `"send"`. We'll dial, via
    /// `relay` (see [`Device::pair`]) if possible.
    #[wasm_bindgen(js_name = pairWithUs)]
    pub fn pair_with_us(
        &self,
        node: &Node,
        name: String,
        role: JsValue,
        relay: Option<String>,
    ) -> js_sys::Promise {
        let this = self.clone();
        let (endpoint, relays) = (node.endpoint.clone(), node.relays.clone());
        future_to_promise(async move {
            let res = async {
                let role: Role =
                    serde_wasm_bindgen::from_value(role).map_err(|e| anyhow!("{e}"))?;
                let custom = custom_relay(relay)?;
                let ours = page_relays(&endpoint, &relays.0);
                let via = relay::choose(custom.as_ref(), &this.inner.relays, &ours);
                if let Some(via) = &via {
                    info!("tunnel relay: {}", via.host());
                }
                let msg = PhoneMsg::Pair {
                    id: encode_id(&endpoint.id()),
                    relay: home_info(&endpoint, &relays.0),
                    role,
                    name,
                    dial: false,
                    via,
                };
                this.introduce(msg).await
            }
            .await;
            res.map_err(js_err)?;
            Ok(JsValue::TRUE)
        })
    }

    /// Receive what the device sends; see [`transfer::receive`] for the events.
    pub fn receive(&self, node: &Node, on_event: js_sys::Function) -> js_sys::Promise {
        let this = self.clone();
        let (endpoint, relays) = (node.endpoint.clone(), node.relays.clone());
        future_to_promise(async move {
            let res = async {
                let (conn, mut send, mut recv) = this.open_tunnel(&endpoint, &relays.1).await?;
                let bytes = transfer::receive(&mut send, &mut recv, &on_event).await?;
                conn.close(0u32.into(), b"done");
                anyhow::Ok(bytes)
            }
            .await;
            finish_transfer(res)
        })
    }

    /// Send `[{text} | {path, file}]` to the device.
    pub fn send(
        &self,
        node: &Node,
        items: js_sys::Array,
        on_event: js_sys::Function,
    ) -> js_sys::Promise {
        let this = self.clone();
        let (endpoint, relays) = (node.endpoint.clone(), node.relays.clone());
        future_to_promise(async move {
            let res = async {
                let out = transfer::Outgoing::from_js(&items)?;
                let (conn, mut send, mut recv) = this.open_tunnel(&endpoint, &relays.1).await?;
                let bytes = transfer::send(&mut send, &mut recv, &out, &on_event).await?;
                conn.close(0u32.into(), b"done");
                anyhow::Ok(bytes)
            }
            .await;
            finish_transfer(res)
        })
    }
}

fn finish_transfer(res: Result<u64>) -> Result<JsValue, JsValue> {
    match res {
        Ok(bytes) => Ok(JsValue::from_f64(bytes as f64)),
        Err(err) => {
            warn!("transfer failed: {err:#}");
            Err(js_err(err))
        }
    }
}

fn emit(cb: &js_sys::Function, value: &JsValue) {
    cb.call1(&JsValue::NULL, value).ok();
}

impl Device {
    /// Open the tunnel to the device ourselves (it was told to expect us).
    async fn open_tunnel(
        &self,
        endpoint: &Endpoint,
        ours: &[RelayUrl],
    ) -> Result<(Connection, SendStream, RecvStream)> {
        let (id, relay) = self.tunnel_addr();
        info!(
            "opening the tunnel to [{}] via {}",
            id.fmt_short(),
            relay.as_ref().map_or("?".into(), |r| r.host())
        );
        let relay = relay.map(|r| relay::dial_url(&r, ours)).transpose()?;
        let addr = endpoint_addr(id, relay);
        let conn = timeout(CONNECT_TIMEOUT, endpoint.connect(addr, ALPN_PIPE))
            .await
            .context("timed out opening the transfer")?
            .context("could not open the transfer")?;
        let (mut send, recv) = conn.open_bi().await?;
        send.write_all(&HANDSHAKE).await?;
        Ok((conn, send, recv))
    }
}

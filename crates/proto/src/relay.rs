//! Which relay carries a tunnel.
//!
//! Endpoints live on the qrtx relay: n0's public relays are shared by
//! everyone using iroh and throttle relayed traffic after the first MB or so.
//! Only an endpoint the qrtx relay won't have (unreachable, or out of
//! allowance) goes with n0's, homed on whichever answers fastest. Each device
//! reports what it measured ([`Relays`], in its welcome), and whoever
//! introduces two devices picks one relay for both ([`choose`]): one the user
//! asked for, else the qrtx relay if both reach it, else the quickest for the
//! two together. The accepting device then waits for the tunnel on that
//! relay; the dialing one only needs its URL.
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, RelayConfig, RelayUrl, Watcher as _, defaults::DEFAULT_RELAY_QUIC_PORT};
use iroh_relay::RelayQuicConfig;
use serde::{Deserialize, Serialize};

/// The qrtx relay. Self-hosters can bake in their own with
/// `QRTX_RELAY_URL=https://relay.example.com/ QRTX_RELAY_TOKEN=… cargo build`
/// (an empty URL leaves it out).
pub const QRTX_RELAY_URL: &str = match option_env!("QRTX_RELAY_URL") {
    Some(url) => url,
    None => "https://relay.qrtx.lol/",
};
/// Not a secret: it keeps the qrtx relay to qrtx, rather than serving as a
/// free relay for any iroh app.
pub const QRTX_RELAY_TOKEN: &str = match option_env!("QRTX_RELAY_TOKEN") {
    Some(token) => token,
    None => "wNlfS_KeJEH07kYCeT_s_B5ehZtAyj_A",
};
/// What the qrtx relay carries, for messages (the relay enforces it).
pub const QRTX_RELAY_LIMITS: &str = "1 GB per transfer, 10 GB per IP per day";
/// Above this, a transfer won't fit through the qrtx relay.
pub const QRTX_RELAY_SESSION_BYTES: u64 = 1_000_000_000;
/// Port of the relays one gives as a bare IP address: the `iroh-relay --dev` default.
pub const DEFAULT_PLAIN_PORT: u16 = 3340;
/// Staying on the accepting device's home relay saves it a new endpoint.
const HOME_BONUS_MS: u32 = 10;

/// A relay, as devices and whoever pairs them talk about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayInfo {
    pub url: String,
    /// Sent as `Authorization: Bearer` (`?token=` from browsers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Round trip from the device reporting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u32>,
    /// Asked for by the user: preferred over anything measured.
    #[serde(default, skip_serializing_if = "is_false")]
    pub custom: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// What a device tells whoever pairs it about relays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relays {
    /// Where it can be reached right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// Relays it knows, with the round trips it measured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known: Vec<RelayInfo>,
    /// Can wait for a tunnel on any relay, not just its home relay.
    #[serde(default, skip_serializing_if = "is_false")]
    pub any: bool,
    /// Can use relays without TLS (browsers on https pages can't).
    #[serde(default, skip_serializing_if = "is_false")]
    pub plain: bool,
}

impl RelayInfo {
    pub fn new(url: &RelayUrl) -> Self {
        Self {
            url: url.to_string(),
            token: None,
            ms: None,
            custom: false,
        }
    }

    /// The qrtx relay, if this build has one.
    pub fn qrtx() -> Option<Self> {
        let url: RelayUrl = QRTX_RELAY_URL.parse().ok()?;
        Some(Self {
            token: Some(QRTX_RELAY_TOKEN.to_owned()).filter(|t| !t.is_empty()),
            ..Self::new(&url)
        })
    }

    /// One the user gave: a URL (`https://relay.example.com/?token=T`), a host
    /// name with an optional port (TLS), or an IP address with an optional
    /// port (no TLS, as there's no certificate for a bare address; port
    /// [`DEFAULT_PLAIN_PORT`] by default). `token` overrides one in the URL.
    pub fn custom(input: &str, token: Option<&str>) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            bail!("no relay given");
        }
        let url = if input.contains("://") {
            input.to_owned()
        } else {
            let (hostport, query) = input.split_once('?').unwrap_or((input, ""));
            let hostport = hostport.trim_end_matches('/');
            let plain = match hostport.parse::<std::net::SocketAddr>() {
                Ok(_) => Some(hostport.to_owned()),
                Err(_) => {
                    let bare = hostport.trim_start_matches('[').trim_end_matches(']');
                    match bare.parse::<std::net::IpAddr>() {
                        Ok(std::net::IpAddr::V6(ip)) => {
                            Some(format!("[{ip}]:{DEFAULT_PLAIN_PORT}"))
                        }
                        Ok(ip) => Some(format!("{ip}:{DEFAULT_PLAIN_PORT}")),
                        Err(_) => None,
                    }
                }
            };
            let base = match plain {
                Some(addr) => format!("http://{addr}/"),
                None => format!("https://{hostport}/"),
            };
            if query.is_empty() {
                base
            } else {
                format!("{base}?{query}")
            }
        };
        let mut url = url::Url::parse(&url).with_context(|| format!("invalid relay {input:?}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            bail!("invalid relay {input:?}: want http(s)://host[:port]/");
        }
        let in_url = url
            .query_pairs()
            .find(|(k, _)| k == "token")
            .map(|(_, v)| v.into_owned());
        url.set_query(None);
        let token = token
            .map(str::to_owned)
            .or(in_url)
            .filter(|t| !t.is_empty())
            // naming the qrtx relay itself needs no token
            .or_else(|| {
                RelayInfo::qrtx()
                    .filter(|q| same_relay(q.url.as_str(), url.as_str()))?
                    .token
            });
        Ok(Self {
            url: url.to_string(),
            token,
            ms: None,
            custom: true,
        })
    }

    pub fn relay_url(&self) -> Result<RelayUrl> {
        RelayUrl::from_str(&self.url).with_context(|| format!("invalid relay {:?}", self.url))
    }

    /// What an endpoint that doesn't have this relay configured dials it at:
    /// the token rides along in the URL.
    pub fn dial_url(&self) -> Result<RelayUrl> {
        let mut url: url::Url = self.relay_url()?.into();
        if let Some(token) = &self.token {
            url.query_pairs_mut().clear().append_pair("token", token);
        }
        Ok(url.into())
    }

    /// For an endpoint's relay map.
    pub fn config(&self) -> Result<RelayConfig> {
        let url = self.relay_url()?;
        // relays without TLS have no QUIC address discovery either
        let quic = (url.scheme() == "https").then(|| RelayQuicConfig::new(DEFAULT_RELAY_QUIC_PORT));
        let config = RelayConfig::new(url, quic);
        Ok(match &self.token {
            Some(token) => config.with_auth_token(token.clone()),
            None => config,
        })
    }

    fn tls(&self) -> bool {
        self.url.starts_with("https://")
    }

    /// The relay name to show people.
    pub fn host(&self) -> String {
        url::Url::parse(&self.url)
            .ok()
            .and_then(|u| {
                let host = u.host_str()?.trim_end_matches('.').to_owned();
                Some(match u.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host,
                })
            })
            .unwrap_or_else(|| self.url.clone())
    }
}

/// Two spellings of one relay compare equal: case, a trailing dot in the
/// host name and the query don't matter.
pub fn same_relay(a: &str, b: &str) -> bool {
    key(a) == key(b)
}

fn key(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => format!(
            "{}://{}:{}{}",
            u.scheme(),
            u.host_str()
                .unwrap_or("")
                .trim_end_matches('.')
                .to_ascii_lowercase(),
            u.port_or_known_default().unwrap_or(0),
            u.path().trim_end_matches('/')
        ),
        Err(_) => url.to_owned(),
    }
}

/// What `endpoint` tells about its relays: `ours` (what it was set up with,
/// as spelled to others) with the round trips it measured, then `custom`.
pub fn report(
    endpoint: &Endpoint,
    home: Option<&RelayUrl>,
    ours: &[RelayInfo],
    custom: Option<&RelayInfo>,
    any: bool,
    plain: bool,
) -> Relays {
    let report = endpoint.net_report().get();
    let ms = |url: &str| {
        let report = report.as_ref()?;
        report
            .relay_latency
            .iter()
            .filter(|(_, u, _)| same_relay(u.as_str(), url))
            .map(|(_, _, d)| d.as_millis().clamp(1, u32::MAX as u128) as u32)
            .min()
    };
    Relays {
        home: home.map(|h| h.to_string()),
        known: ours
            .iter()
            .map(|r| RelayInfo {
                ms: ms(&r.url),
                ..r.clone()
            })
            .chain(custom.cloned())
            .collect(),
        any,
        plain,
    }
}

/// Why an endpoint's relay hasn't let it in.
#[derive(Debug)]
pub struct NotIn {
    /// It answered, and said no (e.g. no allowance left).
    pub refused: bool,
    pub why: String,
}

impl std::fmt::Display for NotIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.refused {
            write!(f, "refused: {}", self.why)
        } else {
            f.write_str(&self.why)
        }
    }
}

impl std::error::Error for NotIn {}

/// Wait up to `wait` for `endpoint`'s relay to let it in; no longer than it
/// takes to say no.
pub async fn admitted(endpoint: &Endpoint, wait: std::time::Duration) -> Result<(), NotIn> {
    use n0_future::StreamExt as _;
    let mut statuses = endpoint.home_relay_status().stream();
    let refused = async {
        while let Some(list) = statuses.next().await {
            if list.iter().any(|s| s.auth_denied_reason().is_some()) {
                return;
            }
        }
        std::future::pending::<()>().await
    };
    let online = async {
        n0_future::future::or(
            async {
                endpoint.online().await;
                true
            },
            async {
                refused.await;
                false
            },
        )
        .await
    };
    match n0_future::time::timeout(wait, online).await {
        Ok(true) => Ok(()),
        _ => Err(not_in(endpoint)),
    }
}

/// Why `endpoint` isn't online, as its home relay tells.
pub fn not_in(endpoint: &Endpoint) -> NotIn {
    let status = endpoint.home_relay_status().get();
    if let Some(reason) = status.iter().find_map(|s| s.auth_denied_reason()) {
        return NotIn {
            refused: true,
            why: reason.to_owned(),
        };
    }
    NotIn {
        refused: false,
        why: status
            .iter()
            .find_map(|s| s.last_error().map(|e| format!("{e:#}")))
            .unwrap_or_else(|| "it didn't answer".into()),
    }
}

/// What to dial `target` at: as we have it configured (`ours`, as we spell
/// them), else with its token in the URL.
pub fn dial_url(target: &RelayInfo, ours: &[RelayUrl]) -> Result<RelayUrl> {
    match ours.iter().find(|o| same_relay(o.as_str(), &target.url)) {
        Some(ours) => Ok(ours.clone()),
        None => target.dial_url(),
    }
}

/// Whether `url` (or a host name as [`RelayInfo::host`] gives it) is the
/// qrtx relay.
pub fn is_qrtx(url: &str) -> bool {
    if !url.contains("://") {
        return RelayInfo::qrtx().is_some_and(|q| q.host() == url);
    }
    !QRTX_RELAY_URL.is_empty() && same_relay(url, QRTX_RELAY_URL)
}

/// Pick the relay a tunnel goes through. `custom` is one the person pairing
/// the devices asked for. `None`: go with the acceptor's home relay as it is.
pub fn choose(custom: Option<&RelayInfo>, acceptor: &Relays, dialer: &Relays) -> Option<RelayInfo> {
    let home = acceptor.home.as_deref();
    let usable = |r: &RelayInfo| {
        (r.tls() || (acceptor.plain && dialer.plain))
            && (acceptor.any || home.is_some_and(|h| same_relay(h, &r.url)))
    };
    let customs = custom
        .into_iter()
        .chain(acceptor.known.iter().filter(|r| r.custom))
        .chain(dialer.known.iter().filter(|r| r.custom));
    for r in customs {
        if usable(r) {
            return Some(RelayInfo {
                ms: None,
                ..r.clone()
            });
        }
    }
    if !acceptor.any {
        return None;
    }
    // the qrtx relay whenever both reach it, however far: n0's throttle
    let mut best: Option<((bool, u32), &RelayInfo)> = None;
    for a in &acceptor.known {
        let Some(a_ms) = a.ms else { continue };
        let Some(d_ms) = dialer
            .known
            .iter()
            .find(|d| same_relay(&d.url, &a.url))
            .and_then(|d| d.ms)
        else {
            continue;
        };
        if !usable(a) {
            continue;
        }
        let mut ms = a_ms + d_ms;
        if home.is_some_and(|h| same_relay(h, &a.url)) {
            ms = ms.saturating_sub(HOME_BONUS_MS);
        }
        let score = (!is_qrtx(&a.url), ms);
        if best.is_none_or(|(s, _)| score < s) {
            best = Some((score, a));
        }
    }
    // nothing both measured, e.g. one couldn't get onto the qrtx relay and
    // the other is on it alone: wait where the dialer is. Not if that's the
    // qrtx relay, which the acceptor would have measured if it could use it.
    let pick = match best {
        Some((_, pick)) => pick,
        None => dialer
            .home
            .as_deref()
            .filter(|h| !is_qrtx(h))
            .and_then(|h| dialer.known.iter().find(|d| same_relay(&d.url, h)))
            .filter(|d| usable(d))?,
    };
    if home.is_some_and(|h| same_relay(h, &pick.url)) {
        return None;
    }
    Some(RelayInfo {
        ms: None,
        custom: false,
        ..pick.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const N0_EU: &str = "https://euc1-1.relay.n0.iroh-canary.iroh.link./";
    const N0_US: &str = "https://use1-1.relay.n0.iroh-canary.iroh.link./";

    fn r(url: &str, ms: u32) -> RelayInfo {
        RelayInfo {
            url: url.into(),
            token: None,
            ms: Some(ms),
            custom: false,
        }
    }

    fn device(home: &str, known: Vec<RelayInfo>) -> Relays {
        Relays {
            home: Some(home.into()),
            known,
            any: true,
            plain: true,
        }
    }

    #[test]
    fn custom_qrtx_gets_its_token() {
        let r = RelayInfo::custom("relay.qrtx.lol", None).unwrap();
        assert_eq!(r.token.as_deref(), Some(QRTX_RELAY_TOKEN));
        let r = RelayInfo::custom("https://relay.qrtx.lol", None).unwrap();
        assert_eq!(r.token.as_deref(), Some(QRTX_RELAY_TOKEN));
        let r = RelayInfo::custom("relay.qrtx.lol?token=other", None).unwrap();
        assert_eq!(r.token.as_deref(), Some("other"));
        assert_eq!(
            RelayInfo::custom("relay.example.com", None).unwrap().token,
            None
        );
    }

    #[test]
    fn parses_custom_relays() {
        let c = |s| RelayInfo::custom(s, None).unwrap();
        assert_eq!(c("relay.example.com").url, "https://relay.example.com/");
        assert_eq!(
            c("relay.example.com:8443").url,
            "https://relay.example.com:8443/"
        );
        assert_eq!(c("10.0.0.5").url, "http://10.0.0.5:3340/");
        assert_eq!(c("10.0.0.5:80").url, "http://10.0.0.5/");
        assert_eq!(c("[::1]:3340").url, "http://[::1]:3340/");
        assert_eq!(c("::1").url, "http://[::1]:3340/");
        let t = c("https://relay.example.com/?token=abc");
        assert_eq!(
            (t.url.as_str(), t.token.as_deref()),
            ("https://relay.example.com/", Some("abc"))
        );
        let t = c("10.0.0.5?token=abc");
        assert_eq!(
            (t.url.as_str(), t.token.as_deref()),
            ("http://10.0.0.5:3340/", Some("abc"))
        );
        let t = RelayInfo::custom("relay.example.com", Some("x")).unwrap();
        assert_eq!(t.token.as_deref(), Some("x"));
        assert!(t.custom);
        assert!(RelayInfo::custom("", None).is_err());
        assert!(RelayInfo::custom("ftp://x/", None).is_err());
    }

    #[test]
    fn token_rides_in_the_dial_url() {
        let t = RelayInfo::custom("relay.example.com?token=a b", None).unwrap();
        assert_eq!(
            t.dial_url().unwrap().as_str(),
            "https://relay.example.com/?token=a+b"
        );
        let plain = RelayInfo::custom("relay.example.com", None).unwrap();
        assert_eq!(
            plain.dial_url().unwrap().as_str(),
            "https://relay.example.com/"
        );
    }

    #[test]
    fn spellings() {
        assert!(same_relay(
            N0_EU,
            "https://EUC1-1.relay.n0.iroh-canary.iroh.link/"
        ));
        assert!(same_relay(
            "https://relay.qrtx.lol",
            "https://relay.qrtx.lol:443/?token=x"
        ));
        assert!(!same_relay(
            "https://relay.qrtx.lol/",
            "http://relay.qrtx.lol/"
        ));
    }

    #[test]
    fn prefers_the_qrtx_relay_whenever_both_reach_it() {
        let a = device(
            N0_EU,
            vec![r(N0_EU, 20), r(N0_US, 100), r(QRTX_RELAY_URL, 300)],
        );
        let b = device(
            N0_EU,
            vec![r(N0_EU, 25), r(N0_US, 110), r(QRTX_RELAY_URL, 310)],
        );
        // far away, but n0's throttle
        assert_eq!(choose(None, &a, &b).unwrap().url, QRTX_RELAY_URL);
        // already home: nothing to do
        let a = device(QRTX_RELAY_URL, vec![r(QRTX_RELAY_URL, 30)]);
        let b = device(QRTX_RELAY_URL, vec![r(QRTX_RELAY_URL, 35)]);
        assert_eq!(choose(None, &a, &b), None);
        // b can't reach it: the quickest of the rest
        let b = device(
            N0_US,
            vec![
                r(N0_EU, 90),
                r(N0_US, 10),
                RelayInfo {
                    ms: None,
                    ..r(QRTX_RELAY_URL, 0)
                },
            ],
        );
        let a = device(
            N0_EU,
            vec![r(N0_EU, 10), r(N0_US, 90), r(QRTX_RELAY_URL, 30)],
        );
        assert_eq!(choose(None, &a, &b), None);
        let a = device(
            N0_EU,
            vec![r(N0_EU, 10), r(N0_US, 40), r(QRTX_RELAY_URL, 30)],
        );
        assert_eq!(choose(None, &a, &b).unwrap().url, N0_US);
    }

    #[test]
    fn meets_a_dialer_that_cant_use_the_qrtx_relay() {
        // a is on the qrtx relay alone, b never got onto it
        let a = device(QRTX_RELAY_URL, vec![r(QRTX_RELAY_URL, 30)]);
        let b = device(N0_US, vec![r(N0_EU, 90), r(N0_US, 10)]);
        assert_eq!(choose(None, &a, &b).unwrap().url, N0_US);
        // the other way round, a stays put: b dials it where it is
        assert_eq!(choose(None, &b, &a), None);
        // a page can't move
        let page = Relays {
            any: false,
            ..a.clone()
        };
        assert_eq!(choose(None, &page, &b), None);
    }

    #[test]
    fn picks_what_suits_both() {
        // a's closest relay is far from b
        let a = device(N0_EU, vec![r(N0_EU, 10), r(N0_US, 90)]);
        let b = device(N0_US, vec![r(N0_EU, 200), r(N0_US, 10)]);
        assert_eq!(choose(None, &a, &b).unwrap().url, N0_US);
        // unmeasured relays don't count
        let b = device(
            N0_US,
            vec![
                r(N0_US, 10),
                RelayInfo {
                    ms: None,
                    ..r(N0_EU, 0)
                },
            ],
        );
        assert_eq!(choose(None, &a, &b).unwrap().url, N0_US);
    }

    #[test]
    fn custom_relays_win() {
        let a = device(N0_EU, vec![r(N0_EU, 10)]);
        let b = device(N0_EU, vec![r(N0_EU, 10)]);
        let lan = RelayInfo::custom("192.168.1.2", Some("t")).unwrap();
        let pick = choose(Some(&lan), &a, &b).unwrap();
        assert_eq!(
            (pick.url.as_str(), pick.token.as_deref()),
            ("http://192.168.1.2:3340/", Some("t"))
        );
        // a device's own custom relay, if the page has none
        let mut b2 = b.clone();
        b2.known.push(lan.clone());
        assert_eq!(choose(None, &a, &b2).unwrap().url, lan.url);
        // no plain relays for browsers
        let browser = Relays {
            plain: false,
            ..b.clone()
        };
        assert_eq!(choose(Some(&lan), &a, &browser), None);
        let tls = RelayInfo::custom("relay.example.com", None).unwrap();
        assert_eq!(choose(Some(&tls), &a, &browser).unwrap().url, tls.url);
    }

    #[test]
    fn fixed_acceptors_keep_their_home() {
        let page = Relays {
            any: false,
            ..device(N0_EU, vec![r(N0_EU, 10), r(QRTX_RELAY_URL, 10)])
        };
        let b = device(N0_US, vec![r(N0_EU, 10), r(QRTX_RELAY_URL, 1)]);
        assert_eq!(choose(None, &page, &b), None);
        let other = RelayInfo::custom("relay.example.com", None).unwrap();
        assert_eq!(choose(Some(&other), &page, &b), None);
        let home = RelayInfo::custom(N0_EU, None).unwrap();
        assert_eq!(choose(Some(&home), &page, &b).unwrap().url, N0_EU);
    }

    #[test]
    fn baked_in_relay_parses() {
        let q = RelayInfo::qrtx().unwrap();
        assert!(q.token.is_some());
        assert!(q.config().unwrap().quic.is_some());
    }
}

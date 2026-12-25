//! The side that shows a code, shared by the CLI and the web page: check that
//! whoever dials in has seen the code, then let them introduce one peer.

use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use iroh::{
    EndpointId, RelayUrl,
    endpoint::{RecvStream, SendStream},
};

use crate::{
    DeviceMsg, PhoneMsg, Role, Ticket, decode_id, encode_id, read_msg,
    relay::{RelayInfo, Relays},
    secret_matches, write_msg,
};

/// The other end of the tunnel, as introduced to us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub id: EndpointId,
    /// With `dial`: where to dial them.
    pub relay: Option<RelayInfo>,
    pub name: String,
    pub role: Role,
    /// Whether we dial them (otherwise they dial us).
    pub dial: bool,
    /// Otherwise, the relay to wait for them on (if not our home relay).
    pub via: Option<RelayInfo>,
}

impl Peer {
    pub fn label(&self) -> String {
        format!("{} [{}]", self.name, self.id.fmt_short())
    }
}

/// A device showing a code. Accepts exactly one peer.
#[derive(Debug)]
pub struct Host {
    pub id: EndpointId,
    pub role: Role,
    pub name: String,
    /// What this device does, shown to whoever scans it.
    pub detail: String,
    secret: [u8; 16],
    needs_peer: Option<(Role, String)>,
    peer: OnceLock<Peer>,
}

impl Host {
    /// With `needs_peer`, only peers with that role are accepted; others get the message.
    pub fn new(
        id: EndpointId,
        role: Role,
        name: String,
        detail: String,
        needs_peer: Option<(Role, String)>,
    ) -> Self {
        Self {
            id,
            role,
            name,
            detail,
            secret: Ticket::random_secret(),
            needs_peer,
            peer: OnceLock::new(),
        }
    }

    pub fn ticket(&self, relay: Option<RelayUrl>) -> Ticket {
        Ticket::new(self.id, self.role, self.secret, relay)
    }

    /// Whether to let this endpoint open the tunnel to us: only the introduced
    /// peer, and only if it was told to dial.
    pub fn admits(&self, remote: EndpointId) -> bool {
        self.peer.get().is_some_and(|p| p.id == remote && !p.dial)
    }

    /// First half of a pairing session: the other side proves it has the code,
    /// we say who we are and what relays we see. Callers should put a timeout
    /// on this.
    pub async fn welcome(
        &self,
        send: &mut SendStream,
        recv: &mut RecvStream,
        relays: impl FnOnce() -> Relays,
    ) -> Result<()> {
        let Some(PhoneMsg::Auth { secret }) = read_msg(recv).await? else {
            bail!("expected auth message");
        };
        if !secret_matches(&self.secret, &secret) {
            bail!(
                "wrong secret: is this the QR code currently shown on {}?",
                self.name
            );
        }
        if self.peer.get().is_some() {
            bail!("{} is already paired", self.name);
        }
        let welcome = DeviceMsg::Welcome {
            role: self.role,
            name: self.name.clone(),
            detail: self.detail.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            relays: relays(),
        };
        write_msg(send, &welcome).await
    }

    /// Second half: wait to be introduced to a peer. `None` if the other side
    /// went away without doing so; we can then be scanned again. There's no
    /// timeout, the user may still be looking for the second code. Answer
    /// with [`Host::ready`] once set up.
    pub async fn meet(&self, recv: &mut RecvStream) -> Result<Option<Peer>> {
        let Ok(Some(msg)) = read_msg::<PhoneMsg>(recv).await else {
            return Ok(None);
        };
        let PhoneMsg::Pair {
            id,
            relay,
            role,
            name,
            dial,
            via,
        } = msg
        else {
            bail!("expected pair message");
        };
        if let Some(relay) = &relay {
            relay.relay_url().context("invalid peer relay")?;
        }
        let peer = Peer {
            id: decode_id(&id).context("invalid peer id")?,
            relay,
            name,
            role,
            dial,
            via: via.filter(|_| !dial),
        };
        self.settle(peer.clone())?;
        Ok(Some(peer))
    }

    /// Tell whoever paired us that we're on it: dialing, or waiting for the
    /// peer as `at` (an endpoint id and its relay).
    pub async fn ready(
        send: &mut SendStream,
        at: Option<(EndpointId, Option<RelayInfo>)>,
    ) -> Result<()> {
        let (id, relay) = match at {
            Some((id, relay)) => (Some(encode_id(&id)), relay),
            None => (None, None),
        };
        write_msg(send, &DeviceMsg::Ready { id, relay }).await
    }

    /// Check that a peer fits and make it ours. Works once.
    pub fn settle(&self, peer: Peer) -> Result<()> {
        if peer.id == self.id {
            bail!("both codes belong to {}; scan the other machine", self.name);
        }
        match self.role.dials(peer.role) {
            Err(why) => bail!(why),
            Ok(Some(expected)) if expected != peer.dial => {
                bail!("asked for the wrong dial direction")
            }
            Ok(_) => {}
        }
        if let Some((needed, why)) = &self.needs_peer
            && peer.role != *needed
        {
            bail!("{why}");
        }
        self.peer
            .set(peer)
            .map_err(|_| anyhow!("{} is already paired", self.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> EndpointId {
        iroh::SecretKey::generate().public()
    }

    fn host(role: Role, needs: Option<Role>) -> Host {
        let needs = needs.map(|r| (r, "wrong peer".to_owned()));
        Host::new(id(), role, "host".into(), String::new(), needs)
    }

    fn peer(role: Role, dial: bool) -> Peer {
        Peer {
            id: id(),
            relay: None,
            name: "peer".into(),
            role,
            dial,
            via: None,
        }
    }

    #[test]
    fn admits_only_the_introduced_peer_if_it_dials() {
        let h = host(Role::Recv, None);
        let p = peer(Role::Send, false);
        assert!(!h.admits(p.id), "nobody before pairing");
        h.settle(p.clone()).unwrap();
        assert!(h.admits(p.id));
        assert!(!h.admits(id()));

        let h = host(Role::Recv, None);
        let p = peer(Role::Send, true);
        h.settle(p.clone()).unwrap();
        assert!(!h.admits(p.id), "we dial them, they don't dial us");
    }

    #[test]
    fn pairs_once() {
        let h = host(Role::Recv, None);
        let first = peer(Role::Send, false);
        h.settle(first.clone()).unwrap();
        let second = peer(Role::Send, false);
        assert!(h.settle(second.clone()).is_err());
        assert!(h.admits(first.id) && !h.admits(second.id));
    }

    #[test]
    fn refuses_unsuitable_peers() {
        let h = host(Role::Recv, Some(Role::Send));
        assert!(h.settle(peer(Role::Recv, false)).is_err(), "both receive");
        let err = h.settle(peer(Role::Pipe, false)).unwrap_err();
        assert_eq!(err.to_string(), "wrong peer");
        let myself = Peer {
            id: h.id,
            ..peer(Role::Send, false)
        };
        assert!(h.settle(myself).is_err(), "can't pair with itself");
        // a refused peer doesn't use up the one pairing
        h.settle(peer(Role::Send, false)).unwrap();

        // listen-tcp never dials
        let h = host(Role::ListenTcp, None);
        assert!(h.settle(peer(Role::ConnectTcp, true)).is_err());
        h.settle(peer(Role::ConnectTcp, false)).unwrap();
    }
}

//! Who used how much: per connection, per session (iroh endpoint) and per
//! client IP per UTC day.
use std::{
    collections::HashMap,
    net::IpAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Bytes are charged to the shared counters in chunks of this size, so that
/// the hot path is one atomic add per read.
const BATCH: u64 = 256 * 1024;
/// Limits are for what people send; this much more (in percent) goes over
/// the wire for QUIC and the relay protocol (measured: about 6.5%).
const OVERHEAD_PERCENT: u64 = 8;

/// What one may relay, as payload; see [`OVERHEAD_PERCENT`].
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub session: u64,
    pub daily: u64,
}

impl Limits {
    fn wire(limit: u64) -> u64 {
        limit.saturating_add(limit / 100 * OVERHEAD_PERCENT)
    }
}

/// One client TCP connection.
#[derive(Debug)]
pub struct Conn {
    pub ip: IpAddr,
    /// Bytes not yet charged to the session and the IP.
    pending: AtomicU64,
    /// The iroh endpoint, once the relay handshake named it.
    session: Mutex<Option<String>>,
    /// Out of budget: stop relaying.
    cut: AtomicBool,
}

pub type ConnInfo = Arc<Conn>;

pub enum Charge {
    Ok,
    Over(String),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Usage {
    /// Days since the epoch (UTC) the `ips` counters are for.
    day: u64,
    ips: HashMap<IpAddr, u64>,
    /// Per session, with the day it was last used, to forget old ones.
    sessions: HashMap<String, (u64, u64)>,
}

#[derive(Debug)]
pub struct Ledger {
    limits: Limits,
    next: AtomicU64,
    conns: Mutex<HashMap<u64, ConnInfo>>,
    usage: Mutex<Usage>,
}

pub fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// What a client is counted as: its IPv4 address, or its IPv6 /64 (one
/// host usually gets a whole /64).
pub fn ip_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            let bits = u128::from(v6) & !((1u128 << 64) - 1);
            IpAddr::V6(bits.into())
        }
    }
}

impl Ledger {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            next: AtomicU64::new(1),
            conns: Mutex::default(),
            usage: Mutex::new(Usage {
                day: today(),
                ..Default::default()
            }),
        }
    }

    /// The saved counters, if any, else fresh ones.
    pub fn load(path: &Path, limits: Limits) -> Self {
        let ledger = Self::new(limits);
        if let Ok(data) = std::fs::read(path) {
            match serde_json::from_slice::<Usage>(&data) {
                Ok(usage) => *ledger.usage.lock().unwrap() = usage,
                Err(err) => tracing::warn!("ignoring {}: {err}", path.display()),
            }
        }
        ledger.roll(&mut ledger.usage.lock().unwrap());
        ledger
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.flush_all();
        let data = {
            let mut usage = self.usage.lock().unwrap();
            self.roll(&mut usage);
            serde_json::to_vec(&*usage)?
        };
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, data).with_context(|| format!("can't write {}", tmp.display()))?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// A new day: forget yesterday's per-IP counters and sessions idle for
    /// two days.
    fn roll(&self, usage: &mut Usage) {
        let day = today();
        if usage.day != day {
            usage.day = day;
            usage.ips.clear();
        }
        usage.sessions.retain(|_, (_, last)| *last + 2 > day);
    }

    pub fn open(&self, ip: IpAddr) -> (u64, ConnInfo) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let conn = Arc::new(Conn {
            ip,
            pending: AtomicU64::new(0),
            session: Mutex::new(None),
            cut: AtomicBool::new(false),
        });
        self.conns.lock().unwrap().insert(id, conn.clone());
        (id, conn)
    }

    pub fn conn(&self, id: u64) -> Option<ConnInfo> {
        self.conns.lock().unwrap().get(&id).cloned()
    }

    pub fn close(&self, id: u64) {
        if let Some(conn) = self.conns.lock().unwrap().remove(&id) {
            self.flush(&conn);
        }
    }

    /// The relay handshake named the connection's endpoint: allowed to use
    /// the relay?
    pub fn admit(&self, conn: &Conn, session: String) -> Result<(), String> {
        let mut usage = self.usage.lock().unwrap();
        self.roll(&mut usage);
        let ip_used = usage.ips.get(&conn.ip).copied().unwrap_or(0);
        if ip_used >= Limits::wire(self.limits.daily) {
            return Err(daily_message(self.limits.daily));
        }
        let day = usage.day;
        let entry = usage.sessions.entry(session.clone()).or_insert((0, day));
        entry.1 = day;
        if entry.0 >= Limits::wire(self.limits.session) {
            return Err(session_message(self.limits.session));
        }
        *conn.session.lock().unwrap() = Some(session);
        Ok(())
    }

    /// `n` more bytes went through `conn`.
    pub fn charge(&self, conn: &Conn, n: u64) -> Charge {
        if conn.cut.load(Ordering::Relaxed) {
            return Charge::Over("out of budget".into());
        }
        let pending = conn.pending.fetch_add(n, Ordering::Relaxed) + n;
        if pending < BATCH {
            return Charge::Ok;
        }
        match self.flush(conn) {
            None => Charge::Ok,
            Some(reason) => {
                conn.cut.store(true, Ordering::Relaxed);
                Charge::Over(reason)
            }
        }
    }

    /// Moves a connection's pending bytes to its session and IP; says why it
    /// has to stop, if it does.
    fn flush(&self, conn: &Conn) -> Option<String> {
        let n = conn.pending.swap(0, Ordering::Relaxed);
        let mut usage = self.usage.lock().unwrap();
        self.roll(&mut usage);
        let ip = usage.ips.entry(conn.ip).or_insert(0);
        *ip += n;
        let ip_used = *ip;
        let session_used = match conn.session.lock().unwrap().as_ref() {
            Some(session) => {
                let day = usage.day;
                let entry = usage.sessions.entry(session.clone()).or_insert((0, day));
                entry.0 += n;
                entry.1 = day;
                entry.0
            }
            None => 0,
        };
        if session_used >= Limits::wire(self.limits.session) {
            Some(session_message(self.limits.session))
        } else if ip_used >= Limits::wire(self.limits.daily) {
            Some(daily_message(self.limits.daily))
        } else {
            None
        }
    }

    fn flush_all(&self) {
        let conns: Vec<_> = self.conns.lock().unwrap().values().cloned().collect();
        for conn in conns {
            self.flush(&conn);
        }
    }

    #[cfg(test)]
    fn used(&self, ip: IpAddr, session: &str) -> (u64, u64) {
        self.flush_all();
        let usage = self.usage.lock().unwrap();
        (
            usage.ips.get(&ip).copied().unwrap_or(0),
            usage.sessions.get(session).map(|s| s.0).unwrap_or(0),
        )
    }
}

fn session_message(limit: u64) -> String {
    format!(
        "this session used up its {} on the qrtx relay",
        human(limit)
    )
}

fn daily_message(limit: u64) -> String {
    format!(
        "this IP used up its {} for today (UTC) on the qrtx relay",
        human(limit)
    )
}

/// In the units it was given in, if it was a round number.
pub fn human(bytes: u64) -> String {
    const DECIMAL: [(&str, u64); 4] = [
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("kB", 1_000),
    ];
    let binary_round =
        bytes.is_multiple_of(1 << 20) || (bytes < 1 << 20 && bytes.is_multiple_of(1 << 10));
    for (unit, size) in DECIMAL {
        if bytes >= size && bytes.is_multiple_of(size / 10) && !binary_round {
            let v = bytes as f64 / size as f64;
            return format!("{v} {unit}");
        }
    }
    const UNITS: [(&str, u64); 4] = [
        ("TiB", 1 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    for (unit, size) in UNITS {
        if bytes >= size {
            let v = bytes as f64 / size as f64;
            return if v.fract() == 0.0 {
                format!("{v:.0} {unit}")
            } else {
                format!("{v:.1} {unit}")
            };
        }
    }
    format!("{bytes} B")
}

/// `1GiB`, `500MB`, `10 GiB`, `12345`.
pub fn parse_bytes(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().map_err(|_| format!("not a size: {s}"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1000,
        "kib" => 1 << 10,
        "m" | "mb" => 1_000_000,
        "mib" => 1 << 20,
        "g" | "gb" => 1_000_000_000,
        "gib" => 1 << 30,
        "t" | "tb" => 1_000_000_000_000,
        "tib" => 1 << 40,
        _ => return Err(format!("unknown unit in {s}")),
    };
    Ok((num * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_bytes("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse_bytes("10 GiB").unwrap(), 10 << 30);
        assert_eq!(parse_bytes("500MB").unwrap(), 500_000_000);
        assert_eq!(parse_bytes("1.5k").unwrap(), 1500);
        assert_eq!(parse_bytes("42").unwrap(), 42);
        assert!(parse_bytes("lots").is_err());
        assert_eq!(human(1 << 30), "1 GiB");
        assert_eq!(human(3 << 29), "1.5 GiB");
        assert_eq!(human(1_000_000_000), "1 GB");
        assert_eq!(human(10_000_000_000), "10 GB");
        assert_eq!(human(2_500_000), "2.5 MB");
    }

    #[test]
    fn ipv6_counts_per_64() {
        assert_eq!(ip_key(ip("2001:db8:1:2:3:4:5:6")), ip("2001:db8:1:2::"));
        assert_eq!(ip_key(ip("::ffff:1.2.3.4")), ip("1.2.3.4"));
    }

    #[test]
    fn session_limit() {
        let ledger = Ledger::new(Limits {
            session: 1 << 20,
            daily: 1 << 30,
        });
        let (_, conn) = ledger.open(ip("1.2.3.4"));
        ledger.admit(&conn, "a".into()).unwrap();
        let mut cut = false;
        for _ in 0..(2 << 20) / 4096 {
            if let Charge::Over(_) = ledger.charge(&conn, 4096) {
                cut = true;
                break;
            }
        }
        assert!(cut);
        let (ip_used, used) = ledger.used(ip("1.2.3.4"), "a");
        let wire = Limits::wire(1 << 20);
        assert!((wire..wire + BATCH).contains(&used), "{used}");
        assert_eq!(ip_used, used);
        // the same session can't come back on a new connection
        let (_, again) = ledger.open(ip("1.2.3.4"));
        assert!(ledger.admit(&again, "a".into()).is_err());
        // a new one can
        let (_, other) = ledger.open(ip("1.2.3.4"));
        ledger.admit(&other, "b".into()).unwrap();
    }

    #[test]
    fn daily_limit() {
        let ledger = Ledger::new(Limits {
            session: 1 << 30,
            daily: 3 << 20,
        });
        for session in ["a", "b", "c", "d"] {
            let (id, conn) = ledger.open(ip("1.2.3.4"));
            if ledger.admit(&conn, session.into()).is_err() {
                assert_eq!(session, "d");
                // someone else is fine
                let (_, other) = ledger.open(ip("5.6.7.8"));
                ledger.admit(&other, "e".into()).unwrap();
                return;
            }
            while let Charge::Ok = ledger.charge(&conn, 64 << 10) {
                if ledger.used(ip("1.2.3.4"), session).1 >= Limits::wire(1 << 20) {
                    break;
                }
            }
            ledger.close(id);
        }
        panic!("the daily limit never kicked in");
    }

    #[test]
    fn survives_restart() {
        let dir = std::env::temp_dir().join(format!("qrtx-relay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage.json");
        let limits = Limits {
            session: 1 << 30,
            daily: 1 << 30,
        };
        let ledger = Ledger::new(limits);
        let (_, conn) = ledger.open(ip("1.2.3.4"));
        ledger.admit(&conn, "a".into()).unwrap();
        ledger.charge(&conn, 1000);
        ledger.save(&path).unwrap();
        let loaded = Ledger::load(&path, limits);
        assert_eq!(loaded.used(ip("1.2.3.4"), "a"), (1000, 1000));
        std::fs::remove_dir_all(dir).ok();
    }
}

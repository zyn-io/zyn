//! What a small public server needs so strangers cannot hold it open.
//!
//! A per-read timeout is not enough: a client sending one byte every 29
//! seconds never trips a 30-second one, and keeps its thread and its place
//! for as long as it likes. So every request here runs against a
//! [`Deadline`] — a moment after which it is dropped, however it is
//! trickling — and every connection takes a [`Ticket`] from a [`Gate`] that
//! caps connections in total and per peer, and gives the place back on drop,
//! a panic included (audit AUX-1, AUX-6 and their review).
//!
//! Loopback peers share only the total cap: behind nginx or an SSH tunnel
//! every client arrives from 127.0.0.1, and a per-peer cap there would be a
//! cap on everyone.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The slowest a body or a reply may move once it has started: below this a
/// transfer of `n` bytes is given `n / MIN_BYTES_PER_SEC` seconds on top of
/// the head's allowance, and then it is dropped.
pub const MIN_BYTES_PER_SEC: u64 = 16 << 10;

/// A moment after which a request is abandoned.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Instant);

impl Deadline {
    pub fn after(d: Duration) -> Deadline {
        Deadline(Instant::now() + d)
    }

    /// `base` plus the time `bytes` take at the slowest allowed rate.
    pub fn for_bytes(base: Duration, bytes: u64) -> Deadline {
        Deadline::after(base + Duration::from_secs(bytes / MIN_BYTES_PER_SEC))
    }

    /// Point both socket timeouts at what is left, or fail if nothing is.
    pub fn arm(&self, s: &TcpStream) -> std::io::Result<()> {
        let left = self.0.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "request deadline passed"));
        }
        s.set_read_timeout(Some(left))?;
        s.set_write_timeout(Some(left))
    }

    /// One `read`, by the deadline.
    pub fn read(&self, s: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
        self.arm(s)?;
        s.read(buf)
    }

    /// `read_exact`, by the deadline, however the bytes trickle in.
    pub fn read_exact(&self, s: &mut TcpStream, mut buf: &mut [u8]) -> std::io::Result<()> {
        while !buf.is_empty() {
            match self.read(s, buf)? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                n => buf = &mut buf[n..],
            }
        }
        Ok(())
    }

    /// `write_all`, by the deadline, a chunk at a time so a slow reader is
    /// cut off when the time is up rather than when one write gives up.
    pub fn write_all(&self, s: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
        for chunk in bytes.chunks(16 << 10) {
            self.arm(s)?;
            s.write_all(chunk)?;
        }
        Ok(())
    }

    /// Copy all of `from` to `s`, by the deadline.
    pub fn copy(&self, from: &mut impl Read, s: &mut TcpStream) -> std::io::Result<()> {
        let mut buf = vec![0u8; 16 << 10];
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            self.arm(s)?;
            s.write_all(&buf[..n])?;
        }
    }
}

/// A deadline for a body whose length the client declared: `base` from the
/// start, extended only as bytes actually arrive (by their time at
/// `MIN_BYTES_PER_SEC`). Declaring a large body and trickling it buys
/// nothing past `base`, and the buffer grows with what came, not with what
/// was promised.
pub struct Progress {
    start: Instant,
    base: Duration,
    received: u64,
}

impl Progress {
    pub fn new(base: Duration) -> Progress {
        Progress { start: Instant::now(), base, received: 0 }
    }

    fn deadline(&self) -> Deadline {
        let earned = Duration::from_millis(self.received.saturating_mul(1000) / MIN_BYTES_PER_SEC);
        Deadline(self.start + self.base + earned)
    }

    /// One `read`, by the deadline as it stands.
    pub fn read(&mut self, s: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.deadline().read(s, buf)?;
        self.received += n as u64;
        Ok(n)
    }

    /// Exactly `n` bytes, appended to `into` as they arrive.
    pub fn read_into(&mut self, s: &mut TcpStream, into: &mut Vec<u8>, n: usize) -> std::io::Result<()> {
        let mut chunk = [0u8; 16 << 10];
        let mut left = n;
        while left > 0 {
            let want = left.min(chunk.len());
            match self.read(s, &mut chunk[..want])? {
                0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                got => {
                    into.extend_from_slice(&chunk[..got]);
                    left -= got;
                }
            }
        }
        Ok(())
    }
}

/// Connections allowed at once: in total, and per peer.
pub struct Gate {
    max_total: usize,
    max_per_peer: usize,
    held: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// Why a connection was not let in.
#[derive(Debug, PartialEq, Eq)]
pub enum Full {
    Total,
    Peer,
}

/// A place at the [`Gate`], given back on drop.
pub struct Ticket {
    gate: Arc<Gate>,
    peer: Option<IpAddr>,
}

/// The key a peer is counted under: an IPv6 peer by its /64, since one host
/// usually has the whole prefix; loopback by nothing (see the module note).
fn peer_key(ip: IpAddr) -> Option<IpAddr> {
    match ip {
        ip if ip.is_loopback() => None,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) if v4.is_loopback() => None,
            Some(v4) => Some(IpAddr::V4(v4)),
            None => {
                let s = v6.segments();
                Some(IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0)))
            }
        },
        v4 => Some(v4),
    }
}

impl Gate {
    pub fn new(max_total: usize, max_per_peer: usize) -> Arc<Gate> {
        Arc::new(Gate { max_total, max_per_peer, held: Mutex::new((0, HashMap::new())) })
    }

    /// A place for a connection from `ip`, or why there is none.
    pub fn admit(self: &Arc<Gate>, ip: IpAddr) -> Result<Ticket, Full> {
        let mut h = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if h.0 >= self.max_total {
            return Err(Full::Total);
        }
        let peer = peer_key(ip);
        if let Some(p) = peer {
            let n = h.1.entry(p).or_insert(0);
            if *n >= self.max_per_peer {
                return Err(Full::Peer);
            }
            *n += 1;
        }
        h.0 += 1;
        Ok(Ticket { gate: Arc::clone(self), peer })
    }

    /// Connections held now.
    pub fn held(&self) -> usize {
        self.held.lock().unwrap_or_else(|p| p.into_inner()).0
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut h = self.gate.held.lock().unwrap_or_else(|p| p.into_inner());
        h.0 -= 1;
        if let Some(p) = self.peer {
            if let Some(n) = h.1.get_mut(&p) {
                *n -= 1;
                if *n == 0 {
                    h.1.remove(&p);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// One peer takes at most its share; others still get in; places come
    /// back on drop.
    #[test]
    fn one_peer_cannot_take_more_than_its_share() {
        let g = Gate::new(10, 3);
        let mine: Vec<_> = (0..3).map(|_| g.admit(ip("203.0.113.7")).unwrap()).collect();
        assert_eq!(g.admit(ip("203.0.113.7")).err(), Some(Full::Peer));
        assert!(g.admit(ip("198.51.100.1")).is_ok());
        drop(mine);
        assert_eq!(g.held(), 0);
        assert!(g.admit(ip("203.0.113.7")).is_ok());
    }

    /// A host has its whole /64; counting each address would be no cap.
    #[test]
    fn an_ipv6_peer_is_counted_by_its_64() {
        let g = Gate::new(10, 2);
        let _a = g.admit(ip("2001:db8:1:2::1")).unwrap();
        let _b = g.admit(ip("2001:db8:1:2::ffff")).unwrap();
        assert_eq!(g.admit(ip("2001:db8:1:2:abcd::9")).err(), Some(Full::Peer));
        assert!(g.admit(ip("2001:db8:1:3::1")).is_ok());
    }

    /// Behind a proxy every client is loopback: only the total applies.
    #[test]
    fn loopback_shares_only_the_total() {
        let g = Gate::new(5, 1);
        let held: Vec<_> = (0..5).map(|_| g.admit(ip("127.0.0.1")).unwrap()).collect();
        assert_eq!(g.admit(ip("::1")).err(), Some(Full::Total));
        assert_eq!(g.admit(ip("203.0.113.7")).err(), Some(Full::Total));
        drop(held);
        assert!(g.admit(ip("::ffff:127.0.0.1")).is_ok());
    }

    /// A panic while holding a place still gives it back.
    #[test]
    fn a_panic_does_not_leak_a_place() {
        let g = Gate::new(1, 1);
        let g2 = Arc::clone(&g);
        let _ = std::thread::spawn(move || {
            let _t = g2.admit(ip("203.0.113.7")).unwrap();
            panic!("handler failed");
        })
        .join();
        assert_eq!(g.held(), 0);
        assert!(g.admit(ip("203.0.113.7")).is_ok());
    }

    /// A body declared large and trickled is given its base time, not the
    /// time its declared size would earn.
    #[test]
    fn a_declared_size_buys_no_time_that_was_not_sent() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for _ in 0..40 {
                if c.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let (mut s, _) = l.accept().unwrap();
        let start = Instant::now();
        let mut body = Vec::new();
        // "64 MiB coming" would have earned over an hour at the minimum rate.
        let e = Progress::new(Duration::from_millis(700)).read_into(&mut s, &mut body, 64 << 20).unwrap_err();
        assert!(matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock), "{e:?}");
        assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
        assert!(body.len() < 64, "the buffer holds what came, not what was promised");
    }

    /// A trickle that would beat any per-read timeout still meets the deadline.
    #[test]
    fn a_trickling_peer_is_cut_off_at_the_deadline() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            for _ in 0..40 {
                if c.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let (mut s, _) = l.accept().unwrap();
        let start = Instant::now();
        let mut buf = [0u8; 64];
        let e = Deadline::after(Duration::from_millis(700)).read_exact(&mut s, &mut buf).unwrap_err();
        assert!(matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock), "{e:?}");
        assert!(start.elapsed() < Duration::from_millis(1500), "{:?}", start.elapsed());
    }
}

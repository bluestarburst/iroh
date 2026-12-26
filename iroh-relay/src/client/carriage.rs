//! Happy Eyeballs race between the QUIC relay and the WebSocket relay.
//!
//! QUIC starts first. The WebSocket dial starts after
//! [`RELAY_QUIC_STAGGER`](crate::defaults::timeouts::RELAY_QUIC_STAGGER) unless
//! QUIC fails sooner. The first handshake to finish wins and dropping the
//! other future cancels that dial. A WebSocket win is remembered per local
//! network so the next dial on that network skips QUIC until the TTL, or until
//! the network identity changes.

use std::{
    fmt,
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    sync::Mutex,
};

use n0_future::{
    MaybeFuture,
    time::{Duration, Instant},
};

use crate::defaults::timeouts::UDP_RELAY_BLOCKED_TTL;

/// Which dial finished first.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CarriageWinner<T> {
    /// The dial that started immediately.
    Preferred(T),
    /// The dial that started after the stagger, or after the preferred dial failed.
    Fallback(T),
}

/// Identity of the local network used to reach a public UDP socket.
///
/// The key is the IPv4 default gateway, when Linux exposes one, plus the
/// source address the kernel would use. A network change produces a different
/// key, which drops a remembered UDP block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NetworkIdentity(String);

impl NetworkIdentity {
    pub(crate) fn current() -> Self {
        let gateway = default_gateway().unwrap_or_else(|| "none".to_string());
        // The kernel's ephemeral port changes every bind. The address identifies
        // the network; the port does not.
        let source = udp_source_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Self(format!("{gateway}|{source}"))
    }

    #[cfg(test)]
    pub(crate) fn for_test(label: &str) -> Self {
        Self(label.to_string())
    }
}

impl fmt::Display for NetworkIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Races `preferred` against a fallback that starts after `stagger`.
///
/// The fallback starts immediately when `preferred` fails. If both are ready
/// in the same poll, `preferred` wins. Returning drops the loser, which
/// cancels that attempt.
pub(crate) async fn race_preferred<T, E, P, F, S>(
    preferred: P,
    start_fallback: S,
    stagger: Duration,
) -> Result<CarriageWinner<T>, E>
where
    P: Future<Output = Result<T, E>>,
    S: FnOnce() -> F,
    F: Future<Output = Result<T, E>>,
{
    tokio::pin!(preferred);
    let mut start_fallback = Some(start_fallback);
    let sleep = n0_future::time::sleep(stagger);
    tokio::pin!(sleep);
    let fallback = MaybeFuture::None;
    tokio::pin!(fallback);
    let mut preferred_done = false;
    let mut fallback_started = false;
    let mut fallback_done = false;
    let mut fallback_error: Option<E> = None;

    loop {
        tokio::select! {
            biased;
            result = &mut preferred, if !preferred_done => {
                match result {
                    Ok(value) => return Ok(CarriageWinner::Preferred(value)),
                    Err(err) => {
                        preferred_done = true;
                        if fallback_done {
                            return Err(fallback_error.unwrap_or(err));
                        }
                        if !fallback_started
                            && let Some(start) = start_fallback.take()
                        {
                            fallback.as_mut().set_future(start());
                            fallback_started = true;
                        }
                    }
                }
            }
            _ = &mut sleep, if !fallback_started && !preferred_done => {
                if let Some(start) = start_fallback.take() {
                    fallback.as_mut().set_future(start());
                    fallback_started = true;
                }
            }
            result = &mut fallback, if fallback_started && !fallback_done => {
                match result {
                    Ok(value) => return Ok(CarriageWinner::Fallback(value)),
                    Err(err) => {
                        fallback_done = true;
                        if preferred_done {
                            return Err(err);
                        }
                        fallback_error = Some(err);
                    }
                }
            }
        }
    }
}

struct UdpRelayBlock {
    network: NetworkIdentity,
    expires_at: Instant,
}

struct UdpRelayBlockCache {
    slot: Option<UdpRelayBlock>,
}

impl UdpRelayBlockCache {
    fn is_blocked(&mut self, network: &NetworkIdentity, now: Instant) -> bool {
        match &self.slot {
            Some(block) if &block.network == network && now < block.expires_at => true,
            Some(_) => {
                self.slot = None;
                false
            }
            None => false,
        }
    }

    fn remember(&mut self, network: NetworkIdentity, now: Instant, ttl: Duration) {
        self.slot = Some(UdpRelayBlock {
            network,
            expires_at: now + ttl,
        });
    }

    fn clear(&mut self, network: &NetworkIdentity) {
        if self
            .slot
            .as_ref()
            .is_some_and(|block| &block.network == network)
        {
            self.slot = None;
        }
    }
}

static UDP_RELAY_BLOCK: Mutex<UdpRelayBlockCache> = Mutex::new(UdpRelayBlockCache { slot: None });

fn cache() -> std::sync::MutexGuard<'static, UdpRelayBlockCache> {
    UDP_RELAY_BLOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn udp_relay_is_blocked(network: &NetworkIdentity) -> bool {
    cache().is_blocked(network, Instant::now())
}

pub(crate) fn remember_udp_relay_block(network: &NetworkIdentity) {
    cache().remember(network.clone(), Instant::now(), UDP_RELAY_BLOCKED_TTL);
}

pub(crate) fn clear_udp_relay_block(network: &NetworkIdentity) {
    cache().clear(network);
}

#[cfg(test)]
#[cfg_attr(not(feature = "server"), allow(dead_code))]
pub(crate) fn clear_udp_relay_block_slot() {
    cache().slot = None;
}

#[cfg(test)]
#[cfg_attr(not(feature = "server"), allow(dead_code))]
pub(crate) fn current_network_blocks_udp() -> bool {
    udp_relay_is_blocked(&NetworkIdentity::current())
}

#[cfg(test)]
#[cfg_attr(not(feature = "server"), allow(dead_code))]
pub(crate) fn carriage_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn default_gateway() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/net/route").ok()?;
        return gateway_from_proc_route(&text);
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn gateway_from_proc_route(text: &str) -> Option<String> {
    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let iface = cols.next()?;
        let destination = cols.next()?;
        let gateway = cols.next()?;
        if destination == "00000000" {
            let ip = decode_le_hex_ipv4(gateway)?;
            return Some(format!("{iface}/{ip}"));
        }
    }
    None
}

fn decode_le_hex_ipv4(hex: &str) -> Option<Ipv4Addr> {
    if hex.len() != 8 {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(value.to_le_bytes()))
}

/// Source address chosen for an outbound UDP packet, without sending one.
fn udp_source_addr() -> Option<SocketAddr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 7843)).ok()?;
    socket.local_addr().ok()
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use super::*;

    #[tokio::test]
    async fn quic_available_wins_and_does_not_start_websocket() {
        let started = Arc::new(AtomicBool::new(false));
        let started_flag = started.clone();
        let winner = race_preferred(
            async {
                n0_future::time::sleep(Duration::from_millis(20)).await;
                Ok::<_, &str>("quic")
            },
            || {
                started_flag.store(true, Ordering::SeqCst);
                async { Ok("websocket") }
            },
            Duration::from_millis(250),
        )
        .await
        .expect("preferred dial");
        assert_eq!(winner, CarriageWinner::Preferred("quic"));
        assert!(!started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn quic_wins_when_both_dials_are_immediately_ready() {
        let winner = race_preferred(
            async { Ok::<_, &str>("quic") },
            || async { Ok("websocket") },
            Duration::from_millis(250),
        )
        .await
        .expect("preferred dial");
        assert_eq!(winner, CarriageWinner::Preferred("quic"));
    }

    #[tokio::test]
    async fn blocked_udp_falls_back_in_under_one_second_and_cancels_quic() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let started = std::time::Instant::now();
        let connect = race_preferred(
            async move {
                struct CancelOnDrop(Arc<AtomicBool>);
                impl Drop for CancelOnDrop {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _cancel = CancelOnDrop(flag);
                pending::<Result<&'static str, &'static str>>().await
            },
            || async {
                n0_future::time::sleep(Duration::from_millis(20)).await;
                Ok("websocket")
            },
            Duration::from_millis(250),
        );
        let winner = n0_future::time::timeout(Duration::from_secs(1), connect)
            .await
            .expect("fallback finished within 1s")
            .expect("websocket dial");
        assert_eq!(winner, CarriageWinner::Fallback("websocket"));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(cancelled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn websocket_failure_still_allows_quic_to_win() {
        let winner = race_preferred(
            async {
                n0_future::time::sleep(Duration::from_millis(40)).await;
                Ok::<_, &str>("quic")
            },
            || async { Err("websocket down") },
            Duration::from_millis(10),
        )
        .await
        .expect("quic dial");
        assert_eq!(winner, CarriageWinner::Preferred("quic"));
    }

    #[tokio::test]
    async fn quic_failure_starts_websocket_without_the_stagger() {
        let started = std::time::Instant::now();
        let winner = race_preferred(
            async { Err::<&str, _>("quic down") },
            || async { Ok("websocket") },
            Duration::from_millis(250),
        )
        .await
        .expect("fallback dial");
        assert_eq!(winner, CarriageWinner::Fallback("websocket"));
        assert!(started.elapsed() < std::time::Duration::from_millis(150));
    }

    #[test]
    fn udp_block_is_cleared_when_the_network_changes_and_when_it_expires() {
        let mut cache = UdpRelayBlockCache { slot: None };
        let now = Instant::now();
        let home = NetworkIdentity::for_test("home");
        let cafe = NetworkIdentity::for_test("cafe");
        let ttl = Duration::from_secs(300);
        cache.remember(home.clone(), now, ttl);
        assert!(cache.is_blocked(&home, now + Duration::from_secs(299)));
        assert!(!cache.is_blocked(&cafe, now));
        assert!(cache.slot.is_none());

        cache.remember(home.clone(), now, ttl);
        cache.clear(&home);
        assert!(!cache.is_blocked(&home, now));

        cache.remember(home.clone(), now, ttl);
        assert!(!cache.is_blocked(&home, now + ttl + Duration::from_secs(1)));
        assert!(cache.slot.is_none());
    }

    #[test]
    fn proc_route_gateway_is_little_endian() {
        let text = "\
Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT
eth0 00000000 0101A8C0 0003 0 0 100 00000000 0 0 0
eth0 0001A8C0 00000000 0001 0 0 100 00FFFFFF 0 0 0
";
        assert_eq!(
            gateway_from_proc_route(text).as_deref(),
            Some("eth0/192.168.1.1")
        );
    }
}

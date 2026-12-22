//! Detection and fast-fail for a host without usable IPv6.
//!
//! The broker races IPv6 and IPv4 bridges by putting the IPv4 bridge behind
//! the IPv6 fallback. On a host with only link-local IPv6 the IPv6 leg still
//! fails immediately (WSAEACCES / ENETUNREACH), but the enclosing timeout and
//! bridge delay still charge the full wait before IPv4 is tried. Probing once
//! before dialing lets the route builder drop IPv6-only branches up front; the
//! per-flight gate also aborts still-pending IPv6-only branches as soon as a
//! definitive IPv6-unavailable error is observed during the dial.
//!
//! The probe is deliberately conservative: a preferred global unicast IPv6
//! address is required. A link-local address (or the ULA assigned to a tunnel
//! interface) does not mean IPv6 can reach a Geph bridge.

use std::{
    io,
    net::{IpAddr, Ipv6Addr},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use sillad::dialer::Dialer;
use tokio::sync::Notify;

#[cfg(not(windows))]
use std::net::{SocketAddr, SocketAddrV6, UdpSocket};

#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET6, AF_UNSPEC, IpDadStatePreferred, SOCKADDR_IN6},
};

/// A global IPv6 reachability probe target. Only the kernel route lookup is
/// used; no packet is sent because this is an unconnected UDP socket ask.
#[cfg(not(windows))]
const IPV6_PROBE_TARGET: SocketAddr = SocketAddr::V6(SocketAddrV6::new(
    Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888),
    53,
    0,
    0,
));

/// After a host-level IPv6 failure (no IPv6 stack/route), avoid retrying IPv6
/// branches for a short while. Destination-specific failures only abort the
/// current flight and are not latched process-wide.
const IPV6_SUPPRESS_FOR: Duration = Duration::from_secs(60);

static IPV6_SUPPRESSED_UNTIL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn suppression_slot() -> &'static Mutex<Option<Instant>> {
    IPV6_SUPPRESSED_UNTIL.get_or_init(|| Mutex::new(None))
}

/// Whether local IPv6 should be considered usable for this dial.
///
/// Cheap enough to call once per dial attempt: it only enumerates local
/// adapter addresses (or, off Windows, performs a local route lookup) and never
/// sends traffic. A recent definitive error suppresses IPv6 for
/// [`IPV6_SUPPRESS_FOR`] to avoid paying the same failure on every retry.
pub(crate) fn usable() -> bool {
    if is_suppressed() {
        return false;
    }
    probe_has_global_ipv6()
}

/// Whether a recent dial observed a host-level IPv6 failure (not merely one
/// unreachable destination). Used to bail out of an IPv6-only route only when
/// the failure was observed rather than inferred by a possibly wrong probe.
pub(crate) fn recently_unavailable() -> bool {
    is_suppressed()
}

fn is_suppressed() -> bool {
    let mut guard = suppression_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match *guard {
        Some(until) if Instant::now() < until => true,
        Some(_) => {
            *guard = None;
            false
        }
        None => false,
    }
}

/// Marks IPv6 as temporarily unusable after a conclusive connect error.
pub(crate) fn suppress_for_retry() {
    *suppression_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(Instant::now() + IPV6_SUPPRESS_FOR);
}

/// A working IPv6 TCP dial invalidates any previous short-lived suppression.
pub(crate) fn note_ipv6_success() {
    *suppression_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn probe_has_global_ipv6() -> bool {
    #[cfg(windows)]
    {
        windows_has_global_ipv6()
    }
    #[cfg(not(windows))]
    {
        // On a full-tunnel Unix/macOS VPN the default route belongs to the
        // utun and may carry a global-looking documentation/ULA address, so a
        // route-selected source does not tell us whether the physical NIC has
        // IPv6. Do not prune there; let the first IPv6 leaf error abort the
        // flight and classify from the real error instead of guessing wrong.
        if std::env::var_os("GEPH_VPN_BIND_IF6").is_some() {
            return true;
        }
        udp_route_probe_has_global_ipv6()
    }
}

/// Enumerates operational adapters and requires a preferred global-unicast
/// IPv6 address. Unlike a route probe this still sees the physical adapter's
/// global address while a full-tunnel manager's TUN also advertises a ULA.
#[cfg(windows)]
fn windows_has_global_ipv6() -> bool {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    // u64 storage guarantees the alignment required by IP_ADAPTER_ADDRESSES_LH.
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..3 {
        buf.resize((size as usize).div_ceil(8), 0);
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if ret != ERROR_SUCCESS {
            return false;
        }
        let mut adapter = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !adapter.is_null() {
            let a = unsafe { &*adapter };
            if a.OperStatus == IfOperStatusUp {
                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = unsafe { &*unicast };
                    if u.DadState == IpDadStatePreferred
                        && let Some(ip) = unsafe { sockaddr_in6_to_ip(u.Address.lpSockaddr) }
                        && is_usable_global_ipv6(ip)
                    {
                        return true;
                    }
                    unicast = u.Next;
                }
            }
            adapter = a.Next;
        }
        return false;
    }
    false
}

#[cfg(windows)]
unsafe fn sockaddr_in6_to_ip(
    sa: *const windows_sys::Win32::Networking::WinSock::SOCKADDR,
) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    if unsafe { (*sa).sa_family } != AF_INET6 {
        return None;
    }
    let sin6 = sa as *const SOCKADDR_IN6;
    let bytes = unsafe { (*sin6).sin6_addr.u.Byte };
    Some(IpAddr::V6(Ipv6Addr::from(bytes)))
}

/// Non-Windows fallback: a zero-payload UDP connect only performs the kernel's
/// source/route selection. A link-local or ULA source does not count.
#[cfg(not(windows))]
fn udp_route_probe_has_global_ipv6() -> bool {
    let bind = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0));
    let Ok(socket) = UdpSocket::bind(bind) else {
        return false;
    };
    if socket.connect(IPV6_PROBE_TARGET).is_err() {
        return false;
    }
    socket
        .local_addr()
        .is_ok_and(|addr| is_usable_global_ipv6(addr.ip()))
}

/// Whether `addr` is a globally routable IPv6 unicast address, as opposed to a
/// link-local, loopback, ULA, site-local, multicast, tunnel, documentation, or
/// special-purpose address.
pub(crate) fn is_usable_global_ipv6(addr: IpAddr) -> bool {
    let IpAddr::V6(v6) = addr else {
        return false;
    };
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() || v6.is_unicast_link_local() {
        return false;
    }
    let first = v6.segments()[0];
    // fc00::/7 unique-local (including the ULA assigned to Geph's own TUN) and
    // fec0::/10 deprecated site-local addresses cannot reach a global bridge.
    if (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfec0 {
        return false;
    }
    // Teredo (2001::/32) and 6to4 (2002::/16) addresses are tunnels over IPv4,
    // not evidence that a native IPv6 path to a bridge exists.
    if (first == 0x2001 && v6.segments()[1] == 0) || first == 0x2002 {
        return false;
    }
    // Documentation prefixes (RFC 3849 / RFC 9637) can appear on a VPN utun;
    // they are not proof of a working IPv6 uplink.
    if (first == 0x2001 && v6.segments()[1] == 0x0db8)
        || (first == 0x3fff && (v6.segments()[1] & 0xf000) == 0)
    {
        return false;
    }
    if v6.to_ipv4_mapped().is_some() {
        return false;
    }
    true
}

/// Whether a connect error should abort other IPv6-only branches in this dial.
///
/// Includes destination-specific failures (firewall/ACL or one unreachable
/// peer) so a route falls through to IPv4 right away. A single such error is
/// not enough to disable IPv6 for later dials; see [`is_ipv6_host_unavailable`].
pub(crate) fn is_ipv6_connect_failure(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(
            err.raw_os_error(),
            Some(10013 | 10047 | 10049 | 10050 | 10051 | 10065)
        )
    }
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(code)
                if code == libc::ENETUNREACH
                    || code == libc::EADDRNOTAVAIL
                    || code == libc::EAFNOSUPPORT
                    || code == libc::EHOSTUNREACH
                    || code == libc::ENETDOWN
        )
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = err;
        false
    }
}

/// Whether an error proves the host has no usable IPv6 stack/route at all.
///
/// Only these errors latch IPv6 off (briefly) for *subsequent* dials and allow
/// an IPv6-only route to fail fast. WSAEACCES (10013) and EADDRNOTAVAIL can be
/// per-destination firewall/ACL results on a host whose IPv6 works elsewhere,
/// and EHOSTUNREACH can be a single unreachable bridge; those are flight-local.
pub(crate) fn is_ipv6_host_unavailable(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(err.raw_os_error(), Some(10047 | 10050 | 10051))
    }
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(code)
                if code == libc::ENETUNREACH
                    || code == libc::EAFNOSUPPORT
                    || code == libc::ENETDOWN
        )
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = err;
        false
    }
}

pub(crate) fn ipv6_unavailable_error() -> io::Error {
    io::Error::new(io::ErrorKind::AddrNotAvailable, "local IPv6 is unavailable")
}

/// One dial's shared IPv6 failure signal.
///
/// A single conclusive IPv6 connect error cancels other IPv6-only branches that
/// are still sleeping in a timeout/delay wrapper, so a fallback reaches its IPv4
/// leg immediately instead of waiting for the rest of the IPv6 fallback tree.
#[derive(Clone, Default)]
pub(crate) struct Ipv6Flight {
    down: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl Ipv6Flight {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn mark_down(&self) {
        if !self.down.swap(true, Ordering::AcqRel) {
            self.notify.notify_waiters();
        }
    }

    pub(crate) fn is_down(&self) -> bool {
        self.down.load(Ordering::Acquire)
    }

    pub(crate) async fn wait_down(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before the check so a concurrent mark_down cannot be
            // lost between checking the flag and awaiting the notification.
            notified.as_mut().enable();
            if self.is_down() {
                return;
            }
            notified.await;
        }
    }
}

/// Aborts a dialer as soon as its flight reports that IPv6 is unavailable.
///
/// Only wrap subtrees that contain no IPv4 endpoints; mixed fallbacks must stay
/// alive so their IPv4 leg can proceed.
pub(crate) struct AbortOnIpv6Down<D> {
    inner: D,
    flight: Ipv6Flight,
}

impl<D> AbortOnIpv6Down<D> {
    pub(crate) fn new(inner: D, flight: Ipv6Flight) -> Self {
        Self { inner, flight }
    }
}

#[async_trait]
impl<D: Dialer> Dialer for AbortOnIpv6Down<D> {
    type P = D::P;

    async fn dial(&self) -> io::Result<Self::P> {
        if self.flight.is_down() {
            return Err(ipv6_unavailable_error());
        }
        tokio::select! {
            biased;
            result = self.inner.dial() => result,
            _ = self.flight.wait_down() => Err(ipv6_unavailable_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_global_unicast_ipv6_counts_as_usable() {
        for usable in [
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "2400:3200::1",
        ] {
            assert!(
                is_usable_global_ipv6(usable.parse().unwrap()),
                "{usable} should count as usable"
            );
        }
        for unusable in [
            "fe80::1",
            "fd00:6765::1",
            "fc00::1",
            "fec0::1",
            "::1",
            "::",
            "ff02::1",
            "2001:0:c612:5:10c5:1042:39ed:fffe",
            "2002:c000:0201::1",
            "2001:db8:6765::1",
            "3fff::1",
            "::ffff:192.0.2.1",
        ] {
            assert!(
                !is_usable_global_ipv6(unusable.parse().unwrap()),
                "{unusable} should not count as usable"
            );
        }
        assert!(!is_usable_global_ipv6("223.5.5.5".parse().unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn conclusive_windows_ipv6_errors_are_recognized() {
        for code in [10013, 10047, 10049, 10050, 10051, 10065] {
            assert!(is_ipv6_connect_failure(&io::Error::from_raw_os_error(code)));
        }
        for code in [10054, 10060, 10061, 111] {
            assert!(!is_ipv6_connect_failure(&io::Error::from_raw_os_error(
                code
            )));
        }
        for code in [10047, 10050, 10051] {
            assert!(is_ipv6_host_unavailable(&io::Error::from_raw_os_error(
                code
            )));
        }
        for code in [10013, 10049, 10065, 10054, 10060, 10061] {
            assert!(!is_ipv6_host_unavailable(&io::Error::from_raw_os_error(
                code
            )));
        }
    }

    #[cfg(unix)]
    #[test]
    fn conclusive_unix_ipv6_errors_are_recognized() {
        for code in [
            libc::ENETUNREACH,
            libc::EADDRNOTAVAIL,
            libc::EAFNOSUPPORT,
            libc::EHOSTUNREACH,
            libc::ENETDOWN,
        ] {
            assert!(is_ipv6_connect_failure(&io::Error::from_raw_os_error(code)));
        }
        for code in [libc::ENETUNREACH, libc::EAFNOSUPPORT, libc::ENETDOWN] {
            assert!(is_ipv6_host_unavailable(&io::Error::from_raw_os_error(
                code
            )));
        }
        for code in [libc::EADDRNOTAVAIL, libc::EHOSTUNREACH, libc::ECONNRESET] {
            assert!(!is_ipv6_host_unavailable(&io::Error::from_raw_os_error(
                code
            )));
        }
        assert!(!is_ipv6_connect_failure(&io::Error::from_raw_os_error(
            libc::ECONNRESET
        )));
    }

    #[tokio::test]
    async fn flight_wakes_waiters_even_when_already_down() {
        let flight = Ipv6Flight::new();
        flight.mark_down();
        tokio::time::timeout(Duration::from_millis(100), flight.wait_down())
            .await
            .expect("already-down flight must not block");
    }

    #[tokio::test]
    async fn flight_wakes_pending_waiters() {
        let flight = Ipv6Flight::new();
        let waiter = flight.clone();
        let wait = tokio::spawn(async move { waiter.wait_down().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        flight.mark_down();
        tokio::time::timeout(Duration::from_millis(100), wait)
            .await
            .expect("waiter should wake on mark_down")
            .unwrap();
    }
}

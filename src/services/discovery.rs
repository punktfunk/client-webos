//! LAN discovery via mDNS. Direct mdns-sd dep to avoid pf-client-core's FFmpeg/PipeWire.
use std::time::Instant;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use pf_console_app::service::Browse;
use pf_console_app::services::discovery::{advert, DiscoveredHost};

/// mDNS service type punktfunk hosts advertise.
const SERVICE_TYPE: &str = "_punktfunk._udp.local.";

/// Turns a resolved record into a host by the consoles' advert parse (core's TXT rules), or
/// `None` if it isn't usable: another protocol, or no IPv4 address.
fn parse_discovery(info: &mdns_sd::ResolvedService) -> Option<DiscoveredHost> {
    let props = info.get_properties();
    let v4: Vec<std::net::Ipv4Addr> = info.get_addresses_v4().iter().copied().collect();
    let txt = |key: &str| props.get_property_val_str(key);
    let host = advert(info.get_fullname(), info.get_port(), &v4, txt);
    if host.is_none() {
        tracing::warn!(
            "mdns: resolved {} is no host this client can dial, skipping",
            info.get_fullname()
        );
    }
    host
}

/// mdns-sd doubles its PTR re-query interval every round (1s, 2s ... capped at an hour) and
/// discards a whole incoming message on any parse error, so answers lost inside one malformed
/// packet can leave the list empty for minutes. Restarting resets that backoff, but also its
/// traffic-quieting — hence this long, not shorter.
const REBROWSE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a fresh browse gets before a host it has not found counts as gone: mdns-sd has
/// queried four times by then (1 s, 2 s, 4 s, 8 s).
const BROWSE_SETTLE: std::time::Duration = std::time::Duration::from_secs(15);

/// A running browse for punktfunk hosts, drained from the menu tick. No thread of its own —
/// mdns-sd's daemon already runs one. That daemon re-queries on its own timers, so what keeps
/// discovery off the network during a stream is the console service dropping this (and with it
/// the daemon) when the menu loop exits, not the tick.
pub struct Discovery {
    daemon: ServiceDaemon,
    events: mdns_sd::Receiver<ServiceEvent>,
    last_browse: std::time::Instant,
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

impl Discovery {
    /// `None` if the daemon or initial browse won't start — discovery is then simply absent.
    pub fn start() -> Option<Self> {
        let daemon = ServiceDaemon::new()
            .inspect_err(|e| tracing::error!("mdns: ServiceDaemon::new failed: {e}"))
            .ok()?;
        let events = match daemon.browse(SERVICE_TYPE) {
            Ok(events) => events,
            Err(e) => {
                // The daemon's thread outlives its handle, so a failed start still has to stop it.
                tracing::error!("mdns: browse({SERVICE_TYPE}) failed: {e}");
                let _ = daemon.shutdown();
                return None;
            }
        };
        tracing::debug!("mdns: browsing {SERVICE_TYPE}");
        Some(Self {
            daemon,
            events,
            last_browse: std::time::Instant::now(),
        })
    }

    /// Hosts resolved since the last call, restarting the browse when due. Empty on almost
    /// every tick, which costs no allocation.
    pub fn poll(&mut self) -> Vec<DiscoveredHost> {
        let mut found = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            let ServiceEvent::ServiceResolved(info) = event else {
                tracing::debug!("mdns: {event:?}");
                continue;
            };
            let Some(host) = parse_discovery(&info) else {
                continue;
            };
            tracing::info!("mdns: resolved {} at {}:{}", host.name, host.addr, host.port);
            found.push(host);
        }
        // After the drain, not before: re-browsing swaps the receiver out and whatever it still
        // held goes with it.
        if self.last_browse.elapsed() >= REBROWSE_INTERVAL {
            self.rebrowse();
        }
        found
    }

    /// When the current browse started, once it has had [`BROWSE_SETTLE`] to find every host
    /// that is up. An advert last seen before then belongs to a host that has gone quiet.
    pub fn settled_browse(&self) -> Option<std::time::Instant> {
        (self.last_browse.elapsed() >= BROWSE_SETTLE).then_some(self.last_browse)
    }

    /// Starts the browse over now. [`Self::poll`] does this on its interval; a player asking
    /// shouldn't have to wait that out.
    pub fn rebrowse(&mut self) {
        // Without the stop, the old retransmission chain keeps running and they stack one per
        // interval. It also drops the cache, which is what makes hosts resolve from scratch.
        let _ = self.daemon.stop_browse(SERVICE_TYPE);
        match self.daemon.browse(SERVICE_TYPE) {
            Ok(events) => self.events = events,
            // The stop already removed the querier, so nothing more arrives until the
            // next interval retries this.
            Err(e) => tracing::error!("mdns: re-browse({SERVICE_TYPE}) failed: {e}"),
        }
        self.last_browse = std::time::Instant::now();
    }
}

/// The console service's browse: the daemon, or `None` while it would not start. Rescan starts
/// the browse over, or tries the daemon again.
pub struct MdnsBrowse(Option<Discovery>);

impl MdnsBrowse {
    pub fn start() -> Self {
        Self(Discovery::start())
    }
}

impl Browse for MdnsBrowse {
    fn poll(&mut self) -> Vec<DiscoveredHost> {
        self.0.as_mut().map(Discovery::poll).unwrap_or_default()
    }

    /// One advert per `addr:port`, kept until a settled re-browse has not found it: mdns-sd
    /// resolves a host once per browse, and a sleeping box sends no goodbye.
    fn hear(&self, heard: &mut Vec<(DiscoveredHost, Instant)>, arrived: Vec<DiscoveredHost>, now: Instant) -> bool {
        let changed = !arrived.is_empty();
        for host in arrived {
            heard.retain(|(d, _)| (d.addr.as_str(), d.port) != (host.addr.as_str(), host.port));
            heard.push((host, now));
        }
        let before = heard.len();
        if let Some(since) = self.0.as_ref().and_then(Discovery::settled_browse) {
            heard.retain(|(_, at)| *at >= since);
        }
        changed | (heard.len() != before)
    }

    fn rescan(&mut self) {
        match &mut self.0 {
            Some(discovery) => discovery.rebrowse(),
            None => self.0 = Discovery::start(),
        }
    }
}

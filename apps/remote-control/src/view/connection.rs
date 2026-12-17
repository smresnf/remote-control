use super::*;
use super::session::run_connected;

/// The session's own key and its device proof (see `ident`).
fn session_key(a: &ViewArgs) -> Result<(SecretKey, String)> {
    let mut lines = std::io::stdin().lines();
    if a.private_display {
        let grant = lines.next().transpose()?.ok_or_else(|| anyhow!("missing private display grant"))?;
        if grant.parse::<EndpointId>().is_err() { bail!("invalid private display grant"); }
        *CHILD_GRANT.lock().unwrap() = Some(grant);
    }
    if a.proof_stdin {
        let mut next = || lines.next().transpose().ok().flatten().unwrap_or_default();
        let (hex, proof) = (next(), next());
        let bytes: Vec<u8> = (0..hex.trim().len() / 2)
            .filter_map(|i| u8::from_str_radix(hex.trim().get(i * 2..i * 2 + 2)?, 16).ok())
            .collect();
        let arr: [u8; 32] = bytes.try_into().map_err(|_| anyhow!("--proof-stdin: bad session key"))?;
        return Ok((SecretKey::from_bytes(&arr), proof.trim().to_string()));
    }
    let device = net::load_key(&a.key.clone().unwrap_or_else(net::default_key_path))?;
    let session = SecretKey::generate();
    let proof = crate::ident::issue(&device, session.public());
    Ok((session, proof))
}

/// Parsed `"ok\t{addrs}\t{via}\t{own}\t{public}[\t{name}]"` reply from the local node's `dial` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DialPlan {
    pub(super) addrs: Vec<SocketAddr>,
    pub(super) via: Vec<RelayUrl>,
    pub(super) own: Vec<RelayUrl>,
    pub(super) public: bool,
}

pub(super) fn parse_dial_reply(reply: &str) -> Option<DialPlan> {
    let body = reply.strip_prefix("ok\t")?;
    let mut parts = body.split('\t');
    let addrs_s = parts.next()?;
    let via_s = parts.next()?;
    let own_s = parts.next()?;
    let public_s = parts.next()?;
    let addrs = addrs_s
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect();
    let via = via_s
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<RelayUrl>().ok())
        .collect();
    let own = own_s
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<RelayUrl>().ok())
        .collect();
    let public = public_s.trim() != "0";
    Some(DialPlan { addrs, via, own, public })
}

/// How this window reaches the host, on either 线路.
pub(super) struct Link {
    id: EndpointId,
    secret: SecretKey,
    relays: net::Relays,
    addrs: Vec<SocketAddr>,
    via: Vec<RelayUrl>,
    /// Initial `--no-public` flag; node refreshes may never re-enable public relays.
    no_public: bool,
    /// True only when lobby-launched (`--proof-stdin`); manual CLI invocations never
    /// query or clobber their explicit `--addr`/`--no-public` from another local node.
    pub(super) from_lobby: bool,
}

impl Link {
    fn new(a: &ViewArgs, secret: SecretKey, proof: String) -> Link {
        let mut own = a.relay.clone();
        let mut theirs = a.via.clone();
        if a.no_public {
            own.retain(|u| net::public_index(u).is_none());
            theirs.retain(|u| net::public_index(u).is_none());
        }
        let mut via = theirs.clone();
        // An empty lobby plan is authoritative (e.g. temporary LAN peers).
        if via.is_empty() && !a.proof_stdin {
            via = own.clone();
            if !a.no_public && via.is_empty() {
                via = net::public_relays();
            }
        }
        let relays = net::Relays { own, public: !a.no_public, theirs, token: Some(proof), keep: false };
        // 只走中转 with a primary relay set tests that relay alone (no rollover).
        let settings = crate::store::Settings::load(&crate::store::settings_path(&a.key.clone().unwrap_or_else(net::default_key_path)));
        if settings.primary {
            net::set_primary(settings.relays.first().cloned().unwrap_or_default());
        }
        Link {
            id: a.id,
            secret,
            relays,
            addrs: a.addr.clone(),
            via,
            no_public: a.no_public,
            from_lobby: a.proof_stdin,
        }
    }

    fn own_with_primary(&self, primary: &[RelayUrl]) -> Vec<RelayUrl> {
        let own: Vec<RelayUrl> = self.via.iter().filter(|u| net::public_index(u).is_none()).cloned().collect();
        let only: Vec<RelayUrl> = own.iter().filter(|u| primary.iter().any(|p| rc_net::select::same_relay(p, u))).cloned().collect();
        if only.is_empty() { own } else { only }
    }

    /// The self-hosted relays to the host: what 只走中转 goes through (a
    /// public relay carries no session, see `rc_net::select`). With a
    /// primary relay set and offered by the host, only that one.
    pub(super) fn own(&self) -> Vec<RelayUrl> {
        let primary = rc_net::select::primary();
        self.own_with_primary(&primary)
    }

    fn dial_parts_with_primary(&self, relay_only: bool, primary: &[RelayUrl]) -> (Vec<SocketAddr>, Vec<RelayUrl>) {
        let own = self.own_with_primary(primary);
        match (relay_only, own.is_empty()) {
            (false, _) => (self.addrs.clone(), self.via.clone()),
            (true, true) if self.from_lobby || !self.relays.public => (Vec::new(), Vec::new()),
            // --relay-only without a self-hosted relay (tests): the relays it has.
            (true, true) => (Vec::new(), self.via.clone()),
            (true, false) => (Vec::new(), own),
        }
    }

    fn dial_parts(&self, relay_only: bool) -> (Vec<SocketAddr>, Vec<RelayUrl>) {
        let primary = rc_net::select::primary();
        self.dial_parts_with_primary(relay_only, &primary)
    }

    fn dial_target_with_primary(&self, relay_only: bool, primary: &[RelayUrl]) -> EndpointAddr {
        let (ips, via) = self.dial_parts_with_primary(relay_only, primary);
        net::dial_addr(self.id, &ips, &via)
    }

    fn dial_target(&self, relay_only: bool) -> EndpointAddr {
        let primary = rc_net::select::primary();
        self.dial_target_with_primary(relay_only, &primary)
    }

    /// Merges a refreshed local-node dial plan into this `Link` while honoring
    /// `--no-public` and keeping fallback addresses if the node momentarily has
    /// none (e.g. during a host restart). Returns any newly discovered
    /// self-hosted relay URLs that must be learned + registered on the live
    /// endpoint with our device-proof `auth_token`.
    fn merge_dial(&mut self, plan: DialPlan) -> Vec<RelayUrl> {
        let mut old_known: Vec<RelayUrl> = Vec::new();
        for u in self.relays.own.iter().chain(&self.relays.theirs) {
            if net::public_index(u).is_none() && !old_known.contains(u) {
                old_known.push(u.clone());
            }
        }

        let allow_public = plan.public && !self.no_public;
        self.relays.public = allow_public;

        if !plan.addrs.is_empty() {
            let max_addrs = 8usize.max(plan.addrs.len());
            let mut merged = Vec::with_capacity(plan.addrs.len() + self.addrs.len());
            for a in plan.addrs {
                if !merged.contains(&a) {
                    merged.push(a);
                }
            }
            for &old in &self.addrs {
                if merged.len() >= max_addrs {
                    break;
                }
                if !merged.contains(&old) {
                    merged.push(old);
                }
            }
            self.addrs = merged;
        }

        let mut new_own: Vec<RelayUrl> = Vec::new();
        for u in plan.own {
            if net::public_index(&u).is_none() && !new_own.contains(&u) {
                new_own.push(u);
            }
        }
        self.relays.own = new_own;

        let mut new_via: Vec<RelayUrl> = Vec::new();
        for u in plan.via {
            if (!allow_public && net::public_index(&u).is_some()) || new_via.contains(&u) {
                continue;
            }
            new_via.push(u);
        }
        self.via = new_via.clone();
        self.relays.theirs = new_via;

        let mut newly_discovered = Vec::new();
        for u in self.relays.own.iter().chain(&self.relays.theirs) {
            if net::public_index(u).is_none() && !old_known.contains(u) && !newly_discovered.contains(u) {
                newly_discovered.push(u.clone());
            }
        }
        newly_discovered
    }

    fn endpoint_relays(&self, relay_only: bool) -> net::Relays {
        let own = self.own();
        match (relay_only, own.is_empty()) {
            (false, _) => self.relays.clone(),
            (true, true) if self.from_lobby || !self.relays.public => {
                net::Relays { public: false, theirs: Vec::new(), ..self.relays.clone() }
            }
            // --relay-only without a self-hosted relay (tests): the relays it has.
            (true, true) => self.relays.clone(),
            (true, false) => net::Relays { public: false, theirs: own, ..self.relays.clone() },
        }
    }

    /// A new endpoint and the host's address. An endpoint with IP transports
    /// always finds the direct paths and one without never does, so another
    /// 线路 is another endpoint.
    async fn open(&self, relay_only: bool) -> Result<(Endpoint, EndpointAddr)> {
        let relays = self.endpoint_relays(relay_only);
        let ep = net::endpoint(self.secret.clone(), &relays, !relay_only).await?;
        Ok((ep, self.dial_target(relay_only)))
    }
}

/// How long 只走中转 tries the relay before it goes 自动 again; never with a
/// primary relay set: 只走中转 then tests that relay (see [`testing_relay`]).
pub(super) const RELAY_TRY: Duration = Duration::from_secs(10);

/// 只走中转 with a primary relay: a test of that relay, which stays on it.
pub(super) fn testing_relay() -> bool {
    !rc_net::select::primary().is_empty()
}


async fn dial_link(ep: &Endpoint, link: &mut Link, relay_only: bool, limit: Duration) -> net::DialResult {
    let (addrs, relays) = link.dial_parts(relay_only);
    rc_relay::tls::learn_all(&relays);
    let outcome = net::connect_with_fallback(ep, link.id, &addrs, &relays, &[], crate::proto::ALPN, limit, || None).await;
    if outcome.poisoned_addrs {
        // This viewer has its own UDP socket. The node's id-only clear would
        // discard addresses learned by a newer Meet while our dial was in flight.
        log!("stale direct address caused handshake abort; cleared this viewer's cached addresses");
        link.addrs.clear();
    }
    outcome.result
}

/// Named-pipe I/O is blocking; never run it on the control/media reader.
async fn local_node_reply(req: String) -> Option<String> {
    tokio::time::timeout(
        Duration::from_millis(500),
        tokio::task::spawn_blocking(move || {
            crate::node::call_here_with_wait(&req, Duration::from_millis(250))
        }),
    )
    .await
    .ok()?
    .ok()?
    .ok()
}

/// Refresh the live map with the exact relay policy used when opening this route.
async fn refresh_link_from_node(ep: &Endpoint, link: &mut Link, relay_only: bool) {
    if !link.from_lobby {
        return;
    }
    let Some(raw) = local_node_reply(format!("dial\t{}", link.id)).await else { return };
    let Some(plan) = parse_dial_reply(&raw) else { return };
    let old_addrs = link.addrs.clone();
    let old_via = link.via.clone();
    let before = link.endpoint_relays(relay_only).map().unwrap_or_else(iroh::RelayMap::empty);
    let new_relays = link.merge_dial(plan);
    let after = link.endpoint_relays(relay_only).map().unwrap_or_else(iroh::RelayMap::empty);
    for url in before.urls::<Vec<_>>() {
        if !after.contains(&url) {
            ep.remove_relay(&url).await;
        }
    }
    for url in after.urls::<Vec<_>>() {
        if !before.contains(&url) {
            ep.insert_relay(url.clone(), after.get(&url).expect("URL from new relay map")).await;
        }
    }
    if link.addrs != old_addrs || link.via != old_via || before != after {
        log!(
            "refreshed dial candidates from local node: {} direct, {} relay ({} new self-hosted)",
            link.addrs.len(),
            link.via.len(),
            new_relays.len()
        );
    }
}

pub(super) fn run_inner(a: &ViewArgs) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let t_start = Instant::now();
    crate::term::set_session(a.id, &a.name.clone().unwrap_or_else(|| a.id.fmt_short().to_string()));
    status("connecting");
    // A window popped out of another one shows that display alone and opens no
    // further windows; the one it came from opens sessions to the same host.
    let (secret, proof) = session_key(a)?;
    let auth_ready = Instant::now();
    log!("viewer startup: session credentials ready at {} ms", t_start.elapsed().as_millis());
    if a.popout_pipe { crate::popout_link::start_reader()?; }
    window::set_parent(a.parent.unwrap_or(0));
    if let Some(display) = a.display.clone() {
        window::set_detached(&display);
    } else {
        let _ = DETACH.set(DetachSpec {
            device: a.id.to_string(),
            key: a.key.clone().unwrap_or_else(net::default_key_path),
            addr: a.addr.clone(),
            via: a.via.clone(),
            relay: a.relay.clone(),
            no_public: a.no_public,
            relay_only: a.relay_only,
            read_only: a.view_only,
            lobby_issuer: if a.proof_stdin {
                if proof.is_empty() { bail!("missing lobby session proof") }
                Some(crate::ident::identify(secret.public(), &proof)?)
            } else { None },
        });
    }
    // Every window of this device takes the picture the others chose: that
    // choice is the device's line, so each window only watches that file.
    crate::quality::follow_shared(a.id.to_string());
    // Whether HEVC (and its 4:4:4) decodes here, found out while connecting.
    #[cfg(windows)]
    let hevc = std::thread::spawn(|| -> Result<u8> {
        mf::init_thread()?;
        let gpu = Gpu::default_adapter()?;
        Decoder::available(&gpu.device, Codec::Hevc)?;
        Ok(CAN_HEVC | if Decoder::can_444(&gpu.device) { CAN_HEVC444 } else { 0 })
    });
    #[cfg(not(windows))]
    let hevc = std::thread::spawn(|| -> Result<u8> {
        let _ = CAN_HEVC444;
        render::hevc_caps()
    });
    crate::cc::set_pacing_gain(a.floor_pacing);
    let mut link = Link::new(a, secret, proof.clone());
    let mut relay_only = a.relay_only || (!link.own().is_empty() && crate::quality::saved(&a.id.to_string()).relay_only);
    let bind_start = Instant::now();
    let (mut ep, _) = rt.block_on(link.open(relay_only))?;
    log!("viewer startup: setup {} ms, endpoint creation {} ms",
        bind_start.duration_since(auth_ready).as_millis(), bind_start.elapsed().as_millis());
    let first_limit = if relay_only && !a.relay_only && !testing_relay() { RELAY_TRY } else { Duration::from_secs(15) };
    let init_parts = link.dial_parts(relay_only);
    log!(
        "initial dial ({}): {} direct addr(s), {} relay(s)",
        if relay_only { "relay-only" } else { "auto" },
        init_parts.0.len(),
        init_parts.1.len()
    );
    let dial_start = Instant::now();
    let mut first = rt.block_on(dial_link(&ep, &mut link, relay_only, first_limit));
    log!("viewer startup: first dial took {} ms", dial_start.elapsed().as_millis());
    if relay_only && !a.relay_only && !testing_relay() && !matches!(first, net::DialResult::Connected(_)) {
        log!("no connection through the relay in {} s: 自动 instead", RELAY_TRY.as_secs());
        rt.block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(1500), ep.close()).await;
        });
        relay_only = false;
        (ep, _) = rt.block_on(link.open(false))?;
        first = rt.block_on(dial_link(&ep, &mut link, false, Duration::from_secs(15)));
    } else if !relay_only && link.from_lobby && !matches!(first, net::DialResult::Connected(_)) {
        // Cold-start recovery: if the first attempt raced relay/QAD startup or
        // hit a stale direct address, refresh candidates from the local node,
        // clear inactive IP paths in memory, and perform one fast retry.
        let tried_addrs = link.addrs.clone();
        log!("initial dial did not connect; refreshing candidates from local node and retrying once");
        first = rt.block_on(async {
            ep.clear_ip_addrs(link.id).await;
            refresh_link_from_node(&ep, &mut link, false).await;
            let (_, relays) = link.dial_parts(false);
            if !relays.is_empty() {
                let _ = tokio::time::timeout(Duration::from_millis(1200), ep.online()).await;
            }
            // If the node returned the exact same non-LAN addresses that just failed
            // and relays exist, drop those stale WAN addresses on the recovery retry
            // so the handshake succeeds via relay and upgrades via QNT.
            if link.addrs == tried_addrs && !relays.is_empty() {
                link.addrs.retain(|a| net::is_lan(a.ip()));
            }
            dial_link(&ep, &mut link, false, Duration::from_secs(10)).await
        });
    }
    let target = link.dial_target(relay_only);
    let no_answer = tr(
        "连不上对方：没有回应（对方没开机、没联网、睡着了，或者找不到通路）",
        "Cannot connect: no response (remote PC is off, offline, asleep, or unreachable)",
    );
    let connected = match first {
        net::DialResult::Connected(conn) => Ok(conn),
        // The handshake gave up: quinn's idle timeout.
        net::DialResult::Failed(e) if format!("{e:#}").contains("timed out") => Err(anyhow!(no_answer)),
        net::DialResult::Failed(e) => Err(anyhow!("{}{e:#}", tr("连不上对方：", "Cannot connect: "))),
        net::DialResult::TimedOut => Err(anyhow!(no_answer)),
    };
    let r = connected.and_then(|conn| {
        let caps = match hevc.join() {
            Ok(Ok(caps)) => caps,
            Ok(Err(e)) => {
                log!("no HEVC decoding here ({e:#}); asking for H.264");
                0
            }
            Err(_) => 0,
        } | crate::proto::CAN_NO_WINDOWS
            | if a.view_only { 0 } else { crate::proto::CAN_RELATIVE_MOUSE | crate::proto::CAN_LOCK_KEYS }
            | if a.display.is_some() {
                crate::proto::CAN_DETACHED_DISPLAY
            } else {
                crate::proto::CAN_PRIVATE_POPOUT | if a.view_only { 0 } else { crate::proto::CAN_VDISPLAY_MEMORY }
            };
        // The Mac viewer supports relative input but not lock-key sync,
        // pop-out windows or virtual display memory.
        #[cfg(not(windows))]
        let caps = caps & !(crate::proto::CAN_LOCK_KEYS
            | crate::proto::CAN_DETACHED_DISPLAY | crate::proto::CAN_PRIVATE_POPOUT | crate::proto::CAN_VDISPLAY_MEMORY);
        run_connected(&rt, a, Route { link, ep: ep.clone(), target, relay_only }, &conn, t_start, caps, proof)
    });
    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(2), ep.close()).await;
    });
    r
}

/// The connection's endpoint and 线路, replaced when 线路 changes.
pub(super) struct Route {
    pub(super) link: Link,
    pub(super) ep: Endpoint,
    target: EndpointAddr,
    pub(super) relay_only: bool,
}

impl Route {
    /// Manual CLI and an explicitly relay-only route must not initiate direct probes.
    pub(super) fn public_pause_route(&self, conn: &Connection) -> Option<(Endpoint, Connection)> {
        (self.link.from_lobby && !self.relay_only && self.link.relays.public)
            .then(|| (self.ep.clone(), conn.clone()))
    }

    /// Over to `relay_only`: the old endpoint goes first, so the relays never
    /// see this session key twice.
    pub(super) async fn switch(&mut self, relay_only: bool) -> Result<()> {
        let _ = tokio::time::timeout(Duration::from_millis(1500), self.ep.close()).await;
        let (ep, target) = self.link.open(relay_only).await?;
        (self.ep, self.target, self.relay_only) = (ep, target, relay_only);
        Ok(())
    }

    pub(super) async fn dial(&mut self, limit: Duration) -> net::DialResult {
        let res = dial_link(&self.ep, &mut self.link, self.relay_only, limit).await;
        self.target = self.link.dial_target(self.relay_only);
        res
    }

    /// Queries the local node for fresh candidate addresses and relays before
    /// reconnecting. No-op for manual CLI invocations (`!from_lobby`) and
    /// bounded so a stalled/absent pipe never blocks reconnect.
    pub(super) async fn refresh_from_node(&mut self) {
        refresh_link_from_node(&self.ep, &mut self.link, self.relay_only).await;
        self.target = self.link.dial_target(self.relay_only);
    }
}

const MAX_LIVE_WAN_PROBES: usize = 6;

// Only the dedicated local IPC reply is eligible, never the old dial plan or device name.
fn new_live_wan<'a>(reply: &str, seen: &'a mut Vec<SocketAddr>) -> &'a [SocketAddr] {
    let first = seen.len();
    if let Some(csv) = reply.strip_prefix("ok\t").filter(|s| !s.contains('\t')) {
        for addr in csv.trim().split(',').take(MAX_LIVE_WAN_PROBES).filter_map(|s| s.parse::<SocketAddr>().ok()) {
            if seen.len() == MAX_LIVE_WAN_PROBES {
                break;
            }
            if addr.port() != 0 && !seen.contains(&addr) {
                seen.push(addr);
            }
        }
    }
    &seen[first..]
}

/// Per control stream: idle until the host reports public-only, then at most
/// four local lookups and six distinct probes, all on this viewer's own endpoint.
pub(super) async fn watch_public_pause(ep: Endpoint, conn: Connection, mut paused: tokio::sync::watch::Receiver<(bool, u64)>) {
    let id = conn.remote_id();
    let mut next_lookup = tokio::time::Instant::now();
    let mut episode = 0;
    // A rapid resume -> pause can coalesce in a watch channel. Keep an episode ID
    // so the second pause still gets a fresh budget even when we never saw false.
    loop {
        episode = match paused.wait_for(|&(on, n)| on && n != episode).await {
            Ok(state) => state.1,
            Err(_) => return,
        };
        let probe = async {
            let mut seen = Vec::new();
            let started = tokio::time::Instant::now();
            for delay in [0, 2, 5, 8] {
                tokio::time::sleep_until(next_lookup.max(started + Duration::from_secs(delay))).await;
                if conn.close_reason().is_some() {
                    break;
                }
                if net::selected_path_kind_rtt(&conn).0 != net::PathKind::Public {
                    continue;
                }
                next_lookup = tokio::time::Instant::now() + Duration::from_secs(1);
                let Some(reply) = local_node_reply(format!("dial-live-wan\t{id}")).await else { continue };
                if conn.close_reason().is_some() || net::selected_path_kind_rtt(&conn).0 != net::PathKind::Public {
                    continue;
                }
                for &addr in new_live_wan(&reply, &mut seen) {
                    ep.try_direct_addr(id, addr);
                }
                if seen.len() >= MAX_LIVE_WAN_PROBES {
                    break;
                }
            }
        };
        // A resume, stream abort (sender dropped), or closed connection cancels
        // outstanding work. The control reader never waits for a local IPC reply.
        tokio::select! {
            biased;
            _ = conn.closed() => return,
            changed = paused.wait_for(|&(on, n)| !on || n != episode) => if changed.is_err() { return },
            _ = probe => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_pause_only_probes_new_live_wan_candidates_within_budget() {
        let mut seen = Vec::new();
        for raw in ["err\tunknown command", "ok\t", "ok\tbad", "ok\t8.8.8.8:0", "ok\t8.8.8.8:1,8.8.8.8:2\tvia\town\t1\tname"] {
            assert!(new_live_wan(raw, &mut seen).is_empty());
        }
        let a: SocketAddr = "8.8.8.8:1".parse().unwrap();
        let b: SocketAddr = "9.9.9.9:2".parse().unwrap();
        assert_eq!(new_live_wan("ok\t8.8.8.8:1,8.8.8.8:1", &mut seen), &[a]);
        assert_eq!(new_live_wan("ok\t8.8.8.8:1,9.9.9.9:2", &mut seen), &[b]);
        assert!(new_live_wan("ok\t8.8.8.8:1", &mut seen).is_empty());
        assert_eq!(new_live_wan("ok\t8.8.8.8:3,8.8.8.8:4,8.8.8.8:5,8.8.8.8:6,8.8.8.8:7", &mut seen).len(), 4);
        assert!(new_live_wan("ok\t8.8.8.8:8", &mut seen).is_empty());
    }

    fn cli_link(flags: &[&str]) -> Link {
        use clap::Parser;
        let id = SecretKey::from_bytes(&[9; 32]).public().to_string();
        let cmd = ["remote-control", "view", &id, "--key", "test-no-public/device.key", "--addr", "192.168.1.5:1111"];
        let cli = crate::Cli::try_parse_from(cmd.into_iter().chain(flags.iter().copied())).unwrap();
        let Some(crate::Cmd::View(args)) = cli.cmd else { unreachable!() };
        Link::new(&args, SecretKey::from_bytes(&[7; 32]), "proof".into())
    }

    #[test]
    fn no_public_filters_explicit_relays_before_dial_and_bind() {
        let public = net::PUBLIC_RELAYS[0];
        let own = "https://own.example/";
        let peer = "https://peer.example/";
        let own_url: RelayUrl = own.parse().unwrap();
        let peer_url: RelayUrl = peer.parse().unwrap();
        let mixed = cli_link(&["--no-public", "--via", public, "--via", peer, "--relay", public, "--relay", own]);
        assert_eq!(mixed.relays.own, [own_url.clone()]);
        assert_eq!(mixed.relays.theirs, [peer_url.clone()]);

        let fallback = cli_link(&["--no-public", "--via", public, "--relay", own]);
        assert!(fallback.relays.theirs.is_empty());
        assert_eq!(fallback.relays.own, [own_url.clone()]);

        let blocked = cli_link(&["--no-public", "--relay-only", "--via", public, "--relay", public]);
        assert!(blocked.relays.own.is_empty() && blocked.relays.theirs.is_empty());
        assert!(blocked.relays.map().is_none());

        for (link, expected) in [(mixed, vec![peer_url]), (fallback, vec![own_url]), (blocked, vec![])] {
            assert!(!link.relays.public);
            assert_eq!(link.via, expected);
            for relay_only in [false, true] {
                let (ips, via) = link.dial_parts_with_primary(relay_only, &[]);
                assert_eq!(ips.is_empty(), relay_only);
                assert_eq!(via, expected);
                let target = link.dial_target_with_primary(relay_only, &[]);
                assert_eq!(target.relay_urls().cloned().collect::<Vec<_>>(), expected);
            }
        }
    }

    #[test]
    fn explicit_public_relays_are_kept_without_no_public() {
        let public = net::PUBLIC_RELAYS[0];
        let link = cli_link(&["--via", public, "--relay", public]);
        assert!(link.relays.public);
        assert_eq!(link.via, [net::public_relays()[0].clone()]);
        assert_eq!(link.relays.own, link.via);
        assert_eq!(link.relays.theirs, link.via);
    }

    #[test]
    fn parse_and_merge_dial_reply_respects_policy_and_fallback() {
        let pub_relay = net::public_relays()[0].clone();
        let r1: RelayUrl = "https://203.0.113.10:7843/?rc-cert=aaa".parse().unwrap();
        let r2: RelayUrl = "https://203.0.113.20:7843/?rc-cert=bbb".parse().unwrap();
        let own2: RelayUrl = "https://203.0.113.30:7843/?rc-cert=ccc".parse().unwrap();
        let a_old: SocketAddr = "192.168.1.5:1111".parse().unwrap();
        let a_new: SocketAddr = "192.168.1.5:2222".parse().unwrap();
        let a_vpn: SocketAddr = "10.0.0.5:3333".parse().unwrap();

        // Reject error / malformed replies.
        assert!(parse_dial_reply("err\tbad id").is_none());
        assert!(parse_dial_reply("ok\t192.168.1.5:1111").is_none());

        // Parse 5-field reply (including trailing display name).
        let reply = format!("ok\t{a_new},{a_vpn}\t{pub_relay},{r1},{r2}\t{own2}\t1\tHostPC");
        let plan = parse_dial_reply(&reply).unwrap();
        assert_eq!(plan.addrs, vec![a_new, a_vpn]);
        assert_eq!(plan.via, vec![pub_relay.clone(), r1.clone(), r2.clone()]);
        assert_eq!(plan.own, vec![own2.clone()]);
        assert!(plan.public);

        // 1) no_public=true must NEVER re-enable public relays even when node says public=1.
        let secret = SecretKey::from_bytes(&[7; 32]);
        let peer_id = SecretKey::from_bytes(&[9; 32]).public();
        let mut link = Link {
            id: peer_id,
            secret: secret.clone(),
            relays: net::Relays { own: vec![], public: false, theirs: vec![r1.clone()], token: Some("proof".into()), keep: false },
            addrs: vec![a_old],
            via: vec![r1.clone()],
            no_public: true,
            from_lobby: true,
        };
        let new_relays = link.merge_dial(plan.clone());
        assert!(!link.relays.public, "--no-public must never be re-enabled");
        assert!(link.via.iter().all(|u| net::public_index(u).is_none()));
        assert_eq!(link.addrs, vec![a_new, a_vpn, a_old], "fresh addrs come first");
        assert_eq!(new_relays, vec![own2.clone(), r2.clone()]);
        // Repeating the same plan reports no newly discovered relays.
        assert!(link.merge_dial(plan.clone()).is_empty());

        // 2) relay_only=true excludes direct IPs & public relays and honors primary().
        let mut link_ro = Link {
            id: peer_id,
            secret,
            relays: net::Relays { own: vec![], public: true, theirs: vec![r1.clone()], token: Some("proof".into()), keep: false },
            addrs: vec![a_old],
            via: vec![r1.clone()],
            no_public: false,
            from_lobby: true,
        };
        let _ = link_ro.merge_dial(plan);
        let t_primary = link_ro.dial_target_with_primary(true, &[r2.clone()]);
        assert_eq!(t_primary.ip_addrs().count(), 0, "relay_only excludes direct IPs");
        let relays_primary: Vec<RelayUrl> = t_primary.relay_urls().cloned().collect();
        assert_eq!(relays_primary, vec![r2.clone()], "primary relay must be honored");

        let t_any = link_ro.dial_target_with_primary(true, &[]);
        assert_eq!(t_any.ip_addrs().count(), 0);
        assert!(t_any.relay_urls().all(|u| net::public_index(u).is_none()));

        // 3) Empty refreshed addrs during host restart keeps existing addrs as fallback.
        let before_addrs = link_ro.addrs.clone();
        let empty_addrs = parse_dial_reply(&format!("ok\t\t{r1}\t\t0")).unwrap();
        let _ = link_ro.merge_dial(empty_addrs);
        assert_eq!(link_ro.addrs, before_addrs);
        assert!(!link_ro.relays.public);
        assert!(link_ro.relays.own.is_empty(), "deleted own relay must not survive");
        assert_eq!(link_ro.via, vec![r1.clone()]);

        let public_only = parse_dial_reply(&format!("ok\t\t{pub_relay}\t\t1")).unwrap();
        assert!(link_ro.merge_dial(public_only).is_empty());
        assert_eq!(link_ro.via, [pub_relay]);
        assert_eq!(link_ro.endpoint_relays(false).map().unwrap().len(), net::public_relays().len());
        assert!(link_ro.endpoint_relays(true).map().is_none());

        let lan_only = parse_dial_reply("ok\t192.168.1.5:2222\t\t\t0").unwrap();
        assert!(link_ro.merge_dial(lan_only).is_empty());
        assert!(link_ro.via.is_empty() && link_ro.relays.theirs.is_empty());
        assert!(link_ro.endpoint_relays(false).map().is_none());
    }
}
